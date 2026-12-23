#!/usr/bin/env python3
"""Extract signed GSP-RM boot ucode payloads from MIT-licensed NVIDIA open-gpu-kernel-modules
source (`--620-src`) or an unstripped open-gpu-kernel-modules `nv-kernel.o_binary` (`--rm-object`).

Packs the decompressed per-chip GSP RISC-V bootloader (`GspRmBoot`), SEC2 HS booter
load/unload (`BooterLoadUcode` / `BooterUnloadUcode`), and SEC2 generic bootloader
(`Sec2GenericBl`) into an offline `NVRSGB01` binary container pending kernel runtime
integration (installing a `*_boot.fw` pack does not change the firmware currently
loaded by `nvidia_rs.ko`).

GA103/GA104/GA106/GA107 share the `ga102` boot pack (`chip_id = 4`, `ga102_boot.fw`),
so `--chip ga106` (and sibling aliases) resolves to canonical `ga102`.

Only signed GPU ucode data payloads are copied; no x86_64 CPU code is extracted.
Licensing note: the source `g_bindata_*.c` tables in NVIDIA open-gpu-kernel-modules carry
NVIDIA's MIT copyright (`Copyright (c) 2016-2026 NVIDIA CORPORATION & AFFILIATES`). If any
generated `*_boot.fw` pack is redistributed, preserve the MIT copyright and permission notice
(see `licenses/gsp-rm-boot-620-mit.txt`). Do not use `--rm-object` on proprietary closed-source
binaries if redistributing output.

Container layout (little endian, all section payloads 8-byte aligned):
  0x00  magic[8]      = b"NVRSGB01"
  0x08  version: u32  = 1
  0x0c  chip_id: u32  = 1=TU102, 2=TU116, 3=GA100, 4=GA102, 5=AD102
  0x10  count: u32    = number of section entries
  0x14  flags: u32    = 0
  0x18  sha256[32]    = SHA-256 over concatenated decompressed sections (or rm-object)
  0x38  entries[count], 16 bytes each:
          kind: u32   (1=BOOT_DESC_PROD, 2=BOOT_IMG_PROD,
                       3=BOOT_DESC_DBG,  4=BOOT_IMG_DBG,
                       10=LOAD_HDR_PROD, 11=LOAD_IMG_PROD, 12=LOAD_SIG_PROD,
                       13=LOAD_HDR_DBG,  14=LOAD_IMG_DBG,  15=LOAD_SIG_DBG,
                       16=LOAD_PATCH_LOC, 17=LOAD_PATCH_META, 18=LOAD_PATCH_SIG, 19=LOAD_NUM_SIGS,
                       20=UNLOAD_HDR_PROD, 21=UNLOAD_IMG_PROD, 22=UNLOAD_SIG_PROD,
                       23=UNLOAD_HDR_DBG,  24=UNLOAD_IMG_DBG,  25=UNLOAD_SIG_DBG,
                       26=UNLOAD_PATCH_LOC, 27=UNLOAD_PATCH_META, 28=UNLOAD_PATCH_SIG, 29=UNLOAD_NUM_SIGS,
                       30=SEC2_BL_DESC, 31=SEC2_BL_IMG)
          offset: u32
          size: u32
          reserved: u32

Exit codes:
  0  Pack validated, atomically committed to `--out`, and reported on stdout.
  1  Validation, input, or atomic-write error before commit (any prior `--out` file is intact).
  2  CLI argument error.
  3  Pack was atomically committed to `--out`, but writing the stdout summary failed;
     the stderr warning prints the committed file's full `pack_sha256`, and callers can
     confirm the destination bytes by verifying `sha256sum -- /path/to/ga102_boot.fw` against that digest
     (or re-running with a fresh `--out` path and comparing file bytes) rather than
     relying solely on the container header digest.
"""
from __future__ import annotations

import argparse
import hashlib
import os
import re
import struct
import sys
import tempfile
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MAGIC = b"NVRSGB01"
SEC2_BL_DESC_SIZE = struct.calcsize("<6I")
EXIT_REPORT_ERROR_AFTER_WRITE = 3

CHIPS = {
    "tu102": (1, "TU102"),
    "tu116": (2, "TU116"),
    "ga100": (3, "GA100"),
    "ga102": (4, "GA102"),
    "ad102": (5, "AD102"),
}

# Consumer Ampere (GA103/GA104/GA106/GA107) shares the GA102 GSP/SEC2 boot pack (`ga102_boot.fw`, chip_id=4).
CHIP_ALIASES = {
    "ga103": "ga102",
    "ga104": "ga102",
    "ga106": "ga102",
    "ga107": "ga102",
}


def resolve_chip_key(chip: str) -> str:
    return CHIP_ALIASES.get(chip, chip)

# (kind_id, archive_prefix, label_suffix)
SECTION_SPECS = [
    (1, "GspRmBoot", "UCODE_DESC_PROD"),
    (2, "GspRmBoot", "UCODE_IMAGE_PROD"),
    (3, "GspRmBoot", "UCODE_DESC_DBG"),
    (4, "GspRmBoot", "UCODE_IMAGE_DBG"),
    (10, "BooterLoadUcode", "HEADER_PROD"),
    (11, "BooterLoadUcode", "IMAGE_PROD"),
    (12, "BooterLoadUcode", "SIG_PROD"),
    (13, "BooterLoadUcode", "HEADER_DBG"),
    (14, "BooterLoadUcode", "IMAGE_DBG"),
    (15, "BooterLoadUcode", "SIG_DBG"),
    (16, "BooterLoadUcode", "PATCH_LOC"),
    (17, "BooterLoadUcode", "PATCH_META"),
    (18, "BooterLoadUcode", "PATCH_SIG"),
    (19, "BooterLoadUcode", "NUM_SIGS"),
    (20, "BooterUnloadUcode", "HEADER_PROD"),
    (21, "BooterUnloadUcode", "IMAGE_PROD"),
    (22, "BooterUnloadUcode", "SIG_PROD"),
    (23, "BooterUnloadUcode", "HEADER_DBG"),
    (24, "BooterUnloadUcode", "IMAGE_DBG"),
    (25, "BooterUnloadUcode", "SIG_DBG"),
    (26, "BooterUnloadUcode", "PATCH_LOC"),
    (27, "BooterUnloadUcode", "PATCH_META"),
    (28, "BooterUnloadUcode", "PATCH_SIG"),
    (29, "BooterUnloadUcode", "NUM_SIGS"),
]


def _decompress_bindata(
    raw: bytes,
    label: str,
    expected_len: int | None = None,
    compressed: bool | None = None,
) -> bytes:
    # Patch metadata scalars (4B/12B) are stored uncompressed unless metadata says otherwise.
    if compressed is False or (
        compressed is None and label in ("PATCH_LOC", "PATCH_META", "PATCH_SIG", "NUM_SIGS")
    ):
        if expected_len is not None and len(raw) < expected_len:
            raise SystemExit(
                f"uncompressed bindata truncated for {label}: got {len(raw)}, expected {expected_len}"
            )
        return raw[:expected_len] if expected_len is not None else raw
    if compressed is None and expected_len is not None and len(raw) == expected_len:
        try:
            out = zlib.decompress(raw, -15)
            if len(out) == expected_len:
                return out
        except zlib.error:
            return raw
    for wbits in (-15, 15, 47):
        try:
            out = zlib.decompress(raw, wbits)
            if expected_len is None or len(out) == expected_len:
                return out
        except zlib.error:
            pass
    raise SystemExit(f"failed to decompress compressed bindata payload for {label}")


def _parse_c_bindata_file(path: Path) -> dict[str, bytes]:
    """Parse one `g_bindata_*.c` file into `{sym_label: decompressed_bytes}`."""
    text = path.read_text(encoding="utf-8")
    out: dict[str, bytes] = {}

    # Parse `NvU64 ..._data[] = { 0x...ULL, ... };` blocks.
    arr_re = re.compile(
        r"static\s+BINDATA_CONST\s+NV_DECLARE_ALIGNED\(NvU64,\s*8\)\s+(\w+_data)\[\]\s*=\s*\{(.*?)\};",
        re.DOTALL,
    )
    arrays: dict[str, bytes] = {}
    for m in arr_re.finditer(text):
        sym = m.group(1)
        words = [int(x, 16) for x in re.findall(r"0x([0-9a-fA-F]+)ULL", m.group(2))]
        arrays[sym] = b"".join(struct.pack("<Q", w) for w in words)

    # Parse `RM_FLCN_BL_DESC ..._data = { ... };` (6 x u32 for Sec2GenericBl descriptor).
    bl_desc_re = re.compile(
        r"static\s+const\s+RM_FLCN_BL_DESC\s+(\w+_data)\s*=\s*\{(.*?)\};",
        re.DOTALL,
    )
    for m in bl_desc_re.finditer(text):
        sym = m.group(1)
        nums = [int(x, 0) for x in re.findall(r"0x[0-9a-fA-F]+|\d+", m.group(2))]
        if len(nums) != 6:
            raise SystemExit(f"unexpected RM_FLCN_BL_DESC field count ({len(nums)}) in {path}")
        arrays[sym] = struct.pack("<6I", *nums)

    # Match each STORAGE_PVT_DEFN entry to get exact uncompressed/compressed sizes & flags.
    defn_re = re.compile(
        r"#if defined\(BINDATA_INCLUDE_STORAGE_PVT_DEFN\)\s*\{\s*"
        r"(?:sizeof\((\w+)\)|(\d+))\s*,\s*//\s*uncompressed[^\n]*\n\s*"
        r"(?:sizeof\((\w+)\)|(\d+))\s*,\s*//\s*compressed[^\n]*\n\s*"
        r"&?(\w+_data)\s*,[^\n]*\n\s*([^,\n]+),",
        re.DOTALL,
    )
    for m in defn_re.finditer(text):
        sym = m.group(5)
        raw = arrays.get(sym)
        if raw is None:
            raise SystemExit(f"missing array body for {sym} in {path}")
        uncomp_sz = int(m.group(2)) if m.group(2) is not None else len(raw)
        comp_sz = int(m.group(4)) if m.group(4) is not None else len(raw)
        flags_str = m.group(6)
        compressed = "BINDATA_FLAG_COMPRESSED" in flags_str
        chunk = raw[:comp_sz]
        if compressed:
            data = zlib.decompress(chunk, -15)
            if len(data) != uncomp_sz:
                raise SystemExit(
                    f"decompressed size mismatch for {sym}: got {len(data)}, expected {uncomp_sz}"
                )
        else:
            if len(chunk) < uncomp_sz:
                raise SystemExit(
                    f"uncompressed size mismatch for {sym}: got {len(chunk)}, expected {uncomp_sz}"
                )
            data = chunk[:uncomp_sz]
        out[sym] = data

    return out


def _source_620_bindata_files(src_root: Path, chip_key: str) -> list[Path]:
    chip_key = resolve_chip_key(chip_key)
    _chip_id, chip_upper = CHIPS[chip_key]
    boot_chip = "TU102" if chip_key == "tu116" else chip_upper
    gen_dir = src_root / "src/nvidia/generated"
    return [
        gen_dir / f"g_bindata_kgspGetBinArchiveGspRmBoot_{boot_chip}.c",
        gen_dir / f"g_bindata_kgspGetBinArchiveBooterLoadUcode_{chip_upper}.c",
        gen_dir / f"g_bindata_kgspGetBinArchiveBooterUnloadUcode_{chip_upper}.c",
        gen_dir / "g_bindata_ksec2GetBinArchiveBlUcode_TU102.c",
    ]


def _reject_output_overwriting_inputs(out_path: Path, input_paths: list[Path]) -> None:
    out_resolved = out_path.resolve()
    out_exists = out_path.exists()
    for inp in input_paths:
        if out_resolved == inp.resolve():
            raise SystemExit(f"refusing to overwrite input file {inp} with output pack {out_path}")
        if out_exists and inp.exists():
            try:
                if os.path.samefile(out_path, inp):
                    raise SystemExit(
                        f"refusing to overwrite input file {inp} with output pack {out_path}"
                    )
            except OSError:
                pass


def build_pack_from_620_src(src_root: Path, chip_key: str) -> tuple[bytes, bytes]:
    chip_key = resolve_chip_key(chip_key)
    chip_id, chip_upper = CHIPS[chip_key]
    boot_chip = "TU102" if chip_key == "tu116" else chip_upper
    gen_dir = src_root / "src/nvidia/generated"
    if not gen_dir.is_dir():
        raise SystemExit(f"missing generated bindata dir: {gen_dir}")

    files = _source_620_bindata_files(src_root, chip_key)
    syms: dict[str, bytes] = {}
    for f in files:
        if not f.exists():
            raise SystemExit(f"missing bindata file: {f}")
        syms.update(_parse_c_bindata_file(f))

    sections: list[tuple[int, bytes]] = []
    for kind, archive, label in SECTION_SPECS:
        target = boot_chip if archive == "GspRmBoot" else chip_upper
        sym = f"kgspBinArchive{archive}_{target}_BINDATA_LABEL_{label}_data"
        if sym not in syms:
            # Turing uses non-PROD/DBG labels for GspRmBoot
            alt_label = label.replace("_PROD", "").replace("_DBG", "")
            alt_sym = f"kgspBinArchive{archive}_{target}_BINDATA_LABEL_{alt_label}_data"
            if alt_sym in syms:
                sym = alt_sym
            else:
                raise SystemExit(f"missing expected bindata symbol: {sym}")
        sections.append((kind, syms[sym]))

    # Include Sec2GenericBl (30 = SEC2_BL_DESC, 31 = SEC2_BL_IMG)
    bl_desc_sym = "ksec2BinArchiveBlUcode_TU102_BINDATA_LABEL_UCODE_DESC_data"
    bl_img_sym = "ksec2BinArchiveBlUcode_TU102_BINDATA_LABEL_UCODE_IMAGE_data"
    if bl_desc_sym not in syms or bl_img_sym not in syms:
        raise SystemExit(f"missing Sec2GenericBl bindata symbols ({bl_desc_sym}, {bl_img_sym})")
    bl_desc = syms[bl_desc_sym]
    if len(bl_desc) != SEC2_BL_DESC_SIZE:
        raise SystemExit(
            f"invalid Sec2GenericBl descriptor size for {bl_desc_sym}: "
            f"got {len(bl_desc)} bytes, expected {SEC2_BL_DESC_SIZE} (6 x u32 RM_FLCN_BL_DESC)"
        )
    bl_img = syms[bl_img_sym]
    if not bl_img:
        raise SystemExit(f"empty Sec2GenericBl image payload for {bl_img_sym}")
    sections.append((30, bl_desc))
    sections.append((31, bl_img))

    h = hashlib.sha256()
    for _, data in sections:
        h.update(data)
    return _assemble_pack(chip_id, sections, h.digest()), h.digest()


def _parse_elf_symbols(blob: bytes) -> dict[str, bytes]:
    if len(blob) < 64 or blob[:4] != b"\x7fELF" or blob[4] != 2 or blob[5] != 1:
        raise SystemExit("input is not a little-endian ELF64 object")
    (e_shoff,) = struct.unpack_from("<Q", blob, 40)
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", blob, 58)
    shdr_min_size = struct.calcsize("<IIQQQQIIQQ")
    if (
        e_shentsize < shdr_min_size
        or e_shnum == 0
        or e_shstrndx >= e_shnum
        or e_shoff + e_shnum * e_shentsize > len(blob)
    ):
        raise SystemExit("truncated or invalid ELF64 section header table")

    def sh(idx: int) -> tuple[int, ...]:
        return struct.unpack_from("<IIQQQQIIQQ", blob, e_shoff + idx * e_shentsize)

    shstr_hdr = sh(e_shstrndx)
    shstr_off, shstr_sz = shstr_hdr[4], shstr_hdr[5]
    if shstr_off > len(blob) or shstr_sz > len(blob) - shstr_off:
        raise SystemExit("truncated ELF64 section string table")
    # (name, sh_type, sh_addr, sh_offset, sh_size, sh_link, sh_info, sh_entsize)
    secs: dict[int, tuple[str, int, int, int, int, int, int, int]] = {}
    for idx in range(e_shnum):
        s = sh(idx)
        end = blob.index(b"\0", shstr_off + s[0])
        secs[idx] = (
            blob[shstr_off + s[0] : end].decode("ascii", "replace"),
            s[1],
            s[3],
            s[4],
            s[5],
            s[6],
            s[7],
            s[9],
        )

    sym_idx = next((i for i, v in secs.items() if v[0] == ".symtab"), None)
    str_entry = next((v for v in secs.values() if v[0] == ".strtab"), None)
    if sym_idx is None or str_entry is None:
        raise SystemExit("input object lacks .symtab/.strtab (must be unstripped open nv-kernel.o_binary)")

    _, _, _, sym_off, sym_sz, sym_link, _, sym_entsz = secs[sym_idx]
    str_sec = secs[sym_link] if sym_link in secs else str_entry
    str_off, str_sz = str_sec[3], str_sec[4]
    stride = sym_entsz or 24
    if stride < 24 or sym_off > len(blob) or sym_sz > len(blob) - sym_off:
        raise SystemExit("truncated or invalid ELF64 .symtab section")
    if str_off > len(blob) or str_sz > len(blob) - str_off:
        raise SystemExit("truncated or invalid ELF64 .strtab section")
    str_end = str_off + str_sz

    sym_table: list[tuple[str, int, int, int]] = []
    loc_to_name: dict[tuple[int, int], str] = {}
    pvt_table: tuple[int, int, int] | None = None
    out: dict[str, bytes] = {}

    for off in range(sym_off, sym_off + sym_sz - (sym_sz % stride), stride):
        st_name, _info, _other, st_shndx, st_val, st_size = struct.unpack_from("<IBBHQQ", blob, off)
        name = ""
        if st_name != 0:
            if st_name >= str_sz:
                raise SystemExit("ELF64 symbol name offset out of .strtab bounds")
            end = blob.find(b"\0", str_off + st_name, str_end)
            if end < 0:
                raise SystemExit("unterminated ELF64 symbol name in .strtab")
            name = blob[str_off + st_name : end].decode("ascii", "replace")
        sym_table.append((name, st_shndx, st_val, st_size))
        if not name or st_shndx not in secs:
            continue
        if name == "g_bindata_pvt":
            pvt_table = (st_shndx, st_val, st_size)
        if (name.startswith("kgspBinArchive") or name.startswith("ksec2BinArchive")) and (
            name.endswith("_data") or name.endswith("_storage_pvt")
        ):
            _, sh_type, _, sec_off, sec_sz, _, _, _ = secs[st_shndx]
            if sh_type == 8:  # SHT_NOBITS
                raise SystemExit(f"bindata symbol {name} has no file payload (SHT_NOBITS)")
            if st_val > sec_sz or st_size > sec_sz - st_val:
                raise SystemExit(
                    f"bindata symbol {name} exceeds section bounds ({st_val} + {st_size} > {sec_sz})"
                )
            file_start = sec_off + st_val
            file_end = file_start + st_size
            if file_start > len(blob) or file_end > len(blob):
                raise SystemExit(
                    f"truncated ELF64 payload for bindata symbol {name}: "
                    f"need {file_end} bytes, file has {len(blob)}"
                )
            payload = blob[file_start:file_end]
            if len(payload) != st_size:
                raise SystemExit(
                    f"incomplete ELF64 payload for bindata symbol {name}: "
                    f"got {len(payload)}, expected {st_size}"
                )
            out[name] = payload
            if name.endswith("_data"):
                loc_to_name[(st_shndx, st_val)] = name

    # NVIDIA 580/620 store per-payload metadata in `BINDATA_STORAGE_PVT g_bindata_pvt[]`
    # (`sizeof == 24`: u32 actualSize, u32 compressedSize, u64 pData, u32 flags, u32 relOffset)
    # where `pData` at offset +8 carries a relocation to the corresponding `*_data` symbol.
    if pvt_table is not None:
        pvt_shndx, pvt_val, pvt_size = pvt_table
        _, pvt_sh_type, _, pvt_sec_off, pvt_sec_sz, _, _, _ = secs[pvt_shndx]
        if pvt_sh_type == 8 or pvt_sec_off > len(blob) or pvt_sec_sz > len(blob) - pvt_sec_off:
            raise SystemExit("truncated or invalid ELF64 g_bindata_pvt section")
        if pvt_val > pvt_sec_sz or pvt_size > pvt_sec_sz - pvt_val:
            raise SystemExit("g_bindata_pvt symbol exceeds section bounds")
        pvt_end = pvt_val + pvt_size
        for sec_info in secs.values():
            _, sh_type, _, r_off, r_sz, _, r_info_sec, r_entsize = sec_info
            if sh_type != 4 or r_info_sec != pvt_shndx:  # SHT_RELA
                continue
            r_stride = r_entsize or 24
            if r_stride < 24 or r_off > len(blob) or r_sz > len(blob) - r_off:
                raise SystemExit("truncated or invalid ELF64 SHT_RELA section")
            for off in range(r_off, r_off + r_sz - (r_sz % r_stride), r_stride):
                r_offset, r_info, r_addend = struct.unpack_from("<QQq", blob, off)
                if r_offset < pvt_val + 8 or r_offset + 16 > pvt_end:
                    continue
                if (r_offset - pvt_val) % 24 != 8:
                    continue
                sym_i = r_info >> 32
                if sym_i >= len(sym_table):
                    continue
                s_name, s_shndx, s_val, _ = sym_table[sym_i]
                target_name = None
                if s_name.endswith("_data") and r_addend == 0 and s_name in out:
                    target_name = s_name
                elif s_shndx in secs:
                    target_name = loc_to_name.get((s_shndx, s_val + r_addend))
                if target_name and target_name.endswith("_data"):
                    stor_name = target_name[:-5] + "_storage_pvt"
                    if stor_name not in out:
                        entry_off = pvt_sec_off + (r_offset - 8)
                        if entry_off + 24 > len(blob):
                            raise SystemExit(
                                f"truncated ELF64 g_bindata_pvt record for {stor_name}"
                            )
                        out[stor_name] = blob[entry_off : entry_off + 24]
    return out


def _decode_object_symbol(
    syms: dict[str, bytes],
    sym: str,
    label: str,
) -> bytes:
    raw = syms[sym]
    expected_len: int | None = None
    compressed: bool | None = None
    storage_sym = sym[:-5] + "_storage_pvt" if sym.endswith("_data") else None
    storage_fmt = "<IIQII"
    storage_min = struct.calcsize(storage_fmt)
    if storage_sym and storage_sym in syms:
        if len(syms[storage_sym]) < storage_min:
            raise SystemExit(
                f"truncated bindata storage record for {storage_sym}: "
                f"{len(syms[storage_sym])} < {storage_min}"
            )
        actual_sz, comp_sz, _ptr, flags, _rel = struct.unpack_from(storage_fmt, syms[storage_sym])
        if comp_sz > len(raw):
            raise SystemExit(
                f"truncated bindata payload for {sym}: got {len(raw)} bytes, "
                f"storage record requires {comp_sz}"
            )
        expected_len = actual_sz
        compressed = bool(flags & 0x01)
        raw = raw[:comp_sz]
    return _decompress_bindata(raw, label, expected_len=expected_len, compressed=compressed)


def build_pack_from_object(blob: bytes, syms: dict[str, bytes], chip_key: str) -> bytes:
    chip_key = resolve_chip_key(chip_key)
    chip_id, chip_upper = CHIPS[chip_key]
    boot_chip = "TU102" if chip_key == "tu116" else chip_upper
    sections: list[tuple[int, bytes]] = []
    for kind, archive, label in SECTION_SPECS:
        target = boot_chip if archive == "GspRmBoot" else chip_upper
        sym = f"kgspBinArchive{archive}_{target}_BINDATA_LABEL_{label}_data"
        eff_label = label
        if sym not in syms:
            if archive == "GspRmBoot":
                # Turing uses unsuffixed UCODE_DESC / UCODE_IMAGE labels for GspRmBoot
                alt_label = label.replace("_PROD", "").replace("_DBG", "")
                alt_sym = f"kgspBinArchive{archive}_{target}_BINDATA_LABEL_{alt_label}_data"
                if alt_sym in syms:
                    sym = alt_sym
                    eff_label = alt_label
                else:
                    raise SystemExit(f"missing expected bindata symbol: {sym}")
            else:
                raise SystemExit(f"missing expected bindata symbol: {sym}")
        sections.append((kind, _decode_object_symbol(syms, sym, eff_label)))

    bl_desc_sym = "ksec2BinArchiveBlUcode_TU102_BINDATA_LABEL_UCODE_DESC_data"
    bl_img_sym = "ksec2BinArchiveBlUcode_TU102_BINDATA_LABEL_UCODE_IMAGE_data"
    if bl_desc_sym not in syms or bl_img_sym not in syms:
        raise SystemExit(f"missing Sec2GenericBl bindata symbols ({bl_desc_sym}, {bl_img_sym})")
    bl_desc_stor = bl_desc_sym[:-5] + "_storage_pvt"
    bl_desc = (
        _decode_object_symbol(syms, bl_desc_sym, "UCODE_DESC")
        if bl_desc_stor in syms
        else syms[bl_desc_sym]
    )
    if len(bl_desc) != SEC2_BL_DESC_SIZE:
        raise SystemExit(
            f"invalid Sec2GenericBl descriptor size for {bl_desc_sym}: "
            f"got {len(bl_desc)} bytes, expected {SEC2_BL_DESC_SIZE} (6 x u32 RM_FLCN_BL_DESC)"
        )
    bl_img = _decode_object_symbol(syms, bl_img_sym, "UCODE_IMAGE")
    if not bl_img:
        raise SystemExit(f"empty Sec2GenericBl image payload for {bl_img_sym}")
    sections.append((30, bl_desc))
    sections.append((31, bl_img))

    digest = hashlib.sha256(blob).digest()
    return _assemble_pack(chip_id, sections, digest)


def _assemble_pack(chip_id: int, sections: list[tuple[int, bytes]], digest: bytes) -> bytes:
    for kind, data in sections:
        if not data:
            raise SystemExit(
                f"refusing to assemble NVRSGB01 pack with empty required section kind={kind}"
            )
    header_size = 0x38 + len(sections) * 16
    offset = (header_size + 7) & ~7
    table = bytearray()
    body = bytearray()
    for kind, data in sections:
        table += struct.pack("<IIII", kind, offset, len(data), 0)
        body += data
        pad = (-len(data)) & 7
        if pad:
            body += b"\x00" * pad
        offset += len(data) + pad

    hdr = struct.pack("<8sIIII", MAGIC, 1, chip_id, len(sections), 0) + digest
    pad_hdr = b"\x00" * (((header_size + 7) & ~7) - header_size)
    return bytes(hdr + table + pad_hdr + body)


def _atomic_write_bytes(out_path: Path, data: bytes) -> None:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path: Path | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="wb",
            dir=out_path.parent,
            prefix=f".{out_path.name}.",
            suffix=".tmp",
            delete=False,
        ) as f:
            tmp_path = Path(f.name)
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp_path, out_path)
    except BaseException:
        if tmp_path is not None:
            try:
                tmp_path.unlink(missing_ok=True)
            except OSError:
                pass
        raise


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--620-src", dest="src_620", type=Path, default=None,
                    help="Path to NVIDIA 620.73.04 open-gpu-kernel-modules source root (or set NV_RS_620_SRC)")
    ap.add_argument("--rm-object", type=Path, default=None,
                    help="Path to unstripped 580.178.04 nv-kernel.o_binary (or set NV_RS_ORIGINAL_BINARY)")
    ap.add_argument(
        "--chip",
        choices=sorted([*CHIPS, *CHIP_ALIASES]),
        default="ga102",
        help="Target chip (ga103/ga104/ga106/ga107 alias to the shared ga102 boot pack)",
    )
    ap.add_argument("-o", "--out", type=Path, default=None)
    args = ap.parse_args()
    chip_key = resolve_chip_key(args.chip)

    env_620 = os.environ.get("NV_RS_620_SRC")
    env_rm_obj = os.environ.get("NV_RS_ORIGINAL_BINARY")
    if args.src_620 is not None or args.rm_object is not None:
        src_620 = args.src_620
        rm_object = args.rm_object
    else:
        src_620 = Path(env_620) if env_620 else None
        rm_object = Path(env_rm_obj) if env_rm_obj else None

    if src_620 is not None:
        out_path = args.out or (ROOT / f"target/firmware/nvidia/nvdriver/{chip_key}_boot.fw")
        _reject_output_overwriting_inputs(out_path, _source_620_bindata_files(src_620, chip_key))
        pack, src_sha = build_pack_from_620_src(src_620, chip_key)
        source_desc = f"620-src={src_620} payload_sha256={src_sha.hex()[:16]}..."
    elif rm_object is not None:
        out_path = args.out or (ROOT / f"target/firmware/nvidia-rs/580.178.04/{chip_key}_boot.fw")
        _reject_output_overwriting_inputs(out_path, [rm_object])
        blob = rm_object.read_bytes()
        syms = _parse_elf_symbols(blob)
        pack = build_pack_from_object(blob, syms, chip_key)
        source_desc = f"rm-object={rm_object}"
    else:
        ap.error("pass --620-src (or set NV_RS_620_SRC) or --rm-object (or set NV_RS_ORIGINAL_BINARY)")

    _atomic_write_bytes(out_path, pack)
    pack_sha256 = hashlib.sha256(pack).hexdigest()
    try:
        print(
            f"wrote {out_path} ({len(pack)} bytes, {source_desc}, "
            f"pack_sha256={pack_sha256[:16]}...)",
            flush=True,
        )
    except OSError as exc:
        # Redirect fd 1 to /dev/null so interpreter shutdown does not retry flushing
        # the broken stdout buffer and overwrite exit code 3 with 120.
        try:
            devnull = os.open(os.devnull, os.O_WRONLY)
            try:
                os.dup2(devnull, sys.stdout.fileno())
            finally:
                os.close(devnull)
        except (OSError, ValueError, AttributeError):
            pass
        try:
            print(
                f"warning: pack was atomically committed to {out_path} "
                f"(pack_sha256={pack_sha256}), but writing stdout summary failed: {exc}",
                file=sys.stderr,
                flush=True,
            )
        except OSError:
            pass
        return EXIT_REPORT_ERROR_AFTER_WRITE
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

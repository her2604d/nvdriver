"""Read the parallel import-name and CRC sections emitted by Linux modpost."""
from __future__ import annotations

from pathlib import Path
import re
import struct
import subprocess


_CRC_SECTION = "__version_ext_crcs"
_NAME_SECTION = "__version_ext_names"
# Wide readelf rows include the section index, name, type, address, offset and size.
_SECTION_ROW = re.compile(r"^\s*\[\s*\d+\]\s+(\S+)\s+\S+\s+\S+\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)")


def _section_offsets(path: Path):
    listing = subprocess.check_output(["readelf", "-SW", str(path)], text=True)
    for line in listing.splitlines():
        match = _SECTION_ROW.match(line)
        if match:
            yield match[1], int(match[2], 16), int(match[3], 16)


def read_section_bytes(path: Path, section: str) -> bytes | None:
    for name, offset, size in _section_offsets(path):
        if name == section:
            with path.open("rb") as stream:
                stream.seek(offset)
                return stream.read(size)
    return None


def read_extended_modversions(path: Path) -> dict[str, str] | None:
    """Return all extended import CRCs, or None if the ELF has no extended table."""
    ranges = {name: (offset, size) for name, offset, size in _section_offsets(path)
              if name in (_CRC_SECTION, _NAME_SECTION)}
    if not ranges:
        return None

    invalid = f"{path}: invalid extended module versions"
    if len(ranges) != 2:
        raise ValueError(f"{invalid}: missing name or CRC section")
    with path.open("rb") as stream:
        encoding = stream.read(6)[5:6]
        if encoding not in (b"\x01", b"\x02"):
            raise ValueError(f"{invalid}: unknown ELF byte order")
        sections = {}
        for name, (offset, size) in ranges.items():
            stream.seek(offset)
            sections[name] = stream.read(size)
            if len(sections[name]) != size:
                raise ValueError(f"{invalid}: truncated {name}")

    crcs, names = sections[_CRC_SECTION], sections[_NAME_SECTION]
    if names and not names.endswith(b"\0"):
        raise ValueError(f"{invalid}: unterminated symbol name")
    # modpost's last explicit NUL can be followed by the C string terminator.
    packed = names.rstrip(b"\0").decode("utf-8", errors="surrogateescape")
    symbols = packed.split("\0") if packed else []
    if len(crcs) != 4 * len(symbols) or "" in symbols or len(set(symbols)) != len(symbols):
        raise ValueError(f"{invalid}: mismatched or duplicate symbol entries")
    crc_format = "<I" if encoding == b"\x01" else ">I"
    return {symbol: f"0x{crc:08x}"
            for symbol, (crc,) in zip(symbols, struct.iter_unpack(crc_format, crcs))}

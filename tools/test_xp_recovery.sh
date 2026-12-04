#!/bin/sh
set -eu
TASK_ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$TASK_ROOT"
TASK_OUT="$TASK_ROOT/target/xp-recovery"
mkdir -p "$TASK_OUT"
RUSTC=${RUSTC:-rustc}
"$RUSTC" --edition=2024 --crate-name nv_rs_abi --crate-type=rlib src/common/abi/src/lib.rs -o "$TASK_OUT/libnv_rs_abi.rlib"
"$RUSTC" --edition=2024 --crate-name nv_rs_core --crate-type=rlib src/nvidia/src/lib.rs --extern nv_rs_abi="$TASK_OUT/libnv_rs_abi.rlib" -o "$TASK_OUT/libnv_rs_core.rlib"
python3 - "$TASK_OUT/fixture.rs" <<'PY'
from pathlib import Path
import sys
source = Path('src/nvidia/kernel/adapter_start.rs').read_text()
recovery = source[source.index('struct RetainedXpLinks('):source.index('#[inline(never)]\nfn run_first_open_stages(')]
tables = source[source.index('struct RetainedGddr5xBaseline {'):source.index('enum Gddr5xApplyOutcome {')]
# Register guard acquisition is kernel-specific; table/replay/apply code stays verbatim.
a = recovery.index('fn restore_xp_pcie_after_unlock(')
b = recovery.index('#[cfg(test)]', a)
recovery = recovery[:a] + recovery[b:]
stubs = '''#![allow(dead_code)]
use nv_rs_abi::NvStatus;
use core::ffi::c_void;
mod gpu_registry { pub const MAX_GPUS: usize = 32; }
struct PascalFlushOwnerStore;
impl PascalFlushOwnerStore { fn lock() -> usize { 0 } fn unlock(_: usize) {} }
static REQUEST: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
fn effective_force_pcie_gen(_: *mut c_void) -> u32 { REQUEST.load(core::sync::atomic::Ordering::Relaxed) }
unsafe fn nv_rs_pci_upstream_max_gen(_: *mut c_void) -> u32 { 3 }
static TLS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(3);
unsafe fn nv_rs_pci_upstream_get_target_gen(_: *mut c_void) -> u32 { TLS.load(core::sync::atomic::Ordering::Relaxed) }
unsafe fn nv_rs_pci_upstream_set_target_gen(_: *mut c_void, value: u32) -> i32 { TLS.store(value, core::sync::atomic::Ordering::Relaxed); 0 }
unsafe fn nv_rs_bringup_note(_: *mut c_void, _: u32, _: u32) {}
unsafe fn nv_rs_os_busy_us(_: u32) {}
fn status_errno(_: NvStatus) -> i32 { -5 }
const NOTE_LEGACY_PCIE_SWITCH: u32 = 0;
const NOTE_LEGACY_PCIE_RESTORE: u32 = 1;
'''
extra = '''
#[test]
fn no_touch_blocks_replay_before_any_register_access() {
    struct ForbiddenIo;
    impl nv_rs_core::gpu::registers::RegisterIo for ForbiddenIo {
        fn read32(&mut self, _: u32) -> Result<u32, NvStatus> { panic!("no-touch read"); }
        fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> { panic!("no-touch write"); }
    }
    use nv_rs_core::gpu::pcie_bif::{PcieSpeed, XpLinkSwitchOutcome, PCIE_GEN_NO_TOUCH};
    let slot = xp_link_slot(9010).unwrap();
    save_xp_link(slot, Some(XpLinkSwitchOutcome { before: PcieSpeed::Gen1,
        target: PcieSpeed::Gen3, after: PcieSpeed::Gen2, width: 16, changed: true,
        saved_upstream_tls: Some(1), saved_registers: Some([0; 3]) }));
    REQUEST.store(PCIE_GEN_NO_TOUCH, core::sync::atomic::Ordering::Relaxed);
    let pci = core::ptr::null_mut();
    assert_eq!(apply_xp_pcie_gen_override(pci, &mut ForbiddenIo, PcieSpeed::Gen3, true, slot), Ok(()));
    assert_eq!(restore_xp_pcie_link(pci, &mut ForbiddenIo, PcieSpeed::Gen3, slot), Err(-16));
    assert!(saved_xp_link(slot).is_some());
    REQUEST.store(0, core::sync::atomic::Ordering::Relaxed);
    unsafe { nv_rs_retire_link_recovery(9010); }
}
'''
core = Path('src/nvidia/src/gpu/pcie_bif.rs').read_text()
mock = core[core.index('    struct MockXpRegs {'):core.index('    #[test]\n    fn xp_auto_switches_gp102_gen1_to_gen3_and_restores_controls_and_link')]
extra += r'''
#[test]
fn apply_failure_rolls_back_before_auto_continue_or_explicit_error() {
    use core::sync::atomic::Ordering::Relaxed;
    for (request, auto_max, expected) in [(0, true, Ok(())), (3, false, Err(-5))] {
        REQUEST.store(request, Relaxed);
        TLS.store(if request == 0 { 3 } else { 1 }, Relaxed);
        let mut regs = MockXpRegs::gp102_gen1_x16();
        let original = (regs.link_cfg0, regs.xv0, regs.b8c0);
        regs.train_to = Some(1);
        let slot = xp_link_slot(9020).unwrap();
        assert_eq!(apply_xp_pcie_gen_override(core::ptr::null_mut(), &mut regs,
            PcieSpeed::Gen3, auto_max, slot), expected);
        assert_eq!(regs.triggers, 11);
        assert_eq!((regs.link_cfg0, regs.xv0, regs.b8c0), original);
        assert_eq!((regs.lcs >> 16) & 0xf, 1);
        assert!(saved_xp_link(slot).is_none());
        assert_eq!(TLS.load(Relaxed), if request == 0 { 3 } else { 1 });
        drop(XpLinkReservation(slot));
    }
    REQUEST.store(0, Relaxed);
}

#[test]
fn apply_failure_keeps_pending_directive_recovery_and_returns_error() {
    use core::sync::atomic::Ordering::Relaxed;
    REQUEST.store(0, Relaxed);
    TLS.store(3, Relaxed);
    let mut regs = MockXpRegs::gp102_gen1_x16();
    regs.stuck_directive = true;
    let slot = xp_link_slot(9021).unwrap();
    assert_eq!(apply_xp_pcie_gen_override(core::ptr::null_mut(), &mut regs,
        PcieSpeed::Gen3, true, slot), Err(-5));
    assert!(saved_xp_link(slot).is_some());
    assert_ne!(regs.link_cfg0 & XP_LINK_CONFIG_DIRECTIVE_MASK, 0);
    unsafe { nv_rs_retire_link_recovery(9021); }
}
'''
imports = 'use nv_rs_core::gpu::{pcie_bif::*, registers::RegisterIo};\n'
Path(sys.argv[1]).write_text(stubs + imports + recovery + tables + mock + extra)
PY
"$RUSTC" --edition=2024 --test "$TASK_OUT/fixture.rs" --extern nv_rs_abi="$TASK_OUT/libnv_rs_abi.rlib" --extern nv_rs_core="$TASK_OUT/libnv_rs_core.rlib" -L dependency="$TASK_OUT" -o "$TASK_OUT/fixture"
"$TASK_OUT/fixture" --test-threads=1

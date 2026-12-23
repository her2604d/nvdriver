"""Exercise the kernel-only GR interrupt service with scripted PCI reads."""

import re
import subprocess
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
ENGINE = ROOT / "src/nvidia/kernel/rmapi_engine.rs"

# The kernel module cannot be linked in a host test. Compile the production
# methods against a PCI stub and record every MMIO access they issue.
HARNESS = r"""
use std::collections::VecDeque;

// The engine shares its checked PCI reader with other engines. Keep its
// unit-test hooks inactive so all operations reach the scripted PCI stub.
use Pci as c_void;
type NvStatus = u32;
mod status {
    pub const INVALID_STATE: u32 = 1;
}
mod tests {
    use super::{NvStatus, Pci};
    pub fn mock_pci_read32(_: *mut Pci, _: u64) -> Option<Result<u32, NvStatus>> { None }
    pub fn mock_pci_write32(_: *mut Pci, _: u64, _: u32) -> Option<Result<(), NvStatus>> { None }
}

// Host fixture cannot link the shared `nv_rs_core` crate directly.
const fn is_pri_fault_word(v: u32) -> bool {
    v == u32::MAX || (v & 0xfff0_0000) == 0xbad0_0000
}

fn pci_is_removed(_: *mut Pci) -> bool {
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PfifoPollOutcome {
    Complete,
    Deferred,
    BudgetExhausted,
    RetryableIoError,
}

impl PfifoPollOutcome {
    const fn is_complete(self) -> bool {
        matches!(self, Self::Complete)
    }

    pub(crate) const fn needs_retry(self) -> bool {
        matches!(self, Self::BudgetExhausted | Self::RetryableIoError)
    }
}

/* PCI_READER */

struct Pci {
    status: VecDeque<Option<u32>>,
    trap_addr: Option<u32>,
    trap_data: Option<u32>,
    rmw_val: Option<u32>,
    fail_write_reg: Option<u64>,
    accesses: Vec<(char, u64, u32)>,
}

unsafe fn nv_rs_pci_read32(pci: *mut Pci, reg: u64, out: *mut u32) -> i32 {
    let pci = unsafe { &mut *pci };
    let value = match reg {
        0x40_0100 => pci.status.pop_front().unwrap_or(Some(0)),
        0x40_0704 => pci.trap_addr,
        0x40_0708 => pci.trap_data,
        0x40_7024 => pci.rmw_val,
        _ => Some(0),
    };
    pci.accesses.push(('r', reg, value.unwrap_or(0)));
    if let Some(value) = value {
        unsafe { *out = value };
        0
    } else {
        -5
    }
}

unsafe fn nv_rs_pci_write32(pci: *mut Pci, reg: u64, value: u32) -> i32 {
    let pci = unsafe { &mut *pci };
    pci.accesses.push(('w', reg, value));
    if pci.fail_write_reg == Some(reg) {
        -5
    } else {
        0
    }
}

struct LiveEngine {
    active: bool,
    pci: *mut Pci,
    gpu_id: u32,
    runtime_gen: u64,
    pgraph_fifo_restore_pending: bool,
}

#[derive(Default)]
struct PgraphExceptionSummary {
    exception: u32,
    gpc_detail: u32,
    warp_esr: u32,
}

impl PgraphExceptionSummary {
    fn fatal_xid_code(&self) -> Option<u32> { None }
    fn faulting_inst_ptr(&self) -> Option<u64> { None }
}

unsafe fn nv_rs_rmapi_pgraph_rc_reserve_slot(_: u32, _: bool) -> u64 { 1 }
unsafe fn nv_rs_rmapi_pgraph_rc_release_slots(_: u32, _: u64, _: u32) {}

unsafe fn nv_rs_rmapi_schedule_pgraph_rc_fault(
    _: u32,
    _: u64,
    _: u64,
    _: u32,
    _: u32,
    _: u32,
    _: u32,
    _: u64,
) {}

fn clear_pgraph_exceptions_into(
    _: &mut LiveEngine,
    _: bool,
    _: &mut PgraphExceptionSummary,
) -> Result<(), NvStatus> {
    panic!("fixture has no PGRAPH exception interrupt");
}

struct FatalFaultBatch;

impl LiveEngine {
    fn clear_pfifo_pbdma_intrs_outcome(&self, _: Option<&mut FatalFaultBatch>) -> PfifoPollOutcome {
        panic!("fixture has no PFIFO interrupt");
    }

    /* ENGINE_METHODS */
}

fn service(status: Option<u32>) -> Vec<(char, u64, u32)> {
    let mut pci = Pci {
        status: [status, Some(0)].into(),
        trap_addr: Some(0),
        trap_data: Some(0),
        rmw_val: Some(0),
        fail_write_reg: None,
        accesses: Vec::new(),
    };
    let mut batch = FatalFaultBatch;
    LiveEngine {
        active: true,
        pci: &mut pci,
        gpu_id: 0,
        runtime_gen: 1,
        pgraph_fifo_restore_pending: false,
    }
    .service_interrupts(&mut batch);
    pci.accesses
}

#[test]
fn invalid_status_stops_before_any_trap_read_or_write() {
    for status in [Some(0xbad0_0200), Some(0xbad0_0010), Some(u32::MAX), Some(0), None] {
        assert_eq!(service(status), [
            ('r', 0x2100, 0),
            ('r', 0x40_0100, status.unwrap_or(0)),
        ], "status {status:x?}");
    }
}

#[test]
fn valid_interrupts_keep_the_ack_and_fifo_enable() {
    for status in [0x200, 0x10] {
        let accesses = service(Some(status));
        let writes: Vec<_> = accesses.iter().copied()
            .filter(|&(op, _, _)| op == 'w').collect();
        let mut expected = vec![('w', 0x40_0100, status), ('w', 0x40_0500, 1)];
        if status == 0x10 {
            assert!(accesses.contains(&('r', 0x40_0704, 0)));
            expected.insert(0, ('w', 0x40_0500, 0x1_0000));
        }
        assert_eq!(writes, expected);
    }
}

#[test]
fn invalid_trap_inputs_leave_method_pending_and_service_other_bits() {
    let mut pci = Pci {
        status: [Some(0x210), Some(0x10)].into(),
        trap_addr: Some(0x023c),
        trap_data: Some(1),
        rmw_val: Some(0xbadf_0000),
        fail_write_reg: None,
        accesses: Vec::new(),
    };
    let mut batch = FatalFaultBatch;
    let outcome = LiveEngine {
        active: true,
        pci: &mut pci,
        gpu_id: 0,
        runtime_gen: 1,
        pgraph_fifo_restore_pending: false,
    }
    .service_interrupts_outcome(&mut batch);
    assert_eq!(outcome, PfifoPollOutcome::RetryableIoError);
    let writes: Vec<_> = pci.accesses.iter().copied()
        .filter(|&(op, _, _)| op == 'w').collect();
    assert_eq!(
        writes,
        vec![
            ('w', 0x40_0500, 0x1_0000),
            ('w', 0x40_0500, 0),
            ('w', 0x40_0100, 0x200),
            ('w', 0x40_0500, 1),
        ]
    );
}

#[test]
fn failed_fifo_restore_retries_on_zero_status_poll() {
    let mut pci = Pci {
        status: [Some(0x200), Some(0)].into(),
        trap_addr: Some(0),
        trap_data: Some(0),
        rmw_val: Some(0),
        fail_write_reg: Some(0x40_0500),
        accesses: Vec::new(),
    };
    let mut batch = FatalFaultBatch;
    let mut eng = LiveEngine {
        active: true,
        pci: &mut pci,
        gpu_id: 0,
        runtime_gen: 1,
        pgraph_fifo_restore_pending: false,
    };
    assert_eq!(eng.service_interrupts_outcome(&mut batch), PfifoPollOutcome::RetryableIoError);
    assert!(eng.pgraph_fifo_restore_pending);
    unsafe { &mut *eng.pci }.fail_write_reg = None;
    unsafe { &mut *eng.pci }.status.push_back(Some(0));
    unsafe { &mut *eng.pci }.accesses.clear();
    assert_eq!(eng.service_interrupts_outcome(&mut batch), PfifoPollOutcome::Complete);
    assert!(!eng.pgraph_fifo_restore_pending);
    let writes: Vec<_> = unsafe { &*eng.pci }.accesses.iter().copied()
        .filter(|&(op, _, _)| op == 'w').collect();
    assert_eq!(writes, vec![('w', 0x40_0500, 1)]);
}

#[test]
fn pgraph_budget_exhaustion_reports_unfinished_work_only_when_still_pending() {
    for (tail, expected) in [
        (Some(0x200), PfifoPollOutcome::BudgetExhausted),
        (Some(0), PfifoPollOutcome::Complete),
        (Some(0xbad0_0001), PfifoPollOutcome::RetryableIoError),
        (None, PfifoPollOutcome::RetryableIoError),
    ] {
        let mut status: VecDeque<Option<u32>> = vec![Some(0x200); 64].into();
        status.push_back(tail);
        let mut pci = Pci {
            status,
            trap_addr: Some(0),
            trap_data: Some(0),
            rmw_val: Some(0),
            fail_write_reg: None,
            accesses: Vec::new(),
        };
        let mut batch = FatalFaultBatch;
        let outcome = LiveEngine {
            active: true,
            pci: &mut pci,
            gpu_id: 0,
            runtime_gen: 1,
            pgraph_fifo_restore_pending: false,
        }
        .service_interrupts_outcome(&mut batch);
        assert_eq!(outcome, expected, "tail={tail:?}");
        assert_eq!(outcome.is_complete(), expected == PfifoPollOutcome::Complete);
        assert_eq!(
            outcome.needs_retry(),
            matches!(
                expected,
                PfifoPollOutcome::BudgetExhausted | PfifoPollOutcome::RetryableIoError
            )
        );
    }
}
"""


class GrInterruptServiceTests(unittest.TestCase):
    def test_mmio_accesses(self):
        engine = ENGINE.read_text()
        live = engine.split("impl LiveEngine {", 1)[1].split("\n}", 1)[0]
        methods = re.findall(
            r"^    (?:pub(?:\(crate\))? )?fn (?:pci_read32_checked|"
            r"pci_write32_checked|read_pci_checked|read_pri_register|"
            r"restore_pgraph_fifo_access|service_interrupts_outcome|"
            r"service_interrupts)\(.*?^    \}",
            live, re.MULTILINE | re.DOTALL,
        )
        reader = re.search(
            r"^pub\(crate\) fn pci_read32_checked\(.*?^\}",
            engine, re.MULTILINE | re.DOTALL,
        )
        writer = re.search(
            r"^pub\(crate\) fn pci_write32_checked\(.*?^\}",
            engine, re.MULTILINE | re.DOTALL,
        )
        self.assertIsNotNone(reader)
        self.assertIsNotNone(writer)
        harness = HARNESS.replace(
            "/* PCI_READER */",
            f"{reader.group()}\n\n{writer.group()}",
        )
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "gr_interrupt.rs"
            runner = Path(directory) / "gr_interrupt"
            source.write_text(harness.replace("/* ENGINE_METHODS */", "\n".join(methods)))
            subprocess.run(
                ["rustc", "--edition=2024", "--test", source, "-o", runner],
                cwd=ROOT, check=True,
            )
            subprocess.run([runner], check=True)


if __name__ == "__main__":
    unittest.main()

use core::{
    cell::{Cell, RefCell},
    hint::black_box,
};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    pmu_events,
    pmu_fbq::{
        self, COMMAND_ELEMENT, ELEMENTS, FixedSurface, HPQ_HEAD, Io, LPQ_HEAD, LPQ_OFFSET,
        MESSAGE_ELEMENT, MSGQ_HEAD, MSGQ_OFFSET, MSGQ_TAIL, Queue, REQUEST_OFFSET, Transport,
    },
    pmu_irq_service as irq, pmu_volt,
};
use pmu_volt::{
    SS_OFF_VOLT_RAIL_GET_STATUS as BASE, SS_SIZE_VOLT_RAIL_GET_STATUS as SIZE,
    VOLT_RAIL_STATUS_ENTRY_BYTES as ENTRY, VOLT_RAIL_STATUS_HDR_BYTES as HDR,
};
use std::collections::BTreeMap;

mod clock {
    use super::*;
    thread_local! {
        pub static NS: Cell<u64> = const { Cell::new(0) };
    }
    pub struct LinuxClock;
    impl LinuxClock {
        pub fn monotonic_ns(self) -> u64 {
            NS.get()
        }
    }
}

#[derive(Default)]
struct State {
    transport: RefCell<Transport>,
    budget: RefCell<Option<u64>>,
    volt_pacing: RefCell<pmu_volt::VoltAskPacing>,
    status_shape: RefCell<Option<(u32, u16)>>,
}

struct Reg {
    cpuctl: Cell<u32>,
    pwm0: Cell<u32>,
    pwm1: Cell<u32>,
    icd_sel: Cell<u32>,
    icd_writes: RefCell<Vec<u32>>,
}

impl Default for Reg {
    fn default() -> Self {
        Self {
            cpuctl: Cell::new(0),
            pwm0: Cell::new(0x00a0),
            pwm1: Cell::new(0x0043),
            icd_sel: Cell::new(0),
            icd_writes: RefCell::new(Vec::new()),
        }
    }
}

impl Reg {
    fn pci_token(&self) -> u32 {
        0
    }
    fn read32(&mut self, off: u32) -> Result<u32, NvStatus> {
        Ok(match off {
            0x0010_a100 => self.cpuctl.get(),
            0x0010_a20c => match self.icd_sel.get() >> 8 {
                0x15 => 0x0002_3695,
                0x14 => 0x0000_ff00,
                0x0e => 0x0000_0042,
                _ => 0,
            },
            0x0002_0340 => self.pwm0.get(),
            0x0002_0344 => self.pwm1.get(),
            other => panic!("unexpected register read {other:#x}"),
        })
    }
    fn write32(&mut self, off: u32, val: u32) -> Result<(), NvStatus> {
        assert_eq!(off, 0x0010_a200);
        self.icd_sel.set(val);
        self.icd_writes.borrow_mut().push(val);
        Ok(())
    }
}

fn nv_rs_pci_gpu_id(_: u32) -> u32 {
    0
}

thread_local! {
    static POWER_LOGS: RefCell<Vec<(u32, u32, u32, u32)>> = const { RefCell::new(Vec::new()) };
    static SCALE_LOGS: RefCell<Vec<(u32, u32, u32, u32, u32)>> = const { RefCell::new(Vec::new()) };
    static FORBID_SET: Cell<bool> = const { Cell::new(false) };
}

fn reset_logs() {
    POWER_LOGS.with(|v| v.borrow_mut().clear());
    SCALE_LOGS.with(|v| v.borrow_mut().clear());
    FORBID_SET.set(false);
}

fn scale_logs() -> Vec<(u32, u32, u32, u32, u32)> {
    SCALE_LOGS.with(|v| v.borrow().clone())
}

fn nv_rs_pmu_power_log(_: u32, stage: u32, a: u32, b: u32, c: u32) {
    POWER_LOGS.with(|v| v.borrow_mut().push((stage, a, b, c)));
}

#[allow(clippy::too_many_arguments)]
fn nv_rs_volt_scale_log(
    _: u32,
    diag_load_st: u32,
    get_st: u32,
    set_st: u32,
    boot_uv: u32,
    target_uv: u32,
    _: u32,
    _: u32,
) {
    SCALE_LOGS.with(|v| {
        v.borrow_mut()
            .push((diag_load_st, get_st, set_st, boot_uv, target_uv))
    });
}

fn nv_rs_os_busy_us(_: u32) {
    if FORBID_SET.get() {
        panic!("unexpected VOLT_SET_VOLTAGE delay");
    }
}

macro_rules! field {
    ($io:ident, volt_rpc_buf) => {
        &mut *$io.rpc.borrow_mut()
    };
    ($io:ident, $f:ident) => {
        &mut *$io.state.$f.borrow_mut()
    };
}

/* PRODUCTION */

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Silent,
    Reject,
    Before,
    Copy,
    Ack,
    Fw(u8),
    AutoReply,
}

struct PmuIo<'a, 'b> {
    state: &'a State,
    rpc: &'b RefCell<[u8; pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE]>,
    registers: Reg,
    regs: BTreeMap<u32, u32>,
    surface: Vec<u8>,
    mode: Mode,
    live_uv: u32,
    max_limit_uv: u32,
    rail_writes: Vec<(u32, usize)>,
    rail_reads: Vec<(u32, usize)>,
    posts: Vec<u8>,
    auto_replied: usize,
    set_rpcs: Vec<u32>,
    fail_on_func: Option<u8>,
    fw_on_func: Option<(u8, u8)>,
    number: u16,
}

// Standalone host fixture linked against non-test `libnv_rs_core.rlib`, which
// cannot import `pmu_fbq::tests` (`#[cfg(test)]`) frame builders directly.
fn init_message(size: u16) -> [u8; MESSAGE_ELEMENT as usize] {
    let mut msg = [0u8; MESSAGE_ELEMENT as usize];
    msg[0] = 0x0f;
    msg[1] = 0x3c;
    msg[0x20..0x22].copy_from_slice(&0x0100u16.to_le_bytes());
    msg[0x22..0x24].copy_from_slice(&size.to_le_bytes());
    msg[0x24..0x26].copy_from_slice(&0x1234u16.to_le_bytes());
    msg
}

#[allow(clippy::too_many_arguments)]
fn custom_msg(
    unit: u8,
    size: u8,
    length: u16,
    b5: u8,
    b6: u8,
    seq: u8,
    flags: u8,
    number: u16,
) -> [u8; MESSAGE_ELEMENT as usize] {
    let mut msg = [0u8; MESSAGE_ELEMENT as usize];
    msg[0] = unit;
    msg[1] = size;
    msg[3] = seq;
    msg[5] = b5;
    msg[6] = b6;
    msg[0xa..0xc].copy_from_slice(&length.to_le_bytes());
    msg[0xc..0xe].copy_from_slice(&number.to_le_bytes());
    msg[0x14] = seq;
    msg[0x15] = flags;
    let covered = ((usize::from(length) + 7) & !3).min(msg.len());
    let mut sum = 0u16;
    for chunk in msg[..covered].chunks_exact(2) {
        sum = sum.wrapping_add(u16::from_le_bytes([chunk[0], chunk[1]]));
    }
    msg[0xe..0x10].copy_from_slice(&0u16.wrapping_sub(sum).to_le_bytes());
    msg
}

impl<'a, 'b> PmuIo<'a, 'b> {
    fn started(state: &'a State, rpc: &'b RefCell<[u8; pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE]>) -> Self {
        let mut io = Self {
            state,
            rpc,
            registers: Reg::default(),
            regs: BTreeMap::from([
                (MSGQ_TAIL, 0),
                (MSGQ_HEAD, 1),
                (LPQ_HEAD, 0),
                (HPQ_HEAD, 0),
                (irq::IRQSTAT, irq::BIT_MESSAGE),
                (irq::IRQMASK, 0x387d),
                (irq::IRQDEST, 0x1_0072),
                (irq::MAILBOX0, 0),
            ]),
            surface: vec![0xa5; (BASE + SIZE) as usize],
            mode: Mode::AutoReply,
            live_uv: 800_000,
            max_limit_uv: 875_000,
            rail_writes: Vec::new(),
            rail_reads: Vec::new(),
            posts: Vec::new(),
            auto_replied: 0,
            set_rpcs: Vec::new(),
            fail_on_func: None,
            fw_on_func: None,
            number: 1,
        };
        let init = init_message(0x0400);
        io.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize].copy_from_slice(&init);
        let mut t = state.transport.borrow_mut();
        assert_eq!(t.receive_init(&mut io), Ok(NvStatus::OK));
        t.interrupt_entry = Some(irq::Gate::running(irq::STATE_INIT_DONE));
        *state.status_shape.borrow_mut() = Some((1, 1));
        io
    }

    fn held(&self) -> bool {
        self.state
            .transport
            .borrow()
            .is_fixed_surface_held(FixedSurface::VoltRailStatus)
    }

    fn status_bytes_written(&self) -> usize {
        self.rail_writes.iter().map(|(_, n)| *n).sum()
    }

    fn surface_at(&self, off: u32, n: usize) -> Result<u32, NvStatus> {
        assert!(off as usize + n <= self.surface.len());
        Ok(off)
    }

    fn bar2_bytes(&mut self, off: u32, n: usize, f: impl Fn(usize) -> u8) -> Result<(), NvStatus> {
        if off >= BASE && off < BASE + SIZE {
            self.rail_writes.push((off, n));
        }
        for (i, dst) in self.surface[off as usize..][..n].iter_mut().enumerate() {
            *dst = f(i);
        }
        Ok(())
    }

    fn bar2_read_bytes(&mut self, off: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        if off >= BASE && off < BASE + SIZE {
            self.rail_reads.push((off, out.len()));
        }
        out.copy_from_slice(&self.surface[off as usize..][..out.len()]);
        Ok(())
    }

    fn enqueue_raw(&mut self, raw: &[u8; MESSAGE_ELEMENT as usize]) {
        let head = self.regs[&MSGQ_HEAD];
        let at = (MSGQ_OFFSET + head * MESSAGE_ELEMENT) as usize;
        self.surface[at..at + MESSAGE_ELEMENT as usize].copy_from_slice(raw);
        self.regs.insert(MSGQ_HEAD, (head + 1) % ELEMENTS);
        self.regs.insert(irq::IRQSTAT, irq::BIT_MESSAGE);
    }

    fn enqueue_reply(&mut self, seq: u8) {
        let num = self.number;
        self.number += 1;
        let msg = custom_msg(0x0f, 24, 20, 0x0f, 4, seq, 0, num);
        self.enqueue_raw(&msg);
    }

    fn volt_set_target(&self, req: usize) -> Option<u32> {
        (self.surface[req + 1] == pmu_volt::UNIT_VOLT
            && self.surface[req + 2] == pmu_volt::FUNC_VOLT_SET_VOLTAGE)
            .then(|| u32::from_le_bytes(self.surface[req + 0x1c..req + 0x20].try_into().unwrap()))
    }
}

impl Io for PmuIo<'_, '_> {
    type Timeout = ();

    fn read32(&mut self, r: u32) -> Result<u32, NvStatus> {
        if self.mode == Mode::Before && r == MSGQ_HEAD {
            return Err(pmu_fbq::INVALID_STATE);
        }
        Ok(*self.regs.get(&r).unwrap_or(&0))
    }

    fn write32(&mut self, r: u32, v: u32) -> Result<(), NvStatus> {
        if r == LPQ_HEAD || r == HPQ_HEAD {
            let queue_off = if r == LPQ_HEAD {
                LPQ_OFFSET
            } else {
                pmu_fbq::HPQ_OFFSET
            };
            let prev = self.regs[&r];
            let start = queue_off + prev * COMMAND_ELEMENT;
            let req = (start + REQUEST_OFFSET) as usize;
            let func = self.surface[req + 2];
            if self.mode == Mode::Reject || self.fail_on_func == Some(func) {
                return Err(pmu_fbq::INVALID_STATE);
            }
            let seq = self.surface[start as usize + 0xb];
            self.posts.push(seq);
            if matches!(self.mode, Mode::Silent | Mode::Before) {
                self.auto_replied = self.posts.len();
            }
            if let Some(target) = self.volt_set_target(req) {
                self.set_rpcs.push(target);
            }
        }
        if self.mode == Mode::Ack && r == irq::IRQSCLR {
            return Err(pmu_fbq::INVALID_STATE);
        }
        if r == irq::IRQSCLR {
            let cur = self.regs[&irq::IRQSTAT];
            self.regs.insert(irq::IRQSTAT, cur & !v);
        } else if r == irq::IRQSSET {
            let cur = self.regs[&irq::IRQSTAT];
            self.regs.insert(irq::IRQSTAT, cur | v);
        } else {
            self.regs.insert(r, v);
        }
        Ok(())
    }

    fn surface_read(&mut self, o: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        if o < MSGQ_OFFSET && self.mode == Mode::Copy {
            return Err(pmu_fbq::INVALID_STATE);
        }
        out.copy_from_slice(&self.surface[o as usize..][..out.len()]);
        Ok(())
    }

    fn surface_write(&mut self, o: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        self.surface[o as usize..][..bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }

    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }

    fn timeout_check(&mut self, _: &mut (), _: u32) -> Result<NvStatus, NvStatus> {
        Ok(pmu_fbq::TIMEOUT)
    }

    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        if self.mode == Mode::Before || self.regs[&MSGQ_HEAD] != self.regs[&MSGQ_TAIL] {
            self.regs.insert(irq::IRQSTAT, irq::BIT_MESSAGE);
            return Ok(true);
        }
        if matches!(self.mode, Mode::Silent | Mode::Reject)
            || self.posts.len() <= self.auto_replied
        {
            return Ok(false);
        }
        self.auto_replied = self.posts.len();
        let idx = (self.regs[&LPQ_HEAD] + ELEMENTS - 1) % ELEMENTS;
        let at = (LPQ_OFFSET + idx * COMMAND_ELEMENT + REQUEST_OFFSET) as usize;
        let unit = self.surface[at + 1];
        let func = self.surface[at + 2];
        let class_id = self.surface[at + 0x10];
        let copy_out = self.surface[at + 0x11];
        self.surface[at + 5] = if let Some((target_func, fw)) = self.fw_on_func {
            if func == target_func { fw } else { 0 }
        } else if let Mode::Fw(fw) = self.mode {
            fw
        } else {
            0
        };
        if unit == pmu_volt::UNIT_VOLT && func == pmu_volt::FUNC_VOLT_RAIL_GET_VOLTAGE {
            self.surface[at + 16..at + 20].copy_from_slice(&self.live_uv.to_le_bytes());
        } else if let Some(target) = self.volt_set_target(at) {
            self.live_uv = target;
        } else if unit == pmu_volt::UNIT_VOLT
            && func == pmu_volt::FUNC_BOARDOBJ_GRP_CMD
            && class_id == pmu_volt::CLASS_VOLT_RAIL
            && copy_out == 1
        {
            let entry = BASE as usize + HDR;
            self.surface[entry + 12..entry + 16].copy_from_slice(&self.live_uv.to_le_bytes());
            self.surface[entry + 32..entry + 36]
                .copy_from_slice(&self.max_limit_uv.to_le_bytes());
        }
        let seq = *self.posts.last().unwrap();
        self.enqueue_reply(seq);
        Ok(true)
    }

    fn init_done(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }

    fn gpu_section(&mut self, _: bool) -> Result<(), NvStatus> {
        Ok(())
    }

    fn falcon_lookup(&mut self, _: u32) -> Result<Option<bool>, NvStatus> {
        Ok(None)
    }

    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(0x1010)
    }

    fn event(
        &mut self,
        _: Option<&'static pmu_events::Handler>,
        _: &[u8; MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
}

#[test]
fn silent_timeout_guards_status_surface_and_late_reply_recovers() {
    reset_logs();
    let state = State::default();
    let rpc = RefCell::new([0u8; pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE]);
    let mut io = PmuIo::started(&state, &rpc);

    io.mode = Mode::Silent;
    let (st1, rail1) = runtime_pmu_volt_rail_status(&mut io, 0);
    assert_eq!(st1, pmu_fbq::TIMEOUT.0);
    assert!(rail1.is_none());
    assert!(io.held());
    assert_eq!(io.status_bytes_written(), SIZE as usize + HDR);

    // Retry while held: zero BAR2 writes, zero command posts, returns STATE_IN_USE.
    io.rail_writes.clear();
    let posts_before = io.posts.len();
    io.mode = Mode::Reject;
    let (st2, rail2) = runtime_pmu_volt_rail_status(&mut io, 0);
    assert_eq!(st2, pmu_fbq::STATE_IN_USE.0);
    assert!(rail2.is_none());
    assert_eq!(io.status_bytes_written(), 0);
    assert_eq!(io.posts.len(), posts_before);
    assert!(io.held());

    // Enqueue late reply for seq 1; retry retires it and proceeds to stage & succeed.
    io.enqueue_reply(1);
    io.mode = Mode::AutoReply;
    let (st3, rail3) = runtime_pmu_volt_rail_status(&mut io, 0);
    assert_eq!(st3, 0);
    let parsed = rail3.expect("expected parsed rail status");
    assert_eq!((parsed.cur_uv, parsed.max_limit_uv), (800_000, 875_000));
    assert!(!io.held());
    assert_eq!(io.status_bytes_written(), SIZE as usize + HDR);
    assert_eq!(io.rail_reads, vec![(BASE + HDR as u32, ENTRY)]);
}

#[test]
fn truncated_foreign_reply_keeps_volt_rail_owner_held_and_blocks_rewrite() {
    for &(size, length) in &[
        (16u8, 12u16),
        (20, 16),
        (21, 17),
        (24, 12),
        (24, 16),
        (24, 17),
    ] {
        reset_logs();
        let state = State::default();
        let rpc = RefCell::new([0u8; pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE]);
        let mut io = PmuIo::started(&state, &rpc);

        // 1. Cancel LPQ VOLT_RAIL_GET_STATUS (seq 1).
        io.mode = Mode::Silent;
        let (st0, _) = runtime_pmu_volt_rail_status(&mut io, 0);
        assert_eq!(st0, pmu_fbq::TIMEOUT.0);
        assert!(io.held());

        // 2. Cancel HPQ inline RPC (seq 2).
        let mut hpq = [0u8; 0x20];
        hpq[1] = pmu_fbq::UNIT_INIT;
        hpq[2] = 0x09;
        let hpq_res = {
            let transport = field!(io, transport);
            transport.execute_on(&mut io, Queue::High, &mut hpq)
        };
        assert_eq!(hpq_res, Ok(pmu_fbq::TIMEOUT));

        // 3. Seed self.message[20]=1 with non-reply event (0xf, 5), then enqueue
        //    a truncated (0xf, 4) reply for seq 2.
        io.rail_writes.clear();
        let num1 = io.number;
        io.number += 1;
        let num2 = io.number;
        io.number += 1;
        let seed = custom_msg(0x0f, 24, 20, 0x0f, 5, 1, 0, num1);
        let trunc = custom_msg(0x0f, size, length, 0x0f, 4, 2, 0, num2);
        io.enqueue_raw(&seed);
        io.enqueue_raw(&trunc);
        io.mode = Mode::Reject;

        let (st, rail) = runtime_pmu_volt_rail_status(&mut io, 0);
        assert_eq!(st, 0x80 | (pmu_fbq::NOT_SUPPORTED.0 & 0x7f), "{size}/{length}");
        assert!(rail.is_none());
        assert!(io.held(), "{size}/{length}");
        assert_eq!(io.status_bytes_written(), 0, "{size}/{length}");

        // 4. Valid 24-byte reply for foreign seq 2 retires only seq 2; owner 1 stays held.
        io.enqueue_reply(2);
        let (st_foreign, rail_foreign) = runtime_pmu_volt_rail_status(&mut io, 0);
        assert_eq!(st_foreign, pmu_fbq::STATE_IN_USE.0, "{size}/{length}");
        assert!(rail_foreign.is_none());
        assert!(io.held(), "{size}/{length}");
        assert_eq!(io.status_bytes_written(), 0, "{size}/{length}");

        // 5. Genuine 24-byte reply for seq 1 clears owner and permits restaging.
        io.enqueue_reply(1);
        io.mode = Mode::AutoReply;
        let (st_ok, rail_ok) = runtime_pmu_volt_rail_status(&mut io, 0);
        assert_eq!(st_ok, 0);
        assert!(rail_ok.is_some());
        assert!(!io.held());
        assert_eq!(io.status_bytes_written(), SIZE as usize + HDR);
    }
}

#[test]
fn all_three_callers_block_restaging_and_volt_set_while_held() {
    reset_logs();
    let state = State::default();
    let rpc = RefCell::new([0u8; pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE]);
    let mut io = PmuIo::started(&state, &rpc);
    io.live_uv = 800_000;
    io.max_limit_uv = 875_000;

    // Seed held owner via silent status call.
    io.mode = Mode::Silent;
    let (st0, _) = runtime_pmu_volt_rail_status(&mut io, 0);
    assert_eq!(st0, pmu_fbq::TIMEOUT.0);
    assert!(io.held());

    // 1) Startup caller (`runtime_pmu_volt_init_and_scale`): zero status writes, zero SET.
    io.rail_writes.clear();
    io.set_rpcs.clear();
    FORBID_SET.set(true);
    io.mode = Mode::AutoReply;
    let init = runtime_pmu_volt_init_and_scale(&mut io, 850_000);
    assert!(!init.raised);
    assert_eq!(io.status_bytes_written(), 0);
    assert!(io.set_rpcs.is_empty());
    let logs = scale_logs();
    assert_eq!(logs.last().unwrap().1, 0);
    assert_eq!(logs.last().unwrap().2, 0xee00 | pmu_fbq::STATE_IN_USE.0);

    // 2) Live caller (`runtime_pmu_volt_ask`): zero status writes, zero SET, answered=false.
    clock::NS.set(5_000_000_000);
    let (observed_uv, answered) = runtime_pmu_volt_ask(&mut io, 0, Some(800_000), 850_000);
    assert!(!answered);
    assert_eq!(observed_uv, Some(800_000));
    assert_eq!(io.status_bytes_written(), 0);
    assert!(io.set_rpcs.is_empty());

    // 3) Restore caller (`runtime_pmu_volt_restore_to`): Err(cur_uv), zero status writes/SET.
    let rest = runtime_pmu_volt_restore_to(&mut io, 800_000, 750_000, true);
    assert_eq!(rest, Err(800_000));
    assert_eq!(io.status_bytes_written(), 0);
    assert!(io.set_rpcs.is_empty());
    FORBID_SET.set(false);

    // 4) After genuine late reply retires seq 1, live ask issues VOLT_SET and
    //    publication recording and auto-reply both agree on the stepped target.
    io.enqueue_reply(1);
    let (stepped_uv, stepped_answered) = runtime_pmu_volt_ask(&mut io, 0, Some(800_000), 825_000);
    assert!(stepped_answered);
    assert_eq!(stepped_uv, Some(825_000));
    assert!(!io.held());
    assert_eq!(io.set_rpcs, vec![825_000]);
    assert_eq!(io.live_uv, 825_000);
}

#[test]
fn volt_load_uses_shared_encoder_and_checks_halt_on_error() {
    for (name, fail_load, fw_err, cpuctl, expected) in [
        ("ok", false, None, 0u32, (0u32, 0u32)),
        ("fw_56", false, Some(1u8), 0x10, (0x56, 0x56)),
        ("fw_65", false, Some(4u8), 0x00, (0x65, 0x65)),
        ("err_c0", true, None, 0x10, (0xc0, 0xc0)),
    ] {
        reset_logs();
        let state = State::default();
        let rpc = RefCell::new([0u8; pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE]);
        let mut io = PmuIo::started(&state, &rpc);
        io.mode = Mode::AutoReply;
        io.registers.cpuctl.set(cpuctl);
        if fail_load {
            io.fail_on_func = Some(pmu_volt::FUNC_VOLT_LOAD);
        }
        if let Some(fw) = fw_err {
            io.fw_on_func = Some((pmu_volt::FUNC_VOLT_LOAD, fw));
        }

        let res = runtime_pmu_volt_load(&mut io, None);
        assert_eq!(res, expected, "case {name}");
        assert_eq!(
            io.state.transport.borrow().has_failed(),
            expected.0 != 0 && cpuctl == 0x10,
            "halt latch case {name}"
        );
    }
}

#[test]
fn pacing_and_halt_margins_preserved_across_pre_and_post_retirement_errors() {
    const S: u64 = 1_000_000_000;
    reset_logs();
    let state = State::default();
    let rpc = RefCell::new([0u8; pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE]);
    let mut io = PmuIo::started(&state, &rpc);

    io.mode = Mode::Silent;
    clock::NS.set(0);
    assert_eq!(
        runtime_pmu_volt_step_live(&mut io, Some(800_000), 850_000),
        Some(800_000)
    );
    assert!(io.held());

    // Sustained pre-retirement service error (Before -> 0xc0) keeps exponential backoff.
    io.mode = Mode::Before;
    let mut now = 0u64;
    for expected_wait_s in [1u64, 2, 4, 8, 16, 32, 32] {
        let due = now + expected_wait_s * S;
        assert!(!io.state.volt_pacing.borrow().due(due - 1));
        assert!(io.state.volt_pacing.borrow().due(due));
        clock::NS.set(due);
        assert_eq!(
            runtime_pmu_volt_step_live(&mut io, Some(800_000), 850_000),
            Some(800_000)
        );
        assert!(io.held());
        now = due;
    }

    // Unconfirmed/PRI-fault CPUCTL does not latch transport failure.
    for cpuctl in [0u32, 0xbad0_0010, u32::MAX] {
        io.registers.cpuctl.set(cpuctl);
        pmu_handle_if_halted(&mut io, 0);
        assert!(!io.state.transport.borrow().has_failed());
    }
    // Confirmed halt (0x10) latches failure and clears cached status shape.
    *io.state.status_shape.borrow_mut() = Some((1, 2));
    io.registers.cpuctl.set(0x10);
    pmu_handle_if_halted(&mut io, 0);
    assert!(io.state.transport.borrow().has_failed());
    assert!(io.state.status_shape.borrow().is_none());

    // Post-retirement Ack error on a fresh transport resets backoff (`answered=true`).
    let state2 = State::default();
    let mut io2 = PmuIo::started(&state2, &rpc);
    io2.mode = Mode::Ack;
    clock::NS.set(2 * S);
    let (_, answered2) = runtime_pmu_volt_ask(&mut io2, 0, Some(800_000), 850_000);
    assert!(answered2);
    assert!(!io2.held());
}

#[test]
fn answered_fw_errors_and_pre_publication_failures_do_not_hold_surface() {
    for mode in [
        Mode::Fw(4),
        Mode::Fw(0x13),
        Mode::Fw(1),
        Mode::Reject,
        Mode::Copy,
        Mode::Ack,
    ] {
        reset_logs();
        let state = State::default();
        let rpc = RefCell::new([0u8; pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE]);
        let mut io = PmuIo::started(&state, &rpc);
        io.mode = mode;
        let (st, rail) = runtime_pmu_volt_rail_status(&mut io, 0);
        assert_ne!(st, 0, "mode {mode:?}");
        assert!(rail.is_none(), "mode {mode:?}");
        assert!(!io.held(), "mode {mode:?} must not hold surface");

        io.rail_writes.clear();
        io.mode = Mode::AutoReply;
        let (st_ok, rail_ok) = runtime_pmu_volt_rail_status(&mut io, 0);
        assert_eq!(st_ok, 0, "mode {mode:?}");
        assert!(rail_ok.is_some(), "mode {mode:?}");
        assert_eq!(io.status_bytes_written(), SIZE as usize + HDR);
    }
}

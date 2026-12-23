//! Light-secure PMU command and message transport over framebuffer queues.
//!
//! After the light-secure start the PMU and the driver exchange fixed-size
//! elements that live in the surface the driver allocated (framebuffer
//! memory, see `pmu_ls_start`), not in Falcon data memory:
//!
//! | queue | logical | position registers     | elements   | surface offset |
//! |-------|---------|------------------------|------------|----------------|
//! | HPQ   | 0       | head 0x10a800          | 16 x 0x800 | 0x200          |
//! | LPQ   | 1       | head 0x10a804          | 16 x 0x800 | 0x8200         |
//! | MSGQ  | 2       | head 0x10a4c8, tail 0x10a4cc | 16 x 0x40 | 0x10200  |
//!
//! The table gives the GV100 register offsets. NVIDIA's GP107 driver selects command
//! heads 0x10a4a0 and 0x10a4a4 from Falcon queue information populated by
//! _nv052061rm. Both chips use the same surface layout and message registers.
//!
//! Original functions reproduced: the transport's message function
//! _nv052433rm (INIT branch with _nv051847rm and _nv052416rm; reply branch
//! with _nv028644rm and the queue functions _nv013398rm, _nv013399rm,
//! _nv013410rm, _nv013403rm, _nv013384rm), the synchronous request
//! _nv052461rm with the post _nv052441rm, and the light-secure manager's
//! Falcon request _nv043191rm -> _nv016743rm (region command, bootstrap
//! command).  The wait is the polling wait of _nv052635rm: one interrupt
//! service pass per iteration, under the caller's locks.
//!
//! The reader applies the original's checks in the original's order (see
//! `Transport::receive`); a message the original rejects stays in the queue,
//! as it does there.  Event messages are classified and counted as in
//! `pmu_events` and handed to the provider (`Io::event`); a provider that
//! does not implement the two event functions refuses them.  Requests go to
//! either command queue (`execute_on`); with `interrupt_entry` set every
//! wait pass runs the PMU class's interrupt service (`pmu_irq_service`)
//! instead of the message function alone.
//!
//! Not reproduced, and refused when met: a reply for an unknown sequence, a
//! message with unit 0 or with a length the original never gets past (it
//! reads the same element again without end), and the callback form of a
//! request.  A reply wait
//! of 0x65 cancels that sequence (`_nv028625rm`) and keeps its command
//! memory; a later request is a new sequence, and a late reply for the
//! cancelled one retires the slot without copying to the expired waiter.
//!
//! A command queue holds at most 15 unanswered commands.  As in the original
//! the tail is the driver's own (queue object +0xc0), not the PMU's tail
//! register: the post _nv013406rm marks an element in use, the retirement
//! _nv028653rm -> _nv013390rm clears the mark and moves the tail past every
//! free element, and the post refuses to publish while head + 1 is the tail
//! (_nv013395rm).  A cancelled command therefore keeps its element too.  On a
//! full queue the post waits with the request's own timeout (_nv052635rm at
//! line 0x4ea); on expiry nothing was published and the status is 0x65.  It
//! waits the same way for command memory that unanswered commands still hold
//! (_nv052001rm, line 0xc3).
//! The outer `Err` is a provider failure or one of these refusals; the inner
//! status is what the original returns.
use super::{
    pmu_command_memory::{Allocation, CommandMemory},
    pmu_events, pmu_irq_service,
    pmu_reply::{self, firmware_status},
};
use core::sync::atomic::{AtomicU64, Ordering};
use nv_rs_abi::NvStatus;

static NEXT_TRANSPORT_ID: AtomicU64 = AtomicU64::new(1);

/// `RM_PMU_UNIT_FAN` (`0x12`; stock `580.178.04` `_nv013281rm`).
const PMU_UNIT_FAN: u8 = 0x12;
/// `RM_PMU_RPC_ID_FAN_LOAD` (`0x01`; stock `580.178.04` `_nv013281rm`).
const PMU_FUNC_FAN_LOAD: u8 = 0x01;
/// Wire payload size (`0x14` bytes) of `RM_PMU_RPC_STRUCT_FAN_LOAD` (`_nv013281rm`).
const PMU_RPC_SIZE_FAN_LOAD: usize = 0x14;

/// Builds the 20-byte (`0x14`) `RM_PMU_UNIT_FAN` (`0x12`) `RM_PMU_RPC_ID_FAN_LOAD` (`0x01`)
/// RPC payload (`bLoad` at `+0x10`; stock `580.178.04` `_nv013281rm`).
const fn build_pmu_fan_load_rpc(load: bool) -> [u8; PMU_RPC_SIZE_FAN_LOAD] {
    let mut rpc = [0u8; PMU_RPC_SIZE_FAN_LOAD];
    rpc[1] = PMU_UNIT_FAN;
    rpc[2] = PMU_FUNC_FAN_LOAD;
    rpc[0x10] = load as u8;
    rpc
}

const fn is_fan_load_rpc(request: &[u8]) -> bool {
    request.len() >= 3 && request[1] == PMU_UNIT_FAN && request[2] == PMU_FUNC_FAN_LOAD
}

pub const HPQ_OFFSET: u32 = 0x200;
pub const LPQ_OFFSET: u32 = 0x8200;
pub const MSGQ_OFFSET: u32 = 0x1_0200;
pub const COMMAND_ELEMENT: u32 = 0x800;
pub const MESSAGE_ELEMENT: u32 = 0x40;
pub const ELEMENTS: u32 = 16;
/// Messages one `Transport::receive` call takes before it refuses.
pub const RECEIVE_LIMIT: u32 = 2 * ELEMENTS;
/// Build identification the INIT handler reads: 0x34 bytes at 0x10610
/// (magic, 16 bytes, two further 16-byte fields).
pub const BUILD_FIELDS: [u32; 2] = [0x1_0624, 0x1_0634];
pub const BUILD_FIELD_BYTES: usize = 0x10;
pub const HPQ_HEAD: u32 = 0x10_a800;
pub const LPQ_HEAD: u32 = 0x10_a804;
const GP107_HPQ_HEAD: u32 = 0x10_a4a0;
const GP107_LPQ_HEAD: u32 = 0x10_a4a4;
pub const MSGQ_HEAD: u32 = 0x10_a4c8;
pub const MSGQ_TAIL: u32 = 0x10_a4cc;
pub const INIT_MESSAGE_BYTES: usize = 0x3c;
pub const UNIT_INIT: u8 = 0x0f;
pub const UNIT_ACR: u8 = 0x0a;
/// Units are numbered below this (first byte of the queue information).
pub const UNIT_LIMIT: u8 = 0x22;
pub const MESSAGE_BYTES_LIMIT: u8 = 0x30;
/// Offset of the request inside a command element.
pub const REQUEST_OFFSET: u32 = 0x14;
pub const REQUEST_BYTES_LIMIT: usize = 0x7f0;
pub const SEQUENCES: u8 = 64;
pub const REPLY_CHECK_LINE: u32 = 0x3d7;
/// The post's wait for a free command element (_nv052441rm -> _nv055424rm).
pub const QUEUE_CHECK_LINE: u32 = 0x4ea;
/// The post's wait for command memory (_nv052001rm -> _nv055426rm).
pub const MEMORY_CHECK_LINE: u32 = 0xc3;
/// Preset of the request's status word.
pub const STATUS_PRESET: u8 = 0x1b;

pub const TIMEOUT: NvStatus = NvStatus(0x65);
pub const STATE_IN_USE: NvStatus = NvStatus::STATE_IN_USE;
pub const NOT_READY: NvStatus = NvStatus(0x55);
pub const INVALID_STATE: NvStatus = NvStatus(0x40);
pub const NO_MEMORY: NvStatus = NvStatus(0x1a);
pub const TOO_LARGE: NvStatus = NvStatus(0x3f);
pub const NO_CALLBACK: NvStatus = NvStatus(0x3d);
pub const OUT_OF_RANGE: NvStatus = NvStatus(0x3b);
pub const NOT_SUPPORTED: NvStatus = NvStatus(0x56);
pub const GENERIC: NvStatus = NvStatus(0xffff);

pub const FALCON_PMU: u32 = 0;
pub const FALCON_FECS: u32 = 2;
pub const FALCON_GPCCS: u32 = 3;
pub const FALCON_SEC2: u32 = 7;
pub const ACR_FUNCTION_REGION: u8 = 0;
pub const ACR_FUNCTION_BOOTSTRAP: u8 = 2;
pub const ACR_REQUEST_BYTES: usize = 0x18;

/// The two command queues (the last argument of _nv052461rm).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Queue {
    High,
    Low,
}

impl Queue {
    /// The default GV100 register. A live transport uses its selected layout.
    pub const fn head(self) -> u32 {
        match self {
            Self::High => HPQ_HEAD,
            Self::Low => LPQ_HEAD,
        }
    }

    pub const fn offset(self) -> u32 {
        match self {
            Self::High => HPQ_OFFSET,
            Self::Low => LPQ_OFFSET,
        }
    }
}

/// Fixed super-surface regions shared across requests whose host staging
/// storage cannot be overwritten until a cancelled command referencing the
/// region retires via its late reply (or `Transport::shut_down`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FixedSurface {
    /// `VOLT_RAIL` `CMD_GET_STATUS` (`0x1e6da0`, `0xc10` bytes).
    VoltRailStatus,
    /// `FAN_COOLER` `CMD_GET_STATUS` (`0x12280`, `0x610` bytes).
    FanCoolerStatus,
    /// `THERM_DEVICE` `CMD_SET` (`0x3c4b0`, `0x410` bytes).
    ThermDeviceSet,
    /// `THERM_CHANNEL` `CMD_SET` (`0x394b0`, `0x3000` bytes).
    ThermChannelSet,
}

impl FixedSurface {
    const COUNT: usize = 4;

    const fn index(self) -> usize {
        match self {
            Self::VoltRailStatus => 0,
            Self::FanCoolerStatus => 1,
            Self::ThermDeviceSet => 2,
            Self::ThermChannelSet => 3,
        }
    }
}

/// How [`Transport::receive`] copied a matched PMU reply.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplyCopy {
    /// No matched reply was successfully copied (unpublished, timeout, refusal,
    /// or `surface_read` error).
    None,
    /// `flags & 2 != 0`: 16 bytes copied into private scratch (`_nv052433rm`
    /// `0xa07828`); caller buffer untouched.
    PrivateShort,
    /// `flags & 2 == 0`: full pending request slice copied into caller buffer
    /// (`_nv052433rm` `0xa07b60`).
    CallerFull,
}

impl ReplyCopy {
    #[must_use]
    pub const fn is_caller_full(self) -> bool {
        matches!(self, Self::CallerFull)
    }
}

/// Per-execution outcome and evidence captured from one [`Transport`] command
/// without sticky transport-wide copy state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExecuteOutcome {
    pub status: Result<NvStatus, NvStatus>,
    /// Matches [`Transport::last_execute_published`].
    pub published: bool,
    pub reply_copy: ReplyCopy,
    /// True if any newly irregular (number mismatch or bad checksum) or
    /// queue-rejected MSGQ frame (`length + 4 >= MESSAGE_ELEMENT`,
    /// `unit >= UNIT_LIMIT`, or `unit != 0 && bytes > MESSAGE_BYTES_LIMIT`)
    /// was observed during this execution call, including pre-publication waits.
    pub irregular: bool,
}

/// Fail-closed replacement classification of a `RM_PMU_RPC_ID_FAN_LOAD` result
/// (stock divergence SD-28: stricter than stock `_nv052461rm`, which maps
/// untouched caller `+5` without requiring full copy or clean MSGQ framing).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PmuFanLoadReply {
    /// Published on a healthy transport with `ReplyCopy::CallerFull`, no newly
    /// irregular or queue-rejected MSGQ frame, and `Ok(NvStatus::OK)`.
    AckOk,
    /// Unpublished exit or clean full-copy non-`OK`, non-`TIMEOUT` rejection.
    Rejected(u32),
    /// Published timeout (host or firmware `0x04`/`0x13`), non-full copy, newly
    /// irregular or queue-rejected frame, failed transport, or
    /// post-publication error (`0x8000_0000 | st`).
    Uncertain(u32),
}

/// Classifies one `RM_PMU_RPC_ID_FAN_LOAD` [`ExecuteOutcome`] under fail-closed
/// replacement policy (stock divergence SD-28).
#[must_use]
pub const fn classify_pmu_fan_load_reply(
    outcome: ExecuteOutcome,
    transport_failed: bool,
) -> PmuFanLoadReply {
    let code = match outcome.status {
        Ok(st) | Err(st) => st.0,
    };
    if !outcome.published {
        return PmuFanLoadReply::Rejected(code);
    }
    // stock divergence SD-28: require full caller copy, healthy transport, and
    // zero newly irregular or queue-rejected MSGQ frames during the call before
    // trusting an ACK or explicit firmware rejection.
    let trusted = !transport_failed && outcome.reply_copy.is_caller_full() && !outcome.irregular;
    match outcome.status {
        Ok(st) if trusted && st.0 == NvStatus::OK.0 => PmuFanLoadReply::AckOk,
        Ok(st) if trusted && st.0 != TIMEOUT.0 => PmuFanLoadReply::Rejected(st.0),
        Ok(_) | Err(_) => PmuFanLoadReply::Uncertain(0x8000_0000 | code),
    }
}

pub trait Io {
    type Timeout;
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus>;
    /// Write a 32-bit BAR0 register. An `Err` guarantees no hardware store
    /// (`writel`) was issued (e.g. removed device, alignment, or range check
    /// failed pre-store); `Ok(())` means the store was issued.
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus>;
    /// Copy out of the mapped surface.
    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus>;
    /// Copy into the mapped surface.
    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus>;
    /// Copy a command element into the mapped surface: `header`, then
    /// `request`, then zeros up to `COMMAND_ELEMENT` bytes. The original
    /// makes one 0x800-byte copy, and so does this default; a provider that
    /// cannot hold an element on its stack writes the three parts itself.
    fn surface_write_command(
        &mut self,
        offset: u32,
        header: &[u8; REQUEST_OFFSET as usize],
        request: &[u8],
    ) -> Result<(), NvStatus> {
        let mut element = [0u8; COMMAND_ELEMENT as usize];
        let end = header.len() + request.len();
        element[..header.len()].copy_from_slice(header);
        element
            .get_mut(header.len()..end)
            .ok_or(INVALID_STATE)?
            .copy_from_slice(request);
        self.surface_write(offset, &element)
    }
    /// KernelBus+4a8 with argument 3 after a command element was written.
    fn bus_flush(&mut self) -> Result<(), NvStatus>;
    fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus>;
    fn timeout_check(
        &mut self,
        timeout: &mut Self::Timeout,
        line: u32,
    ) -> Result<NvStatus, NvStatus>;
    /// One interrupt service pass; true when the PMU message interrupt was
    /// pending (the caller then runs the message function).
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus>;
    /// _nv053004rm(…, 0x2d) and the client notifications after INIT.
    fn init_done(&mut self) -> Result<(), NvStatus>;
    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus>;
    /// The light-secure manager's Falcon lookup (_nv043198rm): `None` when the
    /// Falcon is unknown, else its byte +3ac.
    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus>;
    /// The timer value _nv052459rm reads for an event (_nv059599rm).
    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Err(NOT_SUPPORTED)
    }
    /// The function _nv052457rm selects for an event (`None`: the original
    /// records a diagnostic and drops the message).  The status is reported,
    /// not acted on.
    fn event(
        &mut self,
        _handler: Option<&'static pmu_events::Handler>,
        _message: &[u8; MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        Err(NOT_SUPPORTED)
    }
    /// The class's state dump (vtable +508) of the interrupt service.
    fn state_dump(&mut self, _kind: u32) -> Result<(), NvStatus> {
        Err(NOT_SUPPORTED)
    }
    /// The halt interrupt's function PMU+2a0 (_nv052476rm), not reproduced.
    fn halted(&mut self) -> Result<(), NvStatus> {
        Err(NOT_SUPPORTED)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InitMessage {
    /// Command memory the PMU hands out: offset and bytes (message +0x20, +0x22).
    pub memory_offset: u16,
    pub memory_bytes: u16,
    /// Stored at Falcon+5d0 (message +0x24).
    pub falcon_value: u16,
    /// Firmware status (message +0x26).
    pub status: u8,
}

impl InitMessage {
    /// The checks of _nv052433rm on the first message: unit 0x0f, type 0.
    pub fn parse(bytes: &[u8; INIT_MESSAGE_BYTES]) -> Option<Self> {
        if bytes[0] != UNIT_INIT || bytes[6] != 0 {
            return None;
        }
        Some(Self {
            memory_offset: u16::from_le_bytes([bytes[0x20], bytes[0x21]]),
            memory_bytes: u16::from_le_bytes([bytes[0x22], bytes[0x23]]),
            falcon_value: u16::from_le_bytes([bytes[0x24], bytes[0x25]]),
            status: bytes[0x26],
        })
    }
}

/// A reply message element as the original's queue reader interprets it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MessageElement {
    pub unit: u8,
    pub bytes: u8,
    /// 16-bit length at +0xa, message number at +0xc.
    pub length: u16,
    pub number: u16,
    /// The 16-bit words of the first (length + 7) & !3 bytes sum to zero.
    pub checksum_ok: bool,
    pub is_reply: bool,
    pub sequence: u8,
    pub flags: u8,
}

impl MessageElement {
    pub fn parse(element: &[u8; MESSAGE_ELEMENT as usize]) -> Self {
        let length = u16::from_le_bytes([element[0xa], element[0xb]]);
        let covered = ((usize::from(length) + 7) & !3).min(element.len());
        let sum = element[..covered]
            .as_chunks::<2>()
            .0
            .iter()
            .fold(0u16, |sum, word| {
                sum.wrapping_add(u16::from_le_bytes(*word))
            });
        let class = u32::from_le_bytes([element[4], element[5], element[6], element[7]]);
        Self {
            unit: element[0],
            bytes: element[1],
            length,
            number: u16::from_le_bytes([element[0xc], element[0xd]]),
            checksum_ok: sum == 0,
            is_reply: class & 0x00ff_ff00 == 0x0004_0f00,
            sequence: element[0x14],
            flags: element[0x15],
        }
    }
}

/// The first 0x14 bytes of the command element the original builds for a
/// request, and the bytes it takes from the PMU's command memory.
pub fn command_header(
    index: u32,
    heap_offset: u16,
    sequence: u8,
    request: &[u8],
) -> Option<([u8; REQUEST_OFFSET as usize], u16)> {
    command_header_with_scratch(index, heap_offset, sequence, request, 0)
}

/// Same as `command_header`, adding `scratch_bytes` (`_nv052441rm` `param_5`) to
/// the DMEM heap allocation size `(request.len() + scratch_bytes + 0x17) & !3`.
pub fn command_header_with_scratch(
    index: u32,
    heap_offset: u16,
    sequence: u8,
    request: &[u8],
    scratch_bytes: usize,
) -> Option<([u8; REQUEST_OFFSET as usize], u16)> {
    let heap_bytes = (request.len().checked_add(scratch_bytes)? + 0x17) & !3;
    if request.len() < 4 || heap_bytes >= COMMAND_ELEMENT as usize {
        return None;
    }
    let mut element = [0u8; REQUEST_OFFSET as usize];
    element[..4].copy_from_slice(&index.to_le_bytes());
    element[4..6].copy_from_slice(&(heap_bytes as u16).to_le_bytes());
    element[6..8].copy_from_slice(&heap_offset.to_le_bytes());
    // The 12-byte command: unit, size, control flags, sequence; flags byte of
    // the request; the request's address in command memory.
    element[8] = request[1];
    element[9] = 0x0c;
    element[0xa] = 1;
    element[0xb] = sequence;
    element[0xd] = request[0];
    element[0x10..0x14].copy_from_slice(&(u32::from(heap_offset) + REQUEST_OFFSET).to_le_bytes());
    Some((element, heap_bytes as u16))
}

/// The command element the original builds for a request: the header, the
/// request and zeros.
pub fn command_element(
    index: u32,
    heap_offset: u16,
    sequence: u8,
    request: &[u8],
) -> Option<([u8; COMMAND_ELEMENT as usize], u16)> {
    let (header, heap_bytes) = command_header(index, heap_offset, sequence, request)?;
    let mut element = [0u8; COMMAND_ELEMENT as usize];
    element[..REQUEST_OFFSET as usize].copy_from_slice(&header);
    element[REQUEST_OFFSET as usize..REQUEST_OFFSET as usize + request.len()]
        .copy_from_slice(request);
    Some((element, heap_bytes))
}

/// The region request (function 0) of the ACR unit.
pub fn region_request(region: u32, offset: u32) -> [u8; ACR_REQUEST_BYTES] {
    let mut request = [0u8; ACR_REQUEST_BYTES];
    request[1] = UNIT_ACR;
    request[2] = ACR_FUNCTION_REGION;
    request[0x10..0x14].copy_from_slice(&region.to_le_bytes());
    request[0x14..0x18].copy_from_slice(&offset.to_le_bytes());
    request
}

/// The bootstrap request (function 2) of the ACR unit.
pub fn bootstrap_request(falcon: u32, reset: bool) -> [u8; ACR_REQUEST_BYTES] {
    let mut request = [0u8; ACR_REQUEST_BYTES];
    request[1] = UNIT_ACR;
    request[2] = ACR_FUNCTION_BOOTSTRAP;
    request[0x10..0x14].copy_from_slice(&falcon.to_le_bytes());
    request[0x14] = u8::from(reset);
    request
}

/// What a published command occupies until its reply: the queue element and
/// the command memory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Slot {
    queue: Queue,
    index: u32,
    heap_offset: u16,
}

impl Slot {
    /// The queue and element in one byte: the element index, plus 16 for the
    /// low-priority queue.
    const fn element_byte(self) -> u8 {
        (self.queue as u32 * ELEMENTS + self.index % ELEMENTS) as u8
    }

    const fn from_element_byte(element: u8, heap_offset: u16) -> Self {
        let element = element as u32;
        Self {
            queue: if element < ELEMENTS {
                Queue::High
            } else {
                Queue::Low
            },
            index: element % ELEMENTS,
            heap_offset,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Pending {
    slot: Slot,
    sequence: u8,
    bytes: usize,
    reply_short: Option<bool>,
    reply_read: bool,
    done: bool,
    reply_copy: ReplyCopy,
    fixed_surface: Option<FixedSurface>,
}

/// The driver's side of one command queue: which elements hold a command
/// whose reply has not arrived, and the oldest element not yet given back.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Elements {
    in_use: u16,
    tail: u32,
}

impl Elements {
    const fn bit(index: u32) -> u16 {
        1 << (index % ELEMENTS)
    }

    /// The advance of `_nv013390rm`: the tail passes free elements until it
    /// meets the head or an element still in use.
    fn advance(&mut self, head: u32) {
        for _ in 0..ELEMENTS {
            if self.tail == head || self.in_use & Self::bit(self.tail) != 0 {
                return;
            }
            self.tail = (self.tail + 1) % ELEMENTS;
        }
    }

    /// `_nv013395rm`: no element is left for a command at `head`.
    const fn is_full(&self, head: u32) -> bool {
        (head + 1) % ELEMENTS == self.tail
    }
}

/// Private authoritative GV100 cooling state embedded on [`Transport`].
///
/// Kept private to `pmu_fbq` so no sibling module or external caller can forge
/// ownership transitions or issue untracked `FAN_LOAD` RPCs (stock divergence SD-29).
#[derive(Default)]
struct TransportFanCooling {
    bound: Option<super::fan_cooler::PmuFanIdentity>,
    /// True only after [`Transport::shut_down`] until a strictly newer generation
    /// binds or [`Transport::receive_init`] reactivates the queue.
    rollover_allowed: bool,
    vbios_summary: Option<super::fan_cooler::VbiosFanTableSummary>,
    ownership: super::fan_cooler::PmuFanOwnership,
}

impl TransportFanCooling {
    const fn vbios(&self) -> super::fan_cooler::VbiosCoolingConfig {
        match self.vbios_summary {
            Some(summary) => super::fan_cooler::VbiosCoolingConfig::from_summary(summary),
            None => super::fan_cooler::VbiosCoolingConfig::Unknown,
        }
    }

    fn bind_fresh(&mut self, device: super::fan_cooler::PmuFanIdentity) {
        *self = Self {
            bound: Some(device),
            ..Self::default()
        };
    }

    fn on_queue_init(&mut self) {
        self.rollover_allowed = false;
        self.ownership = self.ownership.on_topology_change(true);
    }

    fn set_vbios(&mut self, summary: super::fan_cooler::VbiosFanTableSummary) {
        let changed = self.vbios_summary != Some(summary);
        self.ownership = self.ownership.on_topology_change(changed);
        self.vbios_summary = Some(summary);
    }
}

pub struct Transport {
    /// Per-instance transport ID distinguishing distinct allocations and
    /// same-storage `Transport::default()` replacements.
    transport_id: u64,
    command_heads: [u32; 2],
    minimum_command_memory: u32,
    memory: Option<CommandMemory>,
    ready: bool,
    failed: bool,
    falcon_value: u16,
    last_sequence: u8,
    next_number: u16,
    /// Messages whose number or checksum the original would report.
    pub irregular_messages: u32,
    pending: Option<Pending>,
    /// Sequences `_nv028625rm` cancelled after a 0x65 wait (bit i = sequence i).
    /// Firmware still owns that reservation until a late reply runs
    /// `_nv028653rm` / `_nv028656rm`.
    cancelled_mask: u64,
    /// Command-heap offset of each cancelled sequence, indexed by sequence
    /// id like stock's 64 slots: every id that can be cancelled has a place
    /// for its offset, so a late reply always returns the memory. An entry
    /// means something only while its bit in `cancelled_mask` is set.
    cancelled_off: [u16; SEQUENCES as usize],
    /// The queue element of the same sequence (`Slot::element_byte`). Not a
    /// `[Slot; 64]`: initialising that in place becomes a memcpy call.
    cancelled_element: [u8; SEQUENCES as usize],
    /// Cancelled sequence that still owns each [`FixedSurface`] super-surface
    /// region: one byte per [`FixedSurface::index`] (`0..SEQUENCES` = owner,
    /// `0xff` = unowned). Packed into a scalar `u32` so `Transport::default()`
    /// stays free of aggregate `memcpy`/`memset` lowering in the kernel object.
    fixed_surface_owners: u32,
    /// The elements of each command queue, indexed by `Queue`.
    elements: [Elements; 2],
    /// A retried command retirement must service latched interrupts before posting again.
    check_irq_after_retirement: bool,
    /// Original arguments of the synchronous region command while its reply is in flight.
    registering_region: Option<(u32, u32)>,
    /// The region command was accepted (OBJACR+37d).
    acknowledged_region: Option<(u32, u32)>,
    pub build: [[u8; BUILD_FIELD_BYTES]; 2],
    /// The original's message buffer (transport +1a8).  A message shorter
    /// than the previous one leaves the previous bytes behind it, and the
    /// original classifies it by them.
    message: [u8; MESSAGE_ELEMENT as usize],
    pub statistics: pmu_events::Statistics,
    /// Messages the original's reader rejected and left in the queue.
    pub rejected_messages: u32,
    /// PMU+f70: set by the unload's detach command, cleared by its event.
    pub detach_pending: bool,
    /// When set, a wait pass that sees the PMU interrupt runs the class's
    /// interrupt service with this gate.
    pub interrupt_entry: Option<pmu_irq_service::Gate>,
    /// True when the most recent `execute*` call completed the queue-head
    /// doorbell store (`queue.head()`), false when it returned before the store.
    last_execute_published: bool,
    /// Per-call scratch flag reset on entry and cleared on exit of
    /// `execute_with_scratch_scoped`, tracking newly irregular or
    /// queue-rejected MSGQ frames throughout that call independently of the
    /// saturating diagnostic counters.
    execute_irregular: bool,
    /// Private authoritative GV100 fan cooling record bound to this transport.
    fan_cooling: TransportFanCooling,
}

impl Default for Transport {
    fn default() -> Self {
        Self::with_command_heads([HPQ_HEAD, LPQ_HEAD])
    }
}

impl Transport {
    /// NVIDIA's GP107 framebuffer queues use the Pascal command doorbells.
    pub fn for_gp107() -> Self {
        let mut transport = Self::with_command_heads([GP107_HPQ_HEAD, GP107_LPQ_HEAD]);
        // Region registration and both bootstrap commands use an ACR-sized RPC.
        transport.minimum_command_memory = ((ACR_REQUEST_BYTES + 0x17) & !3) as u32;
        transport
    }

    pub fn reset_default(&mut self) {
        self.reset_with_heads([HPQ_HEAD, LPQ_HEAD], 0);
    }

    pub fn reset_for_gp107(&mut self) {
        self.reset_with_heads(
            [GP107_HPQ_HEAD, GP107_LPQ_HEAD],
            ((ACR_REQUEST_BYTES + 0x17) & !3) as u32,
        );
    }

    fn reset_with_heads(&mut self, command_heads: [u32; 2], minimum_command_memory: u32) {
        self.transport_id = NEXT_TRANSPORT_ID.fetch_add(1, Ordering::Relaxed);
        self.command_heads = command_heads;
        self.minimum_command_memory = minimum_command_memory;
        self.memory = None;
        self.ready = false;
        self.failed = false;
        self.falcon_value = 0;
        self.last_sequence = 0;
        self.next_number = 1;
        self.irregular_messages = 0;
        self.pending = None;
        self.cancelled_mask = 0;
        self.cancelled_off = [core::hint::black_box(0); SEQUENCES as usize];
        self.cancelled_element = [core::hint::black_box(0); SEQUENCES as usize];
        self.fixed_surface_owners = u32::MAX;
        self.elements = [
            Elements {
                in_use: core::hint::black_box(0),
                tail: core::hint::black_box(0),
            },
            Elements {
                in_use: core::hint::black_box(0),
                tail: core::hint::black_box(0),
            },
        ];
        self.check_irq_after_retirement = false;
        self.registering_region = None;
        self.acknowledged_region = None;
        self.build = [[core::hint::black_box(0); BUILD_FIELD_BYTES]; 2];
        self.message = [core::hint::black_box(0); MESSAGE_ELEMENT as usize];
        self.statistics = pmu_events::Statistics {
            count: 0,
            total: 0,
            shortest: u32::MAX,
            longest: 0,
        };
        self.rejected_messages = 0;
        self.detach_pending = false;
        self.interrupt_entry = None;
        self.last_execute_published = false;
        self.execute_irregular = false;
        self.fan_cooling = TransportFanCooling {
            bound: None,
            rollover_allowed: false,
            vbios_summary: None,
            ownership: super::fan_cooler::PmuFanOwnership::default(),
        };
    }

    fn with_command_heads(command_heads: [u32; 2]) -> Self {
        Self {
            transport_id: NEXT_TRANSPORT_ID.fetch_add(1, Ordering::Relaxed),
            command_heads,
            minimum_command_memory: 0,
            memory: None,
            ready: false,
            failed: false,
            falcon_value: 0,
            last_sequence: 0,
            next_number: 1,
            irregular_messages: 0,
            pending: None,
            cancelled_mask: 0,
            // An opaque zero: a constant fill this long sits next to the
            // other zeroed fields and the in-place initialiser would become
            // a memset call, which check_kernel_module.py refuses.
            cancelled_off: [core::hint::black_box(0); SEQUENCES as usize],
            cancelled_element: [core::hint::black_box(0); SEQUENCES as usize],
            fixed_surface_owners: u32::MAX,
            elements: [Elements::default(); 2],
            check_irq_after_retirement: false,
            registering_region: None,
            acknowledged_region: None,
            build: [[0; BUILD_FIELD_BYTES]; 2],
            message: [0; MESSAGE_ELEMENT as usize],
            statistics: pmu_events::Statistics::default(),
            rejected_messages: 0,
            detach_pending: false,
            interrupt_entry: None,
            last_execute_published: false,
            execute_irregular: false,
            fan_cooling: TransportFanCooling::default(),
        }
    }

    pub fn command_head(&self, queue: Queue) -> u32 {
        match queue {
            Queue::High => self.command_heads[0],
            Queue::Low => self.command_heads[1],
        }
    }

    pub(super) fn is_gp107(&self) -> bool {
        self.command_heads == [GP107_HPQ_HEAD, GP107_LPQ_HEAD]
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn falcon_value(&self) -> u16 {
        self.falcon_value
    }

    pub fn region_sent(&self) -> bool {
        self.acknowledged_region.is_some()
    }

    pub fn has_failed(&self) -> bool {
        self.failed
    }

    /// Marks the transport failed (e.g. after observing a halted PMU Falcon) so subsequent
    /// `execute*` calls immediately return `Err(INVALID_STATE)` without allocating or publishing
    /// commands to a dead PMU.
    pub fn mark_failed(&mut self) {
        self.failed = true;
    }

    /// Returns whether the most recent `execute*` call completed its queue-head
    /// doorbell store (`Io::write32` returned `Ok(())`), so the PMU may have observed it.
    pub fn last_execute_published(&self) -> bool {
        self.last_execute_published
    }

    fn fixed_surface_owner(&self, surface: FixedSurface) -> Option<u8> {
        let owner = (self.fixed_surface_owners >> (surface.index() * 8)) as u8;
        (owner < SEQUENCES).then_some(owner)
    }

    fn set_fixed_surface_owner(&mut self, surface: FixedSurface, sequence: u8) {
        let shift = surface.index() * 8;
        self.fixed_surface_owners =
            (self.fixed_surface_owners & !(0xff << shift)) | (u32::from(sequence) << shift);
    }

    /// Returns whether `surface` is still held by an unretired cancelled
    /// command and therefore cannot be overwritten yet.
    pub fn is_fixed_surface_held(&self, surface: FixedSurface) -> bool {
        self.fixed_surface_owner(surface).is_some()
    }

    /// Ensures `surface` is not still held by an unretired cancelled command
    /// before the caller writes into that fixed super-surface region.
    ///
    /// When `surface` is held, runs at most one non-blocking interrupt service
    /// pass (if `Io::interrupt_pass()` reports a pending PMU interrupt) so an
    /// already-queued late reply can retire the cancelled owner, then rechecks
    /// ownership. Does not start a timeout wait or publish any command.
    pub fn try_acquire_fixed_surface<S: Io>(
        &mut self,
        io: &mut S,
        surface: FixedSurface,
    ) -> Result<NvStatus, NvStatus> {
        if self.failed || self.pending.is_some() {
            return Err(INVALID_STATE);
        }
        if !self.ready {
            return Ok(NOT_READY);
        }
        if !self.is_fixed_surface_held(surface) {
            return Ok(NvStatus::OK);
        }
        if io.interrupt_pass()? {
            let mut scratch = [0u8; 0x18];
            self.pass(io, &mut scratch)?;
        }
        Ok(if self.is_fixed_surface_held(surface) {
            STATE_IN_USE
        } else {
            NvStatus::OK
        })
    }

    /// Mask bit of a sequence id. A reply byte of 64 or more has no bit; the
    /// shift only runs once the range check has passed, so it can't overflow.
    fn cancelled_bit(sequence: u8) -> Option<u64> {
        if sequence < SEQUENCES {
            1u64.checked_shl(u32::from(sequence))
        } else {
            None
        }
    }

    /// Command-heap offset still held for a sequence cancelled by a 0x65 wait.
    #[cfg(test)]
    fn cancelled_offset(&self, sequence: u8) -> Option<u16> {
        let bit = Self::cancelled_bit(sequence)?;
        if self.cancelled_mask & bit == 0 {
            return None;
        }
        self.cancelled_off.get(usize::from(sequence)).copied()
    }

    pub(super) fn handle_halt<S: Io>(&mut self, io: &mut S) -> Result<(), NvStatus> {
        io.halted()
    }

    /// Firmware replied, but the host has not confirmed command retirement.
    pub fn has_unretired_reply(&self) -> bool {
        self.pending.is_some_and(|reply| !reply.done) || self.cancelled_mask != 0
    }

    /// The transport's teardown at unload (_nv052443rm with the kernel-side
    /// object's _nv051831rm): nothing is ready or pending afterwards.
    pub fn shut_down(&mut self) {
        self.ready = false;
        self.pending = None;
        self.cancelled_mask = 0;
        self.fixed_surface_owners = u32::MAX;
        self.memory = None;
        self.elements = [Elements::default(); 2];
        self.execute_irregular = false;
        self.fan_cooling.rollover_allowed = true;
        self.check_irq_after_retirement = false;
        self.acknowledged_region = None;
    }

    /// The first message: _nv052433rm with the PMU not yet initialised.
    pub fn receive_init<S: Io>(&mut self, io: &mut S) -> Result<NvStatus, NvStatus> {
        if self.ready || self.failed {
            return Err(INVALID_STATE);
        }
        let tail = io.read32(MSGQ_TAIL)?;
        if tail != 0 {
            return Ok(INVALID_STATE);
        }
        let mut bytes = [0u8; INIT_MESSAGE_BYTES];
        io.surface_read(MSGQ_OFFSET, &mut bytes)?;
        self.message[..INIT_MESSAGE_BYTES].copy_from_slice(&bytes);
        let Some(message) = InitMessage::parse(&bytes) else {
            return Ok(INVALID_STATE);
        };
        io.write32(MSGQ_TAIL, tail + 1)?;
        let status = firmware_status(message.status);
        if status != NvStatus::OK {
            self.failed = true;
            return Ok(status);
        }
        for (field, offset) in self.build.iter_mut().zip(BUILD_FIELDS) {
            io.surface_read(offset, field)?;
        }
        self.memory = CommandMemory::new(
            u32::from(message.memory_offset),
            u32::from(message.memory_bytes),
        )
        .ok();
        let usable = self
            .memory
            .as_ref()
            .map_or(self.minimum_command_memory == 0, |memory| {
                memory.fits_fbq_address()
                    && memory.largest_free_bytes() >= self.minimum_command_memory
            });
        if !usable {
            self.failed = true;
            return Err(NO_MEMORY);
        }
        self.falcon_value = message.falcon_value;
        // Consume rollover permission and invalidate any prior `Loaded`
        // acknowledgement before `ready = true` becomes visible, including if
        // `io.init_done()` subsequently returns `Err` (stock divergence SD-29).
        self.fan_cooling.on_queue_init();
        self.ready = true;
        io.init_done()?;
        Ok(NvStatus::OK)
    }

    /// The message loop of _nv052433rm: every message present.
    ///
    /// Per message, in the original's order (_nv028644rm, _nv013410rm,
    /// _nv013403rm, _nv013384rm): head and tail (equal: done); tail again;
    /// head; the 0x40-byte element.  The 16-bit number at +0xc and the
    /// 16-bit sum are compared and only reported.  Then:
    ///
    /// * length (+0xa) + 4 >= 0x40: rejected;
    /// * unit (byte 0) at or above 0x22: rejected;
    /// * size (byte 1) above 0x30: rejected;
    /// * size below 5: only the four header bytes are taken;
    /// * otherwise head is read once more and bytes 4..size are taken.
    ///
    /// A rejected message ends the loop with the tail written back
    /// unchanged, so it stays in the queue (`rejected_messages`).  An
    /// accepted one advances the tail only when length + 4 does not exceed
    /// the bytes taken; the original would read any other element again
    /// without end, and so it would for unit 0, which it takes for a rewind
    /// mark.  A zero length with a size above 4 makes it take the body from
    /// the next element.  These three are refused here, after accesses the
    /// original also makes.
    ///
    /// Replacement-only bounds:
    /// * the original's loop has no message cap; one call takes at most
    ///   `RECEIVE_LIMIT` messages (twice the queue) and then refuses with
    ///   `INVALID_STATE`, after the same accesses the original made for them,
    ///   so a PMU that posts as fast as the reader consumes cannot hold the
    ///   caller here (every caller checks its own deadline between calls);
    /// * the original (`_nv028644rm`/`_nv052433rm`) retains its message buffer
    ///   across reads and reads reply `sequence` (+0x14) and `flags` (+0x15)
    ///   without checking that the current element covers them; here the
    ///   retained reply classification (`pmu_events::is_reply`) is preserved,
    ///   and a classified reply must cover bytes +0x14..=0x15 within its
    ///   declared length (`length + 4 <= taken`, checked via
    ///   `pmu_reply::classify`), or it is refused with `NOT_SUPPORTED` after
    ///   advancing `MSGQ_TAIL` without emitting a synthetic event, completing
    ///   an active request, or retiring a cancelled slot.
    pub fn receive<S: Io>(&mut self, io: &mut S, reply: &mut [u8]) -> Result<(), NvStatus> {
        let mut taken_messages = 0u32;
        loop {
            let head = io.read32(MSGQ_HEAD)?;
            if head == io.read32(MSGQ_TAIL)? {
                return Ok(());
            }
            if taken_messages >= RECEIVE_LIMIT {
                return Err(INVALID_STATE);
            }
            taken_messages += 1;
            let position = io.read32(MSGQ_TAIL)?;
            if position >= ELEMENTS {
                return Err(INVALID_STATE);
            }
            io.read32(MSGQ_HEAD)?;
            let mut element = [0u8; MESSAGE_ELEMENT as usize];
            io.surface_read(MSGQ_OFFSET + position * MESSAGE_ELEMENT, &mut element)?;
            let message = MessageElement::parse(&element);
            if message.number != self.next_number || !message.checksum_ok {
                self.irregular_messages = self.irregular_messages.saturating_add(1);
                self.execute_irregular = true;
            }
            self.next_number = message.number.wrapping_add(1);
            let rejected = u32::from(message.length) + 4 >= MESSAGE_ELEMENT
                || message.unit >= UNIT_LIMIT
                || (message.unit != 0 && message.bytes > MESSAGE_BYTES_LIMIT);
            if rejected {
                self.execute_irregular = true;
                io.write32(MSGQ_TAIL, position)?;
                self.rejected_messages = self.rejected_messages.saturating_add(1);
                return Ok(());
            }
            if message.unit == 0 {
                return Err(NOT_SUPPORTED);
            }
            let taken = usize::from(message.bytes).max(4);
            if message.length == 0 && taken > 4 {
                // The original is done with the element after the header
                // and takes the body from the element that follows.
                return Err(NOT_SUPPORTED);
            }
            if taken > 4 {
                io.read32(MSGQ_HEAD)?;
            }
            // Byte by byte through opaque values: the kernel module cannot
            // call the compiler's copy routine.
            for (kept, byte) in self.message[..taken].iter_mut().zip(&element[..taken]) {
                *kept = core::hint::black_box(*byte);
            }
            let declared = usize::from(message.length) + 4;
            if declared > taken {
                io.write32(MSGQ_TAIL, position)?;
                return Err(NOT_SUPPORTED);
            }
            io.write32(MSGQ_TAIL, (position + 1) % ELEMENTS)?;
            if !pmu_events::is_reply(&self.message) {
                let now = io.event_time()?;
                self.statistics.record(now, &self.message);
                let key = (self.message[5], self.message[6]);
                if key == pmu_events::DETACHED {
                    self.detach_pending = false;
                }
                io.event(pmu_events::handler(key.0, key.1), &self.message)?;
                continue;
            }
            let Ok(pmu_reply::Message::Command { sequence, flags }) =
                pmu_reply::classify(&self.message[..declared])
            else {
                return Err(NOT_SUPPORTED);
            };
            let pending = match self.pending {
                Some(pending) if sequence == pending.sequence && !pending.done => pending,
                _ => {
                    // Phase 3 (`_nv052433rm` 0xa07689): retire without
                    // copying into the caller's buffer.
                    if let Some(slot) = self.take_cancelled(sequence) {
                        self.retire(io, slot)?;
                        continue;
                    }
                    return Err(NOT_SUPPORTED);
                }
            };
            // The message is consumed, so this reply can't come again: the
            // request is over and its slot is given back even when the copy
            // fails. The original also only reports a failed copy (0xa07e58)
            // and retires the sequence.
            self.pending = Some(Pending {
                done: true,
                reply_copy: ReplyCopy::None,
                ..pending
            });
            let copied = self.copy_reply(io, &pending, flags, reply);
            if let (Ok(reply_copy), Some(active)) = (copied, self.pending.as_mut()) {
                active.reply_copy = reply_copy;
            }
            let retired = self.retire(io, pending.slot);
            // The copy failed first, so its status is the one to report.
            copied.map(|_| ()).and(retired)?;
        }
    }

    /// The reply of `pending`, which the PMU wrote over the request in the
    /// command element.
    fn copy_reply<S: Io>(
        &mut self,
        io: &mut S,
        pending: &Pending,
        flags: u8,
        reply: &mut [u8],
    ) -> Result<ReplyCopy, NvStatus> {
        let Slot { queue, index, .. } = pending.slot;
        let source = queue.offset() + index * COMMAND_ELEMENT + REQUEST_OFFSET;
        // With flags bit 1 the original copies 0x10 bytes into a buffer
        // of its own: the caller's request keeps what was posted.
        let status = if flags & 2 != 0 {
            let mut short = [0u8; 0x10];
            io.surface_read(source, &mut short)?;
            if let Some(region) = self.registering_region {
                // Region ownership takes effect in firmware before the host
                // checks the command head and releases its heap slot. The
                // GV100 short reply is a private notification; only GP107
                // takes the region command status from its short payload.
                if self.is_gp107() {
                    reply[5] = short[5];
                }
                if firmware_status(reply[5]) == NvStatus::OK {
                    self.acknowledged_region = Some(region);
                }
            }
            return Ok(ReplyCopy::PrivateShort);
        } else {
            // A caller's buffer shorter than the pending request is a
            // refusal, never an index past its end.
            let target = reply.get_mut(..pending.bytes).ok_or(INVALID_STATE)?;
            io.surface_read(source, target)?;
            reply[5]
        };
        if let Some(region) = self.registering_region {
            if firmware_status(status) == NvStatus::OK {
                self.acknowledged_region = Some(region);
            }
        }
        Ok(ReplyCopy::CallerFull)
    }

    /// `_nv028653rm` for a reply, in time or late: the command memory, then
    /// the queue element (`_nv013390rm`, which reads the head).
    fn retire<S: Io>(&mut self, io: &mut S, slot: Slot) -> Result<(), NvStatus> {
        let released = match self.memory.as_mut() {
            Some(memory) => memory
                .release(u32::from(slot.heap_offset))
                .map_err(|_| INVALID_STATE),
            None => Ok(()),
        };
        self.elements[slot.queue as usize].in_use &= !Elements::bit(slot.index);
        let head = io.read32(self.command_head(slot.queue))?;
        self.elements[slot.queue as usize].advance(head);
        released
    }

    /// What a wait pass runs when the PMU interrupt was pending.
    fn pass<S: Io>(&mut self, io: &mut S, reply: &mut [u8]) -> Result<(), NvStatus> {
        match self.interrupt_entry {
            Some(gate) => {
                let pass = pmu_irq_service::service(io, self, &gate, reply)?;
                // HALT may latch while the message interrupt is acknowledged.
                if pass.after & !pass.pending & pmu_irq_service::BIT_HALT != 0 {
                    self.handle_halt(io)?;
                }
                Ok(())
            }
            None => self.receive(io, reply),
        }
    }

    /// Polling wait of _nv052635rm for a condition on the transport: one
    /// interrupt service pass per iteration, one more after expiry.
    pub fn wait<S: Io>(
        &mut self,
        io: &mut S,
        line: u32,
        scratch: &mut [u8],
        done: fn(&Self) -> bool,
    ) -> Result<NvStatus, NvStatus> {
        if done(self) {
            return Ok(NvStatus::OK);
        }
        let mut timeout = io.timeout_start()?;
        self.poll(io, line, scratch, &mut timeout, done)
    }

    /// The loop of _nv052635rm, for a timeout already started.
    fn poll<S: Io>(
        &mut self,
        io: &mut S,
        line: u32,
        scratch: &mut [u8],
        timeout: &mut S::Timeout,
        done: impl Fn(&Self) -> bool,
    ) -> Result<NvStatus, NvStatus> {
        loop {
            if io.interrupt_pass()? {
                self.pass(io, scratch)?;
            }
            if done(self) {
                return Ok(NvStatus::OK);
            }
            let status = io.timeout_check(timeout, line)?;
            if status == TIMEOUT {
                if io.interrupt_pass()? {
                    self.pass(io, scratch)?;
                }
                return Ok(if done(self) { NvStatus::OK } else { TIMEOUT });
            }
            if status != NvStatus::OK {
                return Err(NOT_SUPPORTED);
            }
        }
    }

    /// _nv052461rm: one synchronous request on the low-priority queue.  The
    /// reply overwrites `request`.
    pub fn execute<S: Io>(&mut self, io: &mut S, request: &mut [u8]) -> Result<NvStatus, NvStatus> {
        self.execute_on(io, Queue::Low, request)
    }

    /// _nv052461rm with its queue argument.
    pub fn execute_on<S: Io>(
        &mut self,
        io: &mut S,
        queue: Queue,
        request: &mut [u8],
    ) -> Result<NvStatus, NvStatus> {
        self.execute_with_scratch(io, queue, request, 0)
    }

    /// _nv052461rm with explicit DMEM `scratch_bytes` (`param_5`, required by
    /// `BOARDOBJ_GRP_CMD` `_nv012207rm`).
    pub fn execute_with_scratch<S: Io>(
        &mut self,
        io: &mut S,
        queue: Queue,
        request: &mut [u8],
        scratch_bytes: usize,
    ) -> Result<NvStatus, NvStatus> {
        self.execute_with_scratch_scoped(io, queue, request, scratch_bytes, None)
            .status
    }

    /// Like [`Self::execute_with_scratch`], returning the full [`ExecuteOutcome`]
    /// (`status`, `published`, `reply_copy`, `irregular`) and optionally scoping
    /// cancellation ownership to a [`FixedSurface`], so fail-closed callers can
    /// require a full caller-buffer reply copy and clean MSGQ framing (`SD-28`)
    /// and track publication before a timeout or transport error.
    pub fn execute_with_scratch_outcome<S: Io>(
        &mut self,
        io: &mut S,
        queue: Queue,
        request: &mut [u8],
        scratch_bytes: usize,
        fixed_surface: Option<FixedSurface>,
    ) -> ExecuteOutcome {
        self.execute_with_scratch_scoped(io, queue, request, scratch_bytes, fixed_surface)
    }

    /// Like [`Self::execute_with_scratch`], scoped to a shared fixed
    /// super-surface region.
    ///
    /// Returns `Ok(STATE_IN_USE)` without allocating or publishing if `surface`
    /// is still held by an unretired cancelled command. If the published
    /// command exits before its reply arrives, `cancel_published` associates
    /// `surface` with that cancelled sequence until its matching late reply
    /// retires in `take_cancelled` or `shut_down` runs.
    pub fn execute_with_scratch_for_fixed_surface<S: Io>(
        &mut self,
        io: &mut S,
        queue: Queue,
        request: &mut [u8],
        scratch_bytes: usize,
        surface: FixedSurface,
    ) -> Result<NvStatus, NvStatus> {
        self.execute_with_scratch_scoped(io, queue, request, scratch_bytes, Some(surface))
            .status
    }

    fn execute_with_scratch_scoped<S: Io>(
        &mut self,
        io: &mut S,
        queue: Queue,
        request: &mut [u8],
        scratch_bytes: usize,
        fixed_surface: Option<FixedSurface>,
    ) -> ExecuteOutcome {
        self.execute_with_scratch_gated(io, queue, request, scratch_bytes, fixed_surface, false)
    }

    fn execute_with_scratch_gated<S: Io>(
        &mut self,
        io: &mut S,
        queue: Queue,
        request: &mut [u8],
        scratch_bytes: usize,
        fixed_surface: Option<FixedSurface>,
        allow_fan_load: bool,
    ) -> ExecuteOutcome {
        self.execute_irregular = false;
        self.last_execute_published = false;
        let mut reply_copy = ReplyCopy::None;
        let status = if self.failed {
            Err(INVALID_STATE)
        } else if request.len() < 0x10 {
            Err(NvStatus::INVALID_ARGUMENT)
        } else if !allow_fan_load && is_fan_load_rpc(request) {
            // Refuse untracked raw `FAN_LOAD` on all public `execute*` routes
            // regardless of payload length, flags, `bLoad`, queue, scratch, or
            // fixed surface (stock divergence SD-29).
            Err(NOT_SUPPORTED)
        } else {
            self.execute_with_scratch_inner(
                io,
                queue,
                request,
                scratch_bytes,
                fixed_surface,
                &mut reply_copy,
            )
        };
        let irregular = core::mem::take(&mut self.execute_irregular);
        ExecuteOutcome {
            status,
            published: self.last_execute_published,
            reply_copy,
            irregular,
        }
    }

    fn execute_with_scratch_inner<S: Io>(
        &mut self,
        io: &mut S,
        queue: Queue,
        request: &mut [u8],
        scratch_bytes: usize,
        fixed_surface: Option<FixedSurface>,
        reply_copy: &mut ReplyCopy,
    ) -> Result<NvStatus, NvStatus> {
        if self.check_irq_after_retirement {
            if io.interrupt_pass()? {
                self.pass(io, &mut [])?;
            }
            self.check_irq_after_retirement = false;
        }
        if !self.ready {
            return Ok(NOT_READY);
        }
        if fixed_surface.is_some_and(|surface| self.is_fixed_surface_held(surface)) {
            return Ok(STATE_IN_USE);
        }
        if request.len() > REQUEST_BYTES_LIMIT {
            return Ok(TOO_LARGE);
        }
        request[0xc..0x10].fill(0);
        request[4] = STATUS_PRESET;
        match request[0] & 3 {
            0 => {}
            1 => return Ok(NO_CALLBACK),
            _ => return Err(NOT_SUPPORTED),
        }
        let Some(sequence) = self.next_sequence() else {
            return Ok(NO_MEMORY);
        };
        let mut timeout = io.timeout_start()?;
        let heap_bytes = (request.len().saturating_add(scratch_bytes) + 0x17) & !3;
        if heap_bytes >= COMMAND_ELEMENT as usize {
            return Ok(NO_MEMORY);
        }
        let mut allocation = self.allocate_command(heap_bytes)?;
        if allocation == Allocation::Pending {
            // Unanswered commands hold the memory. Only a message pass can
            // take their late replies, so refusing here without one would
            // refuse every later request too, even from a PMU that answers.
            let waited = self.poll(io, MEMORY_CHECK_LINE, request, &mut timeout, |transport| {
                transport
                    .memory
                    .as_ref()
                    .is_some_and(|memory| memory.largest_free_bytes() as usize >= heap_bytes)
            })?;
            if waited != NvStatus::OK {
                return Ok(TIMEOUT);
            }
            allocation = self.allocate_command(heap_bytes)?;
        }
        let Allocation::Allocated { offset: reserved } = allocation else {
            return Err(NOT_SUPPORTED);
        };
        // Until the queue-head store the PMU cannot see the command, and no
        // pending or cancelled record holds its memory: an exit before the
        // store gives the reservation back. `Io::write32` returning `Err`
        // means the store was not issued. After the store the PMU may own
        // the memory and only its reply releases it.
        let published = self.publish(
            io,
            queue,
            reserved,
            sequence,
            request,
            scratch_bytes,
            &mut timeout,
        );
        let slot = match published {
            Ok(Some(slot)) => {
                self.last_sequence = sequence;
                slot
            }
            unpublished => {
                // `reserved` is the start `allocate` just returned.
                if let Some(memory) = self.memory.as_mut() {
                    let _ = memory.release(reserved);
                }
                // No element came free within the request's timeout: the
                // original returns that 0x65 (0xa06c51) after giving back
                // the memory and the sequence.
                return unpublished.map(|_| TIMEOUT);
            }
        };
        self.last_execute_published = true;
        self.elements[queue as usize].in_use |= Elements::bit(slot.index);
        self.pending = Some(Pending {
            slot,
            sequence,
            bytes: request.len(),
            reply_short: None,
            reply_read: false,
            done: false,
            reply_copy: ReplyCopy::None,
            fixed_surface,
        });
        // The pending record ends with this call on every exit: a provider
        // failure inside the wait must not leave it for a later caller's
        // shorter buffer.
        let waited = self.poll(io, REPLY_CHECK_LINE, request, &mut timeout, |transport| {
            transport.pending.is_some_and(|pending| pending.done)
        });
        // `_nv028625rm` (0x5726f2): phase = 3, DMEM kept. `_nv052441rm`
        // (0xa07258) returns 0x65 without a transport-wide failed flag.
        // An `Err` exit with the reply still outstanding is cancelled the
        // same way: the PMU may still own the command, so its sequence and
        // memory stay reserved until the late reply retires them.
        if let Some(pending) = self.pending.take() {
            *reply_copy = pending.reply_copy;
            if !pending.done {
                self.cancel_published(pending);
            }
        }
        let status = waited?;
        if status != NvStatus::OK {
            return Ok(status);
        }
        Ok(match firmware_status(request[5]) {
            NvStatus(0x2a) => NOT_SUPPORTED,
            status => status,
        })
    }

    /// The post of `_nv052441rm` up to and including the queue-head store:
    /// what the published command occupies. `None` means the queue stayed
    /// full until the timeout; then and on `Err` the store was not issued.
    #[allow(clippy::too_many_arguments)]
    fn publish<S: Io>(
        &mut self,
        io: &mut S,
        queue: Queue,
        reserved: u32,
        sequence: u8,
        request: &mut [u8],
        scratch_bytes: usize,
        timeout: &mut S::Timeout,
    ) -> Result<Option<Slot>, NvStatus> {
        let heap_offset = u16::try_from(reserved).map_err(|_| INVALID_STATE)?;
        let head = self.command_head(queue);
        let index = io.read32(head)?;
        io.read32(head)?;
        io.read32(head)?;
        if index >= ELEMENTS {
            return Err(INVALID_STATE);
        }
        // Only this function moves the head, so `index` stays valid while
        // the passes below retire elements. The advance here is for a head
        // that was not 0 when the queue was set up: elements before it that
        // never held a command of ours are free.
        self.elements[queue as usize].advance(index);
        if self.elements[queue as usize].is_full(index) {
            let waited = self.poll(io, QUEUE_CHECK_LINE, request, timeout, |transport| {
                !transport.elements[queue as usize].is_full(index)
            })?;
            if waited != NvStatus::OK {
                return Ok(None);
            }
        }
        let (header, _) =
            command_header_with_scratch(index, heap_offset, sequence, request, scratch_bytes)
                .ok_or(INVALID_STATE)?;
        io.surface_write_command(queue.offset() + index * COMMAND_ELEMENT, &header, request)?;
        io.bus_flush()?;
        io.write32(head, (index + 1) % ELEMENTS)?;
        Ok(Some(Slot {
            queue,
            index,
            heap_offset,
        }))
    }

    fn allocate_command(&mut self, bytes: usize) -> Result<Allocation, NvStatus> {
        let memory = self.memory.as_mut().ok_or(NOT_SUPPORTED)?;
        Ok(memory.allocate(bytes as u16))
    }

    fn sequence_in_use(&self, sequence: u8) -> bool {
        self.pending
            .is_some_and(|pending| pending.sequence == sequence)
            || Self::cancelled_bit(sequence).is_some_and(|bit| self.cancelled_mask & bit != 0)
    }

    /// `_nv028648rm`: successor of the last allocated index, wrapping, skipping
    /// any slot that is not free (including phase 3).
    fn next_sequence(&self) -> Option<u8> {
        let mut sequence = self.last_sequence;
        for _ in 0..SEQUENCES {
            sequence = (sequence + 1) % SEQUENCES;
            if !self.sequence_in_use(sequence) {
                return Some(sequence);
            }
        }
        None
    }

    /// Clears any fixed-surface ownership held by `sequence` once its late reply retires.
    fn clear_fixed_surface_owner(&mut self, sequence: u8) {
        for slot in 0..FixedSurface::COUNT {
            let shift = slot * 8;
            if ((self.fixed_surface_owners >> shift) as u8) == sequence {
                self.fixed_surface_owners |= 0xff << shift;
            }
        }
    }

    /// What a cancelled sequence still occupies, which the caller retires;
    /// `None` when the sequence was not cancelled. The entry is free for the
    /// id's next use afterwards.
    fn take_cancelled(&mut self, sequence: u8) -> Option<Slot> {
        let bit = Self::cancelled_bit(sequence)?;
        if self.cancelled_mask & bit == 0 {
            return None;
        }
        let offset = self.cancelled_off.get(usize::from(sequence)).copied()?;
        let element = self.cancelled_element.get(usize::from(sequence)).copied()?;
        self.cancelled_mask &= !bit;
        self.clear_fixed_surface_owner(sequence);
        Some(Slot::from_element_byte(element, offset))
    }

    /// `_nv028625rm`: the sequence stays reserved and keeps its command
    /// memory and queue element. The mask bit and the two entries are stored
    /// together or not at all.
    fn cancel_published(&mut self, pending: Pending) {
        let (Some(bit), Some(offset), Some(element)) = (
            Self::cancelled_bit(pending.sequence),
            self.cancelled_off.get_mut(usize::from(pending.sequence)),
            self.cancelled_element
                .get_mut(usize::from(pending.sequence)),
        ) else {
            return;
        };
        *offset = pending.slot.heap_offset;
        *element = pending.slot.element_byte();
        self.cancelled_mask |= bit;
        if let Some(surface) = pending.fixed_surface {
            self.set_fixed_surface_owner(surface, pending.sequence);
        }
    }

    /// _nv043191rm -> _nv016743rm for a GPU without SEC2-managed bootstrap:
    /// ask the PMU to start a light-secure Falcon from its authenticated image.
    pub fn falcon_request<S: Io>(
        &mut self,
        io: &mut S,
        falcon: u32,
        flags: u32,
        region: (u32, u32),
    ) -> Result<NvStatus, NvStatus> {
        io.gpu_section(true)?;
        let status = self.falcon_request_body(io, falcon, flags, region);
        io.gpu_section(false)?;
        status
    }

    /// Record WPR ownership only after the PMU acknowledges the region command.
    pub fn register_region<S: Io>(
        &mut self,
        io: &mut S,
        region: (u32, u32),
    ) -> Result<NvStatus, NvStatus> {
        if let Some(acknowledged) = self.acknowledged_region {
            return if acknowledged == region {
                Ok(NvStatus::OK)
            } else {
                Err(INVALID_STATE)
            };
        }
        if !self.ready {
            return Err(NOT_READY);
        }
        let mut request = region_request(region.0, region.1);
        self.registering_region = Some(region);
        let status = self.execute(io, &mut request);
        self.registering_region = None;
        status
    }

    fn falcon_request_body<S: Io>(
        &mut self,
        io: &mut S,
        falcon: u32,
        flags: u32,
        region: (u32, u32),
    ) -> Result<NvStatus, NvStatus> {
        if falcon > 0x1e {
            return Ok(OUT_OF_RANGE);
        }
        if falcon == FALCON_FECS || falcon == FALCON_GPCCS {
            if flags > 7 {
                return Ok(OUT_OF_RANGE);
            }
        } else if flags != 0 {
            return Ok(OUT_OF_RANGE);
        } else if falcon == FALCON_PMU {
            return Ok(NOT_SUPPORTED);
        }
        if self.register_region(io, region)? != NvStatus::OK {
            return Ok(GENERIC);
        }
        let Some(skip_reset) = io.falcon_lookup(falcon)? else {
            return Ok(GENERIC);
        };
        let mut request = bootstrap_request(falcon, !skip_reset);
        Ok(if self.execute(io, &mut request)? == NvStatus::OK {
            NvStatus::OK
        } else {
            GENERIC
        })
    }

    fn is_fan_binding_valid<S: super::fan_cooler::PmuFanIo>(
        &self,
        transport_id: u64,
        device: super::fan_cooler::PmuFanIdentity,
        io: &S,
    ) -> bool {
        self.transport_id == transport_id
            && self.fan_cooling.bound == Some(device)
            && io.pmu_fan_identity(self) == Some(device)
    }

    fn execute_pmu_fan_load_private<S: Io>(&mut self, io: &mut S, load: bool) -> PmuFanLoadReply {
        let mut rpc = build_pmu_fan_load_rpc(load);
        let outcome = self.execute_with_scratch_gated(io, Queue::Low, &mut rpc, 0, None, true);
        classify_pmu_fan_load_reply(outcome, self.failed)
    }

    /// Commits a verified GV100 fan session identity on this transport
    /// immediately (stock divergence SD-29).
    ///
    /// Preserves state for same-identity peer handles and allows replacing an
    /// existing identity only in the shutdown interval (`shut_down()` before
    /// `receive_init()`) on a non-failed transport with a strictly greater
    /// generation.
    pub(super) fn bind_fan_session<S: super::fan_cooler::PmuFanIo>(
        &mut self,
        io: &S,
    ) -> Option<(u64, super::fan_cooler::PmuFanIdentity)> {
        let device = io.pmu_fan_identity(self)?;
        let bind_fresh = match self.fan_cooling.bound {
            Some(current) if current == device => false,
            None => true,
            Some(current) => {
                !self.failed
                    && !self.ready
                    && self.fan_cooling.rollover_allowed
                    && device.generation > current.generation
            }
        };
        if bind_fresh {
            self.fan_cooling.bind_fresh(device);
        } else if self.fan_cooling.bound != Some(device) {
            return None;
        }
        Some((self.transport_id, device))
    }

    pub(super) fn fan_cooling_snapshot<S: super::fan_cooler::PmuFanIo>(
        &self,
        transport_id: u64,
        device: super::fan_cooler::PmuFanIdentity,
        io: &S,
    ) -> Option<(
        super::fan_cooler::VbiosCoolingConfig,
        super::fan_cooler::PmuFanOwnership,
    )> {
        self.is_fan_binding_valid(transport_id, device, io)
            .then(|| (self.fan_cooling.vbios(), self.fan_cooling.ownership))
    }

    pub(super) fn set_bound_fan_vbios<S: super::fan_cooler::PmuFanIo>(
        &mut self,
        transport_id: u64,
        device: super::fan_cooler::PmuFanIdentity,
        io: &S,
        summary: super::fan_cooler::VbiosFanTableSummary,
    ) -> Result<(), u32> {
        if !self.is_fan_binding_valid(transport_id, device, io) {
            return Err(INVALID_STATE.0);
        }
        self.fan_cooling.set_vbios(summary);
        Ok(())
    }

    /// Atomically verifies binding, issues `RM_PMU_RPC_ID_FAN_LOAD(load)` over
    /// LPQ, and records the resulting ownership transition before returning
    /// (stock divergence SD-29).
    pub(super) fn execute_bound_fan_load<S: super::fan_cooler::PmuFanIo>(
        &mut self,
        transport_id: u64,
        device: super::fan_cooler::PmuFanIdentity,
        io: &mut S,
        load: bool,
    ) -> PmuFanLoadReply {
        if !self.is_fan_binding_valid(transport_id, device, io) {
            return PmuFanLoadReply::Rejected(INVALID_STATE.0);
        }
        let reply = self.execute_pmu_fan_load_private(io, load);
        self.fan_cooling.ownership = self.fan_cooling.ownership.transition(load, reply);
        reply
    }
}

#[cfg(test)]
#[path = "pmu_fbq_tests.rs"]
mod tests;

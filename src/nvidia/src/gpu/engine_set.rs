//! The engine set of one GPU and the dispatch of its stage callbacks.
//!
//! The original builds this at first open: `gpuPostConstruct` (`_nv031028rm`)
//! walks the engine order table four times with `_nv030646rm` to make the
//! init, load, unload and destroy lists (GPU+da0, +db0, +db8, +da8, one count
//! at GPU+dc0), then `gpuCreateChildObjects` (`_nv030241rm`) creates the
//! engine objects. The stage passes walk a list, look each descriptor up
//! (`_nv030522rm`) and call a slot of the engine's stage table (the
//! OBJENGSTATE table, +0x30..+0x98).
//!
//! Here the tables are data (`engine_set_tables`, generated from the
//! first-open spine dossier) and the bodies behind the slots are supplied by
//! a `Bodies` provider. Three things are kept apart and never read as
//! success:
//!
//! * a default slot: the original's own default body, which returns 0
//!   (`_nv026848rm` and its siblings; the oracle executes them);
//! * an absent engine (`EngineState::Absent`): the walk skips it, as the
//!   original skips a descriptor whose object is null. `Absence::Omitted`
//!   marks an engine this driver does not construct yet, which the original
//!   would have; `omitted()` counts them so that no caller can report an
//!   original-equivalent stage while any exists;
//! * a slot with a body the provider does not have: the provider returns an
//!   outer `Err`, the dispatcher records the callback in `unavailable` and
//!   the pass stops. The record names descriptor, slot, wrapper and body.
//!
//! Oracle: tools/check_gpu_engine_dispatch_binary.py runs the original
//! passes `_nv031220rm`, `_nv031215rm` and `_nv031217rm` over the engine
//! objects the original constructs for a GV100 and records every callback;
//! `tests` drives the Rust passes over this dispatcher and compares.
use super::bringup::ExecutedStatus;
pub use super::engine_set_tables::{CLASSES, ORDER};
use nv_rs_abi::NvStatus;

/// What `_nv030262rm` stores in the four lists in place of a removed engine.
pub const TOMBSTONE: u32 = 0xb33b_1500;
/// Capacity of a list. A GV100 has 81 entries.
pub const MAX_ENGINES: usize = 128;
/// GPU function +128 (`_nv030195rm` on GV100), which the default IsPresent
/// `_nv026838rm` calls with the engine's descriptor.
pub const GPU_SLOT_PRESENT: u16 = 0x128;

/// The fourteen slots of an engine's stage table, in table order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Slot {
    ConstructEngine,
    InitMissing,
    PreInitLocked,
    PreInitUnlocked,
    InitLocked,
    InitUnlocked,
    PreLoad,
    Load,
    PostLoad,
    PreUnload,
    Unload,
    PostUnload,
    StateDestroy,
    IsPresent,
}

impl Slot {
    pub const ALL: [Self; 14] = [
        Self::ConstructEngine,
        Self::InitMissing,
        Self::PreInitLocked,
        Self::PreInitUnlocked,
        Self::InitLocked,
        Self::InitUnlocked,
        Self::PreLoad,
        Self::Load,
        Self::PostLoad,
        Self::PreUnload,
        Self::Unload,
        Self::PostUnload,
        Self::StateDestroy,
        Self::IsPresent,
    ];
    pub const fn index(self) -> usize {
        self as usize
    }
    /// Offset of the slot in the OBJENGSTATE table.
    pub const fn table_offset(self) -> u32 {
        0x30 + 8 * self as u32
    }
    pub const fn name(self) -> &'static str {
        [
            "ConstructEngine",
            "InitMissing",
            "PreInitLocked",
            "PreInitUnlocked",
            "InitLocked",
            "InitUnlocked",
            "PreLoad",
            "Load",
            "PostLoad",
            "PreUnload",
            "Unload",
            "PostUnload",
            "StateDestroy",
            "IsPresent",
        ][self as usize]
    }
    /// Symbol number of the original's default body for the slot.
    pub const fn default_body(self) -> u32 {
        [
            26833, 26837, 26848, 26849, 26842, 26843, 26851, 26845, 26846, 26852, 26853, 26847,
            26841, 26838,
        ][self as usize]
    }
}

/// A non-default slot: the wrapper the stage table holds and the function it
/// jumps to, by symbol number. `hal_slot` is zero when the wrapper goes
/// through the class block, else the object offset of the HAL slot it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Binding {
    pub wrapper: u32,
    pub body: u32,
    pub hal_slot: u16,
}

/// One child field of the GPU object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Class {
    pub gpu_offset: u16,
    /// Pointer fields of this class in the GPU object.
    pub fields: u8,
    pub class_id: u32,
    pub name: &'static str,
    /// Created by the first `_nv030241rm` pass.
    pub early: bool,
    /// Instances in the GV100 children-present table (`_nv030452rm`).
    pub gv100_instances: u8,
    /// Indexed by `Slot::index`. `None` is the default body.
    pub stage: [Option<Binding>; 14],
}

/// One entry of the engine order table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Order {
    pub class_id: u32,
    /// 1 init, 2 load, 4 unload, 8 destroy.
    pub flags: u8,
}

/// The four engine lists, by the flag bit that selects their entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum List {
    Init,
    Load,
    Unload,
    Destroy,
}

impl List {
    pub const ALL: [Self; 4] = [Self::Init, Self::Load, Self::Unload, Self::Destroy];
    const fn flag(self) -> u8 {
        1 << self as u8
    }
    /// `_nv030646rm` walks the order table backwards for these two.
    const fn reversed(self) -> bool {
        matches!(self, Self::Unload | Self::Destroy)
    }
}

/// Why a descriptor of the lists has no engine object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Absence {
    /// The original's creation left no object: its constructor declined or
    /// failed and `gpuCreateObject` deleted it.
    NotConstructed,
    /// This driver does not construct the engine yet. The original would
    /// have an object here.
    Omitted,
    /// Destroyed by the missing-engine sweep of the PreInit pass.
    Missing,
    /// Destroyed after its PreInit returned NOT_SUPPORTED.
    PreInitNotSupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineState {
    Constructed,
    Absent(Absence),
}

/// What the caller's construction made of one descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Construction {
    Constructed,
    NotConstructed,
    Omitted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildError {
    /// More entries than `MAX_ENGINES`.
    Capacity,
    /// The four lists differ in length; the original keeps one count.
    UnequalLists,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Record {
    descriptor: u32,
    state: EngineState,
}

/// The engine lists and the state of every engine of one GPU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineSet {
    lists: [[u32; MAX_ENGINES]; 4],
    count: usize,
    /// One record per entry of the init list as built.
    records: [Record; MAX_ENGINES],
}

fn class_in(classes: &[Class], descriptor: u32) -> Option<&Class> {
    classes
        .iter()
        .find(|class| class.class_id == descriptor >> 8)
}

pub fn class_of(descriptor: u32) -> Option<&'static Class> {
    class_in(&CLASSES, descriptor)
}

impl EngineSet {
    /// The lists `_nv031028rm` builds from `order` when class `c` has
    /// `instances(c)` instances, with `construction` giving the state of each
    /// descriptor of the init list.
    pub fn build(
        order: &[Order],
        instances: impl Fn(u32) -> u8,
        mut construction: impl FnMut(u32) -> Construction,
    ) -> Result<Self, BuildError> {
        let mut set = Self {
            lists: [[TOMBSTONE; MAX_ENGINES]; 4],
            count: 0,
            records: [Record {
                descriptor: TOMBSTONE,
                state: EngineState::Absent(Absence::NotConstructed),
            }; MAX_ENGINES],
        };
        for list in List::ALL {
            let mut count = 0usize;
            let mut push = |descriptor: u32| -> Result<(), BuildError> {
                *set.lists[list as usize]
                    .get_mut(count)
                    .ok_or(BuildError::Capacity)? = descriptor;
                count += 1;
                Ok(())
            };
            let selected = |entry: &&Order| entry.flags & list.flag() != 0;
            if list.reversed() {
                for entry in order.iter().rev().filter(selected) {
                    for instance in (0..instances(entry.class_id)).rev() {
                        push(entry.class_id << 8 | u32::from(instance))?;
                    }
                }
            } else {
                for entry in order.iter().filter(selected) {
                    for instance in 0..instances(entry.class_id) {
                        push(entry.class_id << 8 | u32::from(instance))?;
                    }
                }
            }
            if list == List::Init {
                set.count = count;
            } else if count != set.count {
                return Err(BuildError::UnequalLists);
            }
        }
        for index in 0..set.count {
            let descriptor = set.lists[List::Init as usize][index];
            set.records[index] = Record {
                descriptor,
                state: match construction(descriptor) {
                    Construction::Constructed => EngineState::Constructed,
                    Construction::NotConstructed => EngineState::Absent(Absence::NotConstructed),
                    Construction::Omitted => EngineState::Absent(Absence::Omitted),
                },
            };
        }
        Ok(set)
    }

    /// The GV100 lists: the order table with the GV100 children-present counts.
    pub fn gv100(construction: impl FnMut(u32) -> Construction) -> Result<Self, BuildError> {
        Self::build(
            &ORDER,
            |class_id| {
                CLASSES
                    .iter()
                    .find(|class| class.class_id == class_id)
                    .map_or(0, |class| class.gv100_instances)
            },
            construction,
        )
    }

    /// GPU+dc0.
    pub fn count(&self) -> u32 {
        self.count as u32
    }
    pub fn list(&self, list: List) -> &[u32] {
        &self.lists[list as usize][..self.count]
    }
    pub fn descriptor(&self, list: List, index: u32) -> Option<u32> {
        self.list(list).get(index as usize).copied()
    }
    fn record(&self, descriptor: u32) -> Option<&Record> {
        self.records[..self.count]
            .iter()
            .find(|record| record.descriptor == descriptor)
    }
    /// `None` for a descriptor that is in no list.
    pub fn state(&self, descriptor: u32) -> Option<EngineState> {
        self.record(descriptor).map(|record| record.state)
    }
    /// `_nv030522rm` on a single GPU: whether the descriptor has an object.
    /// The FIFO classes' parent-GPU lookup of a multi-GPU device is not
    /// reproduced.
    pub fn constructed(&self, descriptor: u32) -> bool {
        self.state(descriptor) == Some(EngineState::Constructed)
    }
    /// Engines this driver left out. Non-zero means no stage over this set is
    /// the original's stage.
    pub fn omitted(&self) -> usize {
        self.records[..self.count]
            .iter()
            .filter(|record| record.state == EngineState::Absent(Absence::Omitted))
            .count()
    }
    /// `_nv030269rm`: the object is gone. Returns false for a descriptor
    /// without an object.
    pub fn destroy(&mut self, descriptor: u32, why: Absence) -> bool {
        let count = self.count;
        match self.records[..count]
            .iter_mut()
            .find(|record| record.descriptor == descriptor)
        {
            Some(record) if record.state == EngineState::Constructed => {
                record.state = EngineState::Absent(why);
                true
            }
            _ => false,
        }
    }
    /// The list part of `_nv030262rm`: the descriptor becomes `TOMBSTONE` in
    /// all four lists. Its class-database part (`_nv030260rm`, behind the
    /// GPU+e00 and GPU+130 tests) belongs to the class database owner.
    pub fn delete(&mut self, descriptor: u32) {
        let count = self.count;
        for list in &mut self.lists {
            for entry in &mut list[..count] {
                if *entry == descriptor {
                    *entry = TOMBSTONE;
                }
            }
        }
    }
}

/// One stage callback of one engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Callback {
    pub descriptor: u32,
    pub slot: Slot,
    pub binding: Binding,
}

/// The bodies behind the non-default slots. An outer `Err` means the body
/// does not exist here; it is never a status of the original.
pub trait Bodies {
    /// Any slot but IsPresent. `flags` is the stage's flags argument (Load,
    /// PreLoad and PostLoad; zero elsewhere).
    fn call(&mut self, callback: &Callback, flags: u32) -> Result<ExecutedStatus, NvStatus>;
    /// A non-default IsPresent slot.
    fn is_present(&mut self, callback: &Callback) -> Result<bool, NvStatus>;
    /// GPU+128(GPU, descriptor), which the default IsPresent returns.
    fn gpu_slot_128(&mut self, descriptor: u32) -> Result<bool, NvStatus>;
}

/// The GPUs lock as `_nv026850rm` and `_nv026844rm` use it.
pub trait Locks {
    /// `_nv054113rm`.
    fn owned(&mut self) -> Result<bool, NvStatus>;
    /// `_nv054117rm(0, 0)`.
    fn release(&mut self) -> Result<(), NvStatus>;
    /// `_nv054115rm(0, 0x400000)`.
    fn acquire(&mut self) -> Result<ExecutedStatus, NvStatus>;
    /// `_nv047869rm(0xeeb0ae0, line << 16)` and `_nv046745rm(line)`.
    fn not_owned(&mut self, line: u32) -> Result<(), NvStatus>;
}

/// Invalid metadata for an explicit prospective class table. These are
/// pre-dispatch errors, not statuses returned by the original GPU callbacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClassTableError {
    InvalidClass(u32),
    DuplicateClass(u32),
    UnknownDescriptor(u32),
    DuplicateDescriptor(List, u32),
    DifferentMembership(List),
}

pub struct Dispatcher<'a, B: Bodies> {
    pub set: &'a mut EngineSet,
    pub bodies: &'a mut B,
    classes: &'a [Class],
    /// The first callback whose body the provider did not have.
    pub unavailable: Option<Callback>,
}

impl<'a, B: Bodies> Dispatcher<'a, B> {
    pub fn new(set: &'a mut EngineSet, bodies: &'a mut B) -> Self {
        Self {
            set,
            bodies,
            classes: &CLASSES,
            unavailable: None,
        }
    }

    /// Dispatch against an explicitly supplied, reviewed class table instead
    /// of the baseline GV100 table. Validate a fresh engine plan before any
    /// stage callback. This is metadata validation only: the caller must
    /// establish real class layouts, bindings, and compatible Bodies.
    /// It must not substitute baseline default slots for unknown behavior.
    pub fn with_classes(
        set: &'a mut EngineSet,
        bodies: &'a mut B,
        classes: &'a [Class],
    ) -> Result<Self, ClassTableError> {
        for (i, class) in classes.iter().enumerate() {
            if class.class_id == 0 || class.class_id > 0xff_ffff || class.class_id == TOMBSTONE >> 8
            {
                return Err(ClassTableError::InvalidClass(class.class_id));
            }
            if classes[..i].iter().any(|c| c.class_id == class.class_id) {
                return Err(ClassTableError::DuplicateClass(class.class_id));
            }
        }
        let baseline = set.list(List::Init);
        for list in List::ALL {
            let descriptors = set.list(list);
            for (i, &descriptor) in descriptors.iter().enumerate() {
                if descriptor == TOMBSTONE || class_in(classes, descriptor).is_none() {
                    return Err(ClassTableError::UnknownDescriptor(descriptor));
                }
                if descriptors[..i].contains(&descriptor) {
                    return Err(ClassTableError::DuplicateDescriptor(list, descriptor));
                }
                if !baseline.contains(&descriptor) {
                    return Err(ClassTableError::DifferentMembership(list));
                }
            }
        }
        Ok(Self {
            set,
            bodies,
            classes,
            unavailable: None,
        })
    }

    /// The slot of a constructed engine: `Ok(None)` is the default body. A
    /// descriptor without an object or without a class is the caller's
    /// error, not a status of the original.
    pub fn binding(&self, descriptor: u32, slot: Slot) -> Result<Option<Binding>, NvStatus> {
        if !self.set.constructed(descriptor) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let class = class_in(self.classes, descriptor).ok_or(NvStatus::INVALID_CLASS)?;
        Ok(class.stage[slot.index()])
    }

    fn missing<T>(&mut self, callback: Callback, status: NvStatus) -> Result<T, NvStatus> {
        self.unavailable.get_or_insert(callback);
        Err(status)
    }

    /// Calls one slot. The default body of every stage slot returns 0.
    pub fn stage(
        &mut self,
        descriptor: u32,
        slot: Slot,
        flags: u32,
    ) -> Result<ExecutedStatus, NvStatus> {
        let Some(binding) = self.binding(descriptor, slot)? else {
            return Ok(ExecutedStatus::completed(NvStatus::OK));
        };
        let callback = Callback {
            descriptor,
            slot,
            binding,
        };
        match self.bodies.call(&callback, flags) {
            Ok(executed) => Ok(executed),
            Err(status) => self.missing(callback, status),
        }
    }

    /// The IsPresent slot (stage table +98).
    pub fn is_present(&mut self, descriptor: u32) -> Result<bool, NvStatus> {
        let (callback, answer) = match self.binding(descriptor, Slot::IsPresent)? {
            Some(binding) => {
                let callback = Callback {
                    descriptor,
                    slot: Slot::IsPresent,
                    binding,
                };
                (callback, self.bodies.is_present(&callback))
            }
            None => (
                Callback {
                    descriptor,
                    slot: Slot::IsPresent,
                    binding: Binding {
                        wrapper: Slot::IsPresent.default_body(),
                        body: Slot::IsPresent.default_body(),
                        hal_slot: GPU_SLOT_PRESENT,
                    },
                },
                self.bodies.gpu_slot_128(descriptor),
            ),
        };
        match answer {
            Ok(present) => Ok(present),
            Err(status) => self.missing(callback, status),
        }
    }

    /// Whether the slot is not the default, which is what the original
    /// compares before it drops the GPUs lock for an Unlocked slot.
    pub fn has(&self, descriptor: u32, slot: Slot) -> Result<bool, NvStatus> {
        Ok(self.binding(descriptor, slot)?.is_some())
    }

    /// The shape shared by `_nv026850rm` and `_nv026844rm`: the Unlocked slot
    /// without the GPUs lock when it is not the default, then the Locked
    /// slot. A non-zero Unlocked status, or else a failed re-acquisition, is
    /// returned without the Locked call.
    fn unlocked_then_locked<L: Locks>(
        &mut self,
        locks: &mut L,
        descriptor: u32,
        (unlocked, locked, line): (Slot, Slot, u32),
    ) -> Result<ExecutedStatus, NvStatus> {
        if !locks.owned()? {
            locks.not_owned(line)?;
            return Ok(ExecutedStatus::completed(NvStatus::INVALID_LOCK_STATE));
        }
        if self.has(descriptor, unlocked)? {
            locks.release()?;
            let executed = self.stage(descriptor, unlocked, 0);
            let acquired = locks.acquire()?;
            let executed = executed?;
            if executed.status() != NvStatus::OK {
                return Ok(executed);
            }
            if acquired.status() != NvStatus::OK {
                return Ok(acquired);
            }
        }
        self.stage(descriptor, locked, 0)
    }

    /// `_nv026850rm(GPU, engine)`.
    pub fn pre_init<L: Locks>(
        &mut self,
        locks: &mut L,
        descriptor: u32,
    ) -> Result<ExecutedStatus, NvStatus> {
        self.unlocked_then_locked(
            locks,
            descriptor,
            (Slot::PreInitUnlocked, Slot::PreInitLocked, 0xc6),
        )
    }

    /// `_nv026844rm(GPU, engine)`.
    pub fn init<L: Locks>(
        &mut self,
        locks: &mut L,
        descriptor: u32,
    ) -> Result<ExecutedStatus, NvStatus> {
        self.unlocked_then_locked(
            locks,
            descriptor,
            (Slot::InitUnlocked, Slot::InitLocked, 0xf6),
        )
    }
}

#[cfg(test)]
#[path = "engine_set_tests.rs"]
pub(in crate::gpu) mod tests;

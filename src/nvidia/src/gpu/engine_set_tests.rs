extern crate std;
use super::*;
use crate::gpu::{base_load, base_post_load, base_pre_init, bringup};
use std::{
    cell::Cell,
    collections::BTreeMap,
    format,
    rc::Rc,
    string::{String, ToString},
    vec::Vec,
};

pub(in crate::gpu) fn hex(text: &str) -> u32 {
    u32::from_str_radix(text, 16).unwrap_or_else(|_| panic!("hex {text}"))
}

pub(in crate::gpu) fn slot_named(name: &str) -> Slot {
    *Slot::ALL
        .iter()
        .find(|slot| slot.name() == name)
        .unwrap_or_else(|| panic!("slot {name}"))
}

/// One case of target/gpu-stage/original-engine-dispatch.txt.
#[derive(Default)]
struct Case {
    name: String,
    defaults: Vec<(Slot, u32, u32)>,
    lists: BTreeMap<String, Vec<u32>>,
    finals: BTreeMap<String, Vec<u32>>,
    absent: Vec<u32>,
    missing: Vec<u32>,
    gpu_slot_128: u32,
    default_present: BTreeMap<u32, bool>,
    /// class id -> (instances, non-default slots).
    classes: BTreeMap<u32, (u32, Vec<(Slot, Binding)>)>,
    answers: BTreeMap<(u32, usize), u32>,
    unlocked_dispatch: Vec<(u32, u32, u32, String)>,
    events: Vec<String>,
}

fn cases() -> Vec<Case> {
    let path =
        std::env::var_os("NV_RS_ENGINE_DISPATCH_ORACLE").expect("generate the dispatch oracle");
    let text = std::fs::read_to_string(path).unwrap();
    let mut cases = Vec::new();
    let mut case = Case::default();
    for line in text.lines() {
        let mut parts = line.split(' ');
        let kind = parts.next().unwrap();
        let rest: Vec<&str> = parts.collect();
        let numbers = |items: &[&str]| -> Vec<u32> {
            items
                .iter()
                .filter(|item| **item != "-")
                .map(|item| hex(item))
                .collect()
        };
        match kind {
            "case" => case.name = rest[0].to_string(),
            "defaults" => {
                for item in &rest {
                    let (name, value) = item.split_once('=').unwrap();
                    let (symbol, result) = value.split_once(':').unwrap();
                    case.defaults
                        .push((slot_named(name), symbol.parse().unwrap(), hex(result)));
                }
            }
            "list" => {
                case.lists.insert(rest[0].to_string(), numbers(&rest[1..]));
            }
            "final" => {
                case.finals.insert(rest[0].to_string(), numbers(&rest[1..]));
            }
            "absent" => case.absent = numbers(&rest),
            "missing" => case.missing = numbers(&rest),
            "default-present" => {
                case.gpu_slot_128 = rest[0].parse().unwrap();
                for item in &rest[1..] {
                    let (descriptor, answer) = item.split_once('=').unwrap();
                    case.default_present
                        .insert(hex(descriptor), hex(answer) != 0);
                }
            }
            "class" => {
                let mut slots = Vec::new();
                for item in rest[2..].iter().filter(|item| **item != "-") {
                    let (name, value) = item.split_once('=').unwrap();
                    let fields: Vec<&str> = value.split(':').collect();
                    slots.push((
                        slot_named(name),
                        Binding {
                            wrapper: fields[0].parse().unwrap(),
                            body: fields[1].parse().unwrap(),
                            hal_slot: match fields[2].strip_prefix('h') {
                                Some(slot) => hex(slot) as u16,
                                None => 0,
                            },
                        },
                    ));
                }
                case.classes
                    .insert(hex(rest[0]), (rest[1].parse().unwrap(), slots));
            }
            "answer" => {
                case.answers
                    .insert((hex(rest[0]), slot_named(rest[1]).index()), hex(rest[2]));
            }
            "unlocked-dispatch" => case.unlocked_dispatch.push((
                rest[0].parse().unwrap(),
                hex(rest[1]),
                rest[2].parse().unwrap(),
                rest[3..].join(" "),
            )),
            "pass" | "observe" | "delete" | "destroy" | "callback" | "status" => {
                case.events.push(line.to_string());
            }
            "diagnostics" => {}
            "end" => cases.push(core::mem::take(&mut case)),
            other => panic!("oracle line kind {other}"),
        }
    }
    assert!(!cases.is_empty());
    cases
}

fn set_of(case: &Case) -> EngineSet {
    EngineSet::gv100(|descriptor| {
        if case.absent.contains(&descriptor) {
            Construction::NotConstructed
        } else {
            Construction::Constructed
        }
    })
    .unwrap()
}

#[test]
#[ignore = "requires the engine dispatch oracle"]
fn tables_equal_the_constructed_objects() {
    let cases = cases();
    let case = &cases[0];
    // The default bodies and what they return.
    for &(slot, symbol, result) in &case.defaults {
        assert_eq!(slot.default_body(), symbol, "{}", slot.name());
        match slot {
            Slot::IsPresent | Slot::InitMissing => {}
            _ => assert_eq!(result, 0, "{}", slot.name()),
        }
    }
    assert_eq!(case.gpu_slot_128, 30195);
    assert_eq!(case.classes.len(), 60);
    let mut slots = 0;
    for (&class_id, (instances, bindings)) in &case.classes {
        let class = CLASSES
            .iter()
            .find(|class| class.class_id == class_id)
            .unwrap_or_else(|| panic!("class {class_id:x}"));
        assert_eq!(
            u32::from(class.gv100_instances),
            *instances,
            "{}",
            class.name
        );
        for slot in Slot::ALL {
            let expected = bindings
                .iter()
                .find(|(found, _)| *found == slot)
                .map(|(_, binding)| *binding);
            assert_eq!(
                class.stage[slot.index()],
                expected,
                "{} {}",
                class.name,
                slot.name()
            );
            slots += usize::from(expected.is_some());
        }
    }
    assert_eq!(slots, 300);
    // The same tables in every case.
    for other in &cases[1..] {
        assert_eq!(other.classes, case.classes, "{}", other.name);
    }
}

#[test]
#[ignore = "requires the engine dispatch oracle"]
fn lists_equal_the_constructed_gpu() {
    for case in cases() {
        let set = set_of(&case);
        assert_eq!(set.count(), 81);
        for (name, list) in [
            ("init", List::Init),
            ("load", List::Load),
            ("unload", List::Unload),
            ("destroy", List::Destroy),
        ] {
            assert_eq!(
                set.list(list),
                &case.lists[name][..],
                "{} {name}",
                case.name
            );
        }
        // Every descriptor of the lists has a class in the child table, and the
        // absent ones are KernelNvlink, OBJDISP and OBJHDA.
        for &descriptor in set.list(List::Init) {
            assert!(class_of(descriptor).is_some(), "{descriptor:x}");
        }
        assert_eq!(case.absent, [0xce68_1800, 0xd175_5e00, 0xd3bf_b400]);
        assert!(case.missing.is_empty());
        assert_eq!(set.omitted(), 0);
    }
}

/// What the pass fixture needs from a body provider besides `Bodies`: the
/// event journal the passes write their own events to.
pub(in crate::gpu) trait Journal {
    fn journal(&mut self) -> &mut Vec<String>;
}

impl Journal for Recorder {
    fn journal(&mut self) -> &mut Vec<String> {
        &mut self.events
    }
}

/// Bodies that record the callback and answer as the oracle's recorder did.
pub(in crate::gpu) struct Recorder {
    answers: BTreeMap<(u32, usize), u32>,
    observed: BTreeMap<u32, bool>,
    default_present: BTreeMap<u32, bool>,
    locked: Rc<Cell<bool>>,
    events: Vec<String>,
}

impl Bodies for Recorder {
    fn call(&mut self, callback: &Callback, _flags: u32) -> Result<ExecutedStatus, NvStatus> {
        let status = self
            .answers
            .get(&(callback.descriptor, callback.slot.index()))
            .copied()
            .unwrap_or(0);
        self.events.push(format!(
            "callback {:x} {} {} {} {} {:x}",
            callback.descriptor,
            callback.slot.name(),
            callback.binding.wrapper,
            callback.binding.body,
            u8::from(self.locked.get()),
            status
        ));
        Ok(ExecutedStatus::completed(NvStatus(status)))
    }
    fn is_present(&mut self, callback: &Callback) -> Result<bool, NvStatus> {
        let answer = self.observed[&callback.descriptor];
        self.events.push(format!(
            "observe {:x} IsPresent {} {:x}",
            callback.descriptor,
            callback.binding.wrapper,
            u8::from(answer)
        ));
        Ok(answer)
    }
    fn gpu_slot_128(&mut self, descriptor: u32) -> Result<bool, NvStatus> {
        Ok(self.default_present[&descriptor])
    }
}

pub(in crate::gpu) struct Lock {
    pub(in crate::gpu) locked: Rc<Cell<bool>>,
    pub(in crate::gpu) asserted: Vec<u32>,
}

impl Locks for Lock {
    fn owned(&mut self) -> Result<bool, NvStatus> {
        Ok(self.locked.get())
    }
    fn release(&mut self) -> Result<(), NvStatus> {
        self.locked.set(false);
        Ok(())
    }
    fn acquire(&mut self) -> Result<ExecutedStatus, NvStatus> {
        self.locked.set(true);
        Ok(ExecutedStatus::completed(NvStatus::OK))
    }
    fn not_owned(&mut self, line: u32) -> Result<(), NvStatus> {
        self.asserted.push(line);
        Ok(())
    }
}

/// The non-engine services of the passes, answered as a lone physical GPU
/// with no registry key answers them; the engine services go to the
/// dispatcher.
pub(in crate::gpu) struct World<B = Recorder> {
    pub(in crate::gpu) set: EngineSet,
    pub(in crate::gpu) recorder: B,
    pub(in crate::gpu) lock: Lock,
    pub(in crate::gpu) unavailable: Option<Callback>,
    sweeping: bool,
    post: base_post_load::State,
}

type Service<T> = Result<T, NvStatus>;
type Executed<T> = Result<Result<T, NvStatus>, NvStatus>;
const DONE: Service<ExecutedStatus> = Ok(ExecutedStatus::completed(NvStatus::OK));

impl World<Recorder> {
    fn new(case: &Case) -> Self {
        let locked = Rc::new(Cell::new(false));
        let observed = case
            .events
            .iter()
            .filter(|event| event.starts_with("observe "))
            .map(|event| {
                let fields: Vec<&str> = event.split(' ').collect();
                (hex(fields[1]), hex(fields[4]) != 0)
            })
            .collect();
        Self::over(
            set_of(case),
            Recorder {
                answers: case.answers.clone(),
                observed,
                default_present: case.default_present.clone(),
                locked: locked.clone(),
                events: Vec::new(),
            },
            locked,
        )
    }
}

impl<B: Bodies + Journal> World<B> {
    /// The pass fixture over any body provider. `locked` is the GPUs lock
    /// state the provider may share.
    pub(in crate::gpu) fn over(set: EngineSet, bodies: B, locked: Rc<Cell<bool>>) -> Self {
        Self {
            set,
            recorder: bodies,
            lock: Lock {
                locked,
                asserted: Vec::new(),
            },
            unavailable: None,
            sweeping: true,
            post: base_post_load::State {
                gpu_e00: 0,
                gpu_c9c: 0,
                gpu_ca4: 0xb300,
                gpu_23b0: false,
                client_423c: 1,
                subdevice_4244: 3,
                gpu_543e: false,
                gpu_97e: false,
                gpu_6901: false,
                gpu_4360: None,
                failure_6990: 0,
                failure_6994: 0,
            },
        }
    }
    fn with<T>(
        &mut self,
        run: impl FnOnce(&mut Dispatcher<'_, B>, &mut Lock) -> Service<T>,
    ) -> Service<T> {
        let mut dispatcher = Dispatcher::new(&mut self.set, &mut self.recorder);
        let result = run(&mut dispatcher, &mut self.lock);
        if self.unavailable.is_none() {
            self.unavailable = dispatcher.unavailable;
        }
        result
    }
    fn stage(&mut self, descriptor: u64, slot: Slot, flags: u32) -> Service<ExecutedStatus> {
        self.with(|dispatcher, _| dispatcher.stage(descriptor as u32, slot, flags))
    }
    fn object(&self, descriptor: u32) -> Option<u64> {
        self.set
            .constructed(descriptor)
            .then_some(u64::from(descriptor))
    }
    fn relock(&mut self) -> Service<ExecutedStatus> {
        self.lock.locked.set(true);
        DONE
    }
}

impl<B: Bodies + Journal> base_pre_init::Services for World<B> {
    fn create_prereq_tracker(&mut self) -> Service<ExecutedStatus> {
        DONE
    }
    fn init_branding(&mut self) -> Service<ExecutedStatus> {
        DONE
    }
    fn rtd3_gc6_data(&mut self) -> Service<()> {
        Ok(())
    }
    fn nv030279(&mut self) -> Service<()> {
        Ok(())
    }
    fn determine_self_hosted(&mut self) -> Service<()> {
        Ok(())
    }
    fn gpu_lock_owned(&mut self) -> Service<bool> {
        Ok(self.lock.locked.get())
    }
    fn firmware_handles_1fa0(&mut self) -> Service<Option<[u32; 3]>> {
        Ok(None)
    }
    fn allocate_client_and_device(&mut self) -> Executed<[u32; 3]> {
        Ok(Ok([1, 2, 3]))
    }
    fn client_under_lock(&mut self, _client: u32) -> Executed<u64> {
        Ok(Ok(0x10))
    }
    fn subdevice_by_handle(&mut self, _client_object: u64, _subdevice: u32) -> Executed<u64> {
        Ok(Ok(0x20))
    }
    fn free_internal_objects(&mut self) -> Service<()> {
        Ok(())
    }
    fn guest_client_1fa8(&mut self) -> Service<Option<u32>> {
        Ok(None)
    }
    fn nv054215(&mut self, _client: u32, _object: u32) -> Service<()> {
        Ok(())
    }
    fn system_7e(&mut self) -> Service<bool> {
        Ok(false)
    }
    fn allocate_lock_sink(&mut self) -> Executed<u32> {
        Ok(Ok(0))
    }
    fn allocate_chip_info(&mut self) -> Service<bool> {
        Ok(true)
    }
    fn chip_info_control(
        &mut self,
        _client: u32,
        _subdevice: u32,
    ) -> Executed<base_pre_init::ChipInfo> {
        Ok(Ok(base_pre_init::ChipInfo {
            byte_0: 0,
            word_c: 0,
            word_10: 0,
            word_14: 0,
        }))
    }
    fn free_chip_info(&mut self) -> Service<()> {
        Ok(())
    }
    fn construct_user_register_access_map(&mut self) -> Service<ExecutedStatus> {
        DONE
    }
    fn build_generic_falcon_list(&mut self) -> Service<ExecutedStatus> {
        DONE
    }
    fn build_video_engine_list(&mut self) -> Service<ExecutedStatus> {
        DONE
    }
    fn validate_mig(&mut self) -> Service<bool> {
        Ok(false)
    }
    fn nv042366(&mut self) -> Service<ExecutedStatus> {
        DONE
    }
    fn descriptor_count(&mut self) -> Service<u32> {
        Ok(self.set.count())
    }
    fn descriptor(&mut self, index: u32) -> Service<u32> {
        self.set
            .descriptor(List::Init, index)
            .ok_or(NvStatus::INVALID_ARGUMENT)
    }
    fn engine(&mut self, descriptor: u32) -> Service<Option<base_pre_init::Engine>> {
        Ok(self.object(descriptor).map(base_pre_init::Engine))
    }
    fn engine_byte_48(&mut self, _engine: base_pre_init::Engine) -> Service<bool> {
        Ok(false)
    }
    fn engine_is_present(&mut self, engine: base_pre_init::Engine) -> Service<bool> {
        self.with(|dispatcher, _| dispatcher.is_present(engine.0 as u32))
    }
    fn destroy_missing_engine(&mut self, engine: base_pre_init::Engine) -> Service<()> {
        let why = if self.sweeping {
            Absence::Missing
        } else {
            Absence::PreInitNotSupported
        };
        assert!(self.set.destroy(engine.0 as u32, why));
        self.recorder
            .journal()
            .push(format!("destroy {:x}", engine.0));
        Ok(())
    }
    fn delete_engine_class(&mut self, descriptor: u32) -> Service<ExecutedStatus> {
        self.set.delete(descriptor);
        self.recorder
            .journal()
            .push(format!("delete {descriptor:x}"));
        DONE
    }
    // The class database is not part of the engine set.
    fn class_count(&mut self) -> Service<u32> {
        Ok(0)
    }
    fn class_at(&mut self, _index: u32) -> Service<u32> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn class_retained(&mut self, _class: u32) -> Service<bool> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv030260(&mut self, _class: u32) -> Service<ExecutedStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv031235(&mut self) -> Service<ExecutedStatus> {
        DONE
    }
    fn log_transition_pre(&mut self, _engine: base_pre_init::Engine) -> Service<()> {
        self.sweeping = false;
        Ok(())
    }
    fn log_transition_post(&mut self, _engine: base_pre_init::Engine) -> Service<()> {
        Ok(())
    }
    fn engine_pre_init(&mut self, engine: base_pre_init::Engine) -> Service<ExecutedStatus> {
        self.with(|dispatcher, lock| dispatcher.pre_init(lock, engine.0 as u32))
    }
    fn class_list_count(&mut self, _descriptor: u32) -> Executed<u32> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn class_list_fill(&mut self, _descriptor: u32, _count: u32) -> Executed<u32> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn class_list_item(&mut self, _index: u32) -> Service<u32> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn class_list_free(&mut self) -> Service<()> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn delete_class(&mut self, _class: u32) -> Service<()> {
        Ok(())
    }
    fn nv030928(&mut self) -> Service<bool> {
        Ok(true)
    }
    fn init_optimus(&mut self) -> Service<()> {
        Ok(())
    }
    fn log(&mut self, _code: u32, _argument: Option<u32>) {}
    fn note(&mut self, _code: u32) {}
    fn assert_site(&mut self, _line: u32) {}
    fn assert_status(&mut self, _status: NvStatus, _line: u32) {}
    fn assert_level4(&mut self, _status: NvStatus, _line: u32) {}
}

impl<B: Bodies + Journal> bringup::EngineBackend for World<B> {
    fn gpu_lock_owned(&self) -> bool {
        self.lock.locked.get()
    }
    fn satisfy_init_prerequisite(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn engine_present(&self, descriptor: u32) -> bool {
        self.set.constructed(descriptor)
    }
    fn has_unlocked_init(&self, descriptor: u32) -> bool {
        class_of(descriptor).is_some_and(|class| class.stage[Slot::InitUnlocked.index()].is_some())
    }
    fn transition_pre(&mut self, _descriptor: u32) {}
    fn transition_post(&mut self, _descriptor: u32, _status: NvStatus) {}
    fn release_gpu_lock(&mut self) {
        self.lock.locked.set(false);
    }
    fn acquire_gpu_lock(&mut self) -> Result<(), NvStatus> {
        self.lock.locked.set(true);
        Ok(())
    }
    fn init_unlocked(&mut self, descriptor: u32) -> Result<ExecutedStatus, NvStatus> {
        self.stage(u64::from(descriptor), Slot::InitUnlocked, 0)
    }
    fn init_locked(&mut self, descriptor: u32) -> Result<ExecutedStatus, NvStatus> {
        self.stage(u64::from(descriptor), Slot::InitLocked, 0)
    }
    fn finish_init_policy(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn mark_initialized(&mut self) {}
}

impl<B: Bodies + Journal> base_load::Services for World<B> {
    fn performance_counter(&mut self) -> Executed<u64> {
        Ok(Ok(0))
    }
    fn nv013521(&mut self) -> Service<()> {
        Ok(())
    }
    fn nv060495(&mut self) -> Service<ExecutedStatus> {
        DONE
    }
    fn init_sriov(&mut self, _state: &mut base_load::State) -> Service<ExecutedStatus> {
        DONE
    }
    fn create_default_client_share(&mut self) -> Service<ExecutedStatus> {
        DONE
    }
    fn nv030693(&mut self) -> Service<Option<u64>> {
        Ok(None)
    }
    fn nv030693_method_528(&mut self, _object: u64) -> Service<ExecutedStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn bc_enabled(&mut self) -> Service<bool> {
        Ok(false)
    }
    fn descriptor_count(&mut self) -> Service<u32> {
        Ok(self.set.count())
    }
    fn descriptor(&mut self, index: u32) -> Service<u32> {
        self.set
            .descriptor(List::Load, index)
            .ok_or(NvStatus::INVALID_ARGUMENT)
    }
    fn engine(&mut self, descriptor: u32) -> Service<Option<base_load::Engine>> {
        Ok(self.object(descriptor).map(base_load::Engine))
    }
    fn engine_word_4c(&mut self, engine: base_load::Engine) -> Service<u32> {
        Ok(engine.0 as u32)
    }
    fn log_transition_pre(&mut self, _engine: base_load::Engine, _transition: u32) -> Service<()> {
        Ok(())
    }
    fn log_transition_post(&mut self, _engine: base_load::Engine, _transition: u32) -> Service<()> {
        Ok(())
    }
    fn engine_pre_load(
        &mut self,
        engine: base_load::Engine,
        flags: u32,
    ) -> Service<ExecutedStatus> {
        self.stage(engine.0, Slot::PreLoad, flags)
    }
    fn engine_load(&mut self, engine: base_load::Engine, flags: u32) -> Service<ExecutedStatus> {
        self.stage(engine.0, Slot::Load, flags)
    }
    fn release_gpu_locks(&mut self) -> Service<()> {
        self.lock.locked.set(false);
        Ok(())
    }
    fn acquire_gpu_locks(&mut self) -> Service<ExecutedStatus> {
        self.relock()
    }
    fn store_engine_failure(
        &mut self,
        _state: &mut base_load::State,
        _transition: u32,
        _word_4c: u32,
        _start: u64,
        _index: u32,
    ) -> Service<()> {
        Ok(())
    }
    fn nv060467(&mut self) -> Service<()> {
        Ok(())
    }
    fn nv060465(&mut self) -> Service<ExecutedStatus> {
        DONE
    }
    fn nv030853(&mut self) -> Service<ExecutedStatus> {
        DONE
    }
    fn control_2080017e(&mut self, _client: u32, _subdevice: u32) -> Executed<u64> {
        Ok(Ok(0))
    }
    fn instance_quad_ab90(&mut self, _instance: u32) -> Service<Option<u64>> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn invalid_instruction(&mut self) -> NvStatus {
        NvStatus::NOT_SUPPORTED
    }
    fn nv031447(&mut self) -> Service<u32> {
        Ok(1)
    }
    fn post_load(
        &mut self,
        _state: &mut base_load::State,
        _gpu: base_load::Gpu,
        flags: u32,
    ) -> Service<ExecutedStatus> {
        let mut state = self.post;
        let status = base_post_load::post_load(self, &mut state, flags)?;
        self.post = state;
        Ok(ExecutedStatus::completed(status))
    }
    fn this_gpu(&mut self) -> Service<base_load::Gpu> {
        Ok(base_load::Gpu(1))
    }
    fn gpu_word_908(&mut self, _gpu: base_load::Gpu) -> Service<u32> {
        Ok(0)
    }
    fn gpu_byte_90c(&mut self, _gpu: base_load::Gpu) -> Service<bool> {
        Ok(false)
    }
    fn gpu_word_c9c(&mut self, _gpu: base_load::Gpu) -> Service<u32> {
        Ok(0)
    }
    fn clear_gpu_948_9a6(&mut self, _gpu: base_load::Gpu) -> Service<()> {
        Ok(())
    }
    fn attach_info(&mut self) -> Service<(u32, u32)> {
        Ok((1, 1))
    }
    fn next_gpu(&mut self, _mask: u32, _iterator: &mut u32) -> Service<Option<base_load::Gpu>> {
        Ok(None)
    }
    fn nv031415(&mut self) -> Service<u32> {
        Ok(0)
    }
    fn nv031475(&mut self, _value: u32) -> Service<()> {
        Ok(())
    }
    fn nv000797(&mut self) -> Service<()> {
        Ok(())
    }
    fn nv031494(&mut self, _value: u32) -> Service<()> {
        Ok(())
    }
    fn nv031407(&mut self) -> Service<u64> {
        Ok(0)
    }
    fn nv031407_word_50(&mut self, _object: u64) -> Service<u32> {
        Ok(0)
    }
    fn device_gpu_mask(&mut self, _cac: u32) -> Service<u32> {
        Ok(1)
    }
    fn parent_gpu(&mut self) -> Service<base_load::Gpu> {
        Ok(base_load::Gpu(1))
    }
    fn nv031478(&mut self, _begin: bool) -> Service<()> {
        Ok(())
    }
    fn set_bc_enabled(&mut self, _enabled: bool) -> Service<()> {
        Ok(())
    }
    fn nv036619(&mut self) -> Service<bool> {
        Ok(false)
    }
    fn nv041837(&mut self) -> Service<bool> {
        Ok(false)
    }
    fn nv031288(&mut self, _instance: u32, _gpu_ca4: u32) -> Service<ExecutedStatus> {
        DONE
    }
    fn nv043825(&mut self) -> Service<ExecutedStatus> {
        DONE
    }
    fn log(&mut self, _code: u32, _argument: Option<u32>) {}
    fn log2(&mut self, _code: u32, _first: u32, _second: u32) {}
    fn assert_site(&mut self, _line: u32) {}
    fn assert_status(&mut self, _status: NvStatus, _line: u32) {}
    fn check_level4(&mut self, _line: u32) {}
}

impl<B: Bodies + Journal> base_post_load::Services for World<B> {
    fn performance_counter(&mut self) -> Executed<u64> {
        Ok(Ok(0))
    }
    fn gpu_23b0_byte_260(&mut self) -> Service<bool> {
        Ok(false)
    }
    fn gpu_23b0_method_1d8(&mut self) -> Service<ExecutedStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn descriptor_count(&mut self) -> Service<u32> {
        Ok(self.set.count())
    }
    fn descriptor(&mut self, index: u32) -> Service<u32> {
        self.set
            .descriptor(List::Load, index)
            .ok_or(NvStatus::INVALID_ARGUMENT)
    }
    fn engine(&mut self, descriptor: u32) -> Service<Option<base_post_load::Engine>> {
        Ok(self.object(descriptor).map(base_post_load::Engine))
    }
    fn engine_word_4c(&mut self, engine: base_post_load::Engine) -> Service<u32> {
        Ok(engine.0 as u32)
    }
    fn log_transition_pre(
        &mut self,
        _engine: base_post_load::Engine,
        _transition: u32,
    ) -> Service<()> {
        Ok(())
    }
    fn log_transition_post(
        &mut self,
        _engine: base_post_load::Engine,
        _transition: u32,
    ) -> Service<()> {
        Ok(())
    }
    fn engine_post_load(
        &mut self,
        engine: base_post_load::Engine,
        flags: u32,
    ) -> Service<ExecutedStatus> {
        self.stage(engine.0, Slot::PostLoad, flags)
    }
    fn release_gpu_locks(&mut self) -> Service<()> {
        self.lock.locked.set(false);
        Ok(())
    }
    fn acquire_gpu_locks(&mut self) -> Service<ExecutedStatus> {
        self.relock()
    }
    fn store_engine_failure(
        &mut self,
        _state: &mut base_post_load::State,
        _transition: u32,
        _word_4c: u32,
        _start: u64,
        _index: u32,
    ) -> Service<()> {
        Ok(())
    }
    fn nv036619(&mut self) -> Service<bool> {
        Ok(false)
    }
    fn nv042363(&mut self) -> Service<u8> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn control_2080400b(
        &mut self,
        _client: u32,
        _subdevice: u32,
        _value: u8,
    ) -> Service<ExecutedStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn allocate(&mut self, _size: u32) -> Service<Option<base_post_load::Buffer>> {
        Ok(None)
    }
    fn free(&mut self, _buffer: Option<base_post_load::Buffer>) -> Service<()> {
        Ok(())
    }
    fn zero(&mut self, _buffer: base_post_load::Buffer, _size: u32) -> Service<()> {
        Ok(())
    }
    fn attach_info(&mut self) -> Executed<(u32, u32)> {
        Ok(Ok((1, 1)))
    }
    fn next_gpu(
        &mut self,
        _mask: u32,
        _iterator: &mut u32,
    ) -> Service<Option<base_post_load::Gpu>> {
        Ok(None)
    }
    fn this_gpu(&mut self) -> Service<base_post_load::Gpu> {
        Ok(base_post_load::Gpu(1))
    }
    fn gpu_byte_52f3(&mut self, _gpu: base_post_load::Gpu) -> Service<bool> {
        Ok(false)
    }
    fn gpu_word_ca4(&mut self, _gpu: base_post_load::Gpu) -> Service<u32> {
        Ok(0)
    }
    fn gpu_word_c9c(&mut self, _gpu: base_post_load::Gpu) -> Service<u32> {
        Ok(0)
    }
    fn gpu_word_423c(&mut self, _gpu: base_post_load::Gpu) -> Service<u32> {
        Ok(0)
    }
    fn gpu_word_4244(&mut self, _gpu: base_post_load::Gpu) -> Service<u32> {
        Ok(0)
    }
    fn p2p_caps(
        &mut self,
        _gpu_ids: [u32; 2],
        _count: u32,
        _info: &mut base_post_load::PeerInfo,
    ) -> Service<ExecutedStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn control_20800ab5(
        &mut self,
        _gpu: base_post_load::Gpu,
        _handles: (u32, u32),
        _buffer: base_post_load::Buffer,
        _params: &base_post_load::SetP2pCaps,
    ) -> Service<ExecutedStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn control_20800ab6(
        &mut self,
        _gpu: base_post_load::Gpu,
        _handles: (u32, u32),
        _params: &base_post_load::RemoveP2pCaps,
    ) -> Service<ExecutedStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv042370(&mut self) -> Service<ExecutedStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn control_2080013f(
        &mut self,
        _client: u32,
        _subdevice: u32,
        _buffer: base_post_load::Buffer,
    ) -> Service<ExecutedStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv030360(&mut self) -> Service<ExecutedStatus> {
        DONE
    }
    fn gpu_448(&mut self) -> Service<bool> {
        Ok(false)
    }
    fn nv031135(&mut self) -> Service<()> {
        Ok(())
    }
    fn capacity_exceeded(&mut self) -> NvStatus {
        NvStatus::NOT_SUPPORTED
    }
    fn log(&mut self, _code: u32, _argument: Option<u32>) {}
    fn assert_site(&mut self, _line: u32) {}
    fn assert_status(&mut self, _status: NvStatus, _line: u32) {}
    fn check_level4(&mut self, _line: u32) {}
    fn check_status_level4(&mut self, _status: NvStatus, _line: u32) {}
}

const PRE_INIT_STATE: base_pre_init::State = base_pre_init::State {
    gpu_e00: 0,
    client_423c: 0,
    device_4240: 0,
    subdevice_4244: 0,
    lock_sink_4248: 0,
    subdevice_object_4250: 0,
    client_object_4258: 0,
    chip_info_4358: false,
    byte_d38: 0,
    word_cec: 0,
    word_cf4: 0,
    word_cf8: 0,
    mig_92d: false,
    mig_931: false,
    fully_constructed_52f4: false,
};

const LOAD_STATE: base_load::State = base_load::State {
    gpu_e00: 0,
    gpu_c9c: 0,
    gpu_ca4: 0xb300,
    gpu_cac: 0x20,
    gpu_95c: false,
    gpu_1fc8: true,
    client_423c: 1,
    subdevice_4244: 3,
    gpu_4de7: false,
    gpu_52f9: false,
    gpu_543e: false,
    gpu_5440: false,
    gpu_4138: 0,
    gpu_4218: 0,
    gpu_52f1: false,
    gpu_52f3: false,
    failure_6990: 0,
    failure_6994: 0,
};

/// The three passes as the original's first open runs them: the next one
/// only after a zero status.
pub(in crate::gpu) fn run_passes<B: Bodies + Journal>(world: &mut World<B>) {
    world.lock.locked.set(true);
    world.recorder.journal().push("pass 31220".to_string());
    let mut state = PRE_INIT_STATE;
    let status = base_pre_init::pre_init(world, &mut state).unwrap();
    world.recorder.journal().push(format!(
        "status 31220 {:x} {}",
        status.0,
        u8::from(world.lock.locked.get())
    ));
    if status != NvStatus::OK {
        return;
    }
    assert!(state.fully_constructed_52f4);
    world.recorder.journal().push("pass 31215".to_string());
    let descriptors = world.set.list(List::Init).to_vec();
    let status = match bringup::initialize_engines(world, &descriptors) {
        Ok(_) => NvStatus::OK,
        Err(failure) => failure.status,
    };
    world.recorder.journal().push(format!(
        "status 31215 {:x} {}",
        status.0,
        u8::from(world.lock.locked.get())
    ));
    if status != NvStatus::OK {
        return;
    }
    world.recorder.journal().push("pass 31217".to_string());
    let mut state = LOAD_STATE;
    let status = base_load::load(world, &mut state, 0).unwrap();
    world.recorder.journal().push(format!(
        "status 31217 {:x} {}",
        status.0,
        u8::from(world.lock.locked.get())
    ));
}

#[test]
#[ignore = "requires the engine dispatch oracle"]
fn the_passes_reach_the_callbacks_in_the_original_order() {
    let cases = cases();
    assert_eq!(cases.len(), 13);
    let mut callbacks = 0;
    for case in &cases {
        let mut world = World::new(case);
        run_passes(&mut world);
        assert_eq!(world.unavailable, None, "{}", case.name);
        for (index, (found, expected)) in world.recorder.events.iter().zip(&case.events).enumerate()
        {
            assert_eq!(found, expected, "{} event {index}", case.name);
        }
        assert_eq!(
            world.recorder.events.len(),
            case.events.len(),
            "{}",
            case.name
        );
        callbacks += case
            .events
            .iter()
            .filter(|event| event.starts_with("callback "))
            .count();
        for (name, list) in [
            ("init", List::Init),
            ("load", List::Load),
            ("unload", List::Unload),
            ("destroy", List::Destroy),
        ] {
            assert_eq!(
                world.set.list(list),
                &case.finals[name][..],
                "{} {name}",
                case.name
            );
        }
        // KernelDisplay goes in the sweep: GPU+128 answers no for it.
        assert_eq!(
            world.set.state(base_pre_init::KERNEL_DISPLAY),
            Some(EngineState::Absent(Absence::Missing))
        );
    }
    // The first case is the first open with every callback returning 0.
    let first: Vec<&String> = cases[0]
        .events
        .iter()
        .filter(|event| event.starts_with("callback "))
        .collect();
    assert_eq!(first.len(), 189);
    assert_eq!(callbacks, 1664);
}

#[test]
#[ignore = "requires the engine dispatch oracle"]
fn a_dispatch_without_the_gpus_lock_calls_nothing() {
    for case in cases() {
        let mut world = World::new(&case);
        for &(routine, status, events, ref diagnostics) in &case.unlocked_dispatch {
            let descriptor = 0x9aad_0e00;
            let executed = world
                .with(|dispatcher, lock| match routine {
                    26850 => dispatcher.pre_init(lock, descriptor),
                    26844 => dispatcher.init(lock, descriptor),
                    other => panic!("routine {other}"),
                })
                .unwrap();
            assert_eq!(executed.status().0, status);
            assert_eq!(world.recorder.events.len() as u32, events);
            let line = world.lock.asserted.pop().unwrap();
            assert_eq!(&format!("A{line:x}"), diagnostics);
        }
    }
}

// Tests below need no oracle.

struct Nothing;
impl Bodies for Nothing {
    fn call(&mut self, _callback: &Callback, _flags: u32) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn is_present(&mut self, _callback: &Callback) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_slot_128(&mut self, _descriptor: u32) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

#[test]
fn a_missing_body_is_named_and_is_not_a_status() {
    let mut set = EngineSet::gv100(|_| Construction::Constructed).unwrap();
    let mut bodies = Nothing;
    let mut dispatcher = Dispatcher::new(&mut set, &mut bodies);
    // OBJVBIOS PreInitLocked is the first callback of the original's PreInit.
    let vbios = dispatcher.set.descriptor(List::Init, 0).unwrap();
    assert_eq!(vbios, 0x5dc7_7200);
    assert_eq!(
        dispatcher.stage(vbios, Slot::PreInitLocked, 0),
        Err(NvStatus::NOT_SUPPORTED)
    );
    assert_eq!(
        dispatcher.unavailable,
        Some(Callback {
            descriptor: vbios,
            slot: Slot::PreInitLocked,
            binding: Binding {
                wrapper: 4494,
                body: 60193,
                hal_slot: 0
            },
        })
    );
    // A default slot is the original's own body and needs no provider.
    assert_eq!(
        dispatcher.stage(vbios, Slot::Load, 0),
        Ok(ExecutedStatus::completed(NvStatus::OK))
    );
    // The default IsPresent is a GPU function, which this provider lacks; the
    // first missing body stays recorded.
    let mc = 0x9aad_0e00;
    assert_eq!(dispatcher.is_present(mc), Err(NvStatus::NOT_SUPPORTED));
    assert_eq!(dispatcher.unavailable.unwrap().descriptor, vbios);
}

#[test]
fn an_absent_engine_has_no_callbacks() {
    let nvlink = 0xce68_1800;
    let fifo = 0xb023_6500;
    let mut set = EngineSet::gv100(|descriptor| match descriptor {
        d if d == nvlink => Construction::NotConstructed,
        d if d == fifo => Construction::Omitted,
        _ => Construction::Constructed,
    })
    .unwrap();
    assert_eq!(
        set.state(nvlink),
        Some(EngineState::Absent(Absence::NotConstructed))
    );
    assert_eq!(set.omitted(), 1);
    assert!(!set.constructed(fifo));
    assert_eq!(set.state(0x1234_5600), None);
    let mut bodies = Nothing;
    let dispatcher = Dispatcher::new(&mut set, &mut bodies);
    assert_eq!(
        dispatcher.binding(nvlink, Slot::Load),
        Err(NvStatus::INVALID_ARGUMENT)
    );
    // Removal keeps the positions of the other entries in all four lists.
    let before = set.list(List::Load).to_vec();
    assert!(set.destroy(0x5595_2e00, Absence::Missing));
    assert!(!set.destroy(0x5595_2e00, Absence::Missing));
    set.delete(0x5595_2e00);
    for list in List::ALL {
        assert_eq!(set.list(list).len(), 81);
        assert_eq!(
            set.list(list)
                .iter()
                .filter(|&&entry| entry == TOMBSTONE)
                .count(),
            1
        );
    }
    assert_eq!(
        before
            .iter()
            .zip(set.list(List::Load))
            .filter(|(old, new)| old != new)
            .count(),
        1
    );
}

#[test]
fn the_lists_follow_the_order_table() {
    let set = EngineSet::gv100(|_| Construction::Constructed).unwrap();
    assert_eq!(set.count(), 81);
    // Init and load differ only in the block after KernelBus (dossier 3.4).
    let init = set.list(List::Init);
    let load = set.list(List::Load);
    assert_eq!(init[..26], load[..26]);
    assert_eq!(init[26], 0x8a20_bf00); // OBJFBFLCN
    assert_eq!(
        load[26..30],
        [0x9a25_e400, 0xdb32_a100, 0xf3d7_2200, 0xab9d_7d00]
    );
    // Unload starts with the last init entry and walks instances downwards.
    let unload = set.list(List::Unload);
    assert_eq!(unload[0], *init.last().unwrap());
    let ce = unload
        .iter()
        .position(|&entry| entry >> 8 == 0x79_3ceb)
        .unwrap();
    assert_eq!(unload[ce], 0x793c_eb08);
    assert_eq!(unload[ce + 8], 0x793c_eb00);
    // A table whose lists differ in length is refused.
    let order = [
        Order {
            class_id: 0x9a_ad0e,
            flags: 1,
        },
        Order {
            class_id: 0x38_27ff,
            flags: 0xf,
        },
    ];
    assert_eq!(
        EngineSet::build(&order, |_| 1, |_| Construction::Constructed),
        Err(BuildError::UnequalLists)
    );
}

#[test]
fn explicit_class_table_preserves_all_baseline_bindings() {
    let mut original = EngineSet::gv100(|_| Construction::Constructed).unwrap();
    let mut explicit = original.clone();
    let mut a = Nothing;
    let mut b = Nothing;
    let old = Dispatcher::new(&mut original, &mut a);
    let new = Dispatcher::with_classes(&mut explicit, &mut b, &CLASSES).unwrap();
    for list in List::ALL {
        assert_eq!(old.set.list(list), new.set.list(list));
        for &descriptor in old.set.list(list) {
            for slot in Slot::ALL {
                assert_eq!(old.binding(descriptor, slot), new.binding(descriptor, slot));
            }
        }
    }
}

#[test]
fn explicit_class_table_dispatches_synthetic_extension_and_refuses_missing_body() {
    // Deliberately synthetic class and symbol IDs: never installed on a GPU.
    let class_id = 0x00ff_ffff;
    assert!(class_of(class_id << 8).is_none());
    let binding = Binding {
        wrapper: 0xff00_0001,
        body: 0xff00_0002,
        hal_slot: 0,
    };
    let mut stage = [None; 14];
    for slot in [
        Slot::PreInitLocked,
        Slot::Load,
        Slot::Unload,
        Slot::StateDestroy,
    ] {
        stage[slot.index()] = Some(binding);
    }
    let class = Class {
        class_id,
        name: "synthetic",
        gpu_offset: 0,
        fields: 1,
        early: false,
        gv100_instances: 0,
        stage,
    };
    let order = [Order {
        class_id,
        flags: 15,
    }];
    let mut set = EngineSet::build(&order, |_| 1, |_| Construction::Constructed).unwrap();
    let mut bodies = Nothing;
    assert_eq!(
        Dispatcher::new(&mut set, &mut bodies).binding(class_id << 8, Slot::Load),
        Err(NvStatus::INVALID_CLASS)
    );
    struct SyntheticBody {
        calls: Vec<Callback>,
        fail: bool,
    }
    impl Bodies for SyntheticBody {
        fn call(&mut self, callback: &Callback, _: u32) -> Result<ExecutedStatus, NvStatus> {
            self.calls.push(*callback);
            if self.fail {
                Err(NvStatus::NOT_SUPPORTED)
            } else {
                Ok(ExecutedStatus::completed(NvStatus::OK))
            }
        }
        fn is_present(&mut self, _: &Callback) -> Result<bool, NvStatus> {
            Err(NvStatus::NOT_SUPPORTED)
        }
        fn gpu_slot_128(&mut self, _: u32) -> Result<bool, NvStatus> {
            Ok(true)
        }
    }
    let mut provider = SyntheticBody {
        calls: Vec::new(),
        fail: false,
    };
    let classes = [class];
    let mut d = Dispatcher::with_classes(&mut set, &mut provider, &classes).unwrap();
    assert_eq!(d.is_present(class_id << 8), Ok(true));
    for slot in [
        Slot::PreInitLocked,
        Slot::Load,
        Slot::Unload,
        Slot::StateDestroy,
    ] {
        assert_eq!(
            d.stage(class_id << 8, slot, 0),
            Ok(ExecutedStatus::completed(NvStatus::OK))
        );
        assert_eq!(d.bodies.calls.last().unwrap().binding, binding);
        assert_eq!(d.bodies.calls.last().unwrap().slot, slot);
    }
    d.bodies.fail = true;
    assert_eq!(
        d.stage(class_id << 8, Slot::Load, 0),
        Err(NvStatus::NOT_SUPPORTED)
    );
    assert_eq!(d.unavailable.unwrap().descriptor, class_id << 8);
    let mut absent = EngineSet::build(&order, |_| 1, |_| Construction::Omitted).unwrap();
    let d = Dispatcher::with_classes(&mut absent, &mut provider, &classes).unwrap();
    assert_eq!(
        d.binding(class_id << 8, Slot::Load),
        Err(NvStatus::INVALID_ARGUMENT)
    );
}

#[test]
fn explicit_class_table_rejects_invalid_or_ambiguous_plans_before_callbacks() {
    let class = Class {
        class_id: 1,
        name: "synthetic",
        gpu_offset: 0,
        fields: 1,
        early: false,
        gv100_instances: 0,
        stage: [None; 14],
    };
    let order = [Order {
        class_id: 1,
        flags: 15,
    }];
    let mut set = EngineSet::build(&order, |_| 1, |_| Construction::Constructed).unwrap();
    let mut bodies = Nothing;
    assert!(matches!(
        Dispatcher::with_classes(&mut set, &mut bodies, &[]),
        Err(ClassTableError::UnknownDescriptor(256))
    ));
    assert!(matches!(
        Dispatcher::with_classes(&mut set, &mut bodies, &[class, class]),
        Err(ClassTableError::DuplicateClass(1))
    ));
    let invalid = Class {
        class_id: 0x1000000,
        ..class
    };
    assert!(matches!(
        Dispatcher::with_classes(&mut set, &mut bodies, &[invalid]),
        Err(ClassTableError::InvalidClass(0x1000000))
    ));
    let duplicate_order = [order[0], order[0]];
    let mut set = EngineSet::build(&duplicate_order, |_| 1, |_| Construction::Constructed).unwrap();
    assert!(matches!(
        Dispatcher::with_classes(&mut set, &mut bodies, &[class]),
        Err(ClassTableError::DuplicateDescriptor(List::Init, 256))
    ));
    let different = [
        Order {
            class_id: 1,
            flags: 1,
        },
        Order {
            class_id: 2,
            flags: 14,
        },
    ];
    let mut set = EngineSet::build(&different, |_| 1, |_| Construction::Constructed).unwrap();
    assert!(matches!(
        Dispatcher::with_classes(
            &mut set,
            &mut bodies,
            &[
                class,
                Class {
                    class_id: 2,
                    ..class
                }
            ]
        ),
        Err(ClassTableError::DifferentMembership(List::Load))
    ));
}

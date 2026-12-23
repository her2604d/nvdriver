//! Owning Linux PCI/BAR0 bridge. Constructed only from the PCI core's probe.
use core::{ffi::c_void, ptr::NonNull};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    fifo::{context, lpwr, preempt},
    gpu::{
        bringup::ExecutedStatus,
        gv100::load::access::PciAddress,
        gv100::stall_routes::{Engine, StallRoutes},
        pmu_deferred, pmu_dmem, pmu_init, pmu_irq, pmu_post_init, pmu_queue, pmu_reply,
        pmu_sequence, pmu_wait,
        registers::RegisterIo,
        stall_scope,
        timer::interrupt,
    },
    hardware::RegisterReader,
};
unsafe extern "C" {
    fn nv_rs_pci_open(pdev: *mut c_void, result: *mut *mut c_void) -> i32;
    fn nv_rs_pci_read_config32(
        pci: *mut c_void,
        domain: u32,
        bus: u32,
        slot: u32,
        function: u32,
        offset: u32,
        value: *mut u32,
    ) -> i32;
    fn nv_rs_pci_get(pci: *mut c_void) -> bool;
    fn nv_rs_pci_put(pci: *mut c_void);
    fn nv_rs_pci_mark_removed(pci: *mut c_void);
    fn nv_rs_pci_read32(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_read32_irq(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32_irq(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_timer_irq_lock(pci: *mut c_void) -> usize;
    fn nv_rs_pci_timer_irq_unlock(pci: *mut c_void, flags: usize);
    fn nv_rs_pci_context_wc_flush();
    fn nv_rs_pci_context_irq_lock(pci: *mut c_void) -> usize;
    fn nv_rs_pci_context_irq_unlock(pci: *mut c_void, flags: usize);
    fn nv_rs_pci_pmu_mutex_lock(pci: *mut c_void) -> usize;
    fn nv_rs_pci_pmu_mutex_unlock(pci: *mut c_void, flags: usize);
    fn nv_rs_pci_pmu_dmem_lock(pci: *mut c_void) -> usize;
    fn nv_rs_pci_pmu_dmem_unlock(pci: *mut c_void, flags: usize);
    fn nv_rs_pci_write32(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_negotiate_dma(pci: *mut c_void, bits: u32) -> i32;
    fn nv_rs_pci_bus_master(pci: *mut c_void, enabled: bool) -> i32;
    fn nv_rs_pci_bus_master_disable_for_gen(pci: *mut c_void, expected_gen: u64) -> i32;
    pub(crate) fn nv_rs_pci_suspend_dma_gen(pci: *mut c_void) -> u64;
    pub(crate) fn nv_rs_pci_store_u32_release_for_gen(
        pci: *mut c_void,
        dst: *mut u32,
        value: u32,
        generation: u64,
    ) -> i32;
    pub(crate) fn nv_rs_pci_is_suspend_dma_revoked(pci: *mut c_void) -> bool;
    fn nv_rs_pci_function_present(
        pci: *mut c_void,
        domain: u32,
        bus: u32,
        slot: u32,
        function: u32,
        present: *mut bool,
    ) -> i32;
}
fn status(value: i32) -> Result<(), i32> {
    if value == 0 {
        Ok(())
    } else {
        Err(value)
    }
}
/// A resource lease, not a hardware-readiness token. DMA contexts hold additional
/// leases. PCI remove must quiesce engines/interrupts and mark_removed first.
/// This type is not Send/Sync; adapters must explicitly serialize ownership.
pub struct LinuxPci {
    raw: NonNull<c_void>,
}

/// Borrowed BAR0 access that never takes the process-context register mutex.
pub(crate) struct IrqRegisters<'a>(&'a LinuxPci);

impl RegisterIo for IrqRegisters<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        unsafe { self.0.read_in_irq(offset.into()) }.map_err(|_| NvStatus(0xffff))
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        unsafe { self.0.write_in_irq(offset.into(), value) }.map_err(|_| NvStatus(0xffff))
    }
}

struct IrqGuard<'a> {
    pci: &'a LinuxPci,
    flags: usize,
    unlock: unsafe extern "C" fn(*mut c_void, usize),
}

impl Drop for IrqGuard<'_> {
    fn drop(&mut self) {
        unsafe { (self.unlock)(self.pci.raw.as_ptr(), self.flags) }
    }
}

impl<'a> interrupt::IrqLock for IrqRegisters<'a> {
    type Registers = Self;

    fn with_lock<T>(&mut self, operation: impl FnOnce(&mut Self::Registers) -> T) -> T {
        let pci = self.0;
        let _guard = IrqGuard {
            pci,
            flags: unsafe { nv_rs_pci_timer_irq_lock(pci.raw.as_ptr()) },
            unlock: nv_rs_pci_timer_irq_unlock,
        };
        operation(self)
    }
}

/// Owned for one serialized Falcon boot epoch. The IRQ lifecycle retains
/// the received queues even when a later action in the same IRQ fails.
#[derive(Default)]
pub(crate) struct PmuMailbox {
    irq: pmu_irq::Service,
    receiver: pmu_init::Receiver,
    replies: pmu_reply::Receiver,
    boot: pmu_post_init::Boot,
    publisher: pmu_queue::Publisher,
    sequences: pmu_sequence::Sequences,
}

impl PmuMailbox {
    pub(crate) fn lifecycle(&self, command_provider_faulted: bool) -> pmu_wait::Lifecycle {
        self.boot.lifecycle(command_provider_faulted)
    }

    pub(crate) fn boot_phase(&self) -> pmu_post_init::Phase {
        self.boot.phase()
    }
}

pub(crate) enum PmuRuntimeMessage<'a> {
    Event(&'a [u8]),
    Reply {
        command: pmu_sequence::Submitted,
        status: NvStatus,
        notify: bool,
        payload: &'a [u8],
    },
}

type PmuRuntimeDispatch<'a> = dyn FnMut(PmuRuntimeMessage<'_>) -> Result<(), NvStatus> + 'a;

pub(crate) trait PmuPollOwner: stall_scope::Owner {
    /// Apply the original source/provider admission, including the GR
    /// notification gate, and return this boot epoch's live policy.
    fn pmu_message_policy(&mut self) -> Result<Option<pmu_deferred::Policy>, NvStatus>;
    fn record_pmu_residual(&mut self, pending: u32) -> Result<(), NvStatus>;
}

pub(crate) struct PmuPoll<'a, 'runtime> {
    pub(crate) mailbox: &'a mut PmuMailbox,
    pub(crate) handlers: &'a mut dyn pmu_irq::Handlers,
    pub(crate) post_init: &'a mut dyn pmu_post_init::Services,
    pub(crate) power_route: pmu_post_init::PowerReady,
    pub(crate) dmem_bytes: u32,
    pub(crate) scratch: &'a mut [u8; pmu_init::MAX_FRAME],
    pub(crate) reply_scratch: &'a mut [u8],
    pub(crate) runtime: &'a mut PmuRuntimeDispatch<'runtime>,
}

pub(crate) trait PmuStartupOwner: PmuPollOwner {
    fn command_provider_faulted(&mut self) -> Result<bool, NvStatus>;
    fn emulation_wait_allowed(&mut self) -> Result<bool, NvStatus>;
    fn report_poll_expiry(&mut self, elapsed_ns: Option<u64>);
    fn report_wait_expiry(&mut self, elapsed_ns: u64);
}

/// All references remain live under the selected GPU's startup policy.
pub(crate) struct PmuStartup<'a, 'boot, 'runtime, O: PmuStartupOwner + ?Sized> {
    pci: &'a LinuxPci,
    routes: &'a StallRoutes<'a>,
    registered: &'a [Engine],
    owner: &'a mut O,
    poll: &'a mut PmuPoll<'boot, 'runtime>,
}

impl<'a, 'boot, 'runtime, O: PmuStartupOwner + ?Sized> PmuStartup<'a, 'boot, 'runtime, O> {
    /// # Safety
    /// All inputs belong to the same admitted GPU and live Falcon boot epoch.
    /// The caller serializes startup, teardown and competing interrupt work.
    pub(crate) unsafe fn new(
        pci: &'a LinuxPci,
        routes: &'a StallRoutes<'a>,
        registered: &'a [Engine],
        owner: &'a mut O,
        poll: &'a mut PmuPoll<'boot, 'runtime>,
    ) -> Self {
        Self {
            pci,
            routes,
            registered,
            owner,
            poll,
        }
    }

    pub(crate) fn pci_token(&self) -> *mut c_void {
        self.pci.token()
    }

    /// This startup owner already serializes the command and IRQ paths.
    /// Port locks are released before servicing IRQs or checking the timer.
    pub(crate) fn submit_sync(
        &mut self,
        io: &mut dyn nv_rs_core::gpu::timeout::Io,
        data: &nv_rs_core::gpu::timeout::Data,
        deadline: &mut nv_rs_core::gpu::timeout::Token,
        request: pmu_sequence::Request<'_>,
    ) -> Result<pmu_sequence::Submitted, pmu_sequence::Error> {
        use nv_rs_core::gpu::timeout;
        use pmu_sequence::Error;

        let mailbox = &mut self.poll.mailbox;
        command_state(&mut mailbox.boot).map_err(Error::Rejected)?;
        let pending = mailbox.sequences.begin(&mailbox.publisher, request)?;
        let result = pmu_wait::command(
            self,
            io,
            data,
            deadline,
            pmu_wait::DMEM_WAIT_LINE,
            |owner| {
                let mailbox = &mut owner.poll.mailbox;
                let init = command_state(&mut mailbox.boot).map_err(Error::Rejected)?;
                let _guard = unsafe { owner.pci.pmu_dmem_guard() };
                match mailbox.sequences.stage(
                    &mut init.command_memory,
                    &mut unsafe { owner.pci.irq_registers() },
                    &pending,
                ) {
                    Ok(()) => Ok(Some(())),
                    Err(Error::MemoryBusy) => Ok(None),
                    Err(error) => Err(error),
                }
            },
        )
        .and_then(|()| {
            pmu_wait::command(
                self,
                io,
                data,
                deadline,
                pmu_wait::QUEUE_WAIT_LINE,
                |owner| {
                    let mailbox = &mut owner.poll.mailbox;
                    let init = command_state(&mut mailbox.boot).map_err(Error::Rejected)?;
                    let _guard = unsafe { owner.pci.pmu_dmem_guard() };
                    match mailbox.sequences.publish(
                        init,
                        &mut mailbox.publisher,
                        &mut unsafe { owner.pci.irq_registers() },
                        &pending,
                    ) {
                        Ok(submitted) => Ok(Some(submitted)),
                        Err(Error::QueueFull) => Ok(None),
                        Err(error) => Err(error),
                    }
                },
            )
        });
        let submitted = match result {
            Ok(submitted) => submitted,
            Err(error @ Error::HeadUncertain(..)) => return Err(error),
            Err(error) => {
                let mailbox = &mut self.poll.mailbox;
                let init = command_state(&mut mailbox.boot).map_err(Error::Rejected)?;
                mailbox
                    .sequences
                    .discard(&mut init.command_memory, pending)
                    .map_err(Error::Rejected)?;
                return Err(error);
            }
        };
        let result = pmu_wait::command(
            self,
            io,
            data,
            deadline,
            pmu_wait::REPLY_WAIT_LINE,
            |owner| {
                Ok(owner
                    .poll
                    .mailbox
                    .sequences
                    .reply_retired(submitted.ticket)
                    .then_some(submitted))
            },
        );
        match result {
            Err(Error::DeadlineExpired) => {
                self.poll
                    .mailbox
                    .sequences
                    .cancel(submitted.ticket)
                    .map_err(Error::Rejected)?;
                Err(Error::InFlight(submitted, timeout::EXPIRED))
            }
            Err(Error::Rejected(status)) => Err(Error::InFlight(submitted, status)),
            result => result,
        }
    }
}

fn command_state(boot: &mut pmu_post_init::Boot) -> Result<&mut pmu_init::Init, NvStatus> {
    boot.runtime_state()?.ok_or(NvStatus(0x40))
}

impl<O: PmuStartupOwner + ?Sized> pmu_wait::Services for PmuStartup<'_, '_, '_, O> {
    fn lifecycle(&mut self) -> Result<Option<pmu_wait::Lifecycle>, NvStatus> {
        if let pmu_post_init::Phase::Failed(status) = self.poll.mailbox.boot_phase() {
            return Err(status);
        }
        let faulted = self.owner.command_provider_faulted()?;
        Ok(Some(self.poll.mailbox.lifecycle(faulted)))
    }

    fn emulation_wait_allowed(&mut self) -> Result<bool, NvStatus> {
        self.owner.emulation_wait_allowed()
    }

    fn service_interrupts(&mut self, sources: &[u8; 4]) -> Result<(), NvStatus> {
        if *sources != pmu_wait::WAIT_SOURCES {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        unsafe {
            self.pci
                .poll_pmu_irqs(self.routes, self.registered, self.owner, self.poll)
        }
    }

    fn report_poll_expiry(&mut self, elapsed_ns: Option<u64>) {
        self.owner.report_poll_expiry(elapsed_ns);
    }

    fn report_wait_expiry(&mut self, elapsed_ns: u64) {
        self.owner.report_wait_expiry(elapsed_ns);
    }
}

struct PmuMessages<'a, 'runtime> {
    pci: &'a LinuxPci,
    receiver: &'a mut pmu_init::Receiver,
    replies: &'a mut pmu_reply::Receiver,
    boot: &'a mut pmu_post_init::Boot,
    sequences: &'a mut pmu_sequence::Sequences,
    post_init: &'a mut dyn pmu_post_init::Services,
    power_route: pmu_post_init::PowerReady,
    dmem_bytes: u32,
    scratch: &'a mut [u8; pmu_init::MAX_FRAME],
    reply_scratch: &'a mut [u8],
    runtime: &'a mut PmuRuntimeDispatch<'runtime>,
}

impl pmu_irq::Messages for PmuMessages<'_, '_> {
    fn dispatch(&mut self) -> Result<(), pmu_irq::Error> {
        if let Some(init) = self
            .boot
            .runtime_state()
            .map_err(pmu_irq::Error::PostInit)?
        {
            let queue = init.queues[2];
            // Each iteration consumes at least one aligned header. A producer
            // that continues refilling the queue is serviced by IRQ reassert.
            for _ in 0..queue.bytes / 4 {
                let frame = {
                    let _guard = unsafe { self.pci.pmu_dmem_guard() };
                    self.replies.receive(
                        &mut unsafe { self.pci.irq_registers() },
                        queue,
                        self.scratch,
                    )
                }
                .map_err(pmu_irq::Error::Handler)?;
                let Some(frame) = frame else { break };
                match pmu_reply::classify(frame).map_err(pmu_irq::Error::Handler)? {
                    pmu_reply::Message::Event(frame) => {
                        (self.runtime)(PmuRuntimeMessage::Event(frame))
                            .map_err(pmu_irq::Error::Handler)?;
                    }
                    pmu_reply::Message::Command { sequence, flags } => {
                        if self.sequences.is_cancelled(sequence) {
                            self.sequences
                                .retire(&mut init.command_memory, sequence, |_| Ok(()))
                                .map_err(pmu_irq::Error::Handler)?;
                            continue;
                        }
                        let payload = {
                            let _guard = unsafe { self.pci.pmu_dmem_guard() };
                            self.sequences.read_reply(
                                &mut unsafe { self.pci.irq_registers() },
                                &init.command_memory,
                                sequence,
                                flags,
                                self.reply_scratch,
                            )
                        }
                        .map_err(pmu_irq::Error::Handler)?;
                        let status = pmu_reply::firmware_status(payload[5]);
                        self.sequences
                            .retire(&mut init.command_memory, sequence, |command| {
                                (self.runtime)(PmuRuntimeMessage::Reply {
                                    command,
                                    status,
                                    notify: flags & 3 == 1,
                                    payload,
                                })
                            })
                            .map_err(pmu_irq::Error::Handler)?;
                    }
                }
            }
            return Ok(());
        }
        let init = unsafe {
            self.pci
                .receive_pmu_init(self.receiver, self.dmem_bytes, self.scratch)
        }
        .map_err(pmu_irq::Error::Bootstrap)?;
        // The original IRQ parent still acknowledges the interrupt after
        // an executed INIT callback failure. Boot retains its exact result.
        self.boot
            .accept(init, self.power_route, self.post_init)
            .map_err(pmu_irq::Error::PostInit)?;
        Ok(())
    }

    fn queued(&mut self) -> Result<bool, NvStatus> {
        // The IRQ owner serializes this service. Use the same DMEM lock for
        // the active queue cursor as the writer uses for publishing it.
        let _guard = unsafe { self.pci.pmu_dmem_guard() };
        pmu_dmem::messages_queued(&mut unsafe { self.pci.irq_registers() })
    }
}

impl LinuxPci {
    pub(crate) fn token(&self) -> *mut c_void {
        self.raw.as_ptr()
    }

    /// # Safety
    /// The caller pins the actual initialized GV100 PMU and D0/BAR0 lease,
    /// admits direct register routing, and retains the unique mutex state
    /// for this device across acquire, release and recovery.
    pub(crate) unsafe fn try_pmu_lpwr_mutex(
        &self,
        state: &mut lpwr::mutex::Mutex,
        incoming: u32,
    ) -> Result<lpwr::Attempt, NvStatus> {
        unsafe {
            let _guard = self.pmu_mutex_guard();
            state.try_acquire(&mut self.irq_registers(), incoming)
        }
    }

    /// # Safety
    /// Same live owner, lease and retained state as try_pmu_lpwr_mutex.
    pub(crate) unsafe fn release_pmu_lpwr_mutex(
        &self,
        state: &mut lpwr::mutex::Mutex,
        incoming: u32,
    ) -> Result<(), NvStatus> {
        unsafe {
            let _guard = self.pmu_mutex_guard();
            state.release(&mut self.irq_registers(), incoming)
        }
    }

    /// # Safety
    /// Same pinned and admitted GV100 BAR and PMU as service_pmu_irq. The
    /// owner serializes the source registry, lifecycle and fault callbacks.
    pub(crate) unsafe fn poll_pmu_irqs<O: PmuPollOwner + ?Sized>(
        &self,
        routes: &StallRoutes<'_>,
        registered: &[Engine],
        owner: &mut O,
        poll: &mut PmuPoll<'_, '_>,
    ) -> Result<(), NvStatus> {
        unsafe {
            stall_scope::pmu_wait_pass(
                &mut self.irq_registers(),
                routes,
                registered,
                owner,
                |owner| {
                    if let Some(policy) = owner.pmu_message_policy()? {
                        if policy.selects_worker() {
                            // This entry owns the legacy DMEM transport. A worker
                            // route requires a separately constructed descriptor.
                            return Err(NvStatus::NOT_SUPPORTED);
                        }
                        let pending = self.service_pmu_irq(poll).map_err(pmu_irq::Error::status)?;
                        // _nv052485rm resamples Falcon pending after any handled
                        // source, reporting residual status to its registry.
                        let residual = if pending != 0 {
                            pmu_irq::read_pending(&mut self.irq_registers())?
                        } else {
                            0
                        };
                        owner.record_pmu_residual(residual)?;
                        return Ok(ExecutedStatus::completed(NvStatus(residual)));
                    }
                    Ok(ExecutedStatus::completed(NvStatus::OK))
                },
            )
        }
    }

    /// # Safety
    /// The caller owns the serialized, direct GV100 PMU IRQ in D0, the
    /// extended Falcon DMEM route and the complete boot epoch. Handlers
    /// and runtime dispatch use this same owner and may use BAR0.
    pub(crate) unsafe fn service_pmu_irq(
        &self,
        poll: &mut PmuPoll<'_, '_>,
    ) -> Result<u32, pmu_irq::Error> {
        unsafe {
            let mut messages = PmuMessages {
                pci: self,
                receiver: &mut poll.mailbox.receiver,
                replies: &mut poll.mailbox.replies,
                boot: &mut poll.mailbox.boot,
                sequences: &mut poll.mailbox.sequences,
                post_init: poll.post_init,
                power_route: poll.power_route,
                dmem_bytes: poll.dmem_bytes,
                scratch: poll.scratch,
                reply_scratch: poll.reply_scratch,
                runtime: poll.runtime,
            };
            poll.mailbox
                .irq
                .run(&mut self.irq_registers(), poll.handlers, &mut messages)
        }
    }

    /// # Safety
    /// The caller pins the admitted GV100 PF in D0 with a live BAR, owns
    /// the boot epoch and has qualified the pending legacy PMU INIT IRQ.
    /// All concurrent users of the PMU DMEM port must share this lock.
    pub(crate) unsafe fn receive_pmu_init(
        &self,
        receiver: &mut pmu_init::Receiver,
        dmem_bytes: u32,
        scratch: &mut [u8; pmu_init::MAX_FRAME],
    ) -> Result<pmu_init::Init, pmu_init::Error> {
        unsafe {
            let _guard = self.pmu_dmem_guard();
            pmu_dmem::receive_init(receiver, &mut self.irq_registers(), dmem_bytes, scratch)
        }
    }

    /// # Safety
    /// The mailbox and staging reservation belong to the same admitted boot
    /// epoch, D0/BAR0 and serialized command owner. The caller handles a
    /// partially written unpublished command without exposing it to firmware.
    pub(crate) unsafe fn stage_pmu_command(
        &self,
        mailbox: &mut PmuMailbox,
        offset: u32,
        bytes: &[u8],
    ) -> Result<(), NvStatus> {
        unsafe {
            let init = mailbox.boot.runtime_state()?.ok_or(NvStatus(0x40))?;
            let _guard = self.pmu_dmem_guard();
            pmu_dmem::write_command(
                &mut self.irq_registers(),
                &init.command_memory,
                offset,
                bytes,
            )
        }
    }

    /// # Safety
    /// The caller owns the same admitted, direct-DMEM GV100 mailbox epoch
    /// and D0/BAR0 lease. The command is fully encoded and has a retained
    /// sequence record and any referenced payload allocations.
    pub(crate) unsafe fn publish_pmu_command(
        &self,
        mailbox: &mut PmuMailbox,
        queue_index: u8,
        frame: &[u8],
    ) -> Result<(), pmu_queue::Error> {
        unsafe {
            let init = mailbox
                .boot
                .runtime_state()
                .map_err(pmu_queue::Error::Unpublished)?
                .ok_or(pmu_queue::Error::Unpublished(NvStatus(0x40)))?;
            let queue = init
                .queues
                .get(usize::from(queue_index))
                .ok_or(pmu_queue::Error::Unpublished(NvStatus(0x1f)))?;
            let _guard = self.pmu_dmem_guard();
            mailbox
                .publisher
                .publish(&mut self.irq_registers(), *queue, frame)
        }
    }

    /// # Safety
    /// The caller owns this boot epoch, its D0/BAR0 lease, and the service
    /// context that serializes the PMU message dispatcher against submission.
    pub(crate) unsafe fn submit_pmu_command(
        &self,
        mailbox: &mut PmuMailbox,
        request: pmu_sequence::Request<'_>,
    ) -> Result<pmu_sequence::Submitted, pmu_sequence::Error> {
        unsafe {
            let init = mailbox
                .boot
                .runtime_state()
                .map_err(pmu_sequence::Error::Rejected)?
                .ok_or(pmu_sequence::Error::Rejected(NvStatus(0x40)))?;
            let _guard = self.pmu_dmem_guard();
            mailbox.sequences.submit(
                init,
                &mut mailbox.publisher,
                &mut self.irq_registers(),
                request,
            )
        }
    }

    unsafe fn pmu_dmem_guard(&self) -> IrqGuard<'_> {
        unsafe {
            IrqGuard {
                pci: self,
                flags: nv_rs_pci_pmu_dmem_lock(self.raw.as_ptr()),
                unlock: nv_rs_pci_pmu_dmem_unlock,
            }
        }
    }

    unsafe fn pmu_mutex_guard(&self) -> IrqGuard<'_> {
        unsafe {
            IrqGuard {
                pci: self,
                flags: nv_rs_pci_pmu_mutex_lock(self.raw.as_ptr()),
                unlock: nv_rs_pci_pmu_mutex_unlock,
            }
        }
    }

    /// # Safety
    /// The caller pins this admitted physical GV100 FIFO, BAR and D0. The
    /// resolved command descriptor belongs to this GPU, and its backing
    /// remains live until confirmed quiescent. The restriction provider
    /// must be IRQ-safe and must never reacquire the context lock.
    pub(crate) unsafe fn submit_fifo_context(
        &self,
        command: &mut context::Command,
        policy: &preempt::Policy,
        restricted: impl FnMut(u8) -> Result<bool, NvStatus>,
    ) -> Result<ExecutedStatus, NvStatus> {
        unsafe {
            if command.phase() != context::Phase::New {
                return Err(NvStatus(0x40));
            }
            self.with_fifo_context_registers(|io| command.submit_locked(io, policy, restricted))
        }
    }

    unsafe fn with_fifo_context_registers<R>(
        &self,
        operation: impl FnOnce(&mut IrqRegisters<'_>) -> R,
    ) -> R {
        unsafe {
            nv_rs_pci_context_wc_flush();
            let _guard = IrqGuard {
                pci: self,
                flags: nv_rs_pci_context_irq_lock(self.raw.as_ptr()),
                unlock: nv_rs_pci_context_irq_unlock,
            };
            operation(&mut self.irq_registers())
        }
    }

    /// # Safety
    /// Same direct GV100 route and retained descriptor as submit_fifo_context.
    /// The live restriction and power owner must be safe in the caller context.
    pub(crate) unsafe fn dispatch_fifo_context(
        &self,
        transaction: &mut context::Dispatch,
        input: context::DispatchInput<'_>,
        owner: &mut dyn context::DispatchServices,
    ) -> Result<ExecutedStatus, NvStatus> {
        unsafe {
            transaction.run(input, owner, |command, owner| {
                self.with_fifo_context_registers(|registers| {
                    let policy = owner.restriction_policy();
                    command.submit_locked(registers, &policy, |runlist| owner.restricted(runlist))
                })
            })
        }
    }

    /// # Safety
    /// The owner pins D0 and the BAR for the full borrow, owns the required
    /// interrupt/source serialization and drains this handler before removal.
    /// Only admitted ISR-safe offsets and operations may use this transport.
    pub(crate) unsafe fn irq_registers(&self) -> IrqRegisters<'_> {
        IrqRegisters(self)
    }

    /// # Safety
    /// pdev must point to the currently probing device owned by nvidia_rs. The
    /// caller is responsible for matching chip/HAL admission and PCI remove.
    pub unsafe fn from_probe(pdev: *mut c_void) -> Result<Self, i32> {
        unsafe {
            let mut raw = core::ptr::null_mut();
            status(nv_rs_pci_open(pdev, &mut raw))?;
            Ok(Self {
                raw: NonNull::new(raw).ok_or(-5)?,
            })
        }
    }
    /// # Safety
    /// The IRQ owner retains this lease, masks/quiesces/synchronizes handlers
    /// before removal, and serializes chip-specific RMW registers itself.
    /// Unlike process-context read(), this path never takes a sleeping mutex.
    pub unsafe fn read_in_irq(&self, offset: u64) -> Result<u32, i32> {
        unsafe {
            let mut value = 0;
            status(nv_rs_pci_read32_irq(self.raw.as_ptr(), offset, &mut value))?;
            Ok(value)
        }
    }
    /// # Safety
    /// Same lifetime/serialization requirements as read_in_irq, plus the HAL
    /// must establish that this register write is valid for its IRQ state.
    pub unsafe fn write_in_irq(&self, offset: u64, value: u32) -> Result<(), i32> {
        unsafe { status(nv_rs_pci_write32_irq(self.raw.as_ptr(), offset, value)) }
    }
    pub fn try_lease(&self) -> Result<Self, i32> {
        if unsafe { nv_rs_pci_get(self.raw.as_ptr()) } {
            Ok(Self { raw: self.raw })
        } else {
            Err(-19)
        }
    }
    pub fn read(&mut self, offset: u64) -> Result<u32, i32> {
        let mut value = 0;
        status(unsafe { nv_rs_pci_read32(self.raw.as_ptr(), offset, &mut value) })?;
        Ok(value)
    }
    pub fn write(&mut self, offset: u64, value: u32) -> Result<(), i32> {
        status(unsafe { nv_rs_pci_write32(self.raw.as_ptr(), offset, value) })
    }
    /// Read-only process-context lookup for an existing Linux PCI function.
    /// Target references are released before return; no target BAR/config/DMA
    /// access or driver ownership change occurs. Removal of this lease fails.
    pub fn pci_function_present(&mut self, address: PciAddress) -> Result<bool, i32> {
        if address.domain > i32::MAX as u32 || address.slot > 31 || address.function > 7 {
            return Err(-22);
        }
        let mut present = false;
        status(unsafe {
            nv_rs_pci_function_present(
                self.raw.as_ptr(),
                address.domain,
                u32::from(address.bus),
                u32::from(address.slot),
                u32::from(address.function),
                &mut present,
            )
        })?;
        Ok(present)
    }
    /// Read an existing target's config dword without changing its ownership.
    /// None means no target; disconnected device and failed reads remain errors.
    pub fn read_function_config32(
        &mut self,
        address: PciAddress,
        offset: u32,
    ) -> Result<Option<u32>, i32> {
        if address.domain > i32::MAX as u32
            || address.slot > 31
            || address.function > 7
            || offset & 3 != 0
        {
            return Err(-22);
        }
        if offset > 0xffc {
            return Err(-34);
        }
        let mut value = 0;
        let result = unsafe {
            nv_rs_pci_read_config32(
                self.raw.as_ptr(),
                address.domain,
                u32::from(address.bus),
                u32::from(address.slot),
                u32::from(address.function),
                offset,
                &mut value,
            )
        };
        if result == -2 {
            return Ok(None);
        }
        status(result)?;
        Ok(Some(value))
    }
    /// Requires the caller to establish a chip/platform-supported width; the C
    /// domain refuses incompatible changes while any DMA context is alive.
    pub fn negotiate_dma(&mut self, bits: u32) -> Result<(), i32> {
        status(unsafe { nv_rs_pci_negotiate_dma(self.raw.as_ptr(), bits) })
    }
    /// # Safety
    /// Engine/IRQ ownership, DMA mappings and shutdown ordering must be valid
    /// before enabling bus mastering or disabling a device with pending work.
    pub unsafe fn bus_master(&mut self, enabled: bool) -> Result<(), i32> {
        unsafe { status(nv_rs_pci_bus_master(self.raw.as_ptr(), enabled)) }
    }
    /// # Safety
    /// Caller has quiesced all hardware work and interrupts. Existing DMA leases
    /// may perform cleanup, but subsequent MMIO/new DMA operations must fail.
    pub unsafe fn mark_removed(&mut self) {
        unsafe { nv_rs_pci_mark_removed(self.raw.as_ptr()) }
    }
    pub fn lease_pointer(&self) -> *mut c_void {
        self.raw.as_ptr()
    }
}
pub(crate) const ESTALE: i32 = -116;

pub(crate) fn boot_dma_invalidated(expected: u64, current: u64, revoked: bool) -> bool {
    revoked || current != expected
}

pub(crate) unsafe fn boot_dma_invalidated_for(pci: *mut c_void, generation: u64) -> bool {
    unsafe {
        let revoked = nv_rs_pci_is_suspend_dma_revoked(pci);
        boot_dma_invalidated(generation, nv_rs_pci_suspend_dma_gen(pci), revoked)
    }
}

#[derive(Default)]
pub(crate) struct BootBusMaster(bool);

impl BootBusMaster {
    pub(crate) fn may_be_enabled(&self) -> bool {
        self.0
    }

    fn record_enable(&mut self, rc: i32) -> Result<(), i32> {
        self.0 |= rc == 0 || rc == -5;
        status(rc)
    }

    pub(crate) unsafe fn enable(&mut self, pci: *mut c_void) -> Result<(), i32> {
        self.record_enable(unsafe { nv_rs_pci_bus_master(pci, true) })
    }

    pub(crate) unsafe fn confirm_disabled_for_gen(&mut self, pci: *mut c_void, suspend_gen: u64) -> Result<(), i32> {
        if self.0 {
            status(unsafe { nv_rs_pci_bus_master_disable_for_gen(pci, suspend_gen) })?;
            self.0 = false;
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn boot_bus_master_tracks_an_enable_with_failed_readback() {
    let mut bus_master = BootBusMaster::default();
    assert_eq!(bus_master.record_enable(-13), Err(-13));
    assert!(!bus_master.may_be_enabled());
    assert_eq!(bus_master.record_enable(-5), Err(-5));
    assert!(bus_master.may_be_enabled());
}

impl Drop for LinuxPci {
    fn drop(&mut self) {
        unsafe { nv_rs_pci_put(self.raw.as_ptr()) }
    }
}
impl RegisterReader for LinuxPci {
    type Error = i32;
    fn read32(&mut self, offset: u32) -> Result<u32, i32> {
        self.read(u64::from(offset))
    }
}
impl RegisterIo for LinuxPci {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.read(u64::from(offset)).map_err(|_| NvStatus(0xffff))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.write(u64::from(offset), value)
            .map_err(|_| NvStatus(0xffff))
    }
}

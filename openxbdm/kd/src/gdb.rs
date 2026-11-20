//! GDB remote serial protocol server backed by the kernel debugger.
//!
//! Every processor (hardware thread) is a GDB thread whose id is the
//! processor number plus one. A stop freezes all processors, and the kernel
//! serves requests on one of them; reading the registers of another
//! processor makes the kernel switch to it. The processor that reported
//! the stop resumes the console, so the server switches back to it first.
//!
//! A continue always resumes every processor. Stops the debugger cannot
//! expect, such as another processor running into a step breakpoint, are
//! handled without telling it (see `disposition`). One data watchpoint is
//! set in the data address breakpoint register of every processor (see
//! `watch`).
//!
//! While the console runs, its debug output and module loads reach the
//! debugger console as `O` packets.

mod arch;
mod connection;
mod disposition;
mod watch;

use std::io;
use std::marker::PhantomData;
use std::net::TcpStream;
use std::num::NonZeroUsize;
use std::sync::mpsc::Receiver;
use std::time::Duration;
use std::time::Instant;

use gdbstub::common::Signal;
use gdbstub::common::Tid;
use gdbstub::conn::Connection;
use gdbstub::conn::ConnectionExt;
use gdbstub::stub::DisconnectReason;
use gdbstub::stub::GdbStub;
use gdbstub::stub::GdbStubError;
use gdbstub::stub::MultiThreadStopReason;
use gdbstub::stub::run_blocking;
use gdbstub::target::Target;
use gdbstub::target::TargetError;
use gdbstub::target::TargetResult;
use gdbstub::target::ext::base::BaseOps;
use gdbstub::target::ext::base::multithread::MultiThreadBase;
use gdbstub::target::ext::base::multithread::MultiThreadResume;
use gdbstub::target::ext::base::multithread::MultiThreadResumeOps;
use gdbstub::target::ext::base::multithread::MultiThreadSchedulerLocking;
use gdbstub::target::ext::base::multithread::MultiThreadSchedulerLockingOps;
use gdbstub::target::ext::base::multithread::MultiThreadSingleStep;
use gdbstub::target::ext::base::multithread::MultiThreadSingleStepOps;
use gdbstub::target::ext::breakpoints::Breakpoints;
use gdbstub::target::ext::breakpoints::BreakpointsOps;
use gdbstub::target::ext::breakpoints::HwWatchpoint;
use gdbstub::target::ext::breakpoints::HwWatchpointOps;
use gdbstub::target::ext::breakpoints::SwBreakpoint;
use gdbstub::target::ext::breakpoints::SwBreakpointOps;
use gdbstub::target::ext::breakpoints::WatchKind;
use gdbstub::target::ext::thread_extra_info::ThreadExtraInfo;
use gdbstub::target::ext::thread_extra_info::ThreadExtraInfoOps;
use openxbdm_kd_core::NtStatus;
use openxbdm_kd_core::context::Context;
use openxbdm_kd_core::manipulate::ApiNumber;
use openxbdm_kd_core::manipulate::BreakpointHandle;
use openxbdm_kd_core::manipulate::ContinueDisposition;
use openxbdm_kd_core::manipulate::ControlSpaceOffset;
use openxbdm_kd_core::manipulate::MAX_PROCESSORS;
use openxbdm_kd_core::manipulate::Processor;

use crate::access;
use crate::client::KdClient;
use crate::error::KdError;
use crate::step;
use crate::step::BranchEffect;
use crate::step::BranchRegisters;
use crate::step::StepAction;
use crate::step::StepPlan;
use crate::stop::StopReport;
use crate::transport::DatagramTransport;

use self::connection::DebuggerConnection;
use self::disposition::Disposition;
use self::disposition::Judgement;
use self::disposition::Report;
use self::disposition::Step;
use self::watch::Dabr;
use self::watch::Watchpoint;

pub use self::arch::ContextRegisters;
pub use self::arch::Registers32;
pub use self::arch::Registers64;
pub use self::arch::Xenon32;
pub use self::arch::Xenon64;
pub use self::arch::XenonArch;
pub use self::arch::XenonIlp32;
pub use self::disposition::ProcessorSet;

/// Text for the debugger console.
pub type ConsoleText = Vec<u8>;

pub struct KdTarget<T, A>
where
    T: DatagramTransport,
    A: XenonArch,
{
    client: KdClient<T>,
    /// Processors the kernel reports.
    processors: u16,
    /// The processor that reported the stop the kernel waits in.
    home: Processor,

    /// Context of the processor the kernel serves requests on.
    context: Option<CachedContext>,

    breakpoints: Vec<InsertedBreakpoint>,
    /// Breakpoints at the successors of the step and the step-over.
    internal_breakpoints: Vec<InsertedBreakpoint>,
    watchpoint: Option<Watchpoint>,
    /// Data address breakpoint register of each processor while it runs.
    dabr: [DabrState; MAX_PROCESSORS as usize],
    load_stop: LoadStop,

    /// Resume actions collected from the debugger.
    resume_request: ResumeRequest,
    run: Run,
    /// The reported watchpoint stop. Its access has not run yet.
    watch_hit: Option<WatchHit>,
    pending: Pending,
    interrupt_requested: bool,

    console: Receiver<ConsoleText>,
    arch: PhantomData<A>,
}

struct CachedContext {
    processor: Processor,
    context: Context,
    dirty: bool,
}

impl<T, A> KdTarget<T, A>
where
    T: DatagramTransport,
    A: XenonArch,
{
    /// `client` must be stopped. `console` carries text for the debugger
    /// console.
    pub fn new(client: KdClient<T>, console: Receiver<ConsoleText>) -> Result<Self, KdError> {
        let stop = client.stop().ok_or(KdError::NotStopped)?;
        let home = stop.processor;
        let processors = u16::try_from(stop.number_processors)
            .ok()
            .filter(|processors| (1..=MAX_PROCESSORS).contains(processors))
            .ok_or(KdError::ProcessorCount {
                reported: stop.number_processors,
            })?;

        Ok(Self {
            client,
            processors,
            home,
            context: None,
            breakpoints: Vec::new(),
            internal_breakpoints: Vec::new(),
            watchpoint: None,
            dabr: [DabrState::Untouched; MAX_PROCESSORS as usize],
            load_stop: LoadStop::default(),
            resume_request: ResumeRequest::default(),
            run: Run::default(),
            watch_hit: None,
            pending: Pending::Stopped,
            interrupt_requested: false,
            console,
            arch: PhantomData,
        })
    }

    pub fn into_client(self) -> KdClient<T> {
        self.client
    }

    fn stop(&self) -> Result<&StopReport, KdError> {
        self.client.stop().ok_or(KdError::NotStopped)
    }

    /// Makes the kernel serve requests on `processor`, writing back the
    /// registers changed on the processor it leaves.
    fn switch_to(&mut self, processor: Processor) -> Result<(), KdError> {
        if self.stop()?.processor == processor {
            return Ok(());
        }

        self.flush_context()?;
        self.context = None;
        match self.client.switch_processor(processor) {
            // A refused switch repeats the report of the stop.
            Err(error @ KdError::SwitchRejected { .. }) => {
                self.note_kernel_removed()?;
                Err(error)
            }
            Err(error) => Err(error),
            Ok(()) => self.note_kernel_removed(),
        }
    }

    fn context(&mut self, processor: Processor) -> Result<&mut Context, KdError> {
        self.switch_to(processor)?;

        if self.context.is_none() {
            let context = self.client.read_context(processor)?;
            self.context = Some(CachedContext {
                processor,
                context,
                dirty: false,
            });
        }

        match self.context.as_mut() {
            Some(cached) => Ok(&mut cached.context),
            None => unreachable!("context loaded above"),
        }
    }

    fn mark_context_dirty(&mut self) {
        if let Some(cached) = self.context.as_mut() {
            cached.dirty = true;
        }
    }

    fn flush_context(&mut self) -> Result<(), KdError> {
        let Some(cached) = self.context.as_mut() else {
            return Ok(());
        };
        if !cached.dirty {
            return Ok(());
        }

        self.client
            .write_context(cached.processor, &cached.context)?;
        cached.dirty = false;

        Ok(())
    }

    fn read_word(&mut self, address: u32) -> Result<Option<u32>, KdError> {
        let mut word = [0u8; 4];
        let read = self.client.read_memory(u64::from(address), &mut word)?;

        Ok((read == 4).then(|| u32::from_be_bytes(word)))
    }

    fn is_inserted(&self, address: u32) -> bool {
        self.breakpoints
            .iter()
            .any(|inserted| inserted.address == address)
    }

    /// The current stop is a trap instruction the session did not insert.
    fn stopped_on_foreign_trap(&mut self) -> Result<bool, KdError> {
        let stop = self.stop()?;
        let is_breakpoint = stop
            .exception
            .is_some_and(|exception| exception.record.code == NtStatus::BREAKPOINT);
        let pc = stop.pc();

        if !is_breakpoint || self.is_inserted(pc) {
            return Ok(false);
        }

        Ok(self.read_word(pc)?.is_some_and(step::is_unconditional_trap))
    }

    /// Marks breakpoints inside the instruction bytes of the current stop
    /// report as removed: building a report (0x801b6618) removes them.
    fn note_kernel_removed(&mut self) -> Result<(), KdError> {
        /// Bytes at the program counter whose breakpoints a stop report removes.
        const REPORTED_INSTRUCTION_BYTES: u32 = 16;

        let pc = self.stop()?.pc();
        let reported = pc..pc.wrapping_add(REPORTED_INSTRUCTION_BYTES);

        for inserted in self
            .breakpoints
            .iter_mut()
            .chain(self.internal_breakpoints.iter_mut())
        {
            if reported.contains(&inserted.address) {
                inserted.handle = None;
            }
        }

        Ok(())
    }

    /// Takes in a new stop of the kernel.
    fn note_stop(&mut self) -> Result<StopReport, KdError> {
        self.context = None;
        self.note_kernel_removed()?;

        let stop = self.stop()?.clone();
        self.home = stop.processor;

        // The register can have a value from before the session.
        if watch::matched_data_address(&stop).is_some() {
            self.dabr[usize::from(stop.processor.0)] = DabrState::Unknown;
        }

        Ok(stop)
    }

    /// Where the processor the kernel serves resumes: the cached context's
    /// IAR, which a register write may have moved, else the reported
    /// program counter. The cache always belongs to that processor.
    fn resume_pc(&self) -> Result<u32, KdError> {
        match &self.context {
            Some(cached) => Ok(cached.context.iar()),
            None => Ok(self.stop()?.pc()),
        }
    }

    /// The instruction at the program counter of `processor` and how a step
    /// carries it out.
    fn plan_step(&mut self, processor: Processor) -> Result<(u32, StepAction), KdError> {
        let context = self.context(processor)?;
        let pc = context.iar();
        let registers = BranchRegisters {
            lr: context.lr(),
            ctr: context.ctr(),
            cr: context.cr(),
        };

        let Some(instruction) = self.read_word(pc)? else {
            return Err(KdError::ShortTransfer {
                api: ApiNumber::READ_VIRTUAL_MEMORY,
                requested: 4,
                actual: 0,
            });
        };

        Ok((pc, step::action(pc, instruction, registers)))
    }

    /// Moves `processor` past a branch by writing its register effects.
    fn apply_branch(&mut self, processor: Processor, effect: BranchEffect) -> Result<(), KdError> {
        let context = self.context(processor)?;
        context.set_iar(effect.next);
        if let Some(lr) = effect.lr {
            context.set_lr(lr);
        }
        if let Some(ctr) = effect.ctr {
            context.set_ctr(ctr);
        }
        self.mark_context_dirty();

        Ok(())
    }

    /// Inserts the breakpoints the run needs and removes the internal
    /// breakpoints it no longer needs. An instruction a processor stopped
    /// at and has yet to run keeps no breakpoint: where the processor that
    /// resumes the console stopped, if it resumes there, and the
    /// instructions the step and the step-over run. A processor resuming at
    /// a successor of another processor's step is the exception: it stops
    /// there again until the step is done.
    fn arm_breakpoints(&mut self) -> Result<(), KdError> {
        let resume_pc = self.resume_pc()?;
        let at_report = resume_pc == self.stop()?.pc();
        let home = self.home;
        let waits = self
            .run
            .step
            .is_some_and(|step| step.processor != home && step.successors.contains(resume_pc));
        let mut steps = [None::<Step>; 1 + MAX_PROCESSORS as usize];
        for (slot, step) in steps.iter_mut().zip(self.run.steps()) {
            *slot = Some(*step);
        }
        let home_held = (at_report && !waits).then_some(resume_pc);
        let is_held = |address: u32| {
            home_held == Some(address) || steps.iter().flatten().any(|step| step.origin == address)
        };

        for idx in 0..self.breakpoints.len() {
            let address = self.breakpoints[idx].address;
            if self.breakpoints[idx].handle.is_some() || is_held(address) {
                continue;
            }

            self.breakpoints[idx].handle = Some(self.client.add_breakpoint(u64::from(address))?);
        }

        let mut idx = 0;
        while idx < self.internal_breakpoints.len() {
            let InsertedBreakpoint { address, handle } = self.internal_breakpoints[idx];
            if self.run.is_successor(address) && !self.is_inserted(address) {
                idx += 1;
                continue;
            }

            if let Some(handle) = handle {
                self.client.remove_breakpoint(handle)?;
            }
            self.internal_breakpoints.swap_remove(idx);
        }

        for step in steps.iter().flatten() {
            for &address in step.successors.as_slice() {
                if is_held(address) || self.is_inserted(address) {
                    continue;
                }

                let existing = self
                    .internal_breakpoints
                    .iter()
                    .position(|inserted| inserted.address == address);
                match existing {
                    Some(idx) if self.internal_breakpoints[idx].handle.is_some() => {}
                    Some(idx) => {
                        let handle = self.client.add_breakpoint(u64::from(address))?;
                        self.internal_breakpoints[idx].handle = Some(handle);
                    }
                    None => {
                        let handle = self.client.add_breakpoint(u64::from(address))?;
                        self.internal_breakpoints.push(InsertedBreakpoint {
                            address,
                            handle: Some(handle),
                        });
                    }
                }
            }
        }

        Ok(())
    }

    /// Writes the data address breakpoint that each processor loads at the
    /// next continue: the watchpoint's, except for a processor that steps
    /// over an access the watchpoint matched. Returns the processors that
    /// keep another value.
    ///
    /// A processor that was stopped without a trap frame does not load the
    /// register, and refuses to serve the debugger.
    fn program_dabr(&mut self) -> Result<ProcessorSet, KdError> {
        let wanted = self.watchpoint.map(|watchpoint| watchpoint.dabr());
        let mut missing = ProcessorSet::default();

        for index in 0..self.processors {
            let processor = Processor(index);
            let value = if self.run.dabr_suppressed(processor) {
                None
            } else {
                wanted
            };

            let slot = usize::from(index);
            let current = self.dabr[slot];
            if current == DabrState::Loads(value)
                || (current == DabrState::Untouched && value.is_none())
            {
                continue;
            }

            match self.switch_to(processor) {
                Ok(()) => {}
                Err(KdError::SwitchRejected { .. }) => {
                    missing.insert(processor);
                    continue;
                }
                Err(error) => return Err(error),
            }

            // A write the kernel applies without a reply leaves the value
            // unknown.
            self.dabr[slot] = DabrState::Unknown;
            self.client.write_control_word(
                processor,
                ControlSpaceOffset::DABR,
                Dabr::register(value),
            )?;
            self.dabr[slot] = DabrState::Loads(value);
        }

        Ok(missing)
    }

    /// Breaks in, so that `missing` can load the data address breakpoint when
    /// the console resumes again.
    fn request_load_stop(&mut self, missing: ProcessorSet) -> Result<(), KdError> {
        let now = self.client.transport().now();
        self.load_stop.missing = missing;

        if missing == ProcessorSet::default() {
            // A request on its way still stops the console.
            if let Some(sent) = self.load_stop.sent.as_mut() {
                *sent = now;
            }
            return Ok(());
        }

        if self.load_stop.left == 0 {
            self.load_stop.sent = None;
            self.load_stop.untold = Some(missing);
            tracing::warn!(processors = %missing, "data address breakpoint not loaded");
            return Ok(());
        }

        self.load_stop.left -= 1;
        self.load_stop.sent = Some(now);
        self.client.break_in()
    }

    /// Repeats a break-in that the kernel did not answer.
    fn repeat_load_stop(&mut self) -> Result<(), KdError> {
        const TIMEOUT: Duration = Duration::from_secs(2);

        let now = self.client.transport().now();
        let is_due = self
            .load_stop
            .sent
            .is_some_and(|sent| now.saturating_duration_since(sent) >= TIMEOUT);
        if !is_due {
            return Ok(());
        }

        if self.load_stop.missing == ProcessorSet::default() {
            self.load_stop.sent = None;
            return Ok(());
        }

        self.request_load_stop(self.load_stop.missing)
    }

    /// Whether `stop` is the break-in of [`Self::request_load_stop`].
    fn take_load_stop(&mut self, stop: &StopReport) -> bool {
        self.load_stop.sent.is_some()
            && disposition::is_break_in(stop)
            && self.load_stop.sent.take().is_some()
    }

    /// Returns to the processor that reported the stop, arms the run and
    /// lets the console run. A trap instruction the session did not insert
    /// is stepped over unless the processor already resumes elsewhere: the
    /// kernel resumes at the trap otherwise.
    fn resume_from_home(&mut self, disposition: ContinueDisposition) -> Result<(), KdError> {
        // Each switch removes breakpoints, so this comes first.
        let missing = self.program_dabr()?;
        self.switch_to(self.home)?;

        let at_report = self.resume_pc()? == self.stop()?.pc();
        if at_report && self.stopped_on_foreign_trap()? {
            let home = self.home;
            let context = self.context(home)?;
            let next = context.iar().wrapping_add(4);
            context.set_iar(next);
            self.mark_context_dirty();
        }

        self.arm_breakpoints()?;
        self.flush_context()?;
        self.context = None;

        self.client.resume(disposition)?;
        self.pending = Pending::Running;

        self.request_load_stop(missing)
    }

    fn begin_step(
        &mut self,
        processor: Processor,
        disposition: ContinueDisposition,
        watch_hit: Option<WatchHit>,
    ) -> Result<(), KdError> {
        let (pc, action) = self.plan_step(processor)?;

        match action {
            StepAction::Branch(effect) => {
                self.apply_branch(processor, effect)?;
                self.pending = Pending::StepDone(processor);
            }
            StepAction::Plan(StepPlan::SkipTrap { next }) => {
                self.context(processor)?.set_iar(next);
                self.mark_context_dirty();
                self.pending = Pending::StepDone(processor);
            }
            StepAction::Plan(StepPlan::Run(successors)) => {
                let dabr_suppressed =
                    self.watchpoint.is_some() && watch_hit == Some(WatchHit { processor, pc });
                self.run.step = Some(Step {
                    processor,
                    origin: pc,
                    successors,
                    dabr_suppressed,
                });
                self.resume_from_home(disposition)?;
            }
        }

        Ok(())
    }

    /// Removes the internal breakpoints once the debugger is told of a
    /// stop.
    fn end_run(&mut self) -> Result<(), KdError> {
        self.run = Run::default();

        while let Some(inserted) = self.internal_breakpoints.pop() {
            let Some(handle) = inserted.handle else {
                continue;
            };

            if let Err(error) = self.client.remove_breakpoint(handle) {
                self.internal_breakpoints.push(inserted);
                return Err(error);
            }
        }

        Ok(())
    }

    /// Handles the kernel's new stop. Returns the stop the debugger is
    /// told, or `None` when the console was resumed without telling it.
    fn handle_stop(&mut self) -> Result<Option<MultiThreadStopReason<u64>>, KdError> {
        let stop = self.note_stop()?;
        let processor = stop.processor;
        let pc = stop.pc();

        // It interrupted the processor anywhere, so its step-over goes on.
        if self.take_load_stop(&stop) && !self.interrupt_requested {
            self.resume_from_home(ContinueDisposition::Handled)?;
            return Ok(None);
        }

        self.run.end_step_over(processor);

        let access = match stop.instruction() {
            Some(instruction)
                if self.watchpoint.is_some() && watch::matched_data_address(&stop).is_some() =>
            {
                let context = self.context(processor)?;
                access::storage_access(instruction, context)
            }
            _ => None,
        };

        let disposition = disposition::judge(&Judgement {
            stop: &stop,
            breakpoint: self.is_inserted(pc),
            internal: self.run.is_successor(pc),
            step: self.run.step.as_ref(),
            resumed: self.run.resumed,
            interrupt_requested: self.interrupt_requested,
            watchpoint: self.watchpoint,
            access,
        });
        tracing::debug!(processor = processor.0, pc, ?disposition, "stop");

        match disposition {
            Disposition::Report(report) => {
                self.end_run()?;
                self.interrupt_requested = false;
                self.pending = Pending::Stopped;

                Ok(Some(self.stop_reason(processor, pc, report)))
            }
            Disposition::StepOver {
                successors,
                dabr_suppressed,
            } => {
                self.run.start_step_over(Step {
                    processor,
                    origin: pc,
                    successors,
                    dabr_suppressed,
                });
                self.resume_from_home(ContinueDisposition::Handled)?;

                Ok(None)
            }
            Disposition::Branch(effect) => {
                self.apply_branch(processor, effect)?;
                self.resume_from_home(ContinueDisposition::Handled)?;

                Ok(None)
            }
            Disposition::Hold | Disposition::Resume => {
                self.resume_from_home(ContinueDisposition::Handled)?;

                Ok(None)
            }
        }
    }

    fn stop_reason(
        &mut self,
        processor: Processor,
        pc: u32,
        report: Report,
    ) -> MultiThreadStopReason<u64> {
        let tid = thread_id(processor);

        match report {
            Report::Breakpoint => MultiThreadStopReason::SwBreak(tid),
            Report::StepDone => MultiThreadStopReason::SignalWithThread {
                tid,
                signal: Signal::SIGTRAP,
            },
            Report::Watch { kind, address } => {
                self.watch_hit = Some(WatchHit { processor, pc });
                MultiThreadStopReason::Watch {
                    tid,
                    kind,
                    addr: u64::from(address),
                }
            }
            Report::Signal(signal) => MultiThreadStopReason::SignalWithThread { tid, signal },
        }
    }

    /// Removes session breakpoints and the watchpoint and lets the console
    /// run. Called when the debugger detaches or the connection ends.
    pub fn release(&mut self) -> Result<(), KdError> {
        // A stop that arrives while the debugger goes away, or that this
        // waits for, was never translated; it decides where the console
        // resumes.
        let unreported = self.pending == Pending::Running;

        if self.client.stop().is_none() {
            // A break-in request that reaches a stopped kernel is latched and
            // stops it again after the continue, so wait for a pending stop
            // first.
            if !self.client.wait_for_stop(Duration::from_millis(1200))? {
                self.client.break_in()?;

                if !self.client.wait_for_stop(Duration::from_secs(5))? {
                    return Err(KdError::Timeout {
                        waiting_for: "stop for detach",
                        seconds: 5,
                    });
                }
            }
        }

        if unreported {
            self.pending = Pending::Stopped;
            self.note_stop()?;
        }

        // The console must run even when a removal fails.
        self.run = Run::default();
        self.watchpoint = None;
        self.watch_hit = None;
        let internal_breakpoints = std::mem::take(&mut self.internal_breakpoints);
        let breakpoints = std::mem::take(&mut self.breakpoints);
        for inserted in internal_breakpoints.into_iter().chain(breakpoints) {
            let Some(handle) = inserted.handle else {
                continue;
            };

            if let Err(error) = self.client.remove_breakpoint(handle) {
                tracing::warn!(%error, address = inserted.address, "breakpoint removal failed");
            }
        }

        self.load_stop.left = LoadStop::LIMIT;
        if let Err(error) = self.resume_from_home(ContinueDisposition::Handled) {
            if self.client.stop().is_some() {
                self.client.resume(ContinueDisposition::Handled)?;
            }
            return Err(error);
        }

        self.continue_late_stops()
    }

    /// Continues stops that were on their way when the console resumed:
    /// processors that ran into a session breakpoint before its removal
    /// report afterwards, and the kernel then waits for a host. Processors
    /// that keep the watchpoint are stopped again. Returns once no stop
    /// arrives for longer than the kernel retransmission interval. Fails when
    /// a processor keeps the watchpoint or the stops do not end; the console
    /// runs then as well.
    fn continue_late_stops(&mut self) -> Result<(), KdError> {
        const QUIET: Duration = Duration::from_millis(1500);
        const LIMIT: Duration = Duration::from_secs(30);

        let deadline = self.client.transport().now() + LIMIT;
        let mut is_quiet = false;
        while !is_quiet && self.client.transport().now() < deadline {
            if !self.client.wait_for_stop(QUIET)? {
                is_quiet = self.load_stop.sent.is_none();
                self.repeat_load_stop()?;
                continue;
            }

            let stop = self.note_stop()?;
            self.take_load_stop(&stop);
            let disposition = disposition::after_release(&stop);
            tracing::info!(
                processor = stop.processor.0,
                pc = stop.pc(),
                ?disposition,
                "continuing a stop after the session"
            );
            self.resume_from_home(disposition)?;
        }

        let processors = self.load_stop.missing;
        if processors != ProcessorSet::default() {
            return Err(KdError::WatchpointKept { processors });
        }
        if !is_quiet {
            return Err(KdError::StopsAfterRelease {
                seconds: LIMIT.as_secs(),
            });
        }

        Ok(())
    }

    /// Sends pending console text to the debugger.
    fn forward_console(&mut self, conn: &mut DebuggerConnection) -> io::Result<()> {
        if let Some(processors) = self.load_stop.untold.take() {
            let text = format!("the watchpoint did not change on processors {processors}\n");
            write_console_packets(conn, text.as_bytes())?;
        }
        while let Ok(text) = self.console.try_recv() {
            write_console_packets(conn, &text)?;
        }

        Ok(())
    }
}

impl<T, A> Target for KdTarget<T, A>
where
    T: DatagramTransport,
    A: XenonArch,
{
    type Arch = A;
    type Error = KdError;

    fn base_ops(&mut self) -> BaseOps<'_, Self::Arch, Self::Error> {
        BaseOps::MultiThread(self)
    }

    fn support_breakpoints(&mut self) -> Option<BreakpointsOps<'_, Self>> {
        Some(self)
    }
}

impl<T, A> MultiThreadBase for KdTarget<T, A>
where
    T: DatagramTransport,
    A: XenonArch,
{
    fn read_registers(&mut self, regs: &mut A::Registers, tid: Tid) -> TargetResult<(), Self> {
        let processor = self.processor_of(tid)?;
        let context = self.context(processor).map_err(fatal::<T, A>)?;
        regs.load(context);

        Ok(())
    }

    fn write_registers(&mut self, regs: &A::Registers, tid: Tid) -> TargetResult<(), Self> {
        let processor = self.processor_of(tid)?;
        let context = self.context(processor).map_err(fatal::<T, A>)?;
        regs.store(context);
        self.mark_context_dirty();

        Ok(())
    }

    fn read_addrs(
        &mut self,
        start_addr: u64,
        data: &mut [u8],
        _tid: Tid,
    ) -> TargetResult<usize, Self> {
        match self.client.read_memory(start_addr, data) {
            Ok(0) => Err(TargetError::NonFatal),
            Ok(read) => Ok(read),
            Err(error) => Err(fatal::<T, A>(error)),
        }
    }

    fn write_addrs(&mut self, start_addr: u64, data: &[u8], _tid: Tid) -> TargetResult<(), Self> {
        match self.client.write_memory(start_addr, data) {
            Ok(()) => Ok(()),
            Err(KdError::ShortTransfer { .. }) => Err(TargetError::NonFatal),
            Err(error) => Err(fatal::<T, A>(error)),
        }
    }

    fn list_active_threads(
        &mut self,
        thread_is_active: &mut dyn FnMut(Tid),
    ) -> Result<(), Self::Error> {
        // The first thread answers the debugger's first stop query.
        thread_is_active(thread_id(self.home));
        for processor in (0..self.processors).filter(|processor| *processor != self.home.0) {
            thread_is_active(thread_id(Processor(processor)));
        }

        Ok(())
    }

    fn support_resume(&mut self) -> Option<MultiThreadResumeOps<'_, Self>> {
        Some(self)
    }

    fn support_thread_extra_info(&mut self) -> Option<ThreadExtraInfoOps<'_, Self>> {
        Some(self)
    }
}

impl<T, A> KdTarget<T, A>
where
    T: DatagramTransport,
    A: XenonArch,
{
    fn processor_of(&self, tid: Tid) -> TargetResult<Processor, Self> {
        self.thread_processor(tid)
            .map_err(|_| TargetError::NonFatal)
    }

    fn thread_processor(&self, tid: Tid) -> Result<Processor, KdError> {
        u16::try_from(tid.get() - 1)
            .ok()
            .filter(|processor| *processor < self.processors)
            .map(Processor)
            .ok_or(KdError::NoSuchProcessor { thread: tid.get() })
    }

    /// Only the processor that reported the stop holds an exception, so
    /// only its signal decides the continue disposition.
    fn note_resume_signal(&mut self, tid: Tid, signal: Option<Signal>) {
        if tid == thread_id(self.home) {
            self.resume_request.signal = signal;
        }
    }
}

impl<T, A> ThreadExtraInfo for KdTarget<T, A>
where
    T: DatagramTransport,
    A: XenonArch,
{
    fn thread_extra_info(&self, tid: Tid, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let text = format!("processor {}", tid.get() - 1);
        let length = text.len().min(buf.len());
        buf[..length].copy_from_slice(&text.as_bytes()[..length]);

        Ok(length)
    }
}

impl<T, A> MultiThreadResume for KdTarget<T, A>
where
    T: DatagramTransport,
    A: XenonArch,
{
    fn resume(&mut self) -> Result<(), Self::Error> {
        let request = std::mem::take(&mut self.resume_request);

        // A signal the debugger passes back is an exception left to the
        // kernel's exception dispatch.
        let disposition = match request.signal {
            None | Some(Signal::SIGTRAP) | Some(Signal::SIGINT) => ContinueDisposition::Handled,
            Some(_) => ContinueDisposition::NotHandled,
        };

        let mut resumed = if request.scheduler_locked {
            request.continued
        } else {
            ProcessorSet::first(self.processors)
        };
        if let Some(processor) = request.step {
            resumed.insert(processor);
        }
        self.run = Run {
            resumed,
            step: None,
            step_overs: Vec::new(),
        };
        self.load_stop.left = LoadStop::LIMIT;
        let watch_hit = self.watch_hit.take();

        if let Some(processor) = request.step {
            return self.begin_step(processor, disposition, watch_hit);
        }

        // Resumed at the access its watchpoint matched, the processor would
        // match again at once; it runs the access with the watchpoint off.
        // An instruction replaced by a trap, and a branch, make no access.
        if let Some(hit) = watch_hit
            && self.watchpoint.is_some()
        {
            let (pc, action) = self.plan_step(hit.processor)?;
            if let StepAction::Plan(StepPlan::Run(successors)) = action
                && pc == hit.pc
            {
                self.run.start_step_over(Step {
                    processor: hit.processor,
                    origin: pc,
                    successors,
                    dabr_suppressed: true,
                });
            }
        }

        self.resume_from_home(disposition)
    }

    fn clear_resume_actions(&mut self) -> Result<(), Self::Error> {
        self.resume_request = ResumeRequest::default();

        Ok(())
    }

    fn set_resume_action_continue(
        &mut self,
        tid: Tid,
        signal: Option<Signal>,
    ) -> Result<(), Self::Error> {
        let processor = self.thread_processor(tid)?;
        self.resume_request.continued.insert(processor);
        self.note_resume_signal(tid, signal);

        Ok(())
    }

    fn support_single_step(&mut self) -> Option<MultiThreadSingleStepOps<'_, Self>> {
        Some(self)
    }

    fn support_scheduler_locking(&mut self) -> Option<MultiThreadSchedulerLockingOps<'_, Self>> {
        Some(self)
    }
}

/// The kernel resumes every processor on a continue, so processors the
/// debugger leaves stopped run as well. Their stops at the session's
/// breakpoints and watchpoint are passed over without telling the debugger.
impl<T, A> MultiThreadSchedulerLocking for KdTarget<T, A>
where
    T: DatagramTransport,
    A: XenonArch,
{
    fn set_resume_action_scheduler_lock(&mut self) -> Result<(), Self::Error> {
        self.resume_request.scheduler_locked = true;

        Ok(())
    }
}

impl<T, A> MultiThreadSingleStep for KdTarget<T, A>
where
    T: DatagramTransport,
    A: XenonArch,
{
    fn set_resume_action_step(
        &mut self,
        tid: Tid,
        signal: Option<Signal>,
    ) -> Result<(), Self::Error> {
        let processor = self.thread_processor(tid)?;
        self.note_resume_signal(tid, signal);
        self.resume_request.step = Some(processor);

        Ok(())
    }
}

impl<T, A> Breakpoints for KdTarget<T, A>
where
    T: DatagramTransport,
    A: XenonArch,
{
    fn support_sw_breakpoint(&mut self) -> Option<SwBreakpointOps<'_, Self>> {
        Some(self)
    }

    fn support_hw_watchpoint(&mut self) -> Option<HwWatchpointOps<'_, Self>> {
        Some(self)
    }
}

impl<T, A> SwBreakpoint for KdTarget<T, A>
where
    T: DatagramTransport,
    A: XenonArch,
{
    fn add_sw_breakpoint(&mut self, addr: u64, _kind: usize) -> TargetResult<bool, Self> {
        let address = instruction_address(addr);
        if self.is_inserted(address) {
            return Ok(true);
        }

        match self.client.add_breakpoint(u64::from(address)) {
            Ok(handle) => {
                self.breakpoints.push(InsertedBreakpoint {
                    address,
                    handle: Some(handle),
                });
                Ok(true)
            }
            Err(KdError::BreakpointRejected { .. } | KdError::UnalignedBreakpoint { .. }) => {
                Ok(false)
            }
            Err(error) => Err(fatal::<T, A>(error)),
        }
    }

    fn remove_sw_breakpoint(&mut self, addr: u64, _kind: usize) -> TargetResult<bool, Self> {
        let address = instruction_address(addr);
        let Some(position) = self
            .breakpoints
            .iter()
            .position(|inserted| inserted.address == address)
        else {
            return Ok(false);
        };

        let inserted = self.breakpoints.remove(position);
        if let Some(handle) = inserted.handle {
            self.client
                .remove_breakpoint(handle)
                .map_err(fatal::<T, A>)?;
        }

        Ok(true)
    }
}

/// One watchpoint, written to the processors when the console resumes.
/// A range the register cannot cover, or a second watchpoint, is refused.
impl<T, A> HwWatchpoint for KdTarget<T, A>
where
    T: DatagramTransport,
    A: XenonArch,
{
    fn add_hw_watchpoint(
        &mut self,
        addr: u64,
        len: u64,
        kind: WatchKind,
    ) -> TargetResult<bool, Self> {
        if self.watchpoint.is_some() {
            return Ok(false);
        }

        self.watchpoint = Watchpoint::new(addr, len, kind);

        Ok(self.watchpoint.is_some())
    }

    fn remove_hw_watchpoint(
        &mut self,
        addr: u64,
        len: u64,
        kind: WatchKind,
    ) -> TargetResult<bool, Self> {
        let Some(watchpoint) = Watchpoint::new(addr, len, kind) else {
            return Ok(false);
        };
        if self.watchpoint != Some(watchpoint) {
            return Ok(false);
        }

        self.watchpoint = None;

        Ok(true)
    }
}

pub enum KdEventLoop<T, A> {
    #[doc(hidden)]
    Unused(std::convert::Infallible, PhantomData<(T, A)>),
}

impl<T, A> run_blocking::BlockingEventLoop for KdEventLoop<T, A>
where
    T: DatagramTransport,
    A: XenonArch,
{
    type Target = KdTarget<T, A>;
    type Connection = DebuggerConnection;
    type StopReason = MultiThreadStopReason<u64>;

    fn wait_for_stop_reason(
        target: &mut KdTarget<T, A>,
        conn: &mut DebuggerConnection,
    ) -> Result<
        run_blocking::Event<Self::StopReason>,
        run_blocking::WaitForStopReasonError<KdError, io::Error>,
    > {
        use run_blocking::WaitForStopReasonError as WaitError;

        /// How long one wait for a stop blocks before checking the GDB connection.
        const POLL_SLICE: Duration = Duration::from_millis(50);

        loop {
            match target.pending {
                Pending::StepDone(processor) => {
                    target.pending = Pending::Stopped;
                    return Ok(run_blocking::Event::TargetStopped(
                        MultiThreadStopReason::SignalWithThread {
                            tid: thread_id(processor),
                            signal: Signal::SIGTRAP,
                        },
                    ));
                }
                Pending::Stopped => {
                    if let Some(reason) = target.handle_stop().map_err(WaitError::Target)? {
                        return Ok(run_blocking::Event::TargetStopped(reason));
                    }
                }
                // The target runs; poll the kernel and the connection below.
                Pending::Running => {}
            }

            target.repeat_load_stop().map_err(WaitError::Target)?;
            let stopped = target
                .client
                .wait_for_stop(POLL_SLICE)
                .map_err(WaitError::Target)?;

            // The stop is handled before anything can fail on the
            // connection, so that release resumes from the right processor.
            let reason = if stopped {
                target.handle_stop().map_err(WaitError::Target)?
            } else {
                None
            };
            target
                .forward_console(conn)
                .map_err(WaitError::Connection)?;

            if let Some(reason) = reason {
                return Ok(run_blocking::Event::TargetStopped(reason));
            }

            if conn.peek().map_err(WaitError::Connection)?.is_some() {
                let byte = conn.read().map_err(WaitError::Connection)?;
                return Ok(run_blocking::Event::IncomingData(byte));
            }
        }
    }

    fn on_interrupt(target: &mut KdTarget<T, A>) -> Result<Option<Self::StopReason>, KdError> {
        // A break-in that reaches a stopped kernel is latched and stops it
        // again after the next continue, so a stop already on its way is
        // awaited first. Longer than the kernel retransmission interval.
        const PENDING_STOP_WAIT: Duration = Duration::from_millis(1200);

        if target.client.stop().is_none() && !target.client.wait_for_stop(PENDING_STOP_WAIT)? {
            target.client.break_in()?;
        }
        target.interrupt_requested = true;

        Ok(None)
    }
}

/// Resume actions of one resume request.
#[derive(Debug, Default)]
struct ResumeRequest {
    step: Option<Processor>,
    /// Processors continued by name.
    continued: ProcessorSet,
    /// Processors not named stay stopped.
    scheduler_locked: bool,
    signal: Option<Signal>,
}

/// What the console runs for, from a resume until the debugger is told of a
/// stop.
#[derive(Debug, Default)]
struct Run {
    /// Processors the debugger resumed; only their stops are reported.
    resumed: ProcessorSet,
    /// The step the debugger requested.
    step: Option<Step>,
    /// Processors passing over stops the debugger is not told of, at most
    /// one each.
    step_overs: Vec<Step>,
}

impl Run {
    fn steps(&self) -> impl Iterator<Item = &Step> {
        self.step.iter().chain(self.step_overs.iter())
    }

    /// A step-over whose successor is the new one's instruction is dropped:
    /// that instruction keeps no breakpoint until its processor ran it, so
    /// the older step-over would never end. Dropping one is safe, since the
    /// breakpoint at its instruction catches its processor again if it had
    /// not run the instruction yet.
    fn start_step_over(&mut self, step: Step) {
        self.step_overs.retain(|other| {
            other.processor != step.processor && !other.successors.contains(step.origin)
        });
        self.step_overs.push(step);
    }

    /// Any stop of a processor ends its step-over: it reached a successor,
    /// or something else stopped it before or after it ran the instruction.
    /// The breakpoint at the instruction catches it again if it had not.
    fn end_step_over(&mut self, processor: Processor) {
        self.step_overs.retain(|step| step.processor != processor);
    }

    fn is_successor(&self, address: u32) -> bool {
        self.steps().any(|step| step.successors.contains(address))
    }

    fn dabr_suppressed(&self, processor: Processor) -> bool {
        self.steps()
            .any(|step| step.processor == processor && step.dabr_suppressed)
    }
}

/// Break-ins that let processors load the data address breakpoint.
#[derive(Debug, Default)]
struct LoadStop {
    /// Requests until the debugger resumes the console again.
    left: u8,
    /// When the request was sent that no stop has answered.
    sent: Option<Instant>,
    /// Processors that keep an earlier value.
    missing: ProcessorSet,
    /// Processors that did not load the value, until the debugger is told.
    untold: Option<ProcessorSet>,
}

impl LoadStop {
    /// A processor is without a trap frame for moments only.
    const LIMIT: u8 = 16;
}

/// The data address breakpoint register of a processor.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum DabrState {
    /// Not written by the session.
    Untouched,
    /// Another value than the session wrote.
    Unknown,
    /// Loaded when the processor leaves the debugger.
    Loads(Option<Dabr>),
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct WatchHit {
    processor: Processor,
    /// The instruction whose access matched.
    pc: u32,
}

/// What the target does when gdbstub next waits for a stop.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Pending {
    /// The kernel is stopped at a stop not yet handled.
    Stopped,
    Running,
    /// A step of this processor that completed without running.
    StepDone(Processor),
}

#[derive(Debug, Copy, Clone)]
struct InsertedBreakpoint {
    address: u32,
    /// `None` once the kernel removed the breakpoint itself: building a
    /// stop report (0x801b6618) removes every breakpoint in the reported
    /// instruction bytes.
    handle: Option<BreakpointHandle>,
}

/// Serves one debugger on `stream`. The caller releases the console
/// afterwards ([`KdTarget::release`]).
pub fn serve<T, A>(
    target: &mut KdTarget<T, A>,
    stream: TcpStream,
) -> Result<DisconnectReason, GdbStubError<KdError, io::Error>>
where
    T: DatagramTransport,
    A: XenonArch,
{
    let gdb = GdbStub::new(DebuggerConnection::new(stream));

    gdb.run_blocking::<KdEventLoop<T, A>>(target)
}

fn thread_id(processor: Processor) -> Tid {
    match NonZeroUsize::new(usize::from(processor.0) + 1) {
        Some(tid) => tid,
        None => unreachable!("a processor number plus one is nonzero"),
    }
}

/// Instruction addresses are 32-bit effective addresses; the kernel
/// reports them sign-extended and a 64-bit debugger may pass either form.
fn instruction_address(address: u64) -> u32 {
    address as u32
}

/// Writes `text` as console output packets (`O` followed by hex digits).
fn write_console_packets(conn: &mut DebuggerConnection, text: &[u8]) -> io::Result<()> {
    /// Text bytes per packet; well below the packet size the stub reports.
    const CHUNK: usize = 256;
    const HEX: &[u8; 16] = b"0123456789abcdef";

    for chunk in text.chunks(CHUNK) {
        let mut packet = Vec::with_capacity(chunk.len() * 2 + 5);
        packet.extend_from_slice(b"$O");
        for &byte in chunk {
            packet.push(HEX[usize::from(byte >> 4)]);
            packet.push(HEX[usize::from(byte & 0xf)]);
        }

        let checksum = packet[1..]
            .iter()
            .fold(0u8, |sum, &byte| sum.wrapping_add(byte));
        packet.push(b'#');
        packet.push(HEX[usize::from(checksum >> 4)]);
        packet.push(HEX[usize::from(checksum & 0xf)]);

        conn.write_all(&packet)?;
    }

    conn.flush()
}

fn fatal<T, A>(error: KdError) -> TargetError<<KdTarget<T, A> as Target>::Error>
where
    T: DatagramTransport,
    A: XenonArch,
{
    match error {
        // The processor waits without a trap frame and has no context.
        KdError::SwitchRejected { .. } => TargetError::NonFatal,
        error => TargetError::Fatal(error),
    }
}

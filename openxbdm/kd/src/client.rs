//! Blocking kernel debugger client.

use std::net::SocketAddr;
use std::time::Duration;
use std::time::Instant;

use openxbdm_kd_core::NtStatus;
use openxbdm_kd_core::context::CONTEXT_LEN;
use openxbdm_kd_core::context::Context;
use openxbdm_kd_core::context::context_chunks;
use openxbdm_kd_core::manipulate::BreakpointHandle;
use openxbdm_kd_core::manipulate::ContinueDisposition;
use openxbdm_kd_core::manipulate::ControlSpaceOffset;
use openxbdm_kd_core::manipulate::Processor;
use openxbdm_kd_core::manipulate::Request;
use openxbdm_kd_core::manipulate::Version;
use openxbdm_kd_core::packet::BREAK_IN;
use openxbdm_kd_core::packet::MAX_DATAGRAM_LEN;
use openxbdm_kd_core::session::REPEAT_INTERVAL;

use crate::error::KdError;
use crate::follow::Follower;
use crate::follow::Handling;
use crate::follow::Target;
use crate::host_files::HostFiles;
use crate::link::Incoming;
use crate::link::Link;
use crate::link::Notification;
use crate::link::NotifyFn;
use crate::link::Outbox;
use crate::link::OwnedReply;
use crate::ops;
use crate::resend::Resend;
use crate::step;
use crate::stop::StopReport;
use crate::transport::DatagramTransport;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Receives every exchanged datagram with the address of its peer, and what
/// other peers send while the client follows the target.
pub type TraceFn = Box<dyn FnMut(Direction, SocketAddr, &[u8]) + Send>;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Direction {
    Sent,
    Received,
}

/// The wait for the next kernel after the target ended.
enum NextKernel {
    NotDue,
    DueSince(Instant),
    ReportedMissing,
}

pub struct KdClient<T>
where
    T: DatagramTransport,
{
    transport: T,
    began: Instant,
    link: Link,
    resend: Resend,
    follower: Option<Follower>,
    next_kernel: NextKernel,
    trace: Option<TraceFn>,
    buffer: Box<[u8; MAX_DATAGRAM_LEN]>,
}

impl<T> KdClient<T>
where
    T: DatagramTransport,
{
    pub fn new(transport: T) -> Self {
        let now = transport.now();
        let link = Link::new(transport.target());

        Self {
            transport,
            began: now,
            link,
            resend: Resend::new(now),
            follower: None,
            next_kernel: NextKernel::NotDue,
            trace: None,
            buffer: Box::new([0; MAX_DATAGRAM_LEN]),
        }
    }

    pub fn set_notify(&mut self, notify: NotifyFn) {
        self.link.notify = Some(notify);
    }

    /// Serves the kernel's host file requests from `files`. Without it
    /// every request is answered as not found.
    pub fn set_host_files(&mut self, files: HostFiles) {
        self.link.files = files;
    }

    /// Image names whose load-symbols event is kept as a stop, so the image
    /// can be inspected and patched before it runs.
    pub fn set_hold_loads(&mut self, names: Vec<String>) {
        self.link.hold_loads = names;
    }

    /// Continues with the kernels that the console starts later, also at
    /// another address, if its hardware address is known. Each kernel requests
    /// its address anew: DHCP may answer the second kernel of a boot and not
    /// the first, which then used an APIPA address.
    pub fn follow_target(&mut self) {
        self.follower = Some(Follower::new(self.transport.now()));
    }

    pub fn set_trace(&mut self, trace: TraceFn) {
        self.trace = Some(trace);
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// The stop the kernel is waiting in, if any.
    pub fn stop(&self) -> Option<&StopReport> {
        self.link.stop.as_ref()
    }

    fn transmit(&mut self, datagram: &[u8]) -> Result<(), KdError> {
        self.transmit_to(datagram, self.transport.target())
    }

    fn transmit_to(&mut self, datagram: &[u8], address: SocketAddr) -> Result<(), KdError> {
        if let Some(trace) = self.trace.as_mut() {
            trace(Direction::Sent, address, datagram);
        }

        self.transport.send_to(datagram, address)?;

        Ok(())
    }

    fn flush(&mut self, outbox: Outbox) -> Result<(), KdError> {
        if let Some(control) = outbox.control {
            self.transmit(&control)?;
        }

        if outbox.outstanding {
            self.retransmit()?;
        }

        Ok(())
    }

    fn retransmit(&mut self) -> Result<(), KdError> {
        let Self {
            transport,
            link,
            resend,
            trace,
            ..
        } = self;

        let Some(datagram) = link.session.retransmission() else {
            return Ok(());
        };

        resend.sent(transport.now());
        if let Some(trace) = trace.as_mut() {
            trace(Direction::Sent, transport.target(), datagram);
        }
        transport.send_to(datagram, transport.target())?;

        Ok(())
    }

    /// Requests a break-in. The kernel stops at its next poll and sends an
    /// exception state change.
    pub fn break_in(&mut self) -> Result<(), KdError> {
        self.transmit(&BREAK_IN)
    }

    /// Receives and handles one datagram, and sends what is due again.
    fn pump(&mut self, timeout: Duration) -> Result<Option<Incoming>, KdError> {
        let received = self.transport.recv(&mut self.buffer[..], timeout)?;
        let incoming = match received {
            Some((length, source)) => self.handle_datagram(length, source)?,
            None => None,
        };

        let now = self.transport.now();
        if self.link.session.outstanding().is_some() && self.resend.is_due(now) {
            self.retransmit()?;
        }
        self.report_missing_kernel(now);

        Ok(incoming)
    }

    /// Reports once that no kernel followed the one that ended. A kernel that
    /// does not find the host at its start opens every file from its own
    /// devices, and nothing else shows it.
    fn report_missing_kernel(&mut self, now: Instant) {
        /// Development kits were heard again after 2 to 15 s.
        const LONGEST_START: Duration = Duration::from_secs(20);

        self.next_kernel = match self.next_kernel {
            _ if !self.link.ended => NextKernel::NotDue,
            NextKernel::NotDue => NextKernel::DueSince(now),
            NextKernel::DueSince(end) if now.saturating_duration_since(end) >= LONGEST_START => {
                self.link.notify(Notification::KernelMissing(LONGEST_START));
                NextKernel::ReportedMissing
            }
            NextKernel::DueSince(end) => NextKernel::DueSince(end),
            NextKernel::ReportedMissing => NextKernel::ReportedMissing,
        };
    }

    /// Handles the datagram in the buffer.
    fn handle_datagram(
        &mut self,
        length: usize,
        source: SocketAddr,
    ) -> Result<Option<Incoming>, KdError> {
        let now = self.transport.now();
        let clock = now.saturating_duration_since(self.began);
        let target = self.transport.target();
        let Self {
            transport,
            link,
            follower,
            buffer,
            ..
        } = self;

        let handling = match follower {
            Some(follower) => follower.receive(
                source,
                &buffer[..length],
                now,
                clock,
                &Target {
                    address: target,
                    ended: link.ended,
                    session: &link.session,
                },
                |address| transport.hardware_address(address),
            )?,
            None if source == target => Handling::Target,
            None => Handling::Ignored,
        };

        if (source == target || self.follower.is_some())
            && let Some(trace) = self.trace.as_mut()
        {
            trace(Direction::Received, source, &self.buffer[..length]);
        }

        let mut start = None;
        match handling {
            Handling::Target => {}
            Handling::Moved { start: held } => {
                start = held;
                self.transport.set_target(source);
                self.link.begin_session(source);
            }
            Handling::Held { control } => {
                if let Some(control) = control {
                    self.transmit_to(&control, source)?;
                }
                return Ok(None);
            }
            Handling::Refused(refusal) => {
                if source == target {
                    // The rest of the session would reach another console.
                    self.link.end_session();
                }
                self.link.refuse(source, refusal, now);
                return Ok(None);
            }
            Handling::Ignored => {
                tracing::debug!(%source, "ignored datagram from another peer");
                return Ok(None);
            }
        }

        self.resend.heard();
        let datagram = start.as_deref().unwrap_or(&self.buffer[..length]);
        let mut outbox = Outbox::default();
        let incoming = self.link.handle_datagram(datagram, clock, &mut outbox)?;
        self.flush(outbox)?;

        Ok(incoming)
    }

    /// Pumps for at most one retransmission interval.
    fn pump_until(&mut self, deadline: Instant) -> Result<Option<Incoming>, KdError> {
        let remaining = deadline.saturating_duration_since(self.transport.now());

        self.pump(remaining.min(REPEAT_INTERVAL))
    }

    /// Handles traffic for up to `timeout` while the target runs. Returns
    /// `true` once the kernel waits in a stop.
    pub fn wait_for_stop(&mut self, timeout: Duration) -> Result<bool, KdError> {
        let deadline = self.transport.now() + timeout;

        while self.link.stop.is_none() {
            if self.transport.now() >= deadline {
                return Ok(false);
            }

            self.pump_until(deadline)?;
        }

        if !self.link.session.is_synchronized() {
            self.synchronize()?;
        }

        Ok(self.link.stop.is_some())
    }

    /// Handles traffic for `timeout` without waiting for a stop, for
    /// example while the kernel waits in a stop for the next request.
    pub fn service(&mut self, timeout: Duration) -> Result<(), KdError> {
        let deadline = self.transport.now() + timeout;

        while self.transport.now() < deadline {
            self.pump_until(deadline)?;
        }

        Ok(())
    }

    /// Resets packet numbering so the kernel's expected id matches the
    /// session. The kernel answers with a reset and repeats its stop, which
    /// takes the place of the stop reported before: an answer to that one
    /// would leave the repeated stop to be answered as another.
    fn synchronize(&mut self) -> Result<(), KdError> {
        const RESET_TIMEOUT: Duration = Duration::from_secs(3);

        let kernel = self.link.kernels;
        let deadline = self.transport.now() + RESET_TIMEOUT;
        let stop = self.link.stop.take();
        let reset = self.link.session.reset();
        self.transmit(&reset)?;
        let mut last_send = self.transport.now();

        while !self.link.session.is_synchronized() || self.link.stop.is_none() {
            if self.link.kernels != kernel {
                return Ok(());
            }

            let now = self.transport.now();
            if now >= deadline {
                self.link.stop = self.link.stop.take().or(stop);
                self.link.session.abandon();
                return Err(KdError::Timeout {
                    waiting_for: "reset reply",
                    seconds: RESET_TIMEOUT.as_secs(),
                });
            }

            if !self.link.session.is_synchronized()
                && now.saturating_duration_since(last_send) >= REPEAT_INTERVAL
            {
                self.transmit(&reset)?;
                last_send = now;
            }

            self.pump_until(deadline)?;
        }

        Ok(())
    }

    /// Sends a manipulate request for the stopped processor and waits for
    /// its reply.
    pub fn request(&mut self, request: Request, data: &[u8]) -> Result<OwnedReply, KdError> {
        let processor = self
            .link
            .stop
            .as_ref()
            .ok_or(KdError::NotStopped)?
            .processor;

        self.request_on(processor, request, data)
    }

    pub fn request_on(
        &mut self,
        processor: Processor,
        request: Request,
        data: &[u8],
    ) -> Result<OwnedReply, KdError> {
        if self.link.stop.is_none() {
            return Err(KdError::NotStopped);
        }

        let mut outbox = Outbox::default();
        self.link
            .send_request(processor, request, data, &mut outbox)?;
        self.flush(outbox)?;

        let kernel = self.link.kernels;
        let deadline = self.transport.now() + REQUEST_TIMEOUT;

        loop {
            if self.transport.now() >= deadline {
                self.link.session.abandon();
                return Err(KdError::Timeout {
                    waiting_for: "manipulate reply",
                    seconds: REQUEST_TIMEOUT.as_secs(),
                });
            }

            let incoming = self.pump_until(deadline)?;
            if self.link.kernels != kernel {
                return Err(KdError::TargetRestarted);
            }
            if let Some(Incoming::Reply(reply)) = incoming {
                return ops::matching_reply(request, reply);
            }
        }
    }

    /// Waits until the kernel read the outstanding packet or ended.
    fn await_acknowledge(&mut self, waiting_for: &'static str) -> Result<(), KdError> {
        let kernel = self.link.kernels;
        let deadline = self.transport.now() + REQUEST_TIMEOUT;

        while self.link.session.outstanding().is_some() && self.link.kernels == kernel {
            if self.transport.now() >= deadline {
                self.link.session.abandon();
                return Err(KdError::Timeout {
                    waiting_for,
                    seconds: REQUEST_TIMEOUT.as_secs(),
                });
            }

            self.pump_until(deadline)?;
        }

        Ok(())
    }

    /// Ends the stop and lets the kernel run.
    pub fn resume(&mut self, disposition: ContinueDisposition) -> Result<(), KdError> {
        self.send_continue(disposition)?;

        self.await_acknowledge("continue acknowledgement")
    }

    fn send_continue(&mut self, disposition: ContinueDisposition) -> Result<(), KdError> {
        let stop = self.link.stop.take().ok_or(KdError::NotStopped)?;
        self.link.held_reports.clear();

        let mut outbox = Outbox::default();
        self.link.send_request(
            stop.processor,
            Request::Continue { disposition },
            &[],
            &mut outbox,
        )?;

        self.flush(outbox)
    }

    /// Resumes from the current stop the way a debugger user expects: a
    /// trap instruction at the program counter is stepped over, and other
    /// exceptions go to the kernel's exception dispatch.
    pub fn continue_from_stop(&mut self) -> Result<(), KdError> {
        let disposition = self.prepare_continue()?;

        self.resume(disposition)
    }

    /// Continues as [`Self::continue_from_stop`] does and does not wait for
    /// the acknowledgement: a kernel that crashed can write its dump first.
    /// Later calls that handle traffic repeat the request while it is
    /// outstanding.
    pub fn release_stop(&mut self) -> Result<(), KdError> {
        let disposition = self.prepare_continue()?;

        self.send_continue(disposition)
    }

    /// Steps over a trap instruction at the program counter of the stop.
    fn prepare_continue(&mut self) -> Result<ContinueDisposition, KdError> {
        let stop = self.link.stop.as_ref().ok_or(KdError::NotStopped)?;
        let processor = stop.processor;
        let pc = stop.pc();
        let code = stop.exception.map(|exception| exception.record.code);

        let disposition = match code {
            Some(NtStatus::BREAKPOINT) => {
                let mut word = [0u8; 4];
                let read = self.read_memory(u64::from(pc), &mut word)?;

                if read == 4 && step::is_unconditional_trap(u32::from_be_bytes(word)) {
                    let mut context = self.read_context(processor)?;
                    context.set_iar(pc.wrapping_add(4));
                    self.write_context(processor, &context)?;
                }

                ContinueDisposition::Handled
            }
            Some(NtStatus::SINGLE_STEP) | None => ContinueDisposition::Handled,
            Some(_) => ContinueDisposition::NotHandled,
        };

        Ok(disposition)
    }

    /// Makes `processor` the processor that serves requests. The current
    /// processor waits in the kernel until a later switch returns to it.
    pub fn switch_processor(&mut self, processor: Processor) -> Result<(), KdError> {
        /// Time for the target processor to leave its freeze loop and report.
        const SWITCH_TIMEOUT: Duration = Duration::from_secs(5);

        let stop = self.link.stop.take().ok_or(KdError::NotStopped)?;

        let mut outbox = Outbox::default();
        self.link.send_request(
            stop.processor,
            Request::SwitchProcessor { processor },
            &[],
            &mut outbox,
        )?;
        self.flush(outbox)?;
        self.await_acknowledge("switch acknowledgement")?;

        if !self.wait_for_stop(SWITCH_TIMEOUT)? {
            return Err(KdError::Timeout {
                waiting_for: "stop of the switched-to processor",
                seconds: SWITCH_TIMEOUT.as_secs(),
            });
        }

        // A refused switch (0x801b43e8 returns 2) repeats the stop of the
        // current processor.
        let stopped = self.link.stop.as_ref().map(|stop| stop.processor);
        match stopped {
            Some(stopped) if stopped == processor => Ok(()),
            Some(stopped) => Err(KdError::SwitchRejected {
                requested: processor.0,
                stopped: stopped.0,
            }),
            None => Err(KdError::NotStopped),
        }
    }

    pub fn reboot(&mut self) -> Result<(), KdError> {
        let stop = self.link.stop.take().ok_or(KdError::NotStopped)?;
        self.link.held_reports.clear();

        let mut outbox = Outbox::default();
        let sent = self
            .link
            .send_request(stop.processor, Request::Reboot, &[], &mut outbox)
            .and_then(|()| self.flush(outbox));
        if let Err(error) = sent {
            self.link.session.abandon();
            self.link.stop = Some(stop);
            return Err(error);
        }

        self.await_acknowledge("reboot acknowledgement")
    }

    pub fn version(&mut self) -> Result<Version, KdError> {
        let reply = self.request(Request::GetVersion, &[])?;

        ops::version(&reply)
    }

    /// Reads up to `buffer.len()` bytes. Returns the number read, which is
    /// short when the range reaches unmapped memory.
    pub fn read_memory(&mut self, address: u64, buffer: &mut [u8]) -> Result<usize, KdError> {
        let mut done = 0;

        while let Some(request) = ops::read_memory_request(address, buffer.len(), done) {
            let reply = self.request(request, &[])?;
            let copied = ops::copy_read_memory(&reply, request, &mut buffer[done..])?;
            done += copied;

            if !ops::read_complete(request, copied) {
                break;
            }
        }

        Ok(done)
    }

    pub fn write_memory(&mut self, address: u64, bytes: &[u8]) -> Result<(), KdError> {
        for (request, chunk) in ops::write_memory_requests(address, bytes) {
            let reply = self.request(request, chunk)?;
            ops::check_write_memory(&reply, chunk.len())?;
        }

        Ok(())
    }

    pub fn read_context(&mut self, processor: Processor) -> Result<Context, KdError> {
        let mut bytes = [0u8; CONTEXT_LEN];

        for chunk in context_chunks() {
            let request = Request::ReadContextRange {
                offset: chunk.offset,
                length: chunk.length,
            };
            let reply = self.request_on(processor, request, &[])?;
            ops::copy_context_range(&reply, chunk, &mut bytes)?;
        }

        Ok(Context::from_bytes(bytes))
    }

    /// Writes the whole context. The kernel commits it when the final
    /// range arrives.
    pub fn write_context(
        &mut self,
        processor: Processor,
        context: &Context,
    ) -> Result<(), KdError> {
        for chunk in context_chunks() {
            let (request, data) = ops::write_context_request(context, chunk);
            let reply = self.request_on(processor, request, data)?;
            ops::check_status(&reply.reply())?;
        }

        Ok(())
    }

    pub fn add_breakpoint(&mut self, address: u64) -> Result<BreakpointHandle, KdError> {
        ops::check_breakpoint_address(address)?;

        let reply = self.request(Request::WriteBreakpoint { address }, &[])?;

        ops::breakpoint_handle(&reply, address)
    }

    pub fn remove_breakpoint(&mut self, handle: BreakpointHandle) -> Result<(), KdError> {
        let reply = self.request(Request::RestoreBreakpoint { handle }, &[])?;

        ops::check_status(&reply.reply())
    }

    /// Writes a big-endian word into the debugger state of `processor`,
    /// which need not be the processor serving requests.
    pub fn write_control_word(
        &mut self,
        processor: Processor,
        offset: ControlSpaceOffset,
        value: u32,
    ) -> Result<(), KdError> {
        let bytes = value.to_be_bytes();
        let request = Request::WriteControlSpace {
            offset,
            length: bytes.len() as u32,
        };
        let reply = self.request_on(processor, request, &bytes)?;
        ops::check_status(&reply.reply())?;

        ops::check_write_memory(&reply, bytes.len())
    }
}

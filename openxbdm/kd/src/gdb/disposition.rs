//! What the server does with a stop the kernel reports.
//!
//! A continue resumes every processor, including those the debugger leaves
//! stopped, and any processor can run into the breakpoints the server
//! inserts for a step. The debugger is told only of stops it can expect.
//! A processor stopped at a debugger trap it is not told of runs the
//! trapped instruction under breakpoints at its successors (a step-over)
//! and the console resumes, except at a successor of the debugger's step,
//! where it waits until the step is done.

use std::fmt;
use std::ops::Range;

use gdbstub::common::Signal;
use gdbstub::target::ext::breakpoints::WatchKind;
use openxbdm_kd_core::NtStatus;
use openxbdm_kd_core::manipulate::ContinueDisposition;
use openxbdm_kd_core::manipulate::MAX_PROCESSORS;
use openxbdm_kd_core::manipulate::Processor;

use crate::access::Access;
use crate::gdb::watch;
use crate::gdb::watch::Watchpoint;
use crate::step;
use crate::step::BranchEffect;
use crate::step::BranchRegisters;
use crate::step::StepAction;
use crate::step::StepPlan;
use crate::step::Successors;
use crate::stop::StopReport;

/// A set of processors.
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
pub struct ProcessorSet(u8);

impl ProcessorSet {
    /// Processors `0..count`; `count` is at most 8.
    pub fn first(count: u16) -> Self {
        Self(((1u16 << count) - 1) as u8)
    }

    pub fn insert(&mut self, processor: Processor) {
        self.0 |= 1 << processor.0;
    }

    pub fn contains(self, processor: Processor) -> bool {
        self.0 & (1 << processor.0) != 0
    }
}

impl fmt::Display for ProcessorSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut separator = "";
        for processor in (0..MAX_PROCESSORS).filter(|index| self.contains(Processor(*index))) {
            write!(f, "{separator}{processor}")?;
            separator = ", ";
        }

        Ok(())
    }
}

/// One processor running one instruction under breakpoints at its
/// successors.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Step {
    pub processor: Processor,
    /// Address of the instruction; it keeps no breakpoint while the
    /// processor has yet to run it.
    pub origin: u32,
    pub successors: Successors,
    /// The processor stopped at an access its data address breakpoint
    /// matched; the breakpoint is off for it until the step ends.
    pub dabr_suppressed: bool,
}

/// The server state a stop is judged against.
#[derive(Debug, Copy, Clone)]
pub struct Judgement<'a> {
    pub stop: &'a StopReport,
    /// A debugger breakpoint is set at the program counter.
    pub breakpoint: bool,
    /// A successor of the server's step or step-over is the program counter.
    pub internal: bool,
    /// The step the debugger requested.
    pub step: Option<&'a Step>,
    /// Processors the debugger resumed.
    pub resumed: ProcessorSet,
    pub interrupt_requested: bool,
    pub watchpoint: Option<Watchpoint>,
    /// The storage the instruction at the program counter accesses, for a
    /// data address breakpoint match.
    pub access: Option<Access>,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Disposition {
    Report(Report),
    /// Step the stopped processor over its instruction and resume.
    StepOver {
        successors: Successors,
        dabr_suppressed: bool,
    },
    /// Move the stopped processor past its branch instruction by writing
    /// the branch's register effects, and resume.
    Branch(BranchEffect),
    /// Resume the stopped processor at the step breakpoint it ran into, so
    /// that it stops there again until the step is done: running the
    /// instruction would need the breakpoint removed while the stepping
    /// processor may still have to reach it.
    Hold,
    /// Resume without telling the debugger.
    Resume,
}

/// The stop as the debugger is told it.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Report {
    Breakpoint,
    StepDone,
    Watch { kind: WatchKind, address: u32 },
    Signal(Signal),
}

pub fn judge(judgement: &Judgement<'_>) -> Disposition {
    let stop = judgement.stop;
    let Some(exception) = stop.exception else {
        return Disposition::Report(Report::Signal(Signal::SIGTRAP));
    };

    if let Some(address) = watch::matched_data_address(stop) {
        return judge_data_breakpoint(judgement, address);
    }

    let signal = match exception.record.code {
        NtStatus::BREAKPOINT => return judge_trap(judgement),
        NtStatus::ACCESS_VIOLATION => Signal::SIGSEGV,
        NtStatus::ILLEGAL_INSTRUCTION => Signal::SIGILL,
        _ => Signal::SIGTRAP,
    };

    Disposition::Report(Report::Signal(signal))
}

/// Whether the debugger expects this processor to stop.
fn reportable(judgement: &Judgement<'_>) -> bool {
    judgement.interrupt_requested || judgement.resumed.contains(judgement.stop.processor)
}

fn judge_trap(judgement: &Judgement<'_>) -> Disposition {
    let stop = judgement.stop;
    let pc = stop.pc();
    let step_successor = judgement
        .step
        .is_some_and(|step| step.successors.contains(pc));
    let stepping = judgement
        .step
        .is_some_and(|step| step.processor == stop.processor);

    if judgement.breakpoint && reportable(judgement) {
        return Disposition::Report(Report::Breakpoint);
    }

    if stepping && step_successor {
        return Disposition::Report(Report::StepDone);
    }

    if judgement.interrupt_requested {
        return Disposition::Report(Report::Signal(Signal::SIGINT));
    }

    if step_successor {
        return Disposition::Hold;
    }

    if judgement.breakpoint || judgement.internal {
        return step_over(stop, false);
    }

    // The trap is gone when its breakpoint was removed after the processor
    // ran into it; the processor then runs the original instruction.
    match stop.instruction() {
        Some(instruction) if !step::is_unconditional_trap(instruction) => Disposition::Resume,
        _ => Disposition::Report(Report::Signal(Signal::SIGTRAP)),
    }
}

fn judge_data_breakpoint(judgement: &Judgement<'_>, data_address: u32) -> Disposition {
    if let Some(watchpoint) = judgement.watchpoint
        && reportable(judgement)
    {
        // The register also matches accesses to the rest of the doubleword.
        // Outside the decoded forms, its data address is all that is known.
        let address = match judgement.access {
            Some(access) => watchpoint.first_accessed(access),
            None => Some(data_address),
        };

        if let Some(address) = address {
            return Disposition::Report(Report::Watch {
                kind: watchpoint.kind(),
                address,
            });
        }
    }

    if judgement.interrupt_requested {
        return Disposition::Report(Report::Signal(Signal::SIGINT));
    }

    step_over(judgement.stop, true)
}

/// Plans the step-over from the stop report, which carries the instruction
/// and the branch registers of the stopped processor.
fn step_over(stop: &StopReport, dabr_suppressed: bool) -> Disposition {
    let Some(instruction) = stop.instruction() else {
        return Disposition::Report(Report::Signal(Signal::SIGTRAP));
    };

    let report = &stop.control_report;
    let registers = BranchRegisters {
        lr: report.lr,
        ctr: report.ctr,
        cr: report.cr,
    };

    match step::action(stop.pc(), instruction, registers) {
        StepAction::Branch(effect) => Disposition::Branch(effect),
        StepAction::Plan(StepPlan::Run(successors)) => Disposition::StepOver {
            successors,
            dabr_suppressed,
        },
        // A trap underneath the breakpoint is the program's own.
        StepAction::Plan(StepPlan::SkipTrap { .. }) => {
            Disposition::Report(Report::Signal(Signal::SIGTRAP))
        }
    }
}

/// How the server continues a stop after the session removed its breakpoints
/// and watchpoint. A processor that ran into one before resumes at the
/// instruction. Other exceptions go to the kernel's exception dispatch, as
/// without a debugger.
pub fn after_release(stop: &StopReport) -> ContinueDisposition {
    let is_of_session = stop.exception.is_none_or(|exception| {
        exception.record.code == NtStatus::BREAKPOINT || watch::matched_data_address(stop).is_some()
    });

    if is_of_session {
        ContinueDisposition::Handled
    } else {
        ContinueDisposition::NotHandled
    }
}

/// Whether the stop looks like the answer to a break-in request: the kernel
/// polls for requests in its clock interrupt, which then calls
/// `DbgBreakPointWithStatus`, a trap and a return.
pub fn is_break_in(stop: &StopReport) -> bool {
    const RETURN: [u8; 4] = [0x4e, 0x80, 0x00, 0x20];
    const KERNEL: Range<u32> = 0x8004_0000..0x8100_0000;

    let report = &stop.control_report;

    stop.exception
        .is_some_and(|exception| exception.record.code == NtStatus::BREAKPOINT)
        && stop.instruction().is_some_and(step::is_unconditional_trap)
        && report.instruction_stream[4..8] == RETURN
        && KERNEL.contains(&report.lr)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use openxbdm_kd_core::state_change::ControlReport;
    use openxbdm_kd_core::state_change::EXCEPTION_PARAMETER_COUNT;
    use openxbdm_kd_core::state_change::ExceptionRecord;
    use openxbdm_kd_core::state_change::NewState;

    use super::*;
    use crate::stop::StopException;

    const PC: u32 = 0x8009_1000;
    const STW: u32 = 0x9123_0000;
    const BLR: u32 = 0x4e80_0020;
    const TRAP: u32 = 0x0fe0_0016;

    fn stop(processor: u16, code: NtStatus, parameters: &[u64], instruction: u32) -> StopReport {
        let mut information = [0; EXCEPTION_PARAMETER_COUNT];
        information[..parameters.len()].copy_from_slice(parameters);
        let mut instruction_stream = [0; 16];
        instruction_stream[..4].copy_from_slice(&instruction.to_be_bytes());

        StopReport {
            new_state: NewState::EXCEPTION,
            processor: Processor(processor),
            number_processors: 6,
            thread: 0,
            program_counter: u64::from(PC),
            exception: Some(StopException {
                record: ExceptionRecord {
                    code,
                    flags: 0,
                    record: 0,
                    address: u64::from(PC),
                    number_parameters: parameters.len() as u32,
                    information,
                },
                first_chance: true,
            }),
            image: None,
            control_report: ControlReport {
                instruction_count: 16,
                instruction_stream,
                cr: 0,
                ctr: 0,
                lr: 0x8009_2000,
                gpr3: 0,
            },
        }
    }

    #[test]
    fn tells_a_break_in_from_other_traps() {
        let break_in = |lr, next: u32| {
            let mut stop = stop(0, NtStatus::BREAKPOINT, &[u64::from(TRAP)], TRAP);
            stop.control_report.lr = lr;
            stop.control_report.instruction_stream[4..8].copy_from_slice(&next.to_be_bytes());
            is_break_in(&stop)
        };

        assert!(break_in(0x8009_ce8c, BLR));
        // `DbgBreakPoint` called by a title, and a trap inside a function.
        assert!(!break_in(0x8200_1000, BLR));
        assert!(!break_in(0x8009_ce8c, STW));
    }

    #[test]
    fn continues_after_release() {
        let cases = [
            (
                "breakpoint already removed",
                stop(2, NtStatus::BREAKPOINT, &[u64::from(TRAP)], STW),
            ),
            (
                "program trap",
                stop(2, NtStatus::BREAKPOINT, &[u64::from(TRAP)], TRAP),
            ),
            (
                "data address breakpoint",
                stop(2, NtStatus::SINGLE_STEP, &[0, 0x8023_0ee0], STW),
            ),
            ("trace interrupt", stop(2, NtStatus::SINGLE_STEP, &[0], STW)),
            (
                "access violation",
                stop(2, NtStatus::ACCESS_VIOLATION, &[1, 0], STW),
            ),
        ];

        let mut out = String::new();
        for (name, stop) in cases {
            writeln!(out, "{name}: {:x?}", after_release(&stop)).unwrap();
        }

        insta::assert_snapshot!(out);
    }

    #[test]
    fn judges_stops() {
        let watchpoint = Watchpoint::new(0x8023_0ee4, 4, WatchKind::Write);
        let step = Step {
            processor: Processor(3),
            origin: PC - 4,
            successors: match step::plan(PC - 4, STW, 0, 0) {
                StepPlan::Run(successors) => successors,
                StepPlan::SkipTrap { .. } => unreachable!("a store is no trap"),
            },
            dabr_suppressed: false,
        };
        let only_stepping = {
            let mut set = ProcessorSet::default();
            set.insert(Processor(3));
            set
        };
        let breakpoint = stop(4, NtStatus::BREAKPOINT, &[u64::from(TRAP)], STW);
        let stepped = stop(3, NtStatus::BREAKPOINT, &[u64::from(TRAP)], STW);
        let branch = stop(4, NtStatus::BREAKPOINT, &[u64::from(TRAP)], BLR);
        let foreign = stop(4, NtStatus::BREAKPOINT, &[u64::from(TRAP)], TRAP);
        let matched = stop(4, NtStatus::SINGLE_STEP, &[0, 0x8023_0ee0], STW);
        let traced = stop(4, NtStatus::SINGLE_STEP, &[0], STW);
        let fault = stop(4, NtStatus::ACCESS_VIOLATION, &[1, 0], STW);

        let base = Judgement {
            stop: &breakpoint,
            breakpoint: false,
            internal: false,
            step: None,
            resumed: ProcessorSet::first(6),
            interrupt_requested: false,
            watchpoint: None,
            access: None,
        };
        let cases = [
            (
                "debugger breakpoint",
                Judgement {
                    breakpoint: true,
                    ..base
                },
            ),
            (
                "debugger breakpoint, processor left stopped",
                Judgement {
                    breakpoint: true,
                    resumed: only_stepping,
                    ..base
                },
            ),
            (
                "step successor reached by the stepping processor",
                Judgement {
                    stop: &stepped,
                    internal: true,
                    step: Some(&step),
                    ..base
                },
            ),
            (
                "step successor reached by another processor",
                Judgement {
                    internal: true,
                    step: Some(&step),
                    ..base
                },
            ),
            (
                "step successor with a debugger breakpoint, processor left stopped",
                Judgement {
                    breakpoint: true,
                    internal: true,
                    step: Some(&step),
                    resumed: only_stepping,
                    ..base
                },
            ),
            (
                "step-over successor at a branch",
                Judgement {
                    stop: &branch,
                    internal: true,
                    ..base
                },
            ),
            (
                "step successor during an interrupt request",
                Judgement {
                    internal: true,
                    step: Some(&step),
                    interrupt_requested: true,
                    ..base
                },
            ),
            ("trap already removed", base),
            (
                "program trap",
                Judgement {
                    stop: &foreign,
                    ..base
                },
            ),
            (
                "program trap during an interrupt request",
                Judgement {
                    stop: &foreign,
                    interrupt_requested: true,
                    ..base
                },
            ),
            (
                "watchpoint, access overlapping the watched bytes",
                Judgement {
                    stop: &matched,
                    watchpoint,
                    access: Some(Access {
                        address: 0x8023_0ee0,
                        length: 8,
                    }),
                    ..base
                },
            ),
            (
                "watchpoint, access beside the watched bytes",
                Judgement {
                    stop: &matched,
                    watchpoint,
                    access: Some(Access {
                        address: 0x8023_0ee0,
                        length: 4,
                    }),
                    ..base
                },
            ),
            (
                "watchpoint, access not decoded",
                Judgement {
                    stop: &matched,
                    watchpoint,
                    ..base
                },
            ),
            (
                "watchpoint, processor left stopped",
                Judgement {
                    stop: &matched,
                    watchpoint,
                    resumed: only_stepping,
                    ..base
                },
            ),
            (
                "data breakpoint without a watchpoint",
                Judgement {
                    stop: &matched,
                    ..base
                },
            ),
            (
                "trace interrupt",
                Judgement {
                    stop: &traced,
                    ..base
                },
            ),
            (
                "access violation",
                Judgement {
                    stop: &fault,
                    resumed: only_stepping,
                    ..base
                },
            ),
        ];

        let mut out = String::new();
        for (name, judgement) in cases {
            let text = match judge(&judgement) {
                Disposition::Report(Report::Watch { kind, address }) => {
                    format!("report {kind:?} watchpoint at {address:#x}")
                }
                Disposition::Report(Report::Signal(signal)) => format!("report {signal}"),
                Disposition::Report(report) => format!("report {report:?}"),
                Disposition::StepOver {
                    successors,
                    dabr_suppressed,
                } => format!(
                    "step over to {:x?}, data address breakpoint suppressed: {dabr_suppressed}",
                    successors.as_slice()
                ),
                Disposition::Branch(BranchEffect { next, lr, ctr }) => {
                    format!("branch to {next:#010x}, lr {lr:x?}, ctr {ctr:x?}")
                }
                Disposition::Hold => "hold at the breakpoint".to_owned(),
                Disposition::Resume => "resume".to_owned(),
            };
            writeln!(out, "{name}: {text}").unwrap();
        }

        insta::assert_snapshot!(out);
    }
}

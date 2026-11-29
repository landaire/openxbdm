//! Software single-step.
//!
//! The kernel offers no trace mode: setting MSR[SE] in the context makes
//! the next trace interrupt bug check with code 0x2b (0x8009c7fc). A
//! single step is therefore a continue with breakpoints at every address
//! the instruction can transfer control to. A branch is not run: its
//! register effects are applied directly, so that no breakpoint lands at a
//! branch target, which may be code the kernel debugger itself runs.

/// Effects of the instruction at the program counter.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum StepPlan {
    /// Unconditional trap (`tw`/`twi` with TO = 31). Running it would only
    /// stop again; the step advances the program counter instead.
    SkipTrap { next: u32 },
    /// Run with breakpoints at these addresses.
    Run(Successors),
}

impl StepPlan {
    pub fn successors(&self) -> &[u32] {
        match self {
            Self::SkipTrap { .. } => &[],
            Self::Run(successors) => successors.as_slice(),
        }
    }
}

/// One or two distinct addresses an instruction can transfer control to.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Successors {
    addresses: [u32; 2],
    count: usize,
}

impl Successors {
    fn one(address: u32) -> Self {
        Self {
            addresses: [address, 0],
            count: 1,
        }
    }

    fn two(first: u32, second: u32) -> Self {
        Self {
            addresses: [first, second],
            count: 2,
        }
    }

    pub fn as_slice(&self) -> &[u32] {
        &self.addresses[..self.count]
    }

    pub fn contains(&self, address: u32) -> bool {
        self.as_slice().contains(&address)
    }
}

/// The registers a branch reads.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct BranchRegisters {
    pub lr: u32,
    pub ctr: u64,
    pub cr: u32,
}

/// What a branch instruction does to the registers.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct BranchEffect {
    /// Address of the next instruction.
    pub next: u32,
    /// New LR when the branch links.
    pub lr: Option<u32>,
    /// New CTR when the branch decrements it.
    pub ctr: Option<u64>,
}

/// True for a trap instruction that always traps (`tw`, `twi`, `td`, `tdi`
/// with TO = 31). The program interrupt handler reports only these as
/// breakpoints; other traps raise other exception codes.
pub fn is_unconditional_trap(instruction: u32) -> bool {
    const OPCODE_TDI: u32 = 2;
    const OPCODE_TWI: u32 = 3;
    const OPCODE_X: u32 = 31;
    const X_TW: u32 = 4;
    const X_TD: u32 = 68;
    const TO_ALWAYS: u32 = 31;

    let opcode = instruction >> 26;
    let to = (instruction >> 21) & 0x1f;
    let extended = (instruction >> 1) & 0x3ff;
    let immediate = opcode == OPCODE_TWI || opcode == OPCODE_TDI;
    let register = opcode == OPCODE_X && (extended == X_TW || extended == X_TD);

    to == TO_ALWAYS && (immediate || register)
}

pub fn plan(pc: u32, instruction: u32, lr: u32, ctr: u32) -> StepPlan {
    const OPCODE_BC: u32 = 16;
    const OPCODE_B: u32 = 18;
    const OPCODE_XL: u32 = 19;
    const XL_BCLR: u32 = 16;
    const XL_BCCTR: u32 = 528;

    if is_unconditional_trap(instruction) {
        return StepPlan::SkipTrap {
            next: pc.wrapping_add(4),
        };
    }

    let fallthrough = pc.wrapping_add(4);
    let absolute = instruction & 2 != 0;
    let bo = (instruction >> 21) & 0x1f;

    let (target, conditional) = match instruction >> 26 {
        OPCODE_B => {
            let displacement = sign_extend(instruction & 0x03ff_fffc, 26);
            let target = if absolute {
                displacement
            } else {
                pc.wrapping_add(displacement)
            };
            (Some(target), false)
        }
        OPCODE_BC => {
            let displacement = sign_extend(instruction & 0xfffc, 16);
            let target = if absolute {
                displacement
            } else {
                pc.wrapping_add(displacement)
            };
            (Some(target), !branch_always(bo))
        }
        OPCODE_XL => match (instruction >> 1) & 0x3ff {
            XL_BCLR => (Some(lr & !3), !branch_always(bo)),
            XL_BCCTR => (Some(ctr & !3), !branch_always(bo)),
            _ => (None, false),
        },
        _ => (None, false),
    };

    match target {
        None => StepPlan::Run(Successors::one(fallthrough)),
        Some(target) if !conditional || target == fallthrough => {
            StepPlan::Run(Successors::one(target))
        }
        Some(target) => StepPlan::Run(Successors::two(fallthrough, target)),
    }
}

/// How a step carries out one instruction.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum StepAction {
    /// Apply the branch's register effects without running it.
    Branch(BranchEffect),
    Plan(StepPlan),
}

pub fn action(pc: u32, instruction: u32, registers: BranchRegisters) -> StepAction {
    match branch_effect(pc, instruction, registers) {
        Some(effect) => StepAction::Branch(effect),
        // Branch targets hold 32-bit effective addresses.
        None => StepAction::Plan(plan(pc, instruction, registers.lr, registers.ctr as u32)),
    }
}

/// The effect of `instruction` at `pc` if it is a branch (PowerPC ISA
/// Book I, Branch Facility). `None` for any other instruction, for the
/// invalid `bcctr` that decrements CTR, and for a CTR test whose outcome
/// depends on the computation mode, which tests only the low word of CTR
/// in 32-bit mode.
pub fn branch_effect(
    pc: u32,
    instruction: u32,
    registers: BranchRegisters,
) -> Option<BranchEffect> {
    const OPCODE_BC: u32 = 16;
    const OPCODE_B: u32 = 18;
    const OPCODE_XL: u32 = 19;
    const XL_BCLR: u32 = 16;
    const XL_BCCTR: u32 = 528;
    // BO bits in IBM numbering: 0 ignores the condition, 1 is the
    // condition value branched on, 2 leaves CTR alone, 3 branches on a
    // zero CTR instead of a nonzero one.
    const IGNORE_CONDITION: u32 = 0x10;
    const CONDITION_SET: u32 = 0x08;
    const KEEP_CTR: u32 = 0x04;
    const CTR_ZERO: u32 = 0x02;

    let absolute = instruction & 2 != 0;
    let fallthrough = pc.wrapping_add(4);
    let lr = (instruction & 1 != 0).then_some(fallthrough);
    let bo = (instruction >> 21) & 0x1f;
    let relative_to = |displacement: u32| {
        if absolute {
            displacement
        } else {
            pc.wrapping_add(displacement)
        }
    };

    let target = match instruction >> 26 {
        OPCODE_B => {
            return Some(BranchEffect {
                next: relative_to(sign_extend(instruction & 0x03ff_fffc, 26)),
                lr,
                ctr: None,
            });
        }
        OPCODE_BC => relative_to(sign_extend(instruction & 0xfffc, 16)),
        OPCODE_XL => match (instruction >> 1) & 0x3ff {
            XL_BCLR => registers.lr & !3,
            XL_BCCTR if bo & KEEP_CTR != 0 => registers.ctr as u32 & !3,
            _ => return None,
        },
        _ => return None,
    };

    let ctr = (bo & KEEP_CTR == 0).then(|| registers.ctr.wrapping_sub(1));
    let ctr_satisfied = match ctr {
        None => true,
        Some(ctr) => {
            let zero = ctr == 0;
            if zero != (ctr as u32 == 0) {
                return None;
            }

            zero == (bo & CTR_ZERO != 0)
        }
    };

    let bi = (instruction >> 16) & 0x1f;
    let condition = (registers.cr >> (31 - bi)) & 1 != 0;
    let condition_satisfied = bo & IGNORE_CONDITION != 0 || condition == (bo & CONDITION_SET != 0);

    let next = if ctr_satisfied && condition_satisfied {
        target
    } else {
        fallthrough
    };

    Some(BranchEffect { next, lr, ctr })
}

fn sign_extend(value: u32, bits: u32) -> u32 {
    let shift = 32 - bits;

    (((value << shift) as i32) >> shift) as u32
}

/// BO bits that make a conditional branch unconditional: the condition
/// is ignored (BO[0] in IBM numbering, value 0x10) and CTR is not
/// decremented (BO[2], value 0x04).
fn branch_always(bo: u32) -> bool {
    bo & 0x14 == 0x14
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use super::*;

    #[test]
    fn applies_branches() {
        const CR6_EQ: u32 = 1 << (31 - 26);
        const CR0_EQ: u32 = 1 << (31 - 2);

        let registers = |lr, ctr, cr| BranchRegisters { lr, ctr, cr };
        let cases = [
            ("b +0x10", 0x8000_0000, 0x4800_0010, registers(0, 0, 0)),
            (
                "bl KfRaiseIrql",
                0x8009_96cc,
                0x4800_13ad,
                registers(0, 0, 0),
            ),
            ("ba 0x100", 0x8000_0000, 0x4800_0102, registers(0, 0, 0)),
            (
                "beq cr6, +8 taken",
                0x8000_0000,
                0x419a_0008,
                registers(0, 0, CR6_EQ),
            ),
            (
                "beq cr6, +8 not taken",
                0x8000_0000,
                0x419a_0008,
                registers(0, 0, 0),
            ),
            (
                "bne cr6, +8 taken",
                0x8000_0000,
                0x409a_0008,
                registers(0, 0, 0),
            ),
            (
                "blr",
                0x8000_0000,
                0x4e80_0020,
                registers(0x8009_ce8f, 0, 0),
            ),
            (
                "bnelr not taken",
                0x8000_0000,
                0x4c82_0020,
                registers(0x8000_1000, 0, CR0_EQ),
            ),
            (
                "beqlr cr6 taken",
                0x8000_0000,
                0x4d9a_0020,
                registers(0x8000_1000, 0, CR6_EQ),
            ),
            (
                "bctrl",
                0x8000_0000,
                0x4e80_0421,
                registers(0x1234, 0x8001_0000, 0),
            ),
            (
                "bdnz -8 taken",
                0x8000_0020,
                0x4200_fff8,
                registers(0, 2, 0),
            ),
            (
                "bdnz -8 not taken",
                0x8000_0020,
                0x4200_fff8,
                registers(0, 1, 0),
            ),
            (
                "bdnz -8 with CTR 0",
                0x8000_0020,
                0x4200_fff8,
                registers(0, 0, 0),
            ),
            (
                "bdnz -8 mode dependent",
                0x8000_0020,
                0x4200_fff8,
                registers(0, 0x1_0000_0001, 0),
            ),
            ("bdz -8 taken", 0x8000_0024, 0x4240_fff8, registers(0, 1, 0)),
            (
                "bcctr decrementing CTR",
                0x8000_0000,
                0x4c00_0420,
                registers(0, 5, 0),
            ),
            ("mflr r12", 0x8000_0000, 0x7d88_02a6, registers(0, 0, 0)),
        ];

        let mut out = String::new();
        for (name, pc, instruction, registers) in cases {
            match branch_effect(pc, instruction, registers) {
                Some(BranchEffect { next, lr, ctr }) => {
                    writeln!(out, "{name}: next {next:#010x}, lr {lr:x?}, ctr {ctr:x?}")
                }
                None => writeln!(out, "{name}: not applied"),
            }
            .unwrap();
        }

        insta::assert_snapshot!(out);
    }

    #[test]
    fn steps_hypervisor_image_addresses() {
        // The kernel reports HV PCs and LR as the low word, which is the HV
        // image offset; CTR keeps the segment bits above it.
        let registers = |lr, ctr| BranchRegisters { lr, ctr, cr: 0 };
        let branch = |next, lr, ctr| StepAction::Branch(BranchEffect { next, lr, ctr });

        // bla 0x204 from segment 3
        assert_eq!(
            action(0x30c54, 0x4800_0207, registers(0, 0)),
            branch(0x204, Some(0x30c58), None)
        );
        // bctr after the segment 3 far jump
        assert_eq!(
            action(0x30c80, 0x4e80_0420, registers(0, 0x6_0003_0d08)),
            branch(0x30d08, None, None)
        );
        assert_eq!(
            plan(0x30c80, 0x4e80_0420, 0, 0x6_0003_0d08_u64 as u32).successors(),
            &[0x30d08]
        );
        // blr
        assert_eq!(
            action(0x204, 0x4e80_0020, registers(0x2e350, 0)),
            branch(0x2e350, None, None)
        );
        // bl 0x1b0 inside segment 0
        assert_eq!(
            action(0xb204, 0x4bff_4fad, registers(0, 0)),
            branch(0x1b0, Some(0xb208), None)
        );
        // bdnz -8 taken and not taken
        assert_eq!(
            action(0x30d20, 0x4200_fff8, registers(0, 2)),
            branch(0x30d18, None, Some(1))
        );
        assert_eq!(
            action(0x30d20, 0x4200_fff8, registers(0, 1)),
            branch(0x30d24, None, Some(0))
        );
    }

    #[test]
    fn decodes_successors() {
        // b +0x10
        assert_eq!(
            plan(0x8000_0000, 0x4800_0010, 0, 0).successors(),
            &[0x8000_0010]
        );
        // bl -4
        assert_eq!(
            plan(0x8000_0010, 0x4bff_fffd, 0, 0).successors(),
            &[0x8000_000c]
        );
        // beq cr6, +8
        assert_eq!(
            plan(0x8000_0000, 0x419a_0008, 0, 0).successors(),
            &[0x8000_0004, 0x8000_0008]
        );
        // blr
        assert_eq!(
            plan(0x8000_0000, 0x4e80_0020, 0x8009_ce8c, 0).successors(),
            &[0x8009_ce8c]
        );
        // bctrl
        assert_eq!(
            plan(0x8000_0000, 0x4e80_0421, 0, 0x8001_0000).successors(),
            &[0x8001_0000]
        );
        // bnelr
        assert_eq!(
            plan(0x8000_0000, 0x4c82_0020, 0x8000_1000, 0).successors(),
            &[0x8000_0004, 0x8000_1000]
        );
        // mflr r12
        assert_eq!(
            plan(0x8000_0000, 0x7d88_02a6, 0, 0).successors(),
            &[0x8000_0004]
        );
        // twi 31, r0, 22
        assert_eq!(
            plan(0x800a_f588, 0x0fe0_0016, 0, 0),
            StepPlan::SkipTrap { next: 0x800a_f58c }
        );
        // tdi 31, r0, 22 and td 31, r0, r0
        assert_eq!(
            plan(0x8000_0000, 0x0be0_0016, 0, 0),
            StepPlan::SkipTrap { next: 0x8000_0004 }
        );
        assert_eq!(
            plan(0x8000_0000, 0x7fe0_0088, 0, 0),
            StepPlan::SkipTrap { next: 0x8000_0004 }
        );
        // twi 4, r0, 22: traps only when equal
        assert_eq!(
            plan(0x8000_0000, 0x0c80_0016, 0, 0).successors(),
            &[0x8000_0004]
        );
    }
}

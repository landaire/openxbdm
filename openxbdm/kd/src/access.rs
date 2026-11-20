//! Storage operands of load and store instructions (PowerPC ISA Book I
//! fixed-point, floating-point, string and vector loads and stores, and the
//! Xenon VMX128 vector loads and stores).

use openxbdm_kd_core::context::Context;
use openxbdm_kd_core::context::Gpr;

/// Bytes one instruction reads or writes.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Access {
    /// Low word of the effective address of the first byte.
    pub address: u32,
    pub length: u32,
}

impl Access {
    /// The `size`-byte element containing `address`, for a power-of-two
    /// `size`.
    fn element(address: u32, size: u32) -> Self {
        Self {
            address: address & !(size - 1),
            length: size,
        }
    }

    /// `address` through the end of its quadword (lvlx and stvlx forms).
    fn left(address: u32) -> Self {
        Self {
            address,
            length: 16 - (address & 15),
        }
    }

    /// The start of the quadword containing `address` up to `address`
    /// (lvrx and stvrx forms); empty when `address` is aligned.
    fn right(address: u32) -> Self {
        Self {
            address: address & !15,
            length: address & 15,
        }
    }
}

/// The storage `instruction` accesses with the registers in `context`, or
/// `None` for an instruction outside the decoded forms.
pub fn storage_access(instruction: u32, context: &Context) -> Option<Access> {
    const OPCODE_VMX: u32 = 4;
    const OPCODE_X: u32 = 31;
    const OPCODE_LMW: u32 = 46;
    const OPCODE_STMW: u32 = 47;
    const OPCODE_DS_LOAD: u32 = 58;
    const OPCODE_DS_STORE: u32 = 62;

    let rt = (instruction >> 21) & 0x1f;
    let displacement = sign_extend_16(instruction & 0xffff);
    // DS-form displacements are words with the low two bits as opcode.
    let word_displacement = sign_extend_16(instruction & 0xfffc);

    let (displacement, length) = match instruction >> 26 {
        OPCODE_VMX => return vmx128(instruction, context),
        OPCODE_X => return indexed(instruction, context),
        OPCODE_LMW | OPCODE_STMW => (displacement, 4 * (32 - rt)),
        // lwz, lwzu, stw, stwu, lfs, lfsu, stfs, stfsu
        32 | 33 | 36 | 37 | 48 | 49 | 52 | 53 => (displacement, 4),
        // lbz, lbzu, stb, stbu
        34 | 35 | 38 | 39 => (displacement, 1),
        // lhz, lhzu, lha, lhau, sth, sthu
        40..=45 => (displacement, 2),
        // lfd, lfdu, stfd, stfdu
        50 | 51 | 54 | 55 => (displacement, 8),
        OPCODE_DS_LOAD => match instruction & 3 {
            // ld, ldu
            0 | 1 => (word_displacement, 8),
            // lwa
            2 => (word_displacement, 4),
            _ => return None,
        },
        OPCODE_DS_STORE => match instruction & 3 {
            // std, stdu
            0 | 1 => (word_displacement, 8),
            _ => return None,
        },
        _ => return None,
    };

    Some(Access {
        address: base(instruction, context).wrapping_add(displacement) as u32,
        length,
    })
}

/// X-form loads and stores (primary opcode 31): the effective address is
/// (RA|0) + RB, except for the immediate string forms.
fn indexed(instruction: u32, context: &Context) -> Option<Access> {
    let rb = (instruction >> 11) & 0x1f;
    let indexed = indexed_address(instruction, context);

    let access = match (instruction >> 1) & 0x3ff {
        // lbzx, lbzux, stbx, stbux, lvebx, stvebx
        87 | 119 | 215 | 247 | 7 | 135 => Access::element(indexed, 1),
        // lhzx, lhzux, lhax, lhaux, sthx, sthux, lhbrx, sthbrx
        279 | 311 | 343 | 375 | 407 | 439 | 790 | 918 => Access {
            address: indexed,
            length: 2,
        },
        // lvehx, stvehx
        39 | 167 => Access::element(indexed, 2),
        // lwzx, lwzux, stwx, stwux, lwax, lwaux, lwarx, stwcx., lwbrx,
        // stwbrx, lfsx, lfsux, stfsx, stfsux, stfiwx
        23 | 55 | 151 | 183 | 341 | 373 | 20 | 150 | 534 | 662 | 535 | 567 | 663 | 695 | 983 => {
            Access {
                address: indexed,
                length: 4,
            }
        }
        // lvewx, stvewx
        71 | 199 => Access::element(indexed, 4),
        // ldx, ldux, stdx, stdux, ldarx, stdcx., lfdx, lfdux, stfdx, stfdux,
        // ldbrx, stdbrx
        21 | 53 | 149 | 181 | 84 | 214 | 599 | 631 | 727 | 759 | 532 | 660 => Access {
            address: indexed,
            length: 8,
        },
        // lvx, lvxl, stvx, stvxl
        103 | 359 | 231 | 487 => Access::element(indexed, 16),
        // lvlx, lvlxl, stvlx, stvlxl
        519 | 775 | 647 | 903 => Access::left(indexed),
        // lvrx, lvrxl, stvrx, stvrxl
        551 | 807 | 679 | 935 => Access::right(indexed),
        // lswx, stswx: XER[57:63] bytes
        533 | 661 => Access {
            address: indexed,
            length: context.xer() & 0x7f,
        },
        // lswi, stswi: NB bytes at (RA|0), 32 when NB is 0
        597 | 725 => Access {
            address: base(instruction, context) as u32,
            length: if rb == 0 { 32 } else { rb },
        },
        _ => return None,
    };

    (access.length > 0).then_some(access)
}

/// VMX128 loads and stores (primary opcode 4): the effective address is
/// (RA|0) + RB. The extended opcode is the word masked with 0x7f3; the bits
/// under 0x00c are the high bits of the vector register number.
fn vmx128(instruction: u32, context: &Context) -> Option<Access> {
    let indexed = indexed_address(instruction, context);

    // lvsl128 and lvsr128 (0x003, 0x043) compute a permute control vector
    // without accessing storage.
    let access = match instruction & 0x7f3 {
        // lvewx128, stvewx128
        0x083 | 0x183 => Access::element(indexed, 4),
        // lvx128, stvx128, lvxl128, stvxl128
        0x0c3 | 0x1c3 | 0x2c3 | 0x3c3 => Access::element(indexed, 16),
        // lvlx128, stvlx128, lvlxl128, stvlxl128
        0x403 | 0x503 | 0x603 | 0x703 => Access::left(indexed),
        // lvrx128, stvrx128, lvrxl128, stvrxl128
        0x443 | 0x543 | 0x643 | 0x743 => Access::right(indexed),
        _ => return None,
    };

    (access.length > 0).then_some(access)
}

/// Low word of (RA|0) + RB.
fn indexed_address(instruction: u32, context: &Context) -> u32 {
    let rb = (instruction >> 11) & 0x1f;

    base(instruction, context).wrapping_add(gpr(context, rb)) as u32
}

/// (RA|0): register RA, or zero when RA is r0.
fn base(instruction: u32, context: &Context) -> u64 {
    match (instruction >> 16) & 0x1f {
        0 => 0,
        ra => gpr(context, ra),
    }
}

fn gpr(context: &Context, index: u32) -> u64 {
    match Gpr::new(index as u8) {
        Some(register) => context.gpr(register),
        None => unreachable!("a 5-bit register field names a register"),
    }
}

fn sign_extend_16(value: u32) -> u64 {
    i64::from(value as u16 as i16) as u64
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use super::*;

    #[test]
    fn decodes_accesses() {
        let mut context = Context::default();
        let registers = [
            (3, 0x8023_0ee0_u64),
            (4, 0x10),
            (6, 0xffff_ffff_8023_0000),
            (8, 6),
        ];
        for (index, value) in registers {
            context.set_gpr(Gpr::new(index).unwrap(), value);
        }
        context.set_xer(0x2000_0007);

        // Instruction words as a disassembler shows them.
        let instructions = [
            (0xf8e6_0ee0, "std r7,3808(r6)"),
            (0xe8e6_0ee0, "ld r7,3808(r6)"),
            (0xe8e6_0ee2, "lwa r7,3808(r6)"),
            (0x9083_0004, "stw r4,4(r3)"),
            (0x8883_ffff, "lbz r4,-1(r3)"),
            (0xb083_0006, "sth r4,6(r3)"),
            (0xd803_0008, "stfd f0,8(r3)"),
            (0xbfc3_0000, "stmw r30,0(r3)"),
            (0x7ca3_212e, "stwx r5,r3,r4"),
            (0x7ca0_212e, "stwx r5,0,r4"),
            (0x7ca3_212d, "stwcx. r5,r3,r4"),
            (0x7ca3_21ad, "stdcx. r5,r3,r4"),
            (0x7c03_21ce, "stvx v0,r3,r4"),
            (0x7c03_218e, "stvewx v0,r3,r4"),
            (0x7ca3_252a, "stswx r5,r3,r4"),
            (0x7ca3_45aa, "stswi r5,r3,8"),
            (0x7c03_27ec, "dcbz r3,r4"),
            (0x7ca3_2428, "ldbrx r5,r3,r4"),
            (0x7ca3_2528, "stdbrx r5,r3,r4"),
            (0x7c03_240e, "lvlx v0,r3,r4"),
            (0x7c03_250e, "stvlx v0,r3,r4"),
            (0x7c03_244e, "lvrx v0,r3,r4 at a quadword boundary"),
            (0x7c03_464e, "lvrxl v0,r3,r8"),
            (0x7c03_470e, "stvlxl v0,r3,r8"),
            (0x7c03_474e, "stvrxl v0,r3,r8"),
            (0x1003_2003, "lvsl128 v0,r3,r4"),
            (0x1003_2043, "lvsr128 v0,r3,r4"),
            (0x1003_4083, "lvewx128 v0,r3,r8"),
            (0x1083_40cf, "lvx128 v100,r3,r8"),
            (0x1003_4183, "stvewx128 v0,r3,r8"),
            (0x1003_41c3, "stvx128 v0,r3,r8"),
            (0x1003_42c3, "lvxl128 v0,r3,r8"),
            (0x1003_43c3, "stvxl128 v0,r3,r8"),
            (0x1003_4403, "lvlx128 v0,r3,r8"),
            (0x1003_4443, "lvrx128 v0,r3,r8"),
            (0x1003_4503, "stvlx128 v0,r3,r8"),
            (0x1003_4543, "stvrx128 v0,r3,r8"),
            (0x1003_4603, "lvlxl128 v0,r3,r8"),
            (0x1003_4643, "lvrxl128 v0,r3,r8"),
            (0x1003_4703, "stvlxl128 v0,r3,r8"),
            (0x1003_4743, "stvrxl128 v0,r3,r8"),
            (0x13e0_254f, "stvrx128 v127,0,r4 at a quadword boundary"),
            (0x3863_0004, "addi r3,r3,4"),
        ];

        let mut out = String::new();
        for (instruction, text) in instructions {
            match storage_access(instruction, &context) {
                Some(access) => writeln!(
                    out,
                    "{instruction:08x} {text}: {:#010x} {}",
                    access.address, access.length
                ),
                None => writeln!(out, "{instruction:08x} {text}: no decoded access"),
            }
            .unwrap();
        }

        insta::assert_snapshot!(out);
    }
}

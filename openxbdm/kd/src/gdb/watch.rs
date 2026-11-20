//! Data watchpoints through the data address breakpoint register (DABR,
//! SPR 1013).
//!
//! DABR fields (PowerPC ISA Book III-S): bits 0:60 hold the doubleword
//! address, bit 61 (BT) requires data translation to be on (MSR[DR] = 1)
//! for a match, bit 62 (DW) matches stores and bit 63 (DR) matches loads. A
//! match covers any access to the doubleword and is taken before the access
//! completes. The kernel's handler (0x8009c7e4) reports it as
//! `STATUS_SINGLE_STEP` with two parameters, 0 and the data address; the
//! trace interrupt reports the same status with one parameter.
//!
//! Since the register matches whole doublewords, the server decodes the
//! access of a matching instruction to tell whether it touched the watched
//! bytes.

use gdbstub::target::ext::breakpoints::WatchKind;
use openxbdm_kd_core::NtStatus;

use crate::access::Access;
use crate::stop::StopReport;

/// Bytes one register value covers.
const DOUBLEWORD: u32 = 8;

/// A register value that matches accesses.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Dabr(u32);

impl Dabr {
    /// Register contents for `dabr`. Zero selects neither loads nor stores,
    /// so it never matches.
    pub fn register(dabr: Option<Self>) -> u32 {
        dabr.map_or(0, |dabr| dabr.0)
    }
}

/// The one watched range, inside one aligned doubleword.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Watchpoint {
    address: u32,
    length: u32,
    kind: WatchKind,
}

impl Watchpoint {
    /// `None` when the range is empty, is not a 32-bit effective address
    /// (zero- or sign-extended), or does not lie in one aligned doubleword.
    pub fn new(address: u64, length: u64, kind: WatchKind) -> Option<Self> {
        let address = effective_address(address)?;
        let length = u32::try_from(length).ok().filter(|length| *length > 0)?;
        let end = (address % DOUBLEWORD).checked_add(length)?;
        if end > DOUBLEWORD {
            return None;
        }

        Some(Self {
            address,
            length,
            kind,
        })
    }

    pub fn kind(&self) -> WatchKind {
        self.kind
    }

    pub fn dabr(&self) -> Dabr {
        const TRANSLATION: u32 = 0x4;
        const STORES: u32 = 0x2;
        const LOADS: u32 = 0x1;

        let access = match self.kind {
            WatchKind::Write => STORES,
            WatchKind::Read => LOADS,
            WatchKind::ReadWrite => STORES | LOADS,
        };

        Dabr(self.address & !(DOUBLEWORD - 1) | TRANSLATION | access)
    }

    /// The first watched byte `access` touches. An access past the top of
    /// the 32-bit address space continues at address 0.
    pub fn first_accessed(&self, access: Access) -> Option<u32> {
        const SPACE: u64 = 1 << 32;

        let start = u64::from(access.address);
        let end = start + u64::from(access.length);
        let watch_start = u64::from(self.address);
        let watch_end = watch_start + u64::from(self.length);
        let overlaps = |from: u64, to: u64| from < watch_end && watch_start < to;

        if overlaps(start, end.min(SPACE)) {
            return Some(self.address.max(access.address));
        }

        (end > SPACE && overlaps(0, end - SPACE)).then_some(self.address)
    }
}

/// The data address of a data address breakpoint match, or `None` for any
/// other stop.
pub fn matched_data_address(stop: &StopReport) -> Option<u32> {
    const PARAMETERS: u32 = 2;

    let record = stop.exception?.record;
    if record.code != NtStatus::SINGLE_STEP || record.number_parameters != PARAMETERS {
        return None;
    }

    // The kernel passes the low word of the data address register.
    Some(record.information[1] as u32)
}

/// A 32-bit effective address as the debugger may pass it: zero-extended,
/// or sign-extended by a 64-bit debugger.
fn effective_address(address: u64) -> Option<u32> {
    let low = address as u32;
    let high = (address >> 32) as u32;
    let sign_extended = high == u32::MAX && low & 0x8000_0000 != 0;

    (high == 0 || sign_extended).then_some(low)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use super::*;

    #[test]
    fn encodes_ranges() {
        let cases = [
            (0x8023_0ee4, 4, WatchKind::Write),
            (0xffff_ffff_8023_0ee4, 4, WatchKind::Write),
            (0x8023_0ee0, 8, WatchKind::Read),
            (0x8023_0ee7, 1, WatchKind::ReadWrite),
            (0x8023_0ee6, 4, WatchKind::Write),
            (0x8023_0ee0, 16, WatchKind::Write),
            (0x8023_0ee0, 0, WatchKind::Write),
            (0x0000_0001_8023_0ee0, 4, WatchKind::Write),
            (0xffff_ffff_0023_0ee0, 4, WatchKind::Write),
        ];

        let mut out = String::new();
        for (address, length, kind) in cases {
            let dabr = Watchpoint::new(address, length, kind)
                .map(|watchpoint| Dabr::register(Some(watchpoint.dabr())));
            match dabr {
                Some(dabr) => writeln!(out, "{address:#x} {length} {kind:?}: {dabr:#010x}"),
                None => writeln!(out, "{address:#x} {length} {kind:?}: rejected"),
            }
            .unwrap();
        }

        insta::assert_snapshot!(out);
    }

    #[test]
    fn finds_accessed_bytes() {
        let watchpoint = Watchpoint::new(0x8023_0ee4, 4, WatchKind::Write).unwrap();
        let low = Watchpoint::new(0x0000_0004, 4, WatchKind::Write).unwrap();
        let access = |address, length| Access { address, length };
        let cases = [
            ("doubleword store", watchpoint, access(0x8023_0ee0, 8)),
            ("word beside", watchpoint, access(0x8023_0ee0, 4)),
            ("byte inside", watchpoint, access(0x8023_0ee6, 1)),
            (
                "string wrapping onto the watch",
                low,
                access(0xffff_fffc, 12),
            ),
            (
                "string wrapping short of the watch",
                low,
                access(0xffff_fffc, 8),
            ),
        ];

        let mut out = String::new();
        for (name, watchpoint, access) in cases {
            writeln!(out, "{name}: {:x?}", watchpoint.first_accessed(access)).unwrap();
        }

        insta::assert_snapshot!(out);
    }
}

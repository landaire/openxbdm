//! Timing of repeated host packets.

use std::time::Duration;
use std::time::Instant;

use openxbdm_kd_core::session::REPEAT_INTERVAL;

/// Repeats before the peer counts as gone. A kernel that waits for the host
/// sends a beacon every 3 s, and that starts the repeats again.
const MAX_REPEATS: u32 = 20;

/// Schedules the repeats of one unacknowledged packet.
#[derive(Debug)]
pub(crate) struct Resend {
    sent_at: Instant,
    repeats: u32,
}

impl Resend {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            sent_at: now,
            repeats: 0,
        }
    }

    pub(crate) fn sent(&mut self, now: Instant) {
        self.sent_at = now;
        self.repeats += 1;
    }

    /// The peer sent something.
    pub(crate) fn heard(&mut self) {
        self.repeats = 0;
    }

    pub(crate) fn is_due(&self, now: Instant) -> bool {
        !self.is_exhausted() && self.elapsed(now) >= REPEAT_INTERVAL
    }

    fn is_exhausted(&self) -> bool {
        self.repeats >= MAX_REPEATS
    }

    fn elapsed(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.sent_at)
    }
}

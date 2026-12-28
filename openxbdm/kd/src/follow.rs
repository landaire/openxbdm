//! Which console is the target while its kernels come and go.
//!
//! kdnet has no authentication, so the host keeps to one console: the one
//! with the hardware address of the first target. It goes to another network
//! address only when that console sends from there and the kernel at the old
//! address ended or is silent.

use std::net::SocketAddr;
use std::time::Duration;
use std::time::Instant;

use openxbdm_kd_core::packet::Datagram;
use openxbdm_kd_core::packet::HEADER_LEN;
use openxbdm_kd_core::session::Session;

use crate::error::KdError;
use crate::hardware_address::HardwareAddress;

/// Silence after which the target counts as gone: two missed beacons, which
/// a kernel sends every 3 s.
const SILENCE: Duration = Duration::from_millis(6500);

/// The current target as the client knows it.
pub(crate) struct Target<'a> {
    pub(crate) address: SocketAddr,
    pub(crate) ended: bool,
    pub(crate) session: &'a Session,
}

/// What the client does with a received datagram.
pub(crate) enum Handling {
    /// It belongs to the session with the target.
    Target,
    /// The console runs at this address now. A new session begins with
    /// `start`, or with the datagram without one.
    Moved {
        start: Option<Vec<u8>>,
    },
    /// The console started a kernel while the target still seems to run.
    /// With this acknowledgement the kernel waits in its first load.
    Held {
        control: Option<[u8; HEADER_LEN]>,
    },
    /// A kernel started that is not served. It gives up the debugger when it
    /// gets no answer.
    Refused(Refusal),
    Ignored,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    OtherConsole,
    /// The hardware address of this console, or of the target, is not known.
    Unidentified,
}

/// The first packet of a kernel that waits for the host.
struct Start {
    address: SocketAddr,
    datagram: Vec<u8>,
}

struct Lookup {
    address: SocketAddr,
    at: Instant,
    found: Option<HardwareAddress>,
}

pub(crate) struct Follower {
    console: Option<HardwareAddress>,
    target_heard: Instant,
    /// Another console started at the address of the target.
    is_address_lost: bool,
    held: Option<Start>,
    lookup: Option<Lookup>,
}

impl Follower {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            console: None,
            target_heard: now,
            is_address_lost: false,
            held: None,
            lookup: None,
        }
    }

    /// `clock` is the session time at `now`; `look_up` finds the hardware
    /// address of a machine.
    pub(crate) fn receive(
        &mut self,
        source: SocketAddr,
        datagram: &[u8],
        now: Instant,
        clock: Duration,
        target: &Target<'_>,
        mut look_up: impl FnMut(SocketAddr) -> Option<HardwareAddress>,
    ) -> Result<Handling, KdError> {
        if source == target.address {
            return Ok(self.receive_from_target(datagram, now, clock, target, look_up));
        }

        let is_valid = source.port() == target.address.port()
            && match Datagram::decode(datagram) {
                Ok(Datagram::Beacon(_)) => true,
                Ok(Datagram::Data(packet)) => packet.verify().is_ok(),
                _ => false,
            };
        if !is_valid {
            return Ok(Handling::Ignored);
        }

        if self.console.is_none() {
            self.console = self.identify(target.address, now, &mut look_up);
        }
        let identity = self.identify(source, now, look_up);
        let mut fresh = Session::new();
        let is_start = fresh.is_new_kernel_start(datagram, clock);

        if self.console.is_none() || identity != self.console {
            return Ok(match identity.and(self.console) {
                _ if !is_start => Handling::Ignored,
                Some(_) => Handling::Refused(Refusal::OtherConsole),
                None => Handling::Refused(Refusal::Unidentified),
            });
        }

        let is_target_gone = target.ended
            || self.is_address_lost
            || now.saturating_duration_since(self.target_heard) > SILENCE;
        if is_target_gone {
            let held = self.held.take().filter(|held| held.address == source);
            self.target_heard = now;
            self.is_address_lost = false;

            return Ok(Handling::Moved {
                start: held.map(|held| held.datagram).filter(|_| !is_start),
            });
        }

        if !is_start {
            return Ok(Handling::Ignored);
        }

        // It waits without a limit of time: its beacons go on, and the first
        // one after the target is gone moves the session.
        self.held = Some(Start {
            address: source,
            datagram: datagram.to_vec(),
        });

        Ok(Handling::Held {
            control: fresh.receive(datagram, clock)?.reply,
        })
    }

    fn receive_from_target(
        &mut self,
        datagram: &[u8],
        now: Instant,
        clock: Duration,
        target: &Target<'_>,
        look_up: impl FnMut(SocketAddr) -> Option<HardwareAddress>,
    ) -> Handling {
        let is_start = if self.is_address_lost {
            Session::new().is_new_kernel_start(datagram, clock)
        } else {
            target.session.is_new_kernel_start(datagram, clock)
        };

        if is_start || self.console.is_none() {
            let identity = self.identify(target.address, now, look_up);
            self.console = self.console.or(identity);
            self.is_address_lost = identity.is_some_and(|identity| Some(identity) != self.console);
        }
        if self.is_address_lost {
            return match is_start {
                true => Handling::Refused(Refusal::OtherConsole),
                false => Handling::Ignored,
            };
        }

        self.target_heard = now;
        Handling::Target
    }

    /// Looks `address` up, at most once between two copies of a packet: other
    /// systems than Linux run a command for it.
    fn identify(
        &mut self,
        address: SocketAddr,
        now: Instant,
        mut look_up: impl FnMut(SocketAddr) -> Option<HardwareAddress>,
    ) -> Option<HardwareAddress> {
        const VALID: Duration = Duration::from_millis(400);

        if let Some(lookup) = &self.lookup
            && lookup.address == address
            && now.saturating_duration_since(lookup.at) < VALID
        {
            return lookup.found;
        }

        let found = look_up(address);
        self.lookup = Some(Lookup {
            address,
            at: now,
            found,
        });

        found
    }
}

//! Host side of the packet exchange.
//!
//! Kernel behavior this models (0x801ba588 receive, 0x801ba848 send):
//!
//! - Every data packet is answered with an acknowledgement echoing its id.
//!   A bad checksum, bad length, or unexpected type is answered with a
//!   resend request instead.
//! - A sender keeps one data packet outstanding and retransmits it until
//!   it is acknowledged. The kernel retries every 0.5 s and gives up some
//!   messages after three retries; the next message then has the same id.
//! - The kernel's id advances only with an acknowledgement, so its next
//!   packet has the last id or the one after it, and a packet with id 0
//!   comes from a kernel that no host has answered.
//! - A reset sets the receiver's expected id to the reset's id; the kernel
//!   answers with a reset carrying its own next id and repeats its last
//!   state change.
//! - While waiting for an acknowledgement the kernel treats a data packet
//!   carrying its expected id as an implicit acknowledgement and requests
//!   a resend of it. It acknowledges and drops any other data packet.
//!
//! The host mirrors this: one outstanding packet, and a reset for a kernel
//! whose expected id is not known. An acknowledgement retires the host's
//! packet, and so does the kernel's next message: the kernel sends none
//! while it waits for the host. The one exception is a stop that the kernel
//! repeats under a new id after a reset.

mod error;

use core::time::Duration;

use crate::DecodeError;
use crate::packet::Beacon;
use crate::packet::ControlKind;
use crate::packet::ControlPacket;
use crate::packet::DataPacket;
use crate::packet::Datagram;
use crate::packet::HEADER_LEN;
use crate::packet::MAX_DATAGRAM_LEN;
use crate::packet::PacketHeader;
use crate::packet::PacketId;
use crate::packet::PacketType;
use crate::packet::Verified;
use crate::packet::encode_data;
use crate::state_change::StateChange;

pub use self::error::SessionError;

/// Interval in which the kernel repeats an unacknowledged packet.
pub const REPEAT_INTERVAL: Duration = Duration::from_millis(500);
/// A copy that arrives later is another packet: the kernel sends a packet
/// four times before it gives up.
const REPEAT_WINDOW: Duration = Duration::from_secs(2);
/// Copies closer together are one packet that the network delivered twice.
const MIN_REPEAT_INTERVAL: Duration = Duration::from_millis(400);

/// Answer to a beacon. Any datagram from the host sets the kernel's
/// debugger-present flag, without which it neither prints nor requests host
/// files. The kernel's own ids are even, so it ignores this acknowledgement.
const PRESENCE: ControlPacket = ControlPacket::new(ControlKind::Acknowledge, PacketId(u32::MAX));

/// How a data packet follows the one before it.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Sequence {
    /// The kernel's next message.
    Next,
    /// The stop before a reset under a new id. The kernel has not read the
    /// outstanding packet yet.
    RepeatedStop,
    /// The first message heard from another kernel at the same address. The
    /// session began anew.
    NewKernel,
}

#[derive(Debug, Clone)]
pub enum Event<'a> {
    /// A new data packet.
    Data {
        packet: DataPacket<'a, Verified>,
        sequence: Sequence,
    },
    /// A copy of the last data packet. The host's answer is outstanding
    /// again when there is one.
    Duplicate(PacketId),
    /// A packet whose id does not follow the last one: a late copy, or a
    /// packet of an earlier kernel. It is not acknowledged, so a kernel that
    /// means it sends it again and is then heard as a new one.
    OutOfOrder(PacketId),
    /// A data packet that failed validation; a resend was requested.
    Corrupt(DecodeError),
    /// The outstanding packet was acknowledged.
    Acknowledged(PacketId),
    /// An acknowledgement for a packet that is not outstanding.
    UnmatchedAcknowledge(PacketId),
    /// The kernel asks for the outstanding packet again.
    ResendRequested,
    /// The kernel reset packet numbering; `target_next_id` is the id of
    /// its next data packet.
    Reset {
        target_next_id: PacketId,
    },
    Beacon(Beacon),
}

#[derive(Debug, Clone)]
pub struct Received<'a> {
    /// Control packet to transmit in response.
    pub reply: Option<[u8; HEADER_LEN]>,
    pub event: Event<'a>,
}

#[derive(Debug, Copy, Clone)]
struct Seen {
    header: PacketHeader,
    at: Duration,
}

impl Seen {
    fn is_copy(&self, header: &PacketHeader, now: Duration) -> bool {
        self.header == *header && now.saturating_sub(self.at) <= REPEAT_WINDOW
    }
}

enum Order {
    Copy,
    Unexplained,
    Follows(Sequence),
}

/// Times are measured from any fixed start.
pub struct Session {
    next_send_id: PacketId,
    /// The kernel expects `next_send_id`.
    synchronized: bool,

    last: Option<Seen>,
    /// The packet with the first id, whose late copy must not pass for a
    /// new kernel.
    first: Option<Seen>,
    unexplained: Option<Seen>,

    outstanding: Option<PacketId>,
    /// The acknowledged answer to the last packet, still in the buffer.
    answered: Option<PacketId>,
    outstanding_len: usize,
    outstanding_bytes: [u8; MAX_DATAGRAM_LEN],
}

impl Session {
    pub const fn new() -> Self {
        Self {
            next_send_id: PacketId::HOST_INITIAL,
            synchronized: false,
            last: None,
            first: None,
            unexplained: None,
            outstanding: None,
            answered: None,
            outstanding_len: 0,
            outstanding_bytes: [0; MAX_DATAGRAM_LEN],
        }
    }

    pub fn outstanding(&self) -> Option<PacketId> {
        self.outstanding
    }

    /// Whether the kernel is known to expect the host's next id. It is after
    /// a reset, and when the session began with the kernel's first packet.
    pub fn is_synchronized(&self) -> bool {
        self.synchronized
    }

    /// Whether the kernel has sent a data packet in this session.
    pub fn has_received(&self) -> bool {
        self.last.is_some()
    }

    /// Whether `datagram` is the first packet of a kernel, and not a copy of
    /// the one that this session began with.
    pub fn is_new_kernel_start(&self, datagram: &[u8], now: Duration) -> bool {
        let Ok(Datagram::Data(packet)) = Datagram::decode(datagram) else {
            return false;
        };
        let Ok(packet) = packet.verify() else {
            return false;
        };

        packet.id() == PacketId::TARGET_INITIAL
            && is_kernel_load(&packet)
            && matches!(self.order(&packet, now), Order::Follows(_))
    }

    /// Encodes a data packet and makes it the outstanding packet. Returns
    /// the datagram to transmit.
    pub fn send(
        &mut self,
        packet_type: PacketType,
        parts: &[&[u8]],
    ) -> Result<&[u8], SessionError> {
        if let Some(outstanding) = self.outstanding {
            return Err(SessionError::Outstanding { outstanding });
        }

        let id = self.next_send_id;
        let length = encode_data(&mut self.outstanding_bytes, packet_type, id, parts)?;

        self.next_send_id = id.next();
        self.outstanding = Some(id);
        self.answered = None;
        self.outstanding_len = length;

        Ok(&self.outstanding_bytes[..length])
    }

    /// The outstanding datagram, for retransmission after a timeout or a
    /// resend request.
    pub fn retransmission(&self) -> Option<&[u8]> {
        self.outstanding
            .map(|_| &self.outstanding_bytes[..self.outstanding_len])
    }

    /// Forgets the outstanding packet without an acknowledgement. Whether
    /// the kernel read it stays unknown.
    pub fn abandon(&mut self) {
        self.outstanding = None;
        self.answered = None;
        self.synchronized = false;
    }

    /// Takes back the outstanding packet, which the kernel has not read.
    fn withdraw(&mut self) {
        if let Some(id) = self.outstanding.take() {
            self.next_send_id = id;
        }
        self.answered = None;
    }

    /// Starts renumbering. The kernel adopts the returned packet's id as
    /// its expected id.
    pub fn reset(&mut self) -> [u8; HEADER_LEN] {
        self.outstanding = None;
        self.answered = None;
        self.synchronized = false;
        self.last = None;
        self.first = None;
        self.unexplained = None;

        ControlPacket::new(ControlKind::Reset, self.next_send_id).encode()
    }

    pub fn receive<'a>(
        &mut self,
        datagram: &'a [u8],
        now: Duration,
    ) -> Result<Received<'a>, DecodeError> {
        let decoded = match Datagram::decode(datagram) {
            Ok(decoded) => decoded,
            Err(
                error @ (DecodeError::PayloadTooLarge { .. }
                | DecodeError::PayloadLengthMismatch { .. }),
            ) => {
                return Ok(self.corrupt(error));
            }
            Err(error) => return Err(error),
        };

        let received = match decoded {
            Datagram::Data(packet) => match packet.verify() {
                Err(error) => self.corrupt(error),
                Ok(packet) => self.receive_data(packet, now),
            },
            Datagram::Control(control) => {
                let event = match control.kind {
                    ControlKind::Acknowledge if self.outstanding == Some(control.id) => {
                        self.outstanding = None;
                        self.answered = Some(control.id);
                        Event::Acknowledged(control.id)
                    }
                    ControlKind::Acknowledge => Event::UnmatchedAcknowledge(control.id),
                    ControlKind::Resend => Event::ResendRequested,
                    ControlKind::Reset => {
                        self.last = None;
                        self.first = None;
                        self.unexplained = None;
                        self.synchronized = true;
                        Event::Reset {
                            target_next_id: control.id,
                        }
                    }
                };

                Received { reply: None, event }
            }
            Datagram::Beacon(beacon) => Received {
                reply: Some(PRESENCE.encode()),
                event: Event::Beacon(beacon),
            },
            Datagram::BreakIn => {
                return Err(DecodeError::UnrecognizedShortDatagram {
                    length: datagram.len(),
                });
            }
        };

        Ok(received)
    }

    fn receive_data<'a>(
        &mut self,
        packet: DataPacket<'a, Verified>,
        now: Duration,
    ) -> Received<'a> {
        let header = *packet.header();
        let id = header.id;
        let seen = Seen { header, at: now };
        let reply = Some(ControlPacket::new(ControlKind::Acknowledge, id).encode());

        let sequence = match self.order(&packet, now) {
            Order::Copy => {
                self.last = Some(seen);
                // The kernel sends its packet again while it has not read an
                // acknowledgement. It then dropped an answer whose id it did
                // not expect, although it acknowledged it.
                if self.outstanding.is_none() {
                    self.outstanding = self.answered.take();
                }

                return Received {
                    reply,
                    event: Event::Duplicate(id),
                };
            }
            Order::Unexplained => {
                self.unexplained = Some(seen);

                return Received {
                    reply: None,
                    event: Event::OutOfOrder(id),
                };
            }
            Order::Follows(sequence) => sequence,
        };

        match sequence {
            Sequence::NewKernel => *self = Self::new(),
            Sequence::RepeatedStop => {}
            // The message before was given up, and the answer to it unread.
            Sequence::Next if self.last.is_some_and(|last| last.header.id == id) => {
                self.withdraw();
            }
            Sequence::Next => {
                self.outstanding = None;
                self.answered = None;
            }
        }

        if id == PacketId::TARGET_INITIAL {
            self.synchronized = self.next_send_id == PacketId::HOST_INITIAL;
            self.first = Some(seen);
        }
        self.last = Some(seen);
        self.unexplained = None;

        Received {
            reply,
            event: Event::Data { packet, sequence },
        }
    }

    fn order(&self, packet: &DataPacket<'_, Verified>, now: Duration) -> Order {
        /// Messages that can be missing between two: the kernel takes a data
        /// packet of the host for the acknowledgement of a lost message.
        const MAX_MISSING: u32 = 1;

        let header = packet.header();
        let Some(last) = self.last else {
            let is_stop = header.packet_type == PacketType::STATE_CHANGE;

            return Order::Follows(if is_stop && self.outstanding.is_some() {
                Sequence::RepeatedStop
            } else {
                Sequence::Next
            });
        };

        // The kernel repeats a message that needs an answer without end. The
        // first packet of two kernels is the same.
        let is_unanswered = self.outstanding.is_some()
            || self.answered.is_some() && header.id != PacketId::TARGET_INITIAL;
        if last.header == *header && (is_unanswered || last.is_copy(header, now)) {
            return Order::Copy;
        }

        if header.id == PacketId::TARGET_INITIAL {
            if self.first.is_some_and(|first| first.is_copy(header, now)) {
                return Order::Unexplained;
            }

            let is_new = last.header.id != PacketId::TARGET_INITIAL || is_kernel_load(packet);
            return Order::Follows(if is_new {
                Sequence::NewKernel
            } else {
                Sequence::Next
            });
        }

        // Ids are even; an odd distance is out of range as well.
        let distance = header.id.0.wrapping_sub(last.header.id.0);
        if distance.is_multiple_of(2) && distance / 2 <= 1 + MAX_MISSING {
            return Order::Follows(Sequence::Next);
        }

        let is_repeated = self.unexplained.is_some_and(|seen| {
            seen.is_copy(header, now) && now.saturating_sub(seen.at) >= MIN_REPEAT_INTERVAL
        });
        if is_repeated {
            Order::Follows(Sequence::NewKernel)
        } else {
            Order::Unexplained
        }
    }

    fn corrupt<'a>(&self, error: DecodeError) -> Received<'a> {
        Received {
            reply: Some(ControlPacket::new(ControlKind::Resend, PacketId(0)).encode()),
            event: Event::Corrupt(error),
        }
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

fn is_kernel_load(packet: &DataPacket<'_, Verified>) -> bool {
    packet.packet_type() == PacketType::STATE_CHANGE
        && StateChange::decode(packet.payload()).is_ok_and(|change| change.is_kernel_load())
}

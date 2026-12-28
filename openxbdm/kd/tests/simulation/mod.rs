//! Consoles and the network between them and the host, in simulated time.
//!
//! The kernels follow the state machine of the kdnet transport in
//! `docs/re-notes/kd.md`: retries that give up, the debugger-present flag,
//! implicit acknowledgements, resets, beacons, and a receive queue that a busy
//! kernel does not read.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::fmt::Write;
use std::io;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::ops::Range;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;
use std::time::Instant;

use openxbdm_kd::client::Direction;
use openxbdm_kd::describe::describe;
use openxbdm_kd::hardware_address::HardwareAddress;
use openxbdm_kd::transport::DatagramTransport;
use openxbdm_kd_core::file_io::FileIoReply;
use openxbdm_kd_core::file_io::MAX_READ_LEN;
use openxbdm_kd_core::manipulate::ApiNumber;
use openxbdm_kd_core::packet::Beacon;
use openxbdm_kd_core::packet::ControlKind;
use openxbdm_kd_core::packet::ControlPacket;
use openxbdm_kd_core::packet::Datagram;
use openxbdm_kd_core::packet::MAX_DATAGRAM_LEN;
use openxbdm_kd_core::packet::PacketId;
use openxbdm_kd_core::packet::PacketType;
use openxbdm_kd_core::packet::encode_data;

const LATENCY: Duration = Duration::from_millis(1);
const RECEIVE_TIMEOUT: Duration = Duration::from_millis(500);
const BEACON_INTERVAL: Duration = Duration::from_secs(3);
/// From the network setup to the first packet, without receiving.
const START_DELAY: Duration = Duration::from_secs(5);
const RETRIES: u32 = 3;
const RECEIVE_QUEUE: usize = 16;
/// Simulated time after which a test that does not end fails.
const LIMIT: Duration = Duration::from_secs(3600);
/// The host is observed this long after the last kernel is done.
const REST: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub enum Step {
    Load(&'static str),
    /// Prints when the debugger is present.
    Print(&'static str),
    /// Opens, reads and closes a host file, as the module loader does.
    Fetch(&'static str),
    /// An exception that ends in a stop.
    Fault,
    /// Runs and polls the network.
    Run(Duration),
    /// Neither polls nor sends, as while a dump is written.
    Busy(Duration),
    /// Announces the end, as before a reboot or a shadow boot.
    End,
    /// Ends without an announcement, as at a loss of power.
    Reset,
}

#[derive(Debug, Clone)]
pub struct Boot {
    pub address: SocketAddr,
    /// From the end of the previous kernel to the network setup.
    pub delay: Duration,
    pub steps: Vec<Step>,
}

/// What a kernel got from the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Served {
        path: &'static str,
        bytes: Vec<u8>,
    },
    NotServed {
        path: &'static str,
    },
    /// Continues that the kernel read in the stop of a fault.
    Continued,
}

#[derive(Debug, Default, Clone)]
pub struct Faults {
    /// Indexes of lost datagrams, counted over both directions.
    pub lost: Vec<usize>,
    /// Indexes of datagrams that arrive again after a delay.
    pub doubled: Vec<(usize, Duration)>,
    /// The kernel of the first console ends with the console's datagram of
    /// this index.
    pub cut: Option<usize>,
    /// Every first packet of the kernel of this boot of the first console is
    /// lost.
    pub lost_start: Option<usize>,
    /// Every datagram is lost for this long, from the one with this index on.
    pub outage: Option<(usize, Duration)>,
}

pub struct Console {
    hardware_address: HardwareAddress,
    /// The host's ARP table has the console.
    is_known: bool,
    boots: VecDeque<Boot>,
    boot: usize,
    kernel: Option<Kernel>,
    /// Events of earlier kernels do not reach the current one.
    generation: usize,
    /// Datagrams of the console, with those before the host started.
    sent: usize,
    sent_before_host: usize,
    pub outcomes: Vec<(usize, Outcome)>,
    /// When the kernel of each boot set up the network.
    pub started: Vec<(usize, Duration)>,
    /// Boots whose kernel gave up a message.
    pub gave_up: BTreeSet<usize>,
}

impl Console {
    pub fn new(hardware_address: HardwareAddress, boots: impl IntoIterator<Item = Boot>) -> Self {
        Self {
            hardware_address,
            is_known: true,
            boots: boots.into_iter().collect(),
            boot: 0,
            kernel: None,
            generation: 0,
            sent: 0,
            sent_before_host: 0,
            outcomes: Vec::new(),
            started: Vec::new(),
            gave_up: BTreeSet::new(),
        }
    }

    /// Indexes of the datagrams that the host could receive.
    pub fn heard(&self) -> Range<usize> {
        self.sent_before_host..self.sent
    }

    pub fn is_running(&self) -> bool {
        self.kernel.is_some()
    }

    pub fn unknown(mut self) -> Self {
        self.is_known = false;
        self
    }
}

struct Kernel {
    address: SocketAddr,
    steps: VecDeque<Step>,
    state: State,
    /// The timer of the current state; earlier timers are void.
    timer: usize,
    next_id: PacketId,
    expected: PacketId,
    is_debugger_present: bool,
    /// In the load of its own image.
    is_loading: bool,
    queue: VecDeque<Vec<u8>>,
    last_beacon: Duration,
}

#[derive(Debug, Clone)]
enum State {
    Between,
    Running {
        until: Duration,
    },
    Busy,
    /// Waits for the acknowledgement of `packet`.
    Sending {
        packet: Packet,
        retries: u32,
        exchange: Exchange,
    },
    /// Waits for a host packet of the exchange.
    Receiving {
        exchange: Exchange,
    },
    Done,
}

#[derive(Debug, Clone)]
struct Packet {
    packet_type: PacketType,
    payload: Vec<u8>,
    gives_up: bool,
}

/// What the kernel is in the middle of.
#[derive(Debug, Clone)]
enum Exchange {
    Print,
    Stop {
        change: Packet,
        is_fault: bool,
        is_end: bool,
    },
    Open {
        path: &'static str,
        request: Packet,
    },
    Read {
        path: &'static str,
        handle: u64,
        size: u64,
        bytes: Vec<u8>,
        request: Packet,
    },
    Close {
        path: &'static str,
        bytes: Vec<u8>,
        request: Packet,
    },
}

enum Event {
    PowerOn {
        console: usize,
        generation: usize,
    },
    Timer {
        console: usize,
        generation: usize,
        timer: usize,
    },
    ToConsole {
        console: usize,
        address: SocketAddr,
        datagram: Vec<u8>,
    },
    ToHost {
        source: SocketAddr,
        datagram: Vec<u8>,
    },
}

pub struct Exchanged {
    pub at: Duration,
    pub direction: Direction,
    pub peer: SocketAddr,
    datagram: Vec<u8>,
}

pub struct World {
    now: Duration,
    order: usize,
    timeline: BinaryHeap<Reverse<(Duration, usize)>>,
    events: Vec<Option<Event>>,
    pub consoles: Vec<Console>,
    inbox: VecDeque<(SocketAddr, Vec<u8>)>,
    faults: Faults,
    outage_ends: Duration,
    /// Datagrams of both directions.
    pub datagrams: usize,
    /// The datagrams that the host sent and received.
    pub exchanged: Vec<Exchanged>,
    pub receives: usize,
    arp_table: HashMap<IpAddr, Option<HardwareAddress>>,
    done_at: Option<Duration>,
}

impl World {
    pub fn new(consoles: Vec<Console>, faults: Faults) -> Self {
        let mut world = Self {
            now: Duration::ZERO,
            order: 0,
            timeline: BinaryHeap::new(),
            events: Vec::new(),
            consoles,
            inbox: VecDeque::new(),
            faults,
            outage_ends: Duration::ZERO,
            datagrams: 0,
            exchanged: Vec::new(),
            receives: 0,
            arp_table: HashMap::new(),
            done_at: None,
        };
        for console in 0..world.consoles.len() {
            world.schedule_boot(console);
        }

        world
    }

    fn schedule(&mut self, at: Duration, event: Event) {
        self.timeline.push(Reverse((at, self.order)));
        self.events.push(Some(event));
        self.order += 1;
    }

    fn schedule_boot(&mut self, console: usize) {
        let state = &mut self.consoles[console];
        state.kernel = None;
        state.generation += 1;
        let generation = state.generation;
        let Some(delay) = state.boots.front().map(|boot| boot.delay) else {
            return;
        };

        self.schedule(
            self.now + delay,
            Event::PowerOn {
                console,
                generation,
            },
        );
    }

    /// Puts a datagram on the network, with the faults of its index.
    fn carry(&mut self, make: impl Fn() -> Event) {
        let index = self.datagrams;
        self.datagrams += 1;

        if let Some((first, length)) = self.faults.outage
            && index == first
        {
            self.outage_ends = self.now + length;
        }

        if !self.faults.lost.contains(&index) && self.now >= self.outage_ends {
            self.schedule(self.now + LATENCY, make());
        }
        let copies: Vec<Duration> = self
            .faults
            .doubled
            .iter()
            .filter(|(doubled, _)| *doubled == index)
            .map(|(_, delay)| *delay)
            .collect();
        for delay in copies {
            self.schedule(self.now + LATENCY + delay, make());
        }
    }

    fn send_to_host(&mut self, console: usize, datagram: Vec<u8>) {
        let state = &mut self.consoles[console];
        let Some(kernel) = &mut state.kernel else {
            return;
        };
        let source = kernel.address;
        let index = state.sent;
        state.sent += 1;
        let is_first = matches!(
            Datagram::decode(&datagram),
            Ok(Datagram::Data(packet)) if packet.id() == PacketId::TARGET_INITIAL
        ) && kernel.is_loading;
        let is_lost = console == 0 && is_first && self.faults.lost_start == Some(state.boot);

        if !is_lost {
            self.carry(|| Event::ToHost {
                source,
                datagram: datagram.clone(),
            });
        }

        if console == 0 && self.faults.cut == Some(index) {
            self.consoles[0].boots.pop_front();
            self.consoles[0].boot += 1;
            self.schedule_boot(0);
        }
    }

    fn kernel(&mut self, console: usize) -> Option<&mut Kernel> {
        self.consoles[console].kernel.as_mut()
    }

    fn set_state(&mut self, console: usize, state: State, wake: Option<Duration>) {
        let generation = self.consoles[console].generation;
        let Some(kernel) = self.kernel(console) else {
            return;
        };
        kernel.state = state;
        kernel.timer += 1;
        let timer = kernel.timer;

        if let Some(wake) = wake {
            self.schedule(
                wake,
                Event::Timer {
                    console,
                    generation,
                    timer,
                },
            );
        }
    }

    fn beacon(&mut self, console: usize) {
        let now = self.now;
        let Some(kernel) = self.kernel(console) else {
            return;
        };
        kernel.last_beacon = now;

        let beacon = Beacon {
            unidentified: 0,
            host_address: "192.168.1.74".parse().unwrap(),
        };
        self.send_to_host(console, beacon.encode().to_vec());
    }

    fn beacon_if_due(&mut self, console: usize) {
        let now = self.now;
        if self
            .kernel(console)
            .is_some_and(|kernel| now >= kernel.last_beacon + BEACON_INTERVAL)
        {
            self.beacon(console);
        }
    }

    fn control(&mut self, console: usize, kind: ControlKind, id: PacketId) {
        self.send_to_host(console, ControlPacket::new(kind, id).encode().to_vec());
    }

    /// Sends `packet` and waits for its acknowledgement.
    fn transmit(&mut self, console: usize, packet: Packet, retries: u32, exchange: Exchange) {
        let Some(kernel) = self.kernel(console) else {
            return;
        };
        let mut datagram = vec![0; MAX_DATAGRAM_LEN];
        let length = encode_data(
            &mut datagram,
            packet.packet_type,
            kernel.next_id,
            &[&packet.payload],
        )
        .unwrap();
        datagram.truncate(length);

        let deadline = self.now + RECEIVE_TIMEOUT;
        self.set_state(
            console,
            State::Sending {
                packet,
                retries,
                exchange,
            },
            Some(deadline),
        );
        self.send_to_host(console, datagram);
    }

    fn receive_packet(&mut self, console: usize, exchange: Exchange) {
        let wake = self.now + RECEIVE_TIMEOUT;
        self.set_state(console, State::Receiving { exchange }, Some(wake));
        self.read_queue(console);
    }

    fn step(&mut self, console: usize) {
        let now = self.now;
        let Some(kernel) = self.kernel(console) else {
            return;
        };
        let is_present = kernel.is_debugger_present;
        kernel.is_loading = kernel.next_id == PacketId::TARGET_INITIAL
            && matches!(kernel.steps.front(), Some(Step::Load("xboxkrnl.exe")));
        let Some(step) = kernel.steps.pop_front() else {
            self.set_state(console, State::Done, Some(now + RECEIVE_TIMEOUT));
            return;
        };

        match step {
            Step::Run(length) => {
                let until = now + length;
                self.set_state(console, State::Running { until }, Some(now + tick(length)));
                self.read_queue(console);
            }
            Step::Busy(length) => {
                self.set_state(console, State::Busy, Some(now + length));
            }
            Step::Print(text) if is_present => {
                let mut payload = vec![0; 0x10];
                payload[..4].copy_from_slice(&0x3230u32.to_le_bytes());
                payload[8..0xc].copy_from_slice(&(text.len() as u32).to_le_bytes());
                payload.extend_from_slice(text.as_bytes());
                self.transmit(
                    console,
                    Packet {
                        packet_type: PacketType::DEBUG_IO,
                        payload,
                        gives_up: true,
                    },
                    RETRIES,
                    Exchange::Print,
                );
            }
            Step::Load(name) if is_present => {
                self.stop(console, load(name, 0x8004_0000, 0x24_0000, false), false);
            }
            Step::End if is_present => self.stop(console, load("", u64::MAX, 0, true), false),
            Step::Fault if is_present => self.stop(console, fault(), true),
            Step::Fetch(path) if is_present => {
                let request = open(path);
                let exchange = Exchange::Open {
                    path,
                    request: request.clone(),
                };
                self.transmit(console, request, RETRIES, exchange);
            }
            Step::Fetch(path) => {
                self.finish(console, Outcome::NotServed { path });
                self.step(console);
            }
            Step::End | Step::Reset => self.end(console),
            Step::Print(_) | Step::Load(_) | Step::Fault => self.step(console),
        }
    }

    fn stop(&mut self, console: usize, change: Packet, is_fault: bool) {
        let is_end = change.payload[0x40] == 1 && change.payload[0x28] == 0xff;
        let exchange = Exchange::Stop {
            change: change.clone(),
            is_fault,
            is_end,
        };
        self.transmit(console, change, RETRIES, exchange);
    }

    fn finish(&mut self, console: usize, outcome: Outcome) {
        let console = &mut self.consoles[console];
        // A kernel that was cut does not finish what its last datagram began.
        if console.kernel.is_some() {
            console.outcomes.push((console.boot, outcome));
        }
    }

    fn end(&mut self, console: usize) {
        if self.consoles[console].kernel.is_none() {
            return;
        }

        self.consoles[console].boots.pop_front();
        self.consoles[console].boot += 1;
        self.schedule_boot(console);
    }

    /// The packet of `exchange` was acknowledged.
    fn acknowledged(&mut self, console: usize, exchange: Exchange) {
        if let Some(kernel) = self.kernel(console) {
            kernel.next_id = kernel.next_id.next();
            kernel.is_debugger_present = true;
        }

        match exchange {
            Exchange::Print => self.step(console),
            exchange => self.receive_packet(console, exchange),
        }
    }

    fn gave_up(&mut self, console: usize, exchange: Exchange) {
        let state = &mut self.consoles[console];
        state.gave_up.insert(state.boot);
        if let Some(kernel) = self.kernel(console) {
            kernel.is_debugger_present = false;
        }

        match exchange {
            Exchange::Open { path, .. } => self.finish(console, Outcome::NotServed { path }),
            Exchange::Stop { is_end: true, .. } => return self.end(console),
            _ => {}
        }
        self.step(console);
    }

    fn read_queue(&mut self, console: usize) {
        loop {
            let Some(kernel) = self.kernel(console) else {
                return;
            };
            if matches!(kernel.state, State::Busy | State::Between) {
                return;
            }
            let Some(datagram) = kernel.queue.pop_front() else {
                return;
            };
            kernel.is_debugger_present = true;
            let state = kernel.state.clone();
            let (next_id, expected) = (kernel.next_id, kernel.expected);

            match state {
                // The poll looks for a break-in only.
                State::Running { .. } | State::Done => {}
                State::Between | State::Busy => unreachable!(),
                State::Sending {
                    packet,
                    retries,
                    exchange,
                } => match Datagram::decode(&datagram).unwrap() {
                    Datagram::Control(control) => match control.kind {
                        ControlKind::Acknowledge if control.id == next_id => {
                            self.acknowledged(console, exchange);
                        }
                        ControlKind::Acknowledge => self.wait_again(console),
                        ControlKind::Reset => {
                            self.reset(console, control.id);
                            self.transmit(console, packet, retries, exchange);
                        }
                        ControlKind::Resend => self.transmit(console, packet, retries, exchange),
                    },
                    Datagram::Data(data) if data.id() == expected => {
                        self.control(console, ControlKind::Resend, PacketId(0));
                        self.acknowledged(console, exchange);
                    }
                    Datagram::Data(data) => {
                        self.control(console, ControlKind::Acknowledge, data.id());
                        self.wait_again(console);
                    }
                    Datagram::Beacon(_) | Datagram::BreakIn => panic!("not a host packet"),
                },
                State::Receiving { exchange } => match Datagram::decode(&datagram).unwrap() {
                    Datagram::Control(control) => match control.kind {
                        ControlKind::Acknowledge => {}
                        ControlKind::Reset => {
                            self.reset(console, control.id);
                            self.send_again(console, exchange);
                        }
                        ControlKind::Resend => self.send_again(console, exchange),
                    },
                    Datagram::Data(data) if data.packet_type() == exchange.reply_type() => {
                        let payload = data.verify().unwrap().payload().to_vec();
                        self.control(console, ControlKind::Acknowledge, data.id());
                        if let Some(kernel) = self.kernel(console) {
                            kernel.expected = kernel.expected.next();
                        }
                        self.reply(console, exchange, &payload);
                    }
                    Datagram::Data(_) => self.control(console, ControlKind::Resend, PacketId(0)),
                    Datagram::Beacon(_) | Datagram::BreakIn => panic!("not a host packet"),
                },
            }
        }
    }

    /// The receive routine starts its wait again after a packet that does not
    /// end it.
    fn wait_again(&mut self, console: usize) {
        let deadline = self.now + RECEIVE_TIMEOUT;
        let Some(State::Sending {
            packet,
            retries,
            exchange,
        }) = self.kernel(console).map(|kernel| kernel.state.clone())
        else {
            return;
        };

        self.set_state(
            console,
            State::Sending {
                packet,
                retries,
                exchange,
            },
            Some(deadline),
        );
    }

    fn reset(&mut self, console: usize, id: PacketId) {
        let Some(kernel) = self.kernel(console) else {
            return;
        };
        kernel.expected = id;
        let next_id = kernel.next_id;
        self.control(console, ControlKind::Reset, next_id);
    }

    /// A reset or a resend request repeats the whole exchange.
    fn send_again(&mut self, console: usize, exchange: Exchange) {
        let packet = match &exchange {
            Exchange::Print => unreachable!("a print has no reply"),
            Exchange::Stop { change, .. } => change.clone(),
            Exchange::Open { request, .. }
            | Exchange::Read { request, .. }
            | Exchange::Close { request, .. } => request.clone(),
        };
        self.transmit(console, packet, RETRIES, exchange);
    }

    fn reply(&mut self, console: usize, exchange: Exchange, payload: &[u8]) {
        match exchange {
            Exchange::Print => unreachable!("a print has no reply"),
            Exchange::Stop {
                is_fault, is_end, ..
            } => {
                let api = ApiNumber(u32::from_le_bytes(payload[..4].try_into().unwrap()));
                match api {
                    ApiNumber::CONTINUE if is_end => self.end(console),
                    ApiNumber::CONTINUE => {
                        if is_fault {
                            self.finish(console, Outcome::Continued);
                        }
                        self.step(console);
                    }
                    api => panic!("the simulated kernel does not know {api:?}"),
                }
            }
            Exchange::Open { path, .. } => match FileIoReply::decode(payload).unwrap() {
                (FileIoReply::Opened(opened), _) => {
                    self.read(
                        console,
                        path,
                        opened.handle.0.get(),
                        opened.size,
                        Vec::new(),
                    );
                }
                _ => {
                    self.finish(console, Outcome::NotServed { path });
                    self.step(console);
                }
            },
            Exchange::Read {
                path,
                handle,
                size,
                mut bytes,
                ..
            } => {
                assert_eq!(u32::from_le_bytes(payload[..4].try_into().unwrap()), 0x3431);
                assert_eq!(payload[4..8], [0; 4], "the read of {path} failed");
                bytes.extend_from_slice(&payload[0x40..]);
                self.read(console, path, handle, size, bytes);
            }
            Exchange::Close { path, bytes, .. } => {
                assert_eq!(u32::from_le_bytes(payload[..4].try_into().unwrap()), 0x3433);
                assert_eq!(payload[4..8], [0; 4], "the close of {path} failed");
                self.finish(console, Outcome::Served { path, bytes });
                self.step(console);
            }
        }
    }

    fn read(&mut self, console: usize, path: &'static str, handle: u64, size: u64, bytes: Vec<u8>) {
        let offset = bytes.len() as u64;
        if offset == size {
            let request = file_request(0x3433, handle, None);
            let exchange = Exchange::Close {
                path,
                bytes,
                request: request.clone(),
            };
            return self.transmit(console, request, RETRIES, exchange);
        }

        let length = (size - offset).min(MAX_READ_LEN as u64) as u32;
        let request = file_request(0x3431, handle, Some((offset, length)));
        let exchange = Exchange::Read {
            path,
            handle,
            size,
            bytes,
            request: request.clone(),
        };
        self.transmit(console, request, RETRIES, exchange);
    }

    fn timer(&mut self, console: usize) {
        let now = self.now;
        let Some(state) = self.kernel(console).map(|kernel| kernel.state.clone()) else {
            return;
        };

        match state {
            State::Between => {}
            State::Busy => self.step(console),
            State::Running { until } if now >= until => self.step(console),
            State::Running { until } => {
                self.beacon_if_due(console);
                self.set_state(
                    console,
                    State::Running { until },
                    Some(now + tick(until - now)),
                );
            }
            State::Sending {
                packet,
                retries,
                exchange,
            } => {
                self.beacon_if_due(console);
                if retries == 0 && packet.gives_up {
                    self.gave_up(console, exchange);
                } else {
                    self.transmit(console, packet, retries.saturating_sub(1), exchange);
                }
            }
            State::Receiving { exchange } => {
                self.beacon_if_due(console);
                self.set_state(
                    console,
                    State::Receiving { exchange },
                    Some(now + RECEIVE_TIMEOUT),
                );
            }
            State::Done => {
                self.beacon_if_due(console);
                self.set_state(console, State::Done, Some(now + RECEIVE_TIMEOUT));
            }
        }
    }

    fn power_on(&mut self, console: usize) {
        let now = self.now;
        let state = &mut self.consoles[console];
        let boot = state.boots[0].clone();
        state.started.push((state.boot, now));
        let found = state.is_known.then_some(state.hardware_address);
        self.arp_table.insert(boot.address.ip(), found);
        let mut steps = VecDeque::from(boot.steps);
        steps.push_front(Step::Load("xboxkrnl.exe"));
        self.consoles[console].kernel = Some(Kernel {
            address: boot.address,
            steps,
            state: State::Between,
            timer: 0,
            next_id: PacketId::TARGET_INITIAL,
            expected: PacketId::HOST_INITIAL,
            is_debugger_present: true,
            is_loading: true,
            queue: VecDeque::new(),
            last_beacon: self.now,
        });

        self.beacon(console);
        self.beacon(console);
        self.set_state(console, State::Busy, Some(self.now + START_DELAY));
    }

    fn record(&mut self, direction: Direction, peer: SocketAddr, datagram: Vec<u8>) {
        self.exchanged.push(Exchanged {
            at: self.now,
            direction,
            peer,
            datagram,
        });
    }

    /// The exchanged datagrams without the beacons and the answers to them.
    pub fn transcript(&self) -> String {
        let mut out = String::new();

        for exchanged in &self.exchanged {
            let is_beacon = match Datagram::decode(&exchanged.datagram) {
                Ok(Datagram::Beacon(_)) => true,
                Ok(Datagram::Control(control)) => control.id == PacketId(u32::MAX),
                _ => false,
            };
            if is_beacon {
                continue;
            }

            let arrow = match exchanged.direction {
                Direction::Sent => "  ->",
                Direction::Received => "<-",
            };
            let line = describe(&exchanged.datagram, exchanged.direction);
            writeln!(out, "{arrow} {} {line}", exchanged.peer).unwrap();
        }

        out
    }

    pub fn elapsed(&self) -> Duration {
        self.now
    }

    /// Whether every console ran its last kernel to the end of its steps.
    fn is_done(&self) -> bool {
        self.consoles.iter().all(|console| {
            console.boots.len() <= 1
                && match &console.kernel {
                    Some(kernel) => matches!(kernel.state, State::Done),
                    None => console.boots.is_empty(),
                }
        })
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::PowerOn {
                console,
                generation,
            } if self.consoles[console].generation == generation => self.power_on(console),
            Event::Timer {
                console,
                generation,
                timer,
            } if self.consoles[console].generation == generation
                && self
                    .kernel(console)
                    .is_some_and(|kernel| kernel.timer == timer) =>
            {
                self.timer(console);
            }
            Event::PowerOn { .. } | Event::Timer { .. } => {}
            Event::ToConsole {
                console,
                address,
                datagram,
            } => {
                let Some(kernel) = self.kernel(console) else {
                    return;
                };
                if kernel.address == address && kernel.queue.len() < RECEIVE_QUEUE {
                    kernel.queue.push_back(datagram);
                    self.read_queue(console);
                }
            }
            Event::ToHost { source, datagram } => self.inbox.push_back((source, datagram)),
        }
    }

    /// Lets time pass until a datagram reaches the host or until `deadline`.
    fn run_until(&mut self, deadline: Duration) {
        while self.inbox.is_empty() {
            let Some(&Reverse((at, index))) = self.timeline.peek() else {
                break;
            };
            if at > deadline {
                break;
            }

            self.timeline.pop();
            self.now = self.now.max(at);
            if let Some(event) = self.events[index].take() {
                self.handle(event);
            }
        }
        if self.inbox.is_empty() {
            self.now = self.now.max(deadline);
        }
    }
}

impl Exchange {
    fn reply_type(&self) -> PacketType {
        match self {
            Self::Print | Self::Stop { .. } => PacketType::MANIPULATE,
            Self::Open { .. } | Self::Read { .. } | Self::Close { .. } => PacketType::FILE_IO,
        }
    }
}

/// The poll runs with the clock; the simulation needs it only for beacons.
fn tick(left: Duration) -> Duration {
    left.min(RECEIVE_TIMEOUT)
}

fn state_change(state: u32) -> Vec<u8> {
    let mut payload = vec![0; 0xf0];
    payload[..4].copy_from_slice(&state.to_le_bytes());
    payload[8..12].copy_from_slice(&1u32.to_le_bytes());

    payload
}

fn load(name: &str, base: u64, size: u32, unload: bool) -> Packet {
    let mut payload = state_change(0x3031);
    payload[0x20..0x24].copy_from_slice(&(name.len() as u32 + 1).to_le_bytes());
    payload[0x28..0x30].copy_from_slice(&base.to_le_bytes());
    payload[0x3c..0x40].copy_from_slice(&size.to_le_bytes());
    payload[0x40] = unload.into();
    payload.extend_from_slice(name.as_bytes());
    payload.push(0);

    Packet {
        packet_type: PacketType::STATE_CHANGE,
        payload,
        gives_up: true,
    }
}

fn fault() -> Packet {
    let mut payload = state_change(0x3030);
    payload[0x18..0x20].copy_from_slice(&0x9200_0000u64.to_le_bytes());
    payload[0x20..0x24].copy_from_slice(&0xc000_0005u32.to_le_bytes());

    Packet {
        packet_type: PacketType::STATE_CHANGE,
        payload,
        gives_up: false,
    }
}

fn open(path: &str) -> Packet {
    let mut payload = vec![0; 0x40];
    payload[..4].copy_from_slice(&0x3430u32.to_le_bytes());
    for unit in path.encode_utf16().chain([0]) {
        payload.extend_from_slice(&unit.to_le_bytes());
    }

    Packet {
        packet_type: PacketType::FILE_IO,
        payload,
        gives_up: true,
    }
}

fn file_request(api: u32, handle: u64, range: Option<(u64, u32)>) -> Packet {
    let mut payload = vec![0; 0x40];
    payload[..4].copy_from_slice(&api.to_le_bytes());
    payload[8..0x10].copy_from_slice(&handle.to_le_bytes());
    if let Some((offset, length)) = range {
        payload[0x10..0x18].copy_from_slice(&offset.to_le_bytes());
        payload[0x18..0x1c].copy_from_slice(&length.to_le_bytes());
    }

    Packet {
        packet_type: PacketType::FILE_IO,
        payload,
        gives_up: false,
    }
}

/// The host's end of the network. `recv` lets the simulated time pass, and
/// fails once every console is done and the host was observed for a while.
#[derive(Clone)]
pub struct SimulatedTransport {
    world: Arc<Mutex<World>>,
    began: Instant,
    target: SocketAddr,
}

impl SimulatedTransport {
    /// Discovers the target like the UDP transport, by the first datagram
    /// after `started`. The datagram is received again. The kernels that run by
    /// then exchanged packets with an earlier host.
    pub fn discover(world: Arc<Mutex<World>>, started: Duration) -> Self {
        let target = {
            let mut world = world.lock().unwrap();
            while world.now < started {
                world.run_until(started);
                world.inbox.clear();

                for console in &mut world.consoles {
                    console.sent_before_host = console.sent;
                    if let Some(kernel) = &mut console.kernel {
                        kernel.next_id = PacketId(0x1a4e);
                        kernel.expected = PacketId(0x8000_0f32);
                    }
                }
            }
            world.run_until(LIMIT);
            world.inbox[0].0
        };

        Self {
            world,
            began: Instant::now(),
            target,
        }
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }
}

impl DatagramTransport for SimulatedTransport {
    fn target(&self) -> SocketAddr {
        self.target
    }

    fn set_target(&mut self, address: SocketAddr) {
        self.target = address;
    }

    fn send_to(&mut self, datagram: &[u8], address: SocketAddr) -> io::Result<()> {
        let mut world = self.world();
        world.record(Direction::Sent, address, datagram.to_vec());

        for console in 0..world.consoles.len() {
            if world.consoles[console]
                .kernel
                .as_ref()
                .is_some_and(|kernel| kernel.address == address)
            {
                world.carry(|| Event::ToConsole {
                    console,
                    address,
                    datagram: datagram.to_vec(),
                });
            }
        }

        Ok(())
    }

    fn recv(
        &mut self,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        let mut world = self.world();
        world.receives += 1;

        let deadline = world.now + timeout;
        world.run_until(deadline);
        assert!(
            world.now < LIMIT,
            "the simulation does not end\n{}",
            world.transcript()
        );

        if world.is_done() {
            let now = world.now;
            let done_at = *world.done_at.get_or_insert(now);
            if now >= done_at + REST {
                return Err(io::Error::other("end of the simulation"));
            }
        }

        let Some((source, datagram)) = world.inbox.pop_front() else {
            return Ok(None);
        };
        buffer[..datagram.len()].copy_from_slice(&datagram);
        let length = datagram.len();
        world.record(Direction::Received, source, datagram);

        Ok(Some((length, source)))
    }

    fn hardware_address(&self, address: SocketAddr) -> Option<HardwareAddress> {
        self.world().arp_table.get(&address.ip()).copied().flatten()
    }

    fn now(&self) -> Instant {
        self.began + self.world().now
    }
}

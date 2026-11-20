//! A watchpoint of `gdbserver` on a simulated kernel with six processors.

use std::collections::VecDeque;
use std::io;
use std::io::Read;
use std::io::Write;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::TcpListener;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use openxbdm_kd::KdClient;
use openxbdm_kd::KdError;
use openxbdm_kd::gdb;
use openxbdm_kd::gdb::KdTarget;
use openxbdm_kd::gdb::Xenon32;
use openxbdm_kd::hardware_address::HardwareAddress;
use openxbdm_kd::transport::DatagramTransport;
use openxbdm_kd_core::context::CONTEXT_LEN;
use openxbdm_kd_core::manipulate::ApiNumber;
use openxbdm_kd_core::manipulate::HEADER_LEN;
use openxbdm_kd_core::packet::ControlKind;
use openxbdm_kd_core::packet::ControlPacket;
use openxbdm_kd_core::packet::Datagram;
use openxbdm_kd_core::packet::MAX_DATAGRAM_LEN;
use openxbdm_kd_core::packet::PacketId;
use openxbdm_kd_core::packet::PacketType;
use openxbdm_kd_core::packet::encode_data;

const PROCESSORS: usize = 6;
const DABR: usize = 0xa40;
/// Stores to the doubleword at 0x80230ee0, with translation.
const WATCHED: u32 = 0x8023_0ee6;
/// `DbgBreakPointWithStatus`.
const BREAK_IN: u32 = 0x8007_0000;
const TRAP: u32 = 0x0fe0_0016;
const RETURN: u32 = 0x4e80_0020;
/// Where `DbgBreakPointWithStatus` returns to.
const CLOCK_INTERRUPT: u32 = 0x8009_ce8c;

/// The debugger of the kernel. Every datagram arrives.
struct Kernel {
    /// Data address breakpoint registers.
    registers: [u32; PROCESSORS],
    states: Vec<Vec<u8>>,
    /// The processor that serves the debugger. `None` while the console runs.
    serving: Option<usize>,
    /// Processors without a trap frame, for the current and the next stops.
    frameless: &'static [usize],
    next_frameless: VecDeque<&'static [usize]>,
    is_break_in_latched: bool,
    stops: usize,
    next_id: PacketId,
    outgoing: VecDeque<Vec<u8>>,
}

impl Kernel {
    fn has_frame(&self, processor: usize) -> bool {
        !self.frameless.contains(&processor)
    }

    fn with_frame(&self) -> impl Iterator<Item = usize> + use<> {
        let frameless = self.frameless;
        (0..PROCESSORS).filter(move |processor| !frameless.contains(processor))
    }

    /// Processor 0 polls for the break-in and reports it.
    fn stop(&mut self) {
        self.stops += 1;
        self.frameless = self.next_frameless.pop_front().unwrap_or(&[]);
        for processor in self.with_frame() {
            let register = std::mem::take(&mut self.registers[processor]);
            self.states[processor][DABR..].copy_from_slice(&register.to_be_bytes());
        }
        self.states[0][0x10..0x14].copy_from_slice(&BREAK_IN.to_be_bytes());
        self.report(0);
    }

    fn report(&mut self, processor: usize) {
        self.serving = Some(processor);

        let mut change = vec![0; 0xf0];
        change[..4].copy_from_slice(&0x3030u32.to_le_bytes());
        change[6..8].copy_from_slice(&(processor as u16).to_le_bytes());
        change[8..0xc].copy_from_slice(&(PROCESSORS as u32).to_le_bytes());
        change[0x18..0x20].copy_from_slice(&u64::from(BREAK_IN).to_le_bytes());
        change[0x20..0x24].copy_from_slice(&0x8000_0003u32.to_le_bytes());
        change[0xc0..0xc4].copy_from_slice(&16u32.to_le_bytes());
        change[0xc4..0xc8].copy_from_slice(&TRAP.to_be_bytes());
        change[0xc8..0xcc].copy_from_slice(&RETURN.to_be_bytes());
        change[0xe0..0xe4].copy_from_slice(&CLOCK_INTERRUPT.to_be_bytes());
        self.send(PacketType::STATE_CHANGE, &change);
    }

    fn resume(&mut self) {
        for processor in self.with_frame() {
            let saved = self.states[processor][DABR..].try_into().unwrap();
            self.registers[processor] = u32::from_be_bytes(saved);
        }
        self.serving = None;
        if std::mem::take(&mut self.is_break_in_latched) {
            self.stop();
        }
    }

    fn send(&mut self, packet_type: PacketType, payload: &[u8]) {
        let mut datagram = vec![0; MAX_DATAGRAM_LEN];
        let length = encode_data(&mut datagram, packet_type, self.next_id, &[payload]).unwrap();
        datagram.truncate(length);
        self.outgoing.push_back(datagram);
    }

    fn receive(&mut self, datagram: &[u8]) {
        match Datagram::decode(datagram).unwrap() {
            Datagram::BreakIn if self.serving.is_some() => self.is_break_in_latched = true,
            Datagram::BreakIn => self.stop(),
            Datagram::Control(control) => match control.kind {
                ControlKind::Acknowledge => self.next_id = self.next_id.next(),
                kind => panic!("unexpected {kind:?}"),
            },
            Datagram::Data(packet) => {
                let acknowledge = ControlPacket::new(ControlKind::Acknowledge, packet.id());
                self.outgoing.push_back(acknowledge.encode().to_vec());
                let request = packet.verify().unwrap().payload().to_vec();
                self.serve(request);
            }
            Datagram::Beacon(_) => panic!("not a host packet"),
        }
    }

    fn serve(&mut self, mut request: Vec<u8>) {
        let data = request.split_off(HEADER_LEN);
        let header = request.clone();
        let word = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap());
        let processor = usize::from(u16::from_le_bytes(header[6..8].try_into().unwrap()));
        let mut reply = Vec::new();

        match ApiNumber(word(0)) {
            ApiNumber::CONTINUE => return self.resume(),
            ApiNumber::SWITCH_PROCESSOR => {
                // A processor without a trap frame returns to the reporting one.
                let serving = if self.has_frame(processor) {
                    processor
                } else {
                    0
                };
                return self.report(serving);
            }
            ApiNumber::READ_VIRTUAL_MEMORY => {
                assert_eq!((word(0x10), word(0x18)), (BREAK_IN, 4));
                reply.extend_from_slice(&TRAP.to_be_bytes());
                request.copy_within(0x18..0x1c, 0x1c);
            }
            ApiNumber::READ_CONTEXT_RANGE => {
                let start = word(0x10) as usize;
                let end = start + word(0x14) as usize;
                reply.extend_from_slice(&self.states[processor][start..end]);
                request.copy_within(0x14..0x18, 0x18);
            }
            ApiNumber::WRITE_CONTEXT_RANGE => {
                let start = word(0x14) as usize;
                self.states[processor][start..start + data.len()].copy_from_slice(&data);
                request.copy_within(0x18..0x1c, 0x1c);
            }
            ApiNumber::WRITE_CONTROL_SPACE => {
                assert_eq!((word(0x10), data.len()), (DABR as u32, 4));
                self.states[processor][DABR..].copy_from_slice(&data);
                request.copy_within(0x18..0x1c, 0x1c);
            }
            api => panic!("the simulated kernel does not know {api:?}"),
        }

        request.extend_from_slice(&reply);
        self.send(PacketType::MANIPULATE, &request);
    }
}

/// Waits take no time.
struct Transport {
    kernel: Arc<Mutex<Kernel>>,
    now: Instant,
}

impl DatagramTransport for Transport {
    fn target(&self) -> SocketAddr {
        (Ipv4Addr::LOCALHOST, 50000).into()
    }

    fn set_target(&mut self, _address: SocketAddr) {
        unreachable!("the client does not follow the target");
    }

    fn send_to(&mut self, datagram: &[u8], _address: SocketAddr) -> io::Result<()> {
        self.kernel.lock().unwrap().receive(datagram);
        Ok(())
    }

    fn recv(
        &mut self,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        let Some(datagram) = self.kernel.lock().unwrap().outgoing.pop_front() else {
            self.now += timeout;
            return Ok(None);
        };
        buffer[..datagram.len()].copy_from_slice(&datagram);

        Ok(Some((datagram.len(), self.target())))
    }

    fn hardware_address(&self, _address: SocketAddr) -> Option<HardwareAddress> {
        None
    }

    fn now(&self) -> Instant {
        self.now
    }
}

fn send(debugger: &mut TcpStream, packet: &str) {
    let checksum = packet.bytes().fold(0u8, u8::wrapping_add);
    write!(debugger, "${packet}#{checksum:02x}").unwrap();
}

/// Reads until the reply to the last packet, without its acknowledgement.
fn reply(debugger: &mut TcpStream) -> String {
    let mut reply = Vec::new();
    while reply.len() < 3 || reply[reply.len() - 3] != b'#' {
        let mut byte = [0];
        debugger.read_exact(&mut byte).unwrap();
        reply.push(byte[0]);
    }
    debugger.write_all(b"+").unwrap();

    String::from_utf8(reply).unwrap()
}

/// Sets a watchpoint, runs until every processor has it, and detaches.
/// `frameless` are the processors without a trap frame at each stop, and
/// those of the detach follow the stops before it.
fn watch(
    at_attach: &[&'static [usize]],
    at_detach: &[&'static [usize]],
) -> (Arc<Mutex<Kernel>>, Result<(), KdError>) {
    let kernel = Arc::new(Mutex::new(Kernel {
        registers: [0; PROCESSORS],
        states: vec![vec![0; CONTEXT_LEN + 4]; PROCESSORS],
        serving: None,
        frameless: &[],
        next_frameless: at_attach.iter().copied().collect(),
        is_break_in_latched: false,
        stops: 0,
        next_id: PacketId::TARGET_INITIAL,
        outgoing: VecDeque::new(),
    }));
    let mut client = KdClient::new(Transport {
        kernel: Arc::clone(&kernel),
        now: Instant::now(),
    });
    client.break_in().unwrap();
    assert!(client.wait_for_stop(Duration::from_secs(1)).unwrap());

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut debugger = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    debugger
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let (stream, _) = listener.accept().unwrap();
    let server = std::thread::spawn(move || {
        let (_console, text) = mpsc::channel();
        let mut target = KdTarget::<_, Xenon32>::new(client, text).unwrap();
        gdb::serve(&mut target, stream).unwrap();
        target.release()
    });

    send(&mut debugger, "Z2,80230ee4,4");
    assert!(reply(&mut debugger).contains("$OK#"));
    send(&mut debugger, "vCont;c");
    let deadline = Instant::now() + Duration::from_secs(10);
    while kernel.lock().unwrap().registers != [WATCHED; PROCESSORS] {
        assert!(
            Instant::now() < deadline,
            "{:x?}",
            kernel.lock().unwrap().registers
        );
        std::thread::yield_now();
    }

    // The stops for the load are not told.
    kernel.lock().unwrap().next_frameless = at_detach.iter().copied().collect();
    debugger.write_all(&[3]).unwrap();
    let stopped = reply(&mut debugger);
    assert!(stopped.contains("$T02"), "{stopped}");
    send(&mut debugger, "D");
    let released = server.join().unwrap();

    (kernel, released)
}

#[test]
fn every_processor_loads_and_clears_the_watchpoint() {
    let cases: [(&[&[usize]], &[&[usize]], usize); 4] = [
        (&[], &[], 2),
        (&[&[2, 5]], &[], 3),
        (&[&[1, 2, 3, 4, 5], &[1, 5], &[2]], &[], 4),
        (&[], &[&[3], &[3, 4], &[4]], 4),
    ];

    for (at_attach, at_detach, stops) in cases {
        let (kernel, released) = watch(at_attach, at_detach);
        released.unwrap();
        let kernel = kernel.lock().unwrap();

        assert_eq!(
            kernel.registers, [0; PROCESSORS],
            "{at_attach:?} {at_detach:?}"
        );
        assert_eq!(kernel.serving, None);
        assert_eq!(kernel.stops, stops, "{at_attach:?} {at_detach:?}");
    }
}

#[test]
fn detach_fails_when_processors_keep_the_watchpoint() {
    const FRAMELESS: &[usize] = &[1, 4];

    let (kernel, released) = watch(&[], &[FRAMELESS; 100]);
    let kernel = kernel.lock().unwrap();

    assert_eq!(kernel.registers, [0, WATCHED, 0, 0, WATCHED, 0]);
    assert_eq!(kernel.serving, None);
    match released {
        Err(KdError::WatchpointKept { processors }) => assert_eq!(processors.to_string(), "1, 4"),
        released => panic!("{released:?}"),
    }
}

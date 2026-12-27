//! Kernels that start one after the other on one console, as in the two
//! stages of a development kit's boot. The datagrams of the kernels are
//! scripted; the transcript shows what the host answers.

use std::collections::VecDeque;
use std::fmt::Write;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;

use openxbdm_kd::FileOpenAnswer;
use openxbdm_kd::KdClient;
use openxbdm_kd::Notification;
use openxbdm_kd::client::Direction;
use openxbdm_kd::describe::describe;
use openxbdm_kd::host_files::FileMapping;
use openxbdm_kd::host_files::HostFiles;
use openxbdm_kd::transport::DatagramTransport;
use openxbdm_kd_core::packet::Beacon;
use openxbdm_kd_core::packet::ControlKind;
use openxbdm_kd_core::packet::ControlPacket;
use openxbdm_kd_core::packet::MAX_DATAGRAM_LEN;
use openxbdm_kd_core::packet::PacketId;
use openxbdm_kd_core::packet::PacketType;
use openxbdm_kd_core::packet::encode_data;

const FIRST_STAGE: &str = "169.254.58.177:50000";
const SECOND_STAGE: &str = "192.168.1.24:50000";
const XAM: &str = r"host:\Device\Harddisk0\Partition1\DEVKIT\FlashEx\xam.xex";

#[derive(Default)]
struct Wire {
    incoming: VecDeque<(SocketAddr, Vec<u8>)>,
    transcript: String,
}

type SharedWire = Arc<Mutex<Wire>>;

fn lock(wire: &SharedWire) -> MutexGuard<'_, Wire> {
    wire.lock().unwrap()
}

struct ScriptedTransport {
    wire: SharedWire,
    target: SocketAddr,
}

impl DatagramTransport for ScriptedTransport {
    fn target(&self) -> SocketAddr {
        self.target
    }

    fn set_target(&mut self, address: SocketAddr) {
        self.target = address;
    }

    fn send(&mut self, datagram: &[u8]) -> io::Result<()> {
        let line = describe(datagram, Direction::Sent);
        writeln!(lock(&self.wire).transcript, "  -> {} {line}", self.target).unwrap();

        Ok(())
    }

    fn recv(
        &mut self,
        buffer: &mut [u8],
        _timeout: Duration,
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        let mut wire = lock(&self.wire);
        let Some((source, datagram)) = wire.incoming.pop_front() else {
            return Ok(None);
        };

        let line = describe(&datagram, Direction::Received);
        writeln!(wire.transcript, "<- {source} {line}").unwrap();
        buffer[..datagram.len()].copy_from_slice(&datagram);

        Ok(Some((datagram.len(), source)))
    }
}

/// A client whose target is `FIRST_STAGE`.
struct Host {
    wire: SharedWire,
    client: KdClient<ScriptedTransport>,
}

impl Host {
    /// Serves a fixture as `XAM` and follows the target.
    fn new() -> Self {
        let mut host = Self::with_fixed_target();
        host.client.follow_target();

        host
    }

    fn with_fixed_target() -> Self {
        let wire = SharedWire::default();
        let mut client = KdClient::new(ScriptedTransport {
            wire: Arc::clone(&wire),
            target: FIRST_STAGE.parse().unwrap(),
        });

        client.set_host_files(HostFiles::new(vec![FileMapping {
            console_path: XAM.to_owned(),
            local_path: fixture_path("served.txt"),
        }]));
        let notified = Arc::clone(&wire);
        client.set_notify(Box::new(move |notification| {
            let line = notification_line(&notification);
            writeln!(lock(&notified).transcript, "  {line}").unwrap();
        }));

        Self { wire, client }
    }

    fn receive(&self, source: &str, datagrams: impl IntoIterator<Item = Vec<u8>>) {
        let source = source.parse().unwrap();
        lock(&self.wire)
            .incoming
            .extend(datagrams.into_iter().map(|datagram| (source, datagram)));
    }

    /// Handles every scripted datagram.
    fn run(&mut self) {
        while !lock(&self.wire).incoming.is_empty() {
            self.client.service(Duration::from_millis(10)).unwrap();
        }
    }

    fn transcript(&mut self) -> String {
        self.run();

        lock(&self.wire).transcript.clone()
    }
}

/// Buck2 sets CARGO_MANIFEST_DIR at run time relative to the project root,
/// where its tests run; the compile-time value does not serve.
fn fixture_path(name: &str) -> PathBuf {
    let manifest_dir =
        std::env::var_os("CARGO_MANIFEST_DIR").expect("the test runner sets CARGO_MANIFEST_DIR");

    PathBuf::from(manifest_dir)
        .join("tests/fixtures")
        .join(name)
}

/// Without the local path, which depends on the test runner.
fn notification_line(notification: &Notification<'_>) -> String {
    match notification {
        Notification::FileOpen { path, answer } => {
            let answer = match answer {
                FileOpenAnswer::Served { .. } => "served",
                FileOpenAnswer::NotMapped => "not mapped",
                FileOpenAnswer::Failed { .. } => "failed",
            };
            format!("[file open {path}: {answer}]")
        }
        Notification::FileClosed {
            console_path,
            bytes_served,
        } => format!("[file close {console_path}: {bytes_served} bytes]"),
        Notification::LoadSymbols { path, unload, .. } => format!(
            "[{} {}]",
            if *unload { "unload" } else { "load" },
            String::from_utf8_lossy(path)
        ),
        other => format!("[{other:?}]"),
    }
}

fn data(packet_type: PacketType, id: u32, payload: &[u8]) -> Vec<u8> {
    let mut datagram = vec![0; MAX_DATAGRAM_LEN];
    let length = encode_data(&mut datagram, packet_type, PacketId(id), &[payload]).unwrap();
    datagram.truncate(length);

    datagram
}

fn state_change(id: u32, name: &str, base: u64, size: u32, unload: bool) -> Vec<u8> {
    let mut payload = vec![0; 0xf0];
    payload[..4].copy_from_slice(&0x3031u32.to_le_bytes());
    payload[8..12].copy_from_slice(&1u32.to_le_bytes());
    payload[0x20..0x24].copy_from_slice(&(name.len() as u32 + 1).to_le_bytes());
    payload[0x28..0x30].copy_from_slice(&base.to_le_bytes());
    payload[0x3c..0x40].copy_from_slice(&size.to_le_bytes());
    payload[0x40] = unload.into();
    payload.extend_from_slice(name.as_bytes());
    payload.push(0);

    data(PacketType::STATE_CHANGE, id, &payload)
}

/// First packet of a kernel. It is the same for both kernels of a boot.
fn kernel_start() -> Vec<u8> {
    state_change(0, "xboxkrnl.exe", 0xffff_ffff_8004_0000, 0x240000, false)
}

/// Last packet of a kernel before a shadow boot or a reboot.
fn kernel_end(id: u32) -> Vec<u8> {
    state_change(id, "", u64::MAX, 0, true)
}

fn file_open(id: u32, path: &str) -> Vec<u8> {
    let mut payload = vec![0; 0x40];
    payload[..4].copy_from_slice(&0x3430u32.to_le_bytes());
    for unit in path.encode_utf16().chain([0]) {
        payload.extend_from_slice(&unit.to_le_bytes());
    }

    data(PacketType::FILE_IO, id, &payload)
}

fn file_read(id: u32, handle: u64) -> Vec<u8> {
    let mut payload = vec![0; 0x40];
    payload[..4].copy_from_slice(&0x3431u32.to_le_bytes());
    payload[8..0x10].copy_from_slice(&handle.to_le_bytes());
    payload[0x18..0x1c].copy_from_slice(&0x10u32.to_le_bytes());

    data(PacketType::FILE_IO, id, &payload)
}

fn file_close(id: u32, handle: u64) -> Vec<u8> {
    let mut payload = vec![0; 0x40];
    payload[..4].copy_from_slice(&0x3433u32.to_le_bytes());
    payload[8..0x10].copy_from_slice(&handle.to_le_bytes());

    data(PacketType::FILE_IO, id, &payload)
}

/// The kernel's acknowledgement of the host packet `index`.
fn acknowledge(index: u32) -> Vec<u8> {
    ControlPacket::new(ControlKind::Acknowledge, PacketId(0x8000_0000 + 2 * index))
        .encode()
        .to_vec()
}

fn beacon() -> Vec<u8> {
    Beacon {
        unidentified: 0,
        host_address: "192.168.1.74".parse().unwrap(),
    }
    .encode()
    .to_vec()
}

/// A first stage that ends with `XAM` open under handle 1.
fn first_stage() -> [Vec<u8>; 9] {
    [
        kernel_start(),
        acknowledge(0),
        file_open(2, r"host:\xboxromw2d.bin"),
        acknowledge(1),
        file_open(4, XAM),
        acknowledge(2),
        kernel_end(6),
        kernel_end(6),
        acknowledge(3),
    ]
}

#[test]
fn second_stage_at_another_address() {
    let mut host = Host::new();

    host.receive(FIRST_STAGE, first_stage());
    host.receive(SECOND_STAGE, [beacon(), beacon(), kernel_start()]);
    host.receive(FIRST_STAGE, [kernel_end(6)]);
    host.receive(
        SECOND_STAGE,
        [
            kernel_start(),
            acknowledge(0),
            beacon(),
            file_open(2, XAM),
            acknowledge(1),
            file_read(4, 1),
            acknowledge(2),
            file_read(6, 2),
            acknowledge(3),
            file_close(8, 2),
            acknowledge(4),
        ],
    );

    insta::assert_snapshot!(host.transcript());
}

/// At the same address the session goes on: the numbers of the host
/// continue, and the file of the first kernel stays open.
#[test]
fn second_stage_at_the_same_address() {
    let mut host = Host::new();

    host.receive(FIRST_STAGE, first_stage());
    host.receive(
        FIRST_STAGE,
        [
            beacon(),
            beacon(),
            kernel_start(),
            kernel_start(),
            acknowledge(4),
            file_open(2, XAM),
            acknowledge(5),
            file_read(4, 2),
            acknowledge(6),
        ],
    );

    insta::assert_snapshot!(host.transcript());
}

#[test]
fn running_target_is_not_replaced() {
    let mut host = Host::new();

    host.receive(FIRST_STAGE, [kernel_start(), acknowledge(0)]);
    host.receive(SECOND_STAGE, [beacon(), kernel_start()]);

    assert!(!host.transcript().contains(&format!("-> {SECOND_STAGE}")));
}

/// Only the load of a kernel image from the debugger's port moves the target.
#[test]
fn other_packets_do_not_move_the_target() {
    let mut host = Host::new();

    host.receive(FIRST_STAGE, first_stage());
    host.receive("192.168.1.24:50001", [kernel_start()]);
    host.receive(
        SECOND_STAGE,
        [
            data(PacketType(0), 0, &[]),
            data(PacketType::STATE_CHANGE, 0, &[]),
            data(PacketType::DEBUG_IO, 0, &[0; 0x10]),
            file_open(0, XAM),
            state_change(0, "xam.xex", 0x815f_0000, 0x1000, false),
            kernel_end(0),
        ],
    );

    assert!(!host.transcript().contains("-> 192.168.1.24"));
}

#[test]
fn fixed_target_stays() {
    let mut host = Host::with_fixed_target();

    host.receive(FIRST_STAGE, first_stage());
    host.receive(SECOND_STAGE, [kernel_start()]);

    assert!(!host.transcript().contains(&format!("-> {SECOND_STAGE}")));
}

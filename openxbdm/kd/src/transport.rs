//! Datagram transports.

use std::io;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::net::UdpSocket;
use std::time::Duration;
use std::time::Instant;

use openxbdm_kd_core::packet::Datagram;
use openxbdm_kd_core::packet::MAX_DATAGRAM_LEN;

use crate::hardware_address::HardwareAddress;

/// Delay after an error that can return at once and repeatedly.
const TRANSIENT_ERROR_DELAY: Duration = Duration::from_millis(100);

/// UDP port of the host and the target in the stock kdnet settings.
pub const DEFAULT_PORT: u16 = 50000;

/// Blocking datagram exchange with one target, and the clock that times it.
pub trait DatagramTransport {
    fn target(&self) -> SocketAddr;

    fn set_target(&mut self, address: SocketAddr);

    /// A datagram that the network does not take is lost, not an error.
    fn send_to(&mut self, datagram: &[u8], address: SocketAddr) -> io::Result<()>;

    /// Waits up to `timeout` for a datagram from any peer. Returns its length
    /// and source, or `None` when the timeout elapsed.
    fn recv(
        &mut self,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> io::Result<Option<(usize, SocketAddr)>>;

    /// The hardware address of the machine at `address`, if it is known and on
    /// the local network.
    fn hardware_address(&self, address: SocketAddr) -> Option<HardwareAddress>;

    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// UDP transport bound to the host port from the kdnet settings.
///
/// The kernel accepts only datagrams whose source port equals the
/// configured host port, so the socket binds that port.
pub struct UdpTransport {
    socket: UdpSocket,
    target: SocketAddr,
    /// The datagram that discovered the target, until it is received.
    discovered: Option<Vec<u8>>,
}

impl UdpTransport {
    pub fn bind(local: SocketAddr, target: SocketAddr) -> io::Result<Self> {
        let socket = UdpSocket::bind(local)?;

        Ok(Self {
            socket,
            target,
            discovered: None,
        })
    }

    /// Binds `local` and waits for a beacon or packet to learn the target
    /// address from its source. A missing timeout waits indefinitely.
    pub fn discover(local: SocketAddr, timeout: Option<Duration>) -> io::Result<Self> {
        let socket = UdpSocket::bind(local)?;
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let mut buffer = [0u8; MAX_DATAGRAM_LEN];

        loop {
            let remaining =
                deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if remaining.is_some_and(|remaining| remaining.is_zero()) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no kdnet datagram arrived; is kdnet enabled with this host's address?",
                ));
            }

            socket.set_read_timeout(remaining)?;
            let (length, source) = match socket.recv_from(&mut buffer) {
                Ok(received) => received,
                Err(error) if is_timeout(&error) => continue,
                Err(error) if is_transient(&error) => {
                    std::thread::sleep(TRANSIENT_ERROR_DELAY);
                    continue;
                }
                Err(error) => return Err(error),
            };

            if Datagram::decode(&buffer[..length]).is_ok() {
                tracing::info!(%source, "target discovered");
                return Ok(Self {
                    socket,
                    target: source,
                    discovered: Some(buffer[..length].to_vec()),
                });
            }
        }
    }
}

impl DatagramTransport for UdpTransport {
    fn target(&self) -> SocketAddr {
        self.target
    }

    fn set_target(&mut self, address: SocketAddr) {
        self.target = address;
    }

    fn send_to(&mut self, datagram: &[u8], address: SocketAddr) -> io::Result<()> {
        match self.socket.send_to(datagram, address) {
            Ok(_) => Ok(()),
            Err(error) if is_transient(&error) => {
                tracing::debug!(%error, %address, "datagram not sent");
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn recv(
        &mut self,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        if let Some(datagram) = self.discovered.take() {
            buffer[..datagram.len()].copy_from_slice(&datagram);
            return Ok(Some((datagram.len(), self.target)));
        }

        // The socket refuses a zero timeout.
        if timeout.is_zero() {
            return Ok(None);
        }

        self.socket.set_read_timeout(Some(timeout))?;
        match self.socket.recv_from(buffer) {
            Ok(received) => Ok(Some(received)),
            Err(error) if is_timeout(&error) => Ok(None),
            Err(error) if is_transient(&error) => {
                tracing::debug!(%error, "no datagram");
                std::thread::sleep(timeout.min(TRANSIENT_ERROR_DELAY));
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn hardware_address(&self, address: SocketAddr) -> Option<HardwareAddress> {
        HardwareAddress::of(address.ip())
    }
}

pub fn default_local() -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DEFAULT_PORT))
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Errors of a network whose target restarts: the link of a console that is
/// connected directly goes down, and Windows reports a closed port at the
/// next receive.
fn is_transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::NetworkUnreachable
    )
}

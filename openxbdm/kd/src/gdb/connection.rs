//! The TCP connection to the debugger, without repeated packets.
//!
//! GDB sends a packet again every 2 s until it is acknowledged, also while the
//! server still brings the console to a stop. It would take the reply to a
//! copy as the reply to one of its next packets.

use std::collections::VecDeque;
use std::io;
use std::net::TcpStream;

use gdbstub::conn::Connection;
use gdbstub::conn::ConnectionExt;

pub struct DebuggerConnection {
    stream: TcpStream,
    received: Received,
}

impl DebuggerConnection {
    pub fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            received: Received::default(),
        }
    }

    fn receive(&mut self) -> io::Result<()> {
        const CAPACITY: usize = 0x1000;

        let mut buffer = [0; CAPACITY];
        let length = io::Read::read(&mut self.stream, &mut buffer)?;
        if length == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        for &byte in &buffer[..length] {
            self.received.push(byte);
        }

        Ok(())
    }
}

impl Connection for DebuggerConnection {
    type Error = io::Error;

    fn write(&mut self, byte: u8) -> io::Result<()> {
        io::Write::write_all(&mut self.stream, &[byte])
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        io::Write::write_all(&mut self.stream, bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        io::Write::flush(&mut self.stream)
    }

    fn on_session_start(&mut self) -> io::Result<()> {
        self.stream.set_nonblocking(false)?;
        // Replies are small, and the debugger waits for each.
        self.stream.set_nodelay(true)
    }
}

impl ConnectionExt for DebuggerConnection {
    fn read(&mut self) -> io::Result<u8> {
        loop {
            if let Some(byte) = self.received.bytes.pop_front() {
                return Ok(byte);
            }
            self.receive()?;
        }
    }

    fn peek(&mut self) -> io::Result<Option<u8>> {
        if self.received.bytes.is_empty() {
            self.stream.set_nonblocking(true)?;
            let received = self.receive();
            self.stream.set_nonblocking(false)?;

            match received {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                received => received?,
            }
        }

        Ok(self.received.bytes.front().copied())
    }
}

/// Splits the received bytes into packets. The debugger acknowledges the reply
/// to a packet before it sends the next one, so a packet that follows an equal
/// one directly is a copy.
#[derive(Debug, Default)]
struct Received {
    /// Bytes to read, without the copies.
    bytes: VecDeque<u8>,
    /// The packet that was received last, if nothing followed it.
    last: Vec<u8>,
    packet: Vec<u8>,
    /// `packet` is the beginning of a copy so far and not in `bytes`.
    is_copy: bool,
    /// The debugger turned the acknowledgements off, and with them the
    /// repetitions.
    is_reliable: bool,
}

impl Received {
    fn push(&mut self, byte: u8) {
        const CHECKSUM_LEN: usize = 2;

        if self.packet.is_empty() {
            if byte != b'$' {
                // The reply to this request is the last one it acknowledges.
                self.is_reliable |= byte == b'+' && self.last.starts_with(b"$QStartNoAckMode#");
                self.last.clear();
                self.bytes.push_back(byte);
                return;
            }
            self.is_copy = !self.is_reliable && !self.last.is_empty();
        }

        self.packet.push(byte);
        if !self.is_copy {
            self.bytes.push_back(byte);
        } else if !self.last.starts_with(&self.packet) {
            self.is_copy = false;
            self.bytes.extend(&self.packet);
        }

        // A `#` in binary data is escaped as another byte.
        let is_complete = self
            .packet
            .len()
            .checked_sub(1 + CHECKSUM_LEN)
            .is_some_and(|end| self.packet[end] == b'#');
        if is_complete {
            std::mem::swap(&mut self.last, &mut self.packet);
            self.packet.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_of_a_packet_are_dropped() {
        const FIRST: &str = "$qSupported:multiprocess+#c6";
        const NO_ACK: &str = "+$QStartNoAckMode#b0";
        const STEP: &str = "$vCont;s:1#23";

        let read = |sent: &str| -> String {
            let mut received = Received::default();
            sent.bytes().for_each(|byte| received.push(byte));
            received.bytes.into_iter().map(char::from).collect()
        };

        for copies in 1..5 {
            assert_eq!(
                read(&format!("+{}+$vMustReplyEmpty#3a", FIRST.repeat(copies))),
                format!("+{FIRST}+$vMustReplyEmpty#3a")
            );
        }
        // Repeated before the reply, and nothing repeated after it.
        assert_eq!(
            read(&format!("{NO_ACK}{}+{STEP}{STEP}", &NO_ACK[1..])),
            format!("{NO_ACK}+{STEP}{STEP}")
        );
        for sent in [
            // The same packet after a reply, and without acknowledgements.
            format!("{STEP}+{STEP}"),
            format!("{STEP}\x03{STEP}"),
            format!("{NO_ACK}+{STEP}{STEP}{STEP}"),
            // Another packet that begins like the one before.
            "$vCont?#49$vCont;c#a8".to_owned(),
            "$m0,4#fd$m0,40#2d".to_owned(),
        ] {
            assert_eq!(read(&sent), sent);
        }
    }

    /// The copy arrives after the first packet was read, and before anything
    /// is acknowledged.
    #[test]
    fn copy_that_arrives_later_is_dropped() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut debugger = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut connection = DebuggerConnection::new(listener.accept().unwrap().0);
        let mut read =
            |count: usize| -> Vec<u8> { (0..count).map(|_| connection.read().unwrap()).collect() };

        debugger.write_all(b"$?#3f").unwrap();
        assert_eq!(read(5), b"$?#3f");
        debugger.write_all(b"$?#3f+$g#67").unwrap();
        assert_eq!(read(6), b"+$g#67");

        drop(debugger);
        assert_eq!(
            connection.peek().unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
}

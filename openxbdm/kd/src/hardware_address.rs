//! Ethernet addresses of the machines on the local network.
//!
//! A kernel can get another network address at each start and keeps its
//! Ethernet address. The operating system learns it from the ARP request that
//! a kernel sends before its first datagram.

use std::io;
use std::net::IpAddr;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct HardwareAddress(pub [u8; 6]);

impl HardwareAddress {
    /// The address of `machine` in the ARP table of the operating system.
    /// `None` for a machine behind a router: the table has none.
    pub(crate) fn of(machine: IpAddr) -> Option<Self> {
        match arp_table(machine) {
            Ok(table) => find(&table, machine),
            Err(error) => {
                tracing::debug!(%error, %machine, "ARP table not read");
                None
            }
        }
    }

    /// Reads `00:1d:d8:01:02:03`, with the `-` of Windows, or without leading
    /// zeros as in macOS.
    fn parse(text: &str) -> Option<Self> {
        let mut bytes = [0; 6];
        let mut parts = text.split([':', '-']);
        for byte in &mut bytes {
            let part = parts.next().filter(|part| (1..=2).contains(&part.len()))?;
            *byte = u8::from_str_radix(part, 16).ok()?;
        }

        (parts.next().is_none() && bytes != [0; 6] && bytes != [0xff; 6]).then_some(Self(bytes))
    }
}

#[cfg(target_os = "linux")]
fn arp_table(_machine: IpAddr) -> io::Result<String> {
    std::fs::read_to_string("/proc/net/arp")
}

#[cfg(not(target_os = "linux"))]
fn arp_table(machine: IpAddr) -> io::Result<String> {
    let show = if cfg!(windows) { "-a" } else { "-n" };
    let output = std::process::Command::new("arp")
        .arg(show)
        .arg(machine.to_string())
        .output()?;

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Reads the table of Linux, macOS or Windows.
fn find(table: &str, machine: IpAddr) -> Option<HardwareAddress> {
    // The flags of a Linux entry without a valid address.
    const INCOMPLETE: &str = "0x0";

    let machine = machine.to_string();

    table
        .lines()
        .filter(|line| {
            let mut words = line.split_whitespace();
            words
                .clone()
                .any(|word| word.trim_matches(['(', ')']) == machine)
                && !words.any(|word| word == INCOMPLETE)
        })
        .find_map(|line| line.split_whitespace().find_map(HardwareAddress::parse))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINUX: &str = "\
IP address       HW type     Flags       HW address            Mask     Device
192.168.1.240    0x1         0x2         02:00:00:00:00:09     *        eth0
169.254.94.110   0x1         0x0         02:00:00:00:00:01     *        eth0
192.168.1.25     0x1         0x0         00:00:00:00:00:00     *        eth0
192.168.1.24     0x1         0x2         00:1d:d8:01:02:03     *        eth0
";
    const MACOS: &str = "? (192.168.1.24) at 0:1d:d8:1:2:3 on en0 ifscope [ethernet]\n";
    const WINDOWS: &str = "\r
Interface: 192.168.1.74 --- 0x7\r
  Internet Address      Physical Address      Type\r
  192.168.1.24          00-1d-d8-01-02-03     dynamic\r
";

    #[test]
    fn finds_the_address_of_a_machine() {
        let console = HardwareAddress([0, 0x1d, 0xd8, 1, 2, 3]);
        let machine = "192.168.1.24".parse().unwrap();
        for table in [LINUX, MACOS, WINDOWS] {
            assert_eq!(find(table, machine), Some(console), "{table}");
        }

        for (table, machine) in [
            (LINUX, "169.254.94.110"),
            (LINUX, "192.168.1.25"),
            (LINUX, "192.168.1.2"),
            ("? (192.168.1.24) at (incomplete) on en0\n", "192.168.1.24"),
            ("192.168.1.24 (192.168.1.24) -- no entry\n", "192.168.1.24"),
            ("No ARP Entries Found.\r\n", "192.168.1.24"),
        ] {
            assert_eq!(find(table, machine.parse().unwrap()), None, "{table}");
        }
    }
}

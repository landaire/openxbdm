//! Kernel debugger client for the Xbox 360 kdnet transport, with a GDB
//! remote serial protocol server.

mod access;
pub mod client;
pub mod commands;
pub mod connection;
mod datagram_log;
pub mod describe;
pub mod error;
mod follow;
pub mod gdb;
pub mod hardware_address;
pub mod host_files;
pub mod link;
mod ops;
pub mod parse;
mod print;
mod resend;
pub mod step;
pub mod stop;
pub mod transport;

pub use client::KdClient;
pub use error::KdError;
pub use link::FileOpenAnswer;
pub use link::Notification;
pub use stop::StopReport;

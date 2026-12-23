#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

pub use agent_client_protocol as protocol;

pub mod harness;
mod process;
pub use process::Process;

#[cfg(feature = "remote")]
mod remote;
#[cfg(feature = "remote")]
pub use remote::{Error, HttpClient, RemoteAgent, Transport, connect};

#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

pub mod backend;
#[cfg(all(target_os = "linux", feature = "fuse"))]
pub mod control;
#[cfg(all(target_os = "linux", feature = "fuse"))]
pub mod fs;
#[cfg(all(target_os = "linux", feature = "fuse"))]
pub mod memory;
#[cfg(all(target_os = "linux", feature = "fuse"))]
pub mod readonly;
#[cfg(all(target_os = "linux", feature = "fuse"))]
pub mod service;
#[cfg(all(target_os = "linux", feature = "fuse"))]
pub mod socket;

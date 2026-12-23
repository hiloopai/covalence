#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

use futures_io::{AsyncRead, AsyncWrite};
use std::io;

mod command;
pub use command::{AbsolutePath, Argv, Command, Error, RelativeName};

#[cfg(all(feature = "host", unix))]
pub mod local;
#[cfg(feature = "host")]
mod run;
#[cfg(feature = "host")]
pub use run::{Limits, Output, run};

/// How a process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Exit {
    /// It returned this code.
    Code(i32),
    /// The process ended without an exit code.
    Killed,
}

/// The pipes of a running process.
pub struct Pipes<C: Child + ?Sized> {
    /// The process's input. Close it to signal the end of input.
    pub stdin: C::Stdin,
    /// The process's output.
    pub stdout: C::Stdout,
    /// The process's diagnostics. Read them, or a full pipe stops the process.
    pub stderr: C::Stderr,
}

/// A running process.
///
/// The pipes use the runtime-neutral traits of [`futures_io`]. Dropping a
/// running child asks for it to be killed, without waiting.
pub trait Child: Send {
    /// The writer for the process's input.
    type Stdin: AsyncWrite + Send + Unpin + 'static;
    /// The reader for the process's output.
    type Stdout: AsyncRead + Send + Unpin + 'static;
    /// The reader for the process's diagnostics.
    type Stderr: AsyncRead + Send + Unpin + 'static;

    /// Take the pipes. Later calls return `None`.
    fn pipes(&mut self) -> Option<Pipes<Self>>;

    /// Wait for the process to end. Repeated calls return the same result, and
    /// dropping the future leaves the process running.
    fn wait(&mut self) -> impl Future<Output = io::Result<Exit>> + Send;

    /// End the process and the rest of its process group, and wait until it is
    /// gone.
    ///
    /// Succeeds if it already ended. A descendant that left the group can
    /// outlive it.
    fn kill(&mut self) -> impl Future<Output = io::Result<()>> + Send;
}

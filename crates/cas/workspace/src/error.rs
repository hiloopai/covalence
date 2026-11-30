//! Errors, each with the Linux errno a mount reports for it.

use std::io;

use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_error::snafu::Snafu;

use crate::{Ino, RequestId};

/// Errors from workspace operations.
///
/// [`Error::errno`] gives the Linux errno a mount reports. Filesystem
/// errors come first, then control errors (snapshot, apply, fork), then
/// storage failures.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu), visibility(pub(crate)))]
#[non_exhaustive]
pub enum Error {
    /// The name is verifiably absent (`ENOENT`).
    #[snafu(display("no such entry"))]
    NotFound,
    /// The name is taken (`EEXIST`).
    #[snafu(display("the entry exists"))]
    Exists,
    /// A directory was required (`ENOTDIR`).
    #[snafu(display("not a directory"))]
    NotADirectory,
    /// A directory was given where it is not allowed (`EISDIR`).
    #[snafu(display("is a directory"))]
    IsADirectory,
    /// The directory is not empty (`ENOTEMPTY`).
    #[snafu(display("directory not empty"))]
    NotEmpty,
    /// An argument is invalid (`EINVAL`).
    #[snafu(display("invalid argument: {reason}"))]
    Invalid {
        /// What is wrong.
        reason: &'static str,
    },
    /// A name is longer than 255 bytes or a symlink target longer than 4095
    /// (`ENAMETOOLONG`).
    #[snafu(display("name too long"))]
    NameTooLong,
    /// The workspace does not accept edits (`EROFS`).
    #[snafu(display("read-only workspace"))]
    ReadOnly,
    /// The journal, spool or block store is out of space (`ENOSPC`).
    #[snafu(display("no space left"))]
    NoSpace,
    /// The profile cannot represent the operation (`EPERM`), such as a hard
    /// link.
    #[snafu(display("unsupported: {what}"))]
    Unsupported {
        /// What is unsupported.
        what: &'static str,
    },
    /// The inode number is not live in this workspace (`ESTALE`).
    #[snafu(display("stale inode {ino}"))]
    Stale {
        /// The inode number.
        ino: Ino,
    },
    /// The request ID was used for a different request (`EEXIST`).
    #[snafu(display(
        "request {} was used for a different request",
        crate::types::hex(request)
    ))]
    RequestMismatch {
        /// The request ID.
        request: RequestId,
    },
    /// Another snapshot of this workspace is not finished (`EBUSY`). Retry
    /// it first.
    #[snafu(display("snapshot {} is not finished", crate::types::hex(pending)))]
    Busy {
        /// The unfinished request.
        pending: RequestId,
    },
    /// An edit batch was prepared against another revision (`ESTALE`).
    #[snafu(display("expected revision {expected}, found {actual}"))]
    Conflict {
        /// The revision the batch expected.
        expected: u64,
        /// The workspace's revision.
        actual: u64,
    },
    /// A linked CID is missing or is not valid content for its entry
    /// (`EINVAL`).
    #[snafu(display("invalid link {link}: {source}"))]
    InvalidLink {
        /// The link.
        link: Cid<Bdasl>,
        /// Why it is invalid.
        source: Box<covalence_cas_vfs::Error>,
    },
    /// Another writer holds a newer fence (`ESTALE`).
    #[snafu(display("writer fence {fence} is stale"))]
    Fenced {
        /// This writer's fence.
        fence: u64,
    },
    /// Another process has the workspace open (`EBUSY`).
    #[snafu(display("the workspace is open in another process"))]
    Locked,
    /// The local block store lacks `block` of a closure it must hold, and
    /// no upstream store supplied it (`EIO`).
    #[snafu(display("the local closure lacks {block}"))]
    Incomplete {
        /// A missing block.
        block: Cid<Bdasl>,
    },
    /// No snapshot request has this ID (`ENOENT`).
    #[snafu(display("no snapshot request {}", crate::types::hex(request)))]
    UnknownRequest {
        /// The request ID.
        request: RequestId,
    },
    /// A tree, file or delta operation failed (`EIO`), for example on a
    /// missing or corrupt block.
    #[snafu(context(false), display("{source}"))]
    Fs {
        /// The error.
        #[snafu(source(from(covalence_cas_vfs::Error, Box::new)))]
        source: Box<covalence_cas_vfs::Error>,
    },
    /// A block store failed (`EIO`).
    #[snafu(context(false), display("{source}"))]
    Cas {
        /// The error.
        #[snafu(source(from(covalence_cas_trait::Error, Box::new)))]
        source: Box<covalence_cas_trait::Error>,
    },
    /// The journal database failed (`EIO`, or `ENOSPC` when full).
    #[snafu(context(false), display("journal: {source}"))]
    Journal {
        /// The error.
        #[snafu(source(from(covalence_lib_sqlite::rusqlite::Error, Box::new)))]
        source: Box<covalence_lib_sqlite::rusqlite::Error>,
    },
    /// A spool or lock file failed (`EIO`, or the I/O error's own errno).
    #[snafu(context(false), display("{source}"))]
    Io {
        /// The error.
        source: io::Error,
    },
    /// The journal breaks one of its invariants (`EIO`).
    #[snafu(display("corrupt journal: {reason}"))]
    Corrupt {
        /// What is wrong.
        reason: String,
    },
    /// A failure injected for a test (`EIO`).
    #[snafu(display("injected fault at {point}"))]
    Injected {
        /// The fault point.
        point: &'static str,
    },
}

/// Linux errno values the errors map to.
mod errno {
    pub const EPERM: i32 = 1;
    pub const ENOENT: i32 = 2;
    pub const EIO: i32 = 5;
    pub const EBUSY: i32 = 16;
    pub const EEXIST: i32 = 17;
    pub const ENOTDIR: i32 = 20;
    pub const EISDIR: i32 = 21;
    pub const EINVAL: i32 = 22;
    pub const ENOSPC: i32 = 28;
    pub const EROFS: i32 = 30;
    pub const ENAMETOOLONG: i32 = 36;
    pub const ENOTEMPTY: i32 = 39;
    pub const ESTALE: i32 = 116;
}

impl Error {
    /// The Linux errno a mount reports for this error.
    pub fn errno(&self) -> i32 {
        use errno::*;
        match self {
            Error::NotFound | Error::UnknownRequest { .. } => ENOENT,
            Error::Exists | Error::RequestMismatch { .. } => EEXIST,
            Error::NotADirectory => ENOTDIR,
            Error::IsADirectory => EISDIR,
            Error::NotEmpty => ENOTEMPTY,
            Error::Invalid { .. } | Error::InvalidLink { .. } => EINVAL,
            Error::NameTooLong => ENAMETOOLONG,
            Error::ReadOnly => EROFS,
            Error::NoSpace => ENOSPC,
            Error::Unsupported { .. } => EPERM,
            Error::Stale { .. } | Error::Conflict { .. } | Error::Fenced { .. } => ESTALE,
            Error::Busy { .. } | Error::Locked => EBUSY,
            Error::Io { source } => match source.raw_os_error() {
                Some(code) => code,
                None if source.kind() == io::ErrorKind::StorageFull => ENOSPC,
                None => EIO,
            },
            Error::Journal { source } if is_full(source) => ENOSPC,
            Error::Fs { .. } | Error::Cas { .. } | Error::Journal { .. } if full_below(self) => {
                ENOSPC
            }
            Error::Fs { .. }
            | Error::Cas { .. }
            | Error::Journal { .. }
            | Error::Corrupt { .. }
            | Error::Incomplete { .. }
            | Error::Injected { .. } => EIO,
        }
    }

    /// Whether the error means the disk is full.
    pub fn is_no_space(&self) -> bool {
        self.errno() == errno::ENOSPC
    }
}

impl From<Error> for io::Error {
    fn from(error: Error) -> Self {
        io::Error::from_raw_os_error(error.errno())
    }
}

/// Whether an error anywhere below `error` reports a full disk: a SQLite
/// `DiskFull`, or an I/O error with `ENOSPC`. A block store reports its
/// database's errors as sources, so a full `blocks.sqlite` is found here.
fn full_below(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(error);
    while let Some(error) = next {
        if let Some(sql) = error.downcast_ref::<covalence_lib_sqlite::rusqlite::Error>()
            && is_full(sql)
        {
            return true;
        }
        if let Some(io) = error.downcast_ref::<io::Error>()
            && (io.raw_os_error() == Some(errno::ENOSPC) || io.kind() == io::ErrorKind::StorageFull)
        {
            return true;
        }
        next = error.source();
    }
    false
}

/// Whether a SQLite error reports a full disk or database.
fn is_full(error: &covalence_lib_sqlite::rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(covalence_lib_sqlite::rusqlite::ErrorCode::DiskFull)
    )
}

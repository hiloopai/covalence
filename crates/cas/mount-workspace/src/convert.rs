use std::io;

use covalence_cas_mount::backend as mount;
use covalence_cas_vfs::{Path, Profile, Timestamp};
use covalence_cas_workspace as ws;

pub(super) fn control(error: ws::Error) -> mount::ControlError {
    match error {
        ws::Error::RequestMismatch { .. } => mount::ControlError::RequestMismatch,
        ws::Error::Busy { pending } => mount::ControlError::Busy { pending },
        ws::Error::Conflict { expected, actual } => {
            mount::ControlError::Conflict { expected, actual }
        }
        ws::Error::InvalidLink { link, .. } => mount::ControlError::InvalidLink(link.into()),
        ws::Error::Fenced { .. } => mount::ControlError::Fenced,
        ws::Error::Unsupported { .. } => mount::ControlError::Unsupported,
        other if other.errno() == libc::ENOSPC => mount::ControlError::NoSpace,
        other => mount::ControlError::Io(other.into()),
    }
}

pub(super) fn attr(attr: ws::Attr) -> mount::Node {
    mount::Node {
        mode: attr.mode,
        ino: attr.ino,
        generation: attr.generation,
        size: attr.size,
        atime: attr.atime,
        mtime: attr.mtime,
        ctime: attr.ctime,
        kind: match attr.kind {
            ws::Kind::File { executable } => mount::Kind::File(executable),
            ws::Kind::Directory => mount::Kind::Directory,
            ws::Kind::Symlink => mount::Kind::Symlink,
        },
    }
}

pub(super) fn time(update: mount::TimeUpdate) -> ws::TimeUpdate {
    match update {
        mount::TimeUpdate::Now => ws::TimeUpdate::Now,
        mount::TimeUpdate::Explicit(value) => {
            ws::TimeUpdate::Explicit(Timestamp::from_system_time(value))
        }
    }
}

fn profile(profile: Profile) -> io::Result<&'static str> {
    match profile {
        Profile::CANDIDATE => Ok(mount::SOURCE_PROFILE),
        Profile::TIMESTAMPS => Ok(mount::TIMESTAMP_PROFILE),
        Profile::TIMESTAMPS_32K => Ok(mount::TIMESTAMP_32K_PROFILE),
        Profile::WORKER => Ok(mount::WORKER_PROFILE),
        _ => Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP)),
    }
}

pub(super) fn kind(kind: mount::Kind) -> ws::Kind {
    match kind {
        mount::Kind::File(executable) => ws::Kind::File { executable },
        mount::Kind::Directory => ws::Kind::Directory,
        mount::Kind::Symlink => ws::Kind::Symlink,
    }
}

pub(super) fn info(info: ws::Info) -> io::Result<mount::Info> {
    let id = u128::from_be_bytes(info.id.0);
    if id == 0 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    Ok(mount::Info {
        workspace_id: id,
        profile: profile(info.profile)?,
        revision: info.revision,
        origin: info.origin.into(),
        writable: info.writable,
    })
}

pub(super) fn apply(request: mount::Apply<'_>) -> Result<ws::ApplyRequest, mount::ControlError> {
    let path =
        |raw: &[u8]| Path::parse(raw).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL));
    let edits = request
        .edits
        .iter()
        .map(|edit| {
            Ok(match *edit {
                mount::Edit::Attach(raw, cid, executable) => ws::ApplyEdit::Attach {
                    path: path(raw)?,
                    link: cid
                        .cast()
                        .map_err(|_| mount::ControlError::InvalidLink(cid))?,
                    executable,
                },
                mount::Edit::Mkdir(raw) => ws::ApplyEdit::Mkdir { path: path(raw)? },
                mount::Edit::SetExecutable(raw, executable) => ws::ApplyEdit::SetExecutable {
                    path: path(raw)?,
                    executable,
                },
                mount::Edit::Symlink(raw, target) => ws::ApplyEdit::Symlink {
                    path: path(raw)?,
                    target: target.to_vec().into(),
                },
                mount::Edit::Rename(from, to) => ws::ApplyEdit::Rename {
                    from: path(from)?,
                    to: path(to)?,
                },
                mount::Edit::Remove(raw) => ws::ApplyEdit::Remove { path: path(raw)? },
                mount::Edit::Put(..) => return Err(mount::ControlError::Unsupported),
            })
        })
        .collect::<Result<_, mount::ControlError>>()?;
    Ok(ws::ApplyRequest {
        request_id: request.request_id,
        expected_revision: request.expected_revision,
        edits,
    })
}

pub(super) fn snapshot(
    request: mount::Snapshot,
) -> Result<ws::SnapshotRequest, mount::ControlError> {
    if request.durability != mount::Durability::Local {
        return Err(mount::ControlError::Unsupported);
    }
    let basis = match request.basis {
        mount::Basis::Origin => ws::Basis::Origin,
        mount::Basis::Previous => ws::Basis::Previous,
        mount::Basis::Both => ws::Basis::Both,
    };
    Ok(ws::SnapshotRequest {
        request_id: request.request_id,
        basis,
        durability: ws::Durability::Local,
    })
}

pub(super) fn outcome(
    id: ws::WorkspaceId,
    request: ws::SnapshotRequest,
    outcome: ws::Outcome,
) -> Result<mount::Outcome, mount::ControlError> {
    let invalid = || mount::ControlError::Io(io::Error::from_raw_os_error(libc::EIO));
    let ws::Outcome::Committed(receipt) = outcome else {
        return Err(invalid());
    };
    let mut pin = String::from("local/");
    for byte in receipt.request_id {
        use std::fmt::Write;
        write!(pin, "{byte:02x}").expect("writing into a string");
    }
    if receipt.workspace != id
        || receipt.request_id != request.request_id
        || receipt.durability != ws::DurabilityClass::LocalJournal
        || !matches!(receipt.closure, ws::Closure::Local { .. })
        || receipt.pin != pin
        || receipt.origin.is_some() != request.basis.origin()
        || receipt.previous.is_some() != request.basis.previous()
        || receipt.previous_version.checked_add(1) != Some(receipt.version)
    {
        return Err(invalid());
    }
    let overlay = |overlay: ws::Overlay| mount::Overlay {
        basis: overlay.basis.into(),
        delta: overlay.delta.into(),
    };
    Ok(mount::Outcome::Sealed(Box::new(mount::Receipt {
        request_id: receipt.request_id,
        profile: profile(receipt.profile).map_err(|_| invalid())?,
        cut: receipt.cut,
        tree: receipt.tree.into(),
        origin: receipt.origin.map(overlay),
        previous: receipt.previous.map(overlay),
        previous_version: receipt.previous_version,
        version: receipt.version,
        durability: mount::Durability::Local,
        retention: mount::Retention::Pin(receipt.request_id),
    })))
}

//! Linux control packets authenticated by sender UID and mounted root descriptor.

use std::fs::{self, File};
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

use crate::control::{Engine, REGISTER_BATCH, REGISTER_DIRECTORY};

use rustix::fs::{FileType, chown, fstat};
use rustix::io::Errno;
use rustix::net::sockopt::{Timeout, set_socket_passcred, set_socket_timeout};
use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketAddrUnix, SocketFlags, SocketType,
    accept_with, bind, listen, recvmsg, sendmsg, socket_with,
};

/// Maximum request or reply body, excluding the four-byte command or errno.
pub const MAX_BODY: usize = crate::control::MAX_BATCH_BYTES;

fn identity(fd: BorrowedFd<'_>) -> io::Result<(u64, u64)> {
    let stat = fstat(fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(Errno::NOTDIR.into());
    }
    Ok((stat.st_dev, stat.st_ino))
}

/// Listener bound to one principal and the root of one mounted workspace.
pub struct Server<'engine> {
    listener: OwnedFd,
    root: Root,
    key: (u64, u64),
    engine: &'engine Engine,
}

enum Root {
    Pinned(File),
    Child(fuser::EagerMount),
}

impl AsFd for Server<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }
}

impl<'engine> Server<'engine> {
    /// Bind a mode-0600 socket owned by the authorized UID.
    ///
    /// Supply the already-mounted root and the same engine used by its ioctls.
    /// The caller owns the socket pathname and must remove it after shutdown. Existing names
    /// are never unlinked. Use a daemon-owned directory reached through trusted
    /// ancestors. For a separate client UID, grant traversal but not write access.
    pub fn bind(path: &Path, root: File, engine: &'engine Engine) -> io::Result<Self> {
        let uid = engine.uid;
        let parent = path.parent().ok_or(Errno::INVAL)?;
        let meta = fs::symlink_metadata(parent)?;
        if !meta.is_dir()
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o022 != 0
            || uid == u32::MAX
        {
            return Err(Errno::ACCESS.into());
        }
        let key = identity(root.as_fd())?;
        let listener = socket_with(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        set_socket_passcred(&listener, true)?;
        bind(&listener, &SocketAddrUnix::new(path)?)?;
        let setup = || -> io::Result<()> {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            if uid != meta.uid() {
                chown(path, Some(rustix::process::Uid::from_raw(uid)), None)?;
            }
            Ok(listen(&listener, 16)?)
        };
        if let Err(err) = setup() {
            let _ = fs::remove_file(path);
            return Err(err);
        }
        Ok(Self {
            listener,
            root: Root::Pinned(root),
            key,
            engine,
        })
    }

    pub(crate) fn serve_child_root(&mut self, mount: fuser::EagerMount) -> (u64, u64) {
        self.root = Root::Child(mount);
        self.key
    }

    /// Accept one connection and handle one request using the mount's dispatcher.
    ///
    /// Root acquisition, registrations and controls check live session authority.
    /// A client disconnect before reply does not stop the listener.
    pub fn serve_one(&self) -> io::Result<()> {
        let peer = loop {
            match accept_with(&self.listener, SocketFlags::CLOEXEC) {
                Err(Errno::INTR) => continue,
                result => break result?,
            }
        };
        for timeout in [Timeout::Recv, Timeout::Send] {
            set_socket_timeout(&peer, timeout, Some(Duration::from_secs(2)))?;
        }
        let response = self.request(peer.as_fd());
        let (errno, body, right) = match response {
            Ok((body, right)) => (0, body, right),
            Err(error) => (
                error
                    .raw_os_error()
                    .filter(|code| (1..=4095).contains(code))
                    .unwrap_or(Errno::IO.raw_os_error()),
                Vec::new(),
                None,
            ),
        };
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let rights = right.as_ref().map(|fd| [fd.as_fd()]);
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        if let Some(rights) = &rights
            && !ancillary.push(SendAncillaryMessage::ScmRights(rights))
        {
            return Err(Errno::IO.into());
        }
        let _ = sendmsg(
            &peer,
            &[IoSlice::new(&errno.to_le_bytes()), IoSlice::new(&body)],
            &mut ancillary,
            SendFlags::NOSIGNAL,
        );
        Ok(())
    }

    #[tracing::instrument(target = "covalence_cas", name = "cas.control.socket", skip_all)]
    fn request(&self, peer: BorrowedFd<'_>) -> io::Result<(Vec<u8>, Option<File>)> {
        let mut space =
            [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2), ScmCredentials(1))];
        let mut ancillary = RecvAncillaryBuffer::new(&mut space);
        let mut packet = vec![0; 4 + MAX_BODY];
        let message = recvmsg(
            peer,
            &mut [IoSliceMut::new(&mut packet)],
            &mut ancillary,
            RecvFlags::CMSG_CLOEXEC,
        )?;
        if message
            .flags
            .intersects(ReturnFlags::CTRUNC | ReturnFlags::TRUNC)
        {
            return Err(Errno::MSGSIZE.into());
        }
        let mut sender = None;
        let mut rights = Vec::new();
        for item in ancillary.drain() {
            match item {
                RecvAncillaryMessage::ScmRights(fds) => rights.extend(fds),
                RecvAncillaryMessage::ScmCredentials(cred) if sender.is_none() => {
                    sender = Some(cred.uid.as_raw())
                }
                _ => return Err(Errno::INVAL.into()),
            }
        }
        let uid = sender.ok_or(Errno::ACCESS)?;
        if uid != self.engine.uid {
            return Err(Errno::ACCESS.into());
        }
        packet.truncate(message.bytes);
        let (cmd, body) = packet.split_first_chunk::<4>().ok_or(Errno::INVAL)?;
        let cmd = u32::from_le_bytes(*cmd);
        if cmd == 0 {
            if !body.is_empty() || !rights.is_empty() {
                return Err(Errno::INVAL.into());
            }
            self.engine
                .authorize_root(uid)
                .map_err(io::Error::from_raw_os_error)?;
            let root = match &self.root {
                Root::Pinned(file) => file.try_clone()?,
                Root::Child(mount) => mount.open_root()?,
            };
            return Ok((Vec::new(), Some(root)));
        }
        let mut rights = rights.into_iter();
        let root = rights.next().ok_or(Errno::ACCESS)?;
        if identity(root.as_fd()).ok() != Some(self.key) {
            return Err(Errno::ACCESS.into());
        }
        let extra = rights.next();
        if rights.next().is_some() {
            return Err(Errno::INVAL.into());
        }
        let mount = self.engine.mount;
        if cmd == crate::control::RELEASE_CHILD && extra.is_none() {
            let child = u128::from_be_bytes(body.try_into().map_err(|_| Errno::INVAL)?);
            self.engine
                .release_child(uid, child)
                .map_err(io::Error::from_raw_os_error)?;
            return Ok((Vec::new(), None));
        }
        if cmd == crate::control::REDEEM_CHILD && extra.is_none() {
            let ticket = u64::from_le_bytes(body.try_into().map_err(|_| Errno::INVAL)?);
            let root = self
                .engine
                .redeem_child(uid, ticket)
                .map_err(io::Error::from_raw_os_error)?;
            return Ok((Vec::new(), Some(root)));
        }
        let body = match (cmd, extra) {
            (REGISTER_BATCH, None) => self
                .engine
                .register_batch(uid, mount, body.to_vec())
                .map(|handle| handle.to_le_bytes().to_vec()),
            (REGISTER_DIRECTORY, Some(dest)) if body.is_empty() => self
                .engine
                .register_destination(uid, mount, dest)
                .map(|handle| handle.to_le_bytes().to_vec()),
            (_, Some(_)) | (REGISTER_DIRECTORY, None) => Err(libc::EINVAL),
            (_, None) => self
                .engine
                .dispatch(uid, mount, cmd, body)
                .map(|frame| frame.to_vec()),
        }
        .map_err(io::Error::from_raw_os_error)?;
        Ok((body, None))
    }
}

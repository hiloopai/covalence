use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::atomic::{AtomicU8, Ordering},
    time::{Duration, Instant, UNIX_EPOCH},
};

use fuser::{FileAttr, FileType, INodeNo, Notifier, Request};

pub(crate) const TTL: Duration = Duration::from_millis(125);
const FIRST: u64 = 1 << 63;

/// A content-free private inode used before the control socket opens.
pub(crate) struct Probe {
    name: String,
    stage: AtomicU8,
    uid: u32,
    gid: u32,
}

impl Probe {
    pub(crate) fn new(uid: u32, gid: u32) -> io::Result<Self> {
        let mut nonce = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut nonce)?;
        Ok(Self {
            name: format!(".casfs-probe-{:032x}", u128::from_be_bytes(nonce)),
            stage: AtomicU8::new(0),
            uid,
            gid,
        })
    }

    pub(crate) fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr) -> Option<FileAttr> {
        if parent.0 != 1 || name != self.name.as_str() {
            return None;
        }
        let stage = self.stage.load(Ordering::Acquire);
        self.attr(req, inode(stage), stage)
    }

    pub(crate) fn getattr(&self, req: &Request, ino: INodeNo) -> Option<FileAttr> {
        let stage = self.stage.load(Ordering::Acquire);
        (ino == inode(stage))
            .then(|| self.attr(req, ino, stage))
            .flatten()
    }

    fn attr(&self, req: &Request, ino: INodeNo, stage: u8) -> Option<FileAttr> {
        if stage == 0 || req.uid() != Some(self.uid) {
            return None;
        }
        Some(FileAttr {
            ino,
            size: u64::from(stage),
            blocks: 0,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: FileType::RegularFile,
            perm: 0,
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        })
    }

    pub(crate) fn run(&self, mount: &Path, notify: &Notifier) -> io::Result<()> {
        let path = mount.join(&self.name);
        let observe = |expected| {
            let actual = fs::symlink_metadata(&path)?;
            if (actual.ino(), actual.size()) != (inode(expected).0, u64::from(expected)) {
                return Err(io::Error::other(
                    "FUSE invalidation did not refresh VFS metadata",
                ));
            }
            Ok(())
        };
        let result = (|| {
            self.stage.store(1, Ordering::Release);
            let start = Instant::now();
            observe(1)?;
            self.stage.store(2, Ordering::Release);
            observe(1)?;
            notify.inval_inode(inode(1), -1, 0)?;
            observe(2)?;
            self.stage.store(3, Ordering::Release);
            observe(2)?;
            notify.inval_entry(INodeNo(1), OsStr::new(&self.name))?;
            observe(3)?;
            self.stage.store(4, Ordering::Release);
            observe(3)?;
            notify.inc_epoch()?;
            observe(4)?;
            if start.elapsed() >= TTL {
                return Err(io::Error::other(
                    "FUSE invalidation probe outlived its cache entries",
                ));
            }
            Ok(())
        })();
        self.stage.store(0, Ordering::Release);
        // Clear the synthetic identities before exposing the control socket.
        // If a notifier lied, the private names and attributes must age out.
        let cleanup = (|| {
            for stage in [1, 3, 4] {
                notify.inval_inode(inode(stage), -1, 0)?;
            }
            notify.inval_entry(INodeNo(1), OsStr::new(&self.name))?;
            notify.inc_epoch()?;
            match fs::symlink_metadata(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
                Ok(_) => Err(io::Error::other("FUSE probe entry survived cleanup")),
            }
        })();
        if result.is_err() || cleanup.is_err() {
            // A preceding callback may have installed a probe TTL just as the
            // local state was cleared. Leave room for kernel tick rounding.
            std::thread::sleep(TTL + Duration::from_millis(20));
        }
        result.and(cleanup)
    }
}

fn inode(stage: u8) -> INodeNo {
    INodeNo(FIRST + u64::from(stage.saturating_sub(2)))
}

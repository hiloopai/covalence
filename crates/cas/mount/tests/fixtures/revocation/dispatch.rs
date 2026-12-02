use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use covalence_cas_mount::backend::{
    Backend, Info, Inode, Kind, MAX_MOUNT_THREADS, Node, SessionConfig,
};
use covalence_cas_mount::memory::Memory;

const FENCE: u64 = 1;
const FIRST_FILE: Inode = 2;

struct Dispatch {
    memory: Memory,
    signals: PathBuf,
    session_config: SessionConfig,
    revoked: AtomicBool,
    current_fence: AtomicU64,
}

pub(super) fn fixture(
    base: &Path,
    threads: usize,
    fence_loss: bool,
    configure_in_backend: bool,
) -> io::Result<Arc<dyn Backend>> {
    if !(1..=MAX_MOUNT_THREADS).contains(&threads) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let memory = Memory::new(true);
    for index in 0..threads {
        let name = format!("data-{index}");
        let ino = memory
            .create(1, name.as_bytes(), Kind::File(false), None, None)?
            .ino;
        assert_eq!(ino, FIRST_FILE + index as u64);
        memory.write(ino, 0, &[1; 3 * 65536])?;
        memory.forget(ino, 1);
    }
    let mut session_config = SessionConfig::default();
    if configure_in_backend {
        session_config = session_config.with_n_threads(threads);
    }
    let backend = Arc::new(Dispatch {
        memory,
        signals: base.join("signals"),
        session_config,
        revoked: AtomicBool::new(false),
        current_fence: AtomicU64::new(FENCE),
    });
    let data = backend.clone();
    let applied = base.join("applied");
    std::thread::spawn(move || {
        if super::wait_for(&data.signals.join("change")) {
            if fence_loss {
                data.current_fence.fetch_add(1, Ordering::SeqCst);
            } else {
                data.revoked.store(true, Ordering::SeqCst);
            }
            std::fs::write(applied, b"denied\n").expect("acknowledge authority change");
        }
    });
    Ok(backend)
}

macro_rules! delegate {
    ($(fn $method:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        $(fn $method(&self, $($arg: $ty),*) -> $ret { self.memory.$method($($arg),*) })*
    };
}

impl Backend for Dispatch {
    fn session_config(&self) -> SessionConfig {
        self.session_config
    }

    fn info(&self) -> io::Result<Info> {
        if self.revoked.load(Ordering::SeqCst) {
            return Err(io::Error::from_raw_os_error(libc::EACCES));
        }
        if self.current_fence.load(Ordering::SeqCst) != FENCE {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        self.memory.info()
    }

    fn read_info(&self) -> io::Result<Info> {
        // Simulate a still-warm admission lease after the authority changes.
        self.memory.info()
    }

    fn read(&self, ino: Inode, offset: u64, size: u32) -> io::Result<Vec<u8>> {
        let bytes = self.memory.read(ino, offset, size)?;
        if offset == 0 {
            let index = ino - FIRST_FILE;
            std::fs::write(self.signals.join(format!("prepared-{index}")), b"")?;
            let release = self.signals.join(format!("release-{index}"));
            if !super::wait_for(&release) {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
        Ok(bytes)
    }

    delegate! {
        fn lookup(parent: Inode, name: &[u8]) -> io::Result<Node>;
        fn forget(ino: Inode, nlookup: u64) -> ();
        fn getattr(ino: Inode) -> io::Result<Node>;
        fn parent(ino: Inode) -> io::Result<Option<Inode>>;
        fn readdir(ino: Inode, after: Option<&[u8]>, limit: usize) -> io::Result<Vec<(Vec<u8>, Node)>>;
        fn open(ino: Inode, write: bool) -> io::Result<()>;
        fn close(ino: Inode) -> ();
        fn readlink(ino: Inode) -> io::Result<Vec<u8>>;
        fn create(parent: Inode, name: &[u8], kind: Kind, target: Option<&[u8]>, open: Option<bool>) -> io::Result<Node>;
        fn write(ino: Inode, offset: u64, data: &[u8]) -> io::Result<u32>;
        fn setattr(ino: Inode, size: Option<u64>, executable: Option<bool>) -> io::Result<Node>;
        fn rename(parent: Inode, name: &[u8], dest: Inode, new_name: &[u8], no_replace: bool) -> io::Result<()>;
        fn unlink(parent: Inode, name: &[u8], directory: bool) -> io::Result<()>;
        fn fsync(ino: Inode, directory: bool) -> io::Result<()>;
    }
}

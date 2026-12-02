#![cfg(all(target_os = "linux", feature = "fuse"))]

use std::io;
use std::os::fd::AsFd;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use covalence_cas_mount::backend::{
    Backend, Info, Inode, Kind, MAX_MOUNT_THREADS, Node, SessionConfig,
};
use covalence_cas_mount::control::{FRAME_SIZE, GET_INFO};
use covalence_cas_mount::fs::MountFs;
use covalence_cas_mount::memory::Memory;
use covalence_cas_mount::service::{ChildMount, serve, serve_pinned_probe};
use fuser::{Config, InitFlags, Session, SessionACL};

const OWNER: u32 = 65534;
const FENCE: u64 = 71;
const ROOT: u64 = 1;

fn put<const N: usize>(packet: &mut [u8], offset: usize, field: [u8; N]) {
    packet[offset..offset + N].copy_from_slice(&field);
}

fn word(packet: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(packet[offset..offset + 4].try_into().unwrap())
}

fn wide(packet: &[u8], offset: usize) -> u64 {
    u64::from_ne_bytes(packet[offset..offset + 8].try_into().unwrap())
}

struct Wire {
    socket: UnixDatagram,
    unique: u64,
    worker: JoinHandle<io::Result<()>>,
}

impl Wire {
    fn new(backend: Arc<dyn Backend>, directory_ioctl: bool) -> Self {
        let fs = MountFs::new(
            backend,
            |uid, fence, cmd, bytes, out| {
                assert_eq!(
                    (uid, fence, cmd, out),
                    (OWNER, FENCE, GET_INFO, FRAME_SIZE as u32)
                );
                Ok(bytes.to_vec())
            },
            OWNER,
            OWNER,
            FENCE,
        );
        let (client, server) = UnixDatagram::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let worker = thread::spawn(move || {
            Session::from_fd(fs, server.into(), SessionACL::All, Config::default())?.run()
        });
        let mut wire = Self {
            socket: client,
            unique: 0,
            worker,
        };
        let mut init = [0; 64];
        put(&mut init, 0, 7u32.to_ne_bytes());
        put(&mut init, 4, 38u32.to_ne_bytes());
        put(&mut init, 8, 65536u32.to_ne_bytes());
        let unsafe_flags = InitFlags::FUSE_WRITEBACK_CACHE
            | InitFlags::FUSE_DIRECT_IO_ALLOW_MMAP
            | InitFlags::FUSE_ALLOW_IDMAP;
        let mut offered = unsafe_flags | InitFlags::FUSE_INIT_EXT | InitFlags::FUSE_POSIX_LOCKS;
        if directory_ioctl {
            offered |= InitFlags::FUSE_HAS_IOCTL_DIR;
        }
        put(&mut init, 12, (offered.bits() as u32).to_ne_bytes());
        put(&mut init, 16, ((offered.bits() >> 32) as u32).to_ne_bytes());
        let negotiated = wire.call(26, 0, OWNER, &init).unwrap();
        let negotiated = InitFlags::from_bits_retain(
            u64::from(word(&negotiated, 12)) | u64::from(word(&negotiated, 32)) << 32,
        );
        assert!(!negotiated.intersects(unsafe_flags));
        assert!(!negotiated.contains(InitFlags::FUSE_POSIX_LOCKS));
        assert_eq!(
            negotiated.contains(InitFlags::FUSE_HAS_IOCTL_DIR),
            directory_ioctl
        );
        wire
    }

    fn send(&mut self, opcode: u32, ino: u64, uid: u32, body: &[u8]) {
        self.unique += 1;
        let mut request = vec![0; 40];
        put(&mut request, 0, ((40 + body.len()) as u32).to_ne_bytes());
        put(&mut request, 4, opcode.to_ne_bytes());
        put(&mut request, 8, self.unique.to_ne_bytes());
        put(&mut request, 16, ino.to_ne_bytes());
        put(&mut request, 24, uid.to_ne_bytes());
        put(&mut request, 28, OWNER.to_ne_bytes());
        request.extend_from_slice(body);
        assert_eq!(self.socket.send(&request).unwrap(), request.len());
    }

    fn call(&mut self, opcode: u32, ino: u64, uid: u32, body: &[u8]) -> Result<Vec<u8>, i32> {
        self.send(opcode, ino, uid, body);
        let mut reply = vec![0; 131072];
        let len = self.socket.recv(&mut reply).unwrap();
        reply.truncate(len);
        assert_eq!(wide(&reply, 8), self.unique);
        assert_eq!(word(&reply, 0) as usize, len);
        match word(&reply, 4) as i32 {
            0 => Ok(reply.split_off(16)),
            error => Err(-error),
        }
    }

    fn finish(mut self) {
        self.call(38, 0, OWNER, &[]).unwrap();
        self.worker.join().unwrap().unwrap();
    }
}

fn io_request(handle: u64, offset: u64, size: u32) -> [u8; 40] {
    let mut data = [0; 40];
    put(&mut data, 0, handle.to_ne_bytes());
    put(&mut data, 8, offset.to_ne_bytes());
    put(&mut data, 16, size.to_ne_bytes());
    data
}

fn direct_read(handle: u64, offset: u64, size: u32) -> [u8; 40] {
    let mut request = io_request(handle, offset, size);
    // Native FUSE_READ_LOCKOWNER marks caller direct I/O.
    put(&mut request, 20, 2u32.to_ne_bytes());
    request
}

fn names(data: &[u8]) -> Vec<(Vec<u8>, u64)> {
    let mut index = 0;
    let mut names = Vec::new();
    while index < data.len() {
        let cookie = wide(data, index + 8);
        let len = word(data, index + 16) as usize;
        let end = index + 24 + len;
        names.push((data[index + 24..end].to_vec(), cookie));
        index = end.next_multiple_of(8);
    }
    names
}

#[test]
fn root_bootstrap_is_not_control_authority() {
    for supported in [false, true] {
        let mut wire = Wire::new(Arc::new(Memory::new(false)), supported);
        let fh = wide(&wire.call(27, ROOT, 0, &[0; 8]).unwrap(), 0);
        let mut ioctl = vec![0; 32 + FRAME_SIZE];
        put(&mut ioctl, 0, fh.to_ne_bytes());
        put(&mut ioctl, 8, 16u32.to_ne_bytes());
        put(&mut ioctl, 12, GET_INFO.to_ne_bytes());
        put(&mut ioctl, 24, (FRAME_SIZE as u32).to_ne_bytes());
        put(&mut ioctl, 28, (FRAME_SIZE as u32).to_ne_bytes());
        for uid in [0, OWNER - 1, u32::MAX] {
            assert_eq!(wire.call(39, ROOT, uid, &ioctl), Err(libc::EACCES));
            assert_eq!(
                wire.call(28, ROOT, uid, &io_request(fh, 0, 64)),
                Err(libc::EACCES)
            );
        }
        if supported {
            assert_eq!(
                wire.call(39, ROOT, OWNER, &ioctl).unwrap().len(),
                16 + FRAME_SIZE
            );
            put(&mut ioctl, 28, 1u32.to_ne_bytes());
            assert_eq!(wire.call(39, ROOT, OWNER, &ioctl), Err(libc::EINVAL));
        } else {
            assert_eq!(wire.call(39, ROOT, OWNER, &ioctl), Err(libc::ENOTTY));
        }
        wire.finish();
    }
}

struct Probe {
    memory: Memory,
    session_config: SessionConfig,
    deny_fresh: std::sync::atomic::AtomicBool,
    pages: AtomicUsize,
    recycled: Mutex<Option<(Vec<u8>, Node)>>,
    syncs: Mutex<Vec<(Inode, bool)>>,
    sync_error: AtomicI32,
}

impl Probe {
    fn new() -> Self {
        Self {
            memory: Memory::new(true),
            session_config: SessionConfig::default(),
            deny_fresh: Default::default(),
            pages: AtomicUsize::new(0),
            recycled: Mutex::default(),
            syncs: Mutex::default(),
            sync_error: AtomicI32::new(0),
        }
    }
}

macro_rules! delegate {
    ($(fn $method:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        $(fn $method(&self, $($arg: $ty),*) -> $ret { self.memory.$method($($arg),*) })*
    };
}

impl Backend for Probe {
    fn session_config(&self) -> SessionConfig {
        self.session_config
    }

    fn info(&self) -> io::Result<Info> {
        if self.deny_fresh.load(Ordering::SeqCst) {
            return Err(io::Error::from_raw_os_error(libc::EACCES));
        }
        self.memory.info()
    }

    delegate! {
        fn read_info() -> io::Result<Info>;
        fn lookup(parent: Inode, name: &[u8]) -> io::Result<Node>;
        fn forget(ino: Inode, count: u64) -> ();
        fn getattr(ino: Inode) -> io::Result<Node>;
        fn open(ino: Inode, write: bool) -> io::Result<()>;
        fn close(ino: Inode) -> ();
        fn read(ino: Inode, offset: u64, size: u32) -> io::Result<Vec<u8>>;
        fn readlink(ino: Inode) -> io::Result<Vec<u8>>;
        fn create(parent: Inode, name: &[u8], kind: Kind, target: Option<&[u8]>, open: Option<bool>) -> io::Result<Node>;
        fn write(ino: Inode, offset: u64, data: &[u8]) -> io::Result<u32>;
        fn setattr(ino: Inode, size: Option<u64>, executable: Option<bool>) -> io::Result<Node>;
        fn rename(parent: Inode, name: &[u8], dest: Inode, new_name: &[u8], no_replace: bool) -> io::Result<()>;
        fn unlink(parent: Inode, name: &[u8], directory: bool) -> io::Result<()>;
    }

    fn readdir(
        &self,
        ino: Inode,
        after: Option<&[u8]>,
        limit: usize,
    ) -> io::Result<Vec<(Vec<u8>, Node)>> {
        Ok(self.directory_page(ino, after, limit, None)?.entries)
    }

    fn directory_page(
        &self,
        ino: Inode,
        after: Option<&[u8]>,
        limit: usize,
        expected: Option<u64>,
    ) -> io::Result<covalence_cas_mount::backend::DirectoryPage> {
        assert!(limit <= 256);
        let mut page = self.memory.directory_page(ino, after, limit, expected)?;
        self.pages.fetch_add(1, Ordering::Relaxed);
        if let Some((name, replacement)) = &*self.recycled.lock().unwrap()
            && let Some((_, node)) = page.entries.iter_mut().find(|(entry, _)| entry == name)
        {
            *node = *replacement;
        }
        Ok(page)
    }

    fn fsync(&self, ino: Inode, directory: bool) -> io::Result<()> {
        let mut syncs = self.syncs.lock().unwrap();
        syncs.push((ino, directory));
        let error = self.sync_error.swap(0, Ordering::SeqCst);
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
        self.memory.fsync(ino, directory)
    }
}

#[test]
fn invalid_dispatcher_counts_fail_before_startup() {
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("missing-mount");
    let socket = dir.path().join("socket");
    let (_stop, reader) = UnixStream::pair().unwrap();
    for count in [0, MAX_MOUNT_THREADS + 1, usize::MAX] {
        let backend = Arc::new(Probe {
            session_config: SessionConfig::default().with_n_threads(count),
            // A live backend check would return EACCES. Thread validation must run first.
            deny_fresh: true.into(),
            ..Probe::new()
        });
        let results = [
            serve(
                backend.clone(),
                &mount,
                &socket,
                OWNER,
                OWNER,
                FENCE,
                reader.as_fd(),
            ),
            serve_pinned_probe(
                backend.clone(),
                &mount,
                &socket,
                (OWNER, OWNER),
                FENCE,
                reader.as_fd(),
                (7, 38),
            ),
            ChildMount::start(backend, &mount, &socket, OWNER, OWNER, FENCE).map(drop),
        ];
        for result in results {
            assert_eq!(
                result.unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{count}"
            );
        }
        assert!(!socket.exists());
    }
}

#[test]
fn invalid_dispatcher_environment_refuses_daemon_startup() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("missing-mount");
    let socket = dir.path().join("socket");
    for value in [b"0".as_slice(), b"65", b"", b"+4", b" 4", b"many", b"\xff"] {
        let output = Command::new(env!("CARGO_BIN_EXE_casfs-volatile"))
            .arg(&mount)
            .arg(&socket)
            .args(["65534", "65534"])
            .env("COVALENCE_CAS_MOUNT_THREADS", OsStr::from_bytes(value))
            .output()
            .unwrap();
        assert!(!output.status.success(), "{value:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("InvalidInput"), "{stderr}");
        assert!(stderr.contains("COVALENCE_CAS_MOUNT_THREADS"), "{stderr}");
        assert!(!socket.exists());
    }
}

#[test]
fn arbitrary_issued_positions_in_a_hundred_thousand_names() {
    let probe = Arc::new(Probe::new());
    const N: usize = 100_000;
    for i in 0..N {
        probe
            .memory
            .create(
                ROOT,
                format!("{i:06}").as_bytes(),
                Kind::File(false),
                None,
                None,
            )
            .unwrap();
    }
    let mut wire = Wire::new(probe.clone(), true);
    let fh = wide(&wire.call(27, ROOT, OWNER, &[0; 8]).unwrap(), 0);
    let mut cookies = vec![2];
    let mut seed = 43u32;
    let mut random = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        seed as usize
    };
    loop {
        let size = (32 * (1 + random() % 160)) as u32;
        let page = names(
            &wire
                .call(
                    28,
                    ROOT,
                    OWNER,
                    &io_request(fh, *cookies.last().unwrap(), size),
                )
                .unwrap(),
        );
        if page.is_empty() {
            break;
        }
        for (name, cookie) in page {
            assert_eq!(name, format!("{:06}", cookies.len() - 1).as_bytes());
            cookies.push(cookie);
        }
    }
    assert_eq!(cookies.len(), N + 1);
    for i in [1, 127, 128, 129, N - 1, N]
        .into_iter()
        .chain((0..600).map(|_| random() % (N + 1)))
    {
        let count = probe.pages.load(Ordering::Relaxed);
        let page = names(
            &wire
                .call(28, ROOT, OWNER, &io_request(fh, cookies[i], 4096))
                .unwrap(),
        );
        assert_eq!(probe.pages.load(Ordering::Relaxed), count + 1);
        assert_eq!(page.len(), 128.min(N - i));
        for (j, (name, cookie)) in page.into_iter().enumerate() {
            assert_eq!(name, format!("{:06}", i + j).as_bytes());
            assert_eq!(cookie, cookies[i + j + 1]);
        }
    }
    wire.finish();
}

#[test]
fn raw_name_cookies_survive_inode_reuse_but_expire_without_a_scan() {
    let probe = Arc::new(Probe::new());
    let memory = &probe.memory;
    for number in 0..300 {
        let node = memory
            .create(
                ROOT,
                format!("{number:03}").as_bytes(),
                Kind::File(false),
                None,
                None,
            )
            .unwrap();
        memory.forget(node.ino, 1);
    }
    let mut wire = Wire::new(probe.clone(), true);
    let fh = wide(&wire.call(27, ROOT, OWNER, &[0; 8]).unwrap(), 0);
    let first = names(&wire.call(28, ROOT, OWNER, &io_request(fh, 0, 128)).unwrap());
    assert_eq!(
        first
            .iter()
            .map(|entry| entry.0.as_slice())
            .collect::<Vec<_>>(),
        [b".".as_slice(), b"..", b"000", b"001"]
    );
    let old = first[2].1;
    let cursor = first[3].1;
    let mut reused = memory.lookup(ROOT, b"001").unwrap();
    memory.forget(reused.ino, 1);
    memory.unlink(ROOT, b"001", false).unwrap();
    reused.generation += 1;
    *probe.recycled.lock().unwrap() = Some((b"004".to_vec(), reused));
    let recent = names(
        &wire
            .call(28, ROOT, OWNER, &io_request(fh, cursor, 96))
            .unwrap(),
    );
    assert_eq!(recent[2].0, b"004");
    assert_ne!(recent[2].1, cursor);
    let next = names(
        &wire
            .call(28, ROOT, OWNER, &io_request(fh, cursor, 65536))
            .unwrap(),
    );
    assert_eq!(next[0].0, b"002");
    assert_eq!(next.len(), 128);
    let next = names(
        &wire
            .call(
                28,
                ROOT,
                OWNER,
                &io_request(fh, next.last().unwrap().1, 65536),
            )
            .unwrap(),
    );
    assert_eq!(next[0].0, b"130");
    let pages = probe.pages.load(Ordering::Relaxed);
    for stale in [old, cursor, i64::MAX as u64] {
        assert_eq!(
            wire.call(28, ROOT, OWNER, &io_request(fh, stale, 32)),
            Err(libc::ESTALE)
        );
    }
    assert_eq!(probe.pages.load(Ordering::Relaxed), pages);
    let restarted = names(&wire.call(28, ROOT, OWNER, &io_request(fh, 0, 96)).unwrap());
    assert_eq!(restarted[2].0, b"000");
    assert_ne!(restarted[2].1, old);
    memory.set_authorized(false);
    assert_eq!(
        wire.call(28, ROOT, OWNER, &io_request(fh, old, 32)),
        Err(libc::EACCES)
    );
    wire.finish();
}

#[test]
fn held_directories_observe_out_of_band_moves_replacement_and_removal() {
    let memory = Arc::new(Memory::new(true));
    let directory = |parent, name: &[u8]| {
        let node = memory
            .create(parent, name, Kind::Directory, None, None)
            .unwrap();
        memory.forget(node.ino, 1);
        node.ino
    };
    let moved = directory(ROOT, b"moved");
    let dest = directory(ROOT, b"dest");
    let victim = directory(dest, b"victim");
    let mut wire = Wire::new(memory.clone(), true);
    for (parent, name, ino, links) in [
        (ROOT, &b"moved\0"[..], moved, 2),
        (ROOT, &b"dest\0"[..], dest, 3),
        (dest, &b"victim\0"[..], victim, 2),
    ] {
        let entry = wire.call(1, parent, OWNER, name).unwrap();
        assert_eq!(wide(&entry, 0), ino);
        assert_eq!(word(&entry, 40 + 64), links);
    }
    let handle = wide(&wire.call(27, moved, OWNER, &[0; 8]).unwrap(), 0);
    let other = wide(&wire.call(27, victim, OWNER, &[0; 8]).unwrap(), 0);
    wire.send(2, moved, OWNER, &1u64.to_ne_bytes());
    wire.send(2, victim, OWNER, &1u64.to_ne_bytes());
    let metadata = |wire: &mut Wire, ino, fh| {
        let mut getattr = [0; 16];
        put(&mut getattr, 0, 1u32.to_ne_bytes());
        put(&mut getattr, 8, u64::to_ne_bytes(fh));
        let attr = wire.call(3, ino, OWNER, &getattr).unwrap();
        let dots = wire.call(28, ino, OWNER, &io_request(fh, 1, 32)).unwrap();
        assert_eq!(names(&dots), vec![(b"..".to_vec(), 2)]);
        (wide(&dots, 0), word(&attr, 16 + 64))
    };
    let stat = |wire: &mut Wire, ino| word(&wire.call(3, ino, OWNER, &[0; 16]).unwrap(), 16 + 64);
    assert_eq!(stat(&mut wire, ROOT), 4);
    assert_eq!(metadata(&mut wire, moved, handle), (ROOT, 2));
    let nested = directory(moved, b"nested");
    assert_eq!(metadata(&mut wire, moved, handle), (ROOT, 3));
    memory.unlink(moved, b"nested", true).unwrap();
    assert!(memory.getattr(nested).is_err());
    assert_eq!(metadata(&mut wire, moved, handle), (ROOT, 2));
    memory
        .rename(ROOT, b"moved", dest, b"victim", false)
        .unwrap();
    assert_eq!(stat(&mut wire, ROOT), 3);
    assert_eq!(stat(&mut wire, dest), 3);
    assert_eq!(metadata(&mut wire, moved, handle), (dest, 2));
    assert_eq!(metadata(&mut wire, victim, other), (victim, 0));
    memory.unlink(dest, b"victim", true).unwrap();
    assert_eq!(stat(&mut wire, dest), 2);
    assert_eq!(metadata(&mut wire, moved, handle), (moved, 0));
    wire.finish();
    assert!(memory.getattr(moved).is_err());
    assert!(memory.getattr(victim).is_err());
}

#[test]
fn immutable_data_is_direct_and_access_is_rechecked_on_every_read() {
    let memory = Arc::new(Memory::fixture(false));
    let mut wire = Wire::new(memory.clone(), true);
    let ino = wide(&wire.call(1, ROOT, OWNER, b"run\0").unwrap(), 0);
    let mut open = [0; 8];
    put(&mut open, 0, libc::O_RDWR.to_ne_bytes());
    assert_eq!(wire.call(14, ino, OWNER, &open), Err(libc::EROFS));
    let read = wire.call(14, ino, OWNER, &[0; 8]).unwrap();
    assert_eq!(word(&read, 8), 1);
    let packet = direct_read(wide(&read, 0), 0, 2);
    assert_eq!(wire.call(15, ino, OWNER, &packet).unwrap(), b"#!");
    assert_eq!(wire.call(15, ROOT, OWNER, &packet), Err(libc::EBADF));
    assert_eq!(wire.call(15, ino, 0, &packet), Err(libc::EACCES));
    let link = wide(&wire.call(1, ROOT, OWNER, b"link\0").unwrap(), 0);
    assert_eq!(wire.call(5, link, OWNER, &[]).unwrap(), b"run");
    assert_eq!(wire.call(14, link, OWNER, &[0; 8]), Err(libc::ELOOP));
    memory.set_authorized(false);
    assert_eq!(wire.call(15, ino, OWNER, &packet), Err(libc::EACCES));
    assert_eq!(wire.call(1, ROOT, OWNER, b"run\0"), Err(libc::EACCES));
    wire.finish();
}

#[test]
fn immutable_forget_and_batch_forget_do_not_retarget_a_stale_handle() {
    use covalence_cas_checked::{Legacy, Scope, View};
    use covalence_cas_memory::MemoryCas;
    use covalence_cas_mount::readonly::ReadOnly;
    use covalence_cas_trait::Cas as _;
    use covalence_cas_vfs::{Path, Profile, Tree};
    use std::time::Instant;

    let cas = MemoryCas::default().into_dyn();
    let tree = Tree::empty(cas.clone(), Profile::CANDIDATE)
        .unwrap()
        .write(&Path::parse("old").unwrap(), b"old", false)
        .unwrap()
        .write(&Path::parse("new").unwrap(), b"new", false)
        .unwrap()
        .write(&Path::parse("extra").unwrap(), b"extra", false)
        .unwrap();
    let view = View::new(
        Scope::new(
            "wire".into(),
            "wire".into(),
            "wire".into(),
            1,
            Instant::now() + Duration::from_secs(60),
        ),
        Arc::new(|_: &Scope, _, _: &_| Ok(())),
        Arc::new(Legacy::local(cas)),
    );
    let backend = Arc::new(ReadOnly::new(tree.root().into(), view, 2 << 20).unwrap());
    let mut wire = Wire::new(backend, true);
    let old = wire.call(1, ROOT, OWNER, b"old\0").unwrap();
    let ino = wide(&old, 0);
    let generation = wide(&old, 8);
    for _ in 0..2 {
        assert_eq!(wire.call(1, ROOT, OWNER, b"old\0").unwrap(), old);
    }
    wire.send(2, ino, OWNER, &1u64.to_ne_bytes());
    wire.call(3, ino, OWNER, &[0; 16]).unwrap();
    let fh = wide(&wire.call(14, ino, OWNER, &[0; 8]).unwrap(), 0);
    let extra = wide(&wire.call(1, ROOT, OWNER, b"extra\0").unwrap(), 0);
    let mut batch = [0; 40];
    put(&mut batch, 0, 2u32.to_ne_bytes());
    put(&mut batch, 8, ino.to_ne_bytes());
    put(&mut batch, 16, 2u64.to_ne_bytes());
    put(&mut batch, 24, extra.to_ne_bytes());
    put(&mut batch, 32, 1u64.to_ne_bytes());
    wire.send(42, 0, OWNER, &batch);
    assert_eq!(wire.call(3, extra, OWNER, &[0; 16]), Err(libc::ESTALE));
    assert_eq!(
        wire.call(15, ino, OWNER, &direct_read(fh, 0, 3)).unwrap(),
        b"old"
    );
    assert_eq!(wire.call(1, ROOT, OWNER, b"old\0").unwrap(), old);
    wire.send(2, ino, OWNER, &1u64.to_ne_bytes());
    let mut release = [0; 24];
    put(&mut release, 0, fh.to_ne_bytes());
    wire.call(18, ino, OWNER, &release).unwrap();

    let new = wire.call(1, ROOT, OWNER, b"new\0").unwrap();
    assert_eq!((wide(&new, 0), wide(&new, 8)), (ino, generation + 1));
    let new_fh = wide(&wire.call(14, ino, OWNER, &[0; 8]).unwrap(), 0);
    assert_ne!(new_fh, fh);
    assert_eq!(
        wire.call(15, ino, OWNER, &direct_read(fh, 0, 3)),
        Err(libc::ESTALE)
    );
    assert_eq!(
        wire.call(15, ino, OWNER, &direct_read(new_fh, 0, 3))
            .unwrap(),
        b"new"
    );
    wire.finish();
}

#[test]
fn read_permit_never_releases_file_data_or_opens_new_handles() {
    let probe = Arc::new(Probe::new());
    let ino = probe
        .create(ROOT, b"file", Kind::File(false), None, None)
        .unwrap()
        .ino;
    probe.write(ino, 0, b"data").unwrap();
    let mut wire = Wire::new(probe.clone(), true);
    let fh = wide(&wire.call(14, ino, OWNER, &[0; 8]).unwrap(), 0);
    let dh = wide(&wire.call(27, ROOT, OWNER, &[0; 8]).unwrap(), 0);
    let request = direct_read(fh, 0, 4);
    assert_eq!(wire.call(15, ino, OWNER, &request).unwrap(), b"data");
    probe.deny_fresh.store(true, Ordering::SeqCst);
    assert!(probe.read_info().is_ok());
    assert_eq!(wire.call(15, ino, OWNER, &request), Err(libc::EACCES));
    assert!(
        !wire
            .call(28, ROOT, OWNER, &io_request(dh, 0, 4096))
            .unwrap()
            .is_empty()
    );
    for (op, node, uid) in [(14, ino, OWNER), (27, ROOT, OWNER), (27, ROOT, 0)] {
        assert_eq!(wire.call(op, node, uid, &[0; 8]), Err(libc::EACCES));
    }
    let mut flush = [0; 24];
    put(&mut flush, 0, fh.to_ne_bytes());
    assert_eq!(wire.call(25, ino, OWNER, &flush), Err(libc::EACCES));
    wire.finish();
}

#[test]
fn required_sync_errors_do_not_disable_file_or_directory_sync() {
    let probe = Arc::new(Probe::new());
    let file = probe
        .create(ROOT, b"file", Kind::File(false), None, None)
        .unwrap()
        .ino;
    probe.forget(file, 1);
    let mut wire = Wire::new(probe.clone(), true);
    for (open, sync, ino, directory) in [(14, 20, file, false), (27, 30, ROOT, true)] {
        let handle = wide(&wire.call(open, ino, OWNER, &[0; 8]).unwrap(), 0);
        let mut request = [0; 16];
        put(&mut request, 0, handle.to_ne_bytes());
        probe.sync_error.store(libc::ENOSYS, Ordering::SeqCst);
        assert_eq!(wire.call(sync, ino, OWNER, &request), Err(libc::EOPNOTSUPP));
        put(&mut request, 8, 1u32.to_ne_bytes());
        wire.call(sync, ino, OWNER, &request).unwrap();
        let (synced, is_dir, _) = probe.memory.last_sync().unwrap();
        assert_eq!((synced, is_dir), (ino, directory));
    }
    assert_eq!(
        *probe.syncs.lock().unwrap(),
        [(file, false), (file, false), (ROOT, true), (ROOT, true)]
    );
    wire.finish();
}

#[test]
fn writes_with_masked_flags_wait_for_sync_and_report_its_failure() {
    let probe = Arc::new(Probe::new());
    let mut wire = Wire::new(probe.clone(), true);
    let mut create = vec![0; 16];
    put(&mut create, 0, libc::O_RDWR.to_ne_bytes());
    create.extend_from_slice(b"file\0");
    let created = wire.call(35, ROOT, OWNER, &create).unwrap();
    let ino = wide(&created, 0);
    let mut open = [0; 8];
    put(&mut open, 0, libc::O_RDWR.to_ne_bytes());
    let opened = wire.call(14, ino, OWNER, &open).unwrap();
    for (handle, cause, expected) in [
        (
            wide(&created, created.len() - 16),
            libc::ENOSYS,
            libc::EOPNOTSUPP,
        ),
        (wide(&opened, 0), libc::ENOSPC, libc::ENOSPC),
    ] {
        let mut write = io_request(handle, 0, 1).to_vec();
        write.push(b'x');
        let prior = probe.memory.last_sync();
        probe.sync_error.store(cause, Ordering::SeqCst);
        assert_eq!(wire.call(16, ino, OWNER, &write), Err(expected));
        assert_eq!(probe.memory.last_sync(), prior);
        assert_eq!(probe.memory.read(ino, 0, 1).unwrap(), b"x");
        *write.last_mut().unwrap() = b'y';
        assert_eq!(word(&wire.call(16, ino, OWNER, &write).unwrap(), 0), 1);
        assert_eq!(
            probe.memory.last_sync(),
            Some((ino, false, probe.info().unwrap().revision))
        );
    }
    assert_eq!(*probe.syncs.lock().unwrap(), [(ino, false); 4]);
    wire.finish();
}

#[test]
fn sync_flags_are_rejected_without_creating_or_writing() {
    let memory = Arc::new(Memory::fixture(true));
    let mut wire = Wire::new(memory.clone(), true);
    let ino = wide(&wire.call(1, ROOT, OWNER, b"run\0").unwrap(), 0);
    let mut open = [0; 8];
    put(&mut open, 0, libc::O_RDWR.to_ne_bytes());
    let fh = wide(&wire.call(14, ino, OWNER, &open).unwrap(), 0);
    let original = memory.read(ino, 0, 1).unwrap();
    for sync in [libc::O_SYNC, libc::O_DSYNC] {
        put(&mut open, 0, (libc::O_RDWR | sync).to_ne_bytes());
        assert_eq!(wire.call(14, ino, OWNER, &open), Err(libc::EOPNOTSUPP));
        put(&mut open, 0, (libc::O_RDONLY | sync).to_ne_bytes());
        assert_eq!(wire.call(27, ROOT, OWNER, &open), Err(libc::EOPNOTSUPP));
        let mut create = vec![0; 16];
        put(&mut create, 0, (libc::O_WRONLY | sync).to_ne_bytes());
        create.extend_from_slice(b"new\0");
        assert_eq!(wire.call(35, ROOT, OWNER, &create), Err(libc::EOPNOTSUPP));
        assert_eq!(wire.call(1, ROOT, OWNER, b"new\0"), Err(libc::ENOENT));
        let mut write = io_request(fh, 0, 1).to_vec();
        put(&mut write, 32, (libc::O_RDWR | sync).to_ne_bytes());
        write.push(0);
        assert_eq!(wire.call(16, ino, OWNER, &write), Err(libc::EOPNOTSUPP));
        assert_eq!(memory.read(ino, 0, 1).unwrap(), original);
    }
    wire.finish();
}

#[test]
fn unlinked_file_survives_forget_until_release_and_sync_errors_propagate() {
    let memory = Arc::new(Memory::new(true));
    let mut wire = Wire::new(memory.clone(), true);
    let mut create = vec![0; 16];
    put(&mut create, 0, libc::O_RDWR.to_ne_bytes());
    put(&mut create, 4, 0o600u32.to_ne_bytes());
    create.extend_from_slice(b"\xff\0");
    let created = wire.call(35, ROOT, OWNER, &create).unwrap();
    let ino = wide(&created, 0);
    let open = &created[created.len() - 16..];
    let fh = wide(open, 0);
    assert_eq!(word(open, 8), 1);
    assert_eq!(word(&created, 40 + 60) & 0o7777, 0o644);
    let mut attrs = [0; 88];
    put(&mut attrs, 0, 1u32.to_ne_bytes());
    for (mode, projected) in [(0o700u32, 0o755), (0o600, 0o644)] {
        put(&mut attrs, 68, mode.to_ne_bytes());
        let out = wire.call(4, ino, OWNER, &attrs).unwrap();
        assert_eq!(word(&out, 16 + 60) & 0o7777, projected);
        assert_eq!(
            memory.getattr(ino).unwrap().kind,
            Kind::File(mode & 0o100 != 0)
        );
    }
    put(&mut attrs, 68, 0o4700u32.to_ne_bytes());
    assert_eq!(wire.call(4, ino, OWNER, &attrs), Err(libc::EPERM));
    let mut write = io_request(fh, 0, 3).to_vec();
    write.extend_from_slice(b"old");
    put(&mut write, 20, 1u32.to_ne_bytes());
    assert_eq!(wire.call(16, ino, OWNER, &write), Err(libc::EIO));
    assert_eq!(memory.getattr(ino).unwrap().size, 0);
    put(&mut write, 20, 0u32.to_ne_bytes());
    assert_eq!(word(&wire.call(16, ino, OWNER, &write).unwrap(), 0), 3);
    wire.call(10, ROOT, OWNER, b"\xff\0").unwrap();
    let mut getattr = [0; 16];
    put(&mut getattr, 0, 1u32.to_ne_bytes());
    put(&mut getattr, 8, fh.to_ne_bytes());
    assert_eq!(
        word(&wire.call(3, ino, OWNER, &getattr).unwrap(), 16 + 64),
        0
    );
    assert_eq!(wire.call(1, ROOT, OWNER, b"\xff\0"), Err(libc::ENOENT));
    assert_eq!(
        wire.call(15, ino, OWNER, &direct_read(fh, 0, 3)).unwrap(),
        b"old"
    );
    let mut sync = [0; 16];
    put(&mut sync, 0, fh.to_ne_bytes());
    wire.call(20, ino, OWNER, &sync).unwrap();
    assert_eq!(memory.last_sync().unwrap().0, ino);
    memory.set_full(true);
    assert_eq!(wire.call(20, ino, OWNER, &sync), Err(libc::ENOSPC));
    memory.set_full(false);
    let dir = wide(&wire.call(27, ROOT, OWNER, &[0; 8]).unwrap(), 0);
    put(&mut sync, 0, dir.to_ne_bytes());
    wire.call(30, ROOT, OWNER, &sync).unwrap();
    assert!(memory.last_sync().unwrap().1);
    let mut release = [0; 24];
    put(&mut release, 0, fh.to_ne_bytes());
    wire.call(18, ino, OWNER, &release).unwrap();
    assert_eq!(
        wire.call(15, ino, OWNER, &direct_read(fh, 0, 3)),
        Err(libc::EBADF)
    );
    assert!(memory.getattr(ino).is_ok());
    wire.send(2, ino, OWNER, &1u64.to_ne_bytes());
    wire.finish();
    assert!(memory.getattr(ino).is_err());
}

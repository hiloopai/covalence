//! Adversarial checks of saved directory positions through the FUSE wire.
//!
//! A reference model replays every `READDIR` against the names the directory
//! holds. It runs over the in-memory backend and over a real journalled
//! workspace whose directories mix inherited names, new names and removals.
//!
//! The model enforces, per open directory handle:
//!
//! - a position in a listing that has not changed since it was issued returns
//!   exactly the names after it, however long ago it was issued;
//! - one of the last 128 emitted positions resumes strictly after its
//!   original name across any edit;
//! - any other position returns `ESTALE`: one never issued on this handle,
//!   or an older one after an edit;
//! - a cookie value never names two different entries on one handle;
//! - each request reads at most one backend page of at most 256 names.
//!
//! Set `POSITION_MODEL_STEPS` for a longer run; the default keeps the suite
//! to seconds.
//!
//! The same wire also checks `GETATTR` of a held directory whose parent an
//! edit batch removed, across the snapshots that follow.
//! It checks uncached reply TTLs and revocation during workspace basis reads.
#![cfg(target_os = "linux")]

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io;
use std::os::unix::net::UnixDatagram;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use covalence_cas_memory::MemoryCas;
use covalence_cas_mount::backend::{
    Backend, Basis, DirectoryPage, Durability, Info, Inode, KernelCache, Kind, Node, Outcome,
    Snapshot,
};
use covalence_cas_mount::fs::MountFs;
use covalence_cas_mount::memory::Memory;
use covalence_cas_mount_workspace::Adapter;
use covalence_cas_trait::Cas as _;
use covalence_cas_vfs::{Path as TreePath, Profile, Tree, file};
use covalence_cas_workspace::{Store, Workspace, WorkspaceId};
use fuser::{Config, Session, SessionACL};

const OWNER: u32 = 65534;
const ROOT: u64 = 1;
const RECENT: usize = 128;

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
    threads: usize,
}

impl Wire {
    fn new(backend: Arc<dyn Backend>) -> Self {
        Self::with_threads(backend, 1)
    }

    fn with_threads(backend: Arc<dyn Backend>, threads: usize) -> Self {
        let fs = MountFs::new(
            backend,
            |_, _, _, bytes, _| Ok(bytes.to_vec()),
            OWNER,
            OWNER,
            71,
        );
        let (client, server) = UnixDatagram::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let worker = thread::spawn(move || {
            let mut config = Config::default();
            config.n_threads = Some(threads);
            Session::from_fd(fs, server.into(), SessionACL::All, config)?.run()
        });
        let mut wire = Self {
            socket: client,
            unique: 0,
            worker,
            threads,
        };
        let mut init = [0; 64];
        put(&mut init, 0, 7u32.to_ne_bytes());
        put(&mut init, 4, 38u32.to_ne_bytes());
        put(&mut init, 8, 65536u32.to_ne_bytes());
        wire.call(26, 0, &init).unwrap();
        wire
    }

    fn send(&mut self, opcode: u32, ino: u64, body: &[u8]) -> u64 {
        self.unique += 1;
        let mut request = vec![0; 40];
        put(&mut request, 0, ((40 + body.len()) as u32).to_ne_bytes());
        put(&mut request, 4, opcode.to_ne_bytes());
        put(&mut request, 8, self.unique.to_ne_bytes());
        put(&mut request, 16, ino.to_ne_bytes());
        put(&mut request, 24, OWNER.to_ne_bytes());
        put(&mut request, 28, OWNER.to_ne_bytes());
        request.extend_from_slice(body);
        assert_eq!(self.socket.send(&request).unwrap(), request.len());
        self.unique
    }

    fn receive(&self) -> (u64, Result<Vec<u8>, i32>) {
        let mut reply = vec![0; 131072];
        let len = self.socket.recv(&mut reply).unwrap();
        reply.truncate(len);
        let unique = wide(&reply, 8);
        let result = match word(&reply, 4) as i32 {
            0 => Ok(reply.split_off(16)),
            error => {
                assert_eq!(reply.len(), 16, "an error reply carried data");
                Err(-error)
            }
        };
        (unique, result)
    }

    fn call(&mut self, opcode: u32, ino: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let sent = self.send(opcode, ino, body);
        let (received, result) = self.receive();
        assert_eq!(received, sent);
        result
    }

    fn lookup(&mut self, parent: u64, name: &[u8]) -> u64 {
        let mut body = name.to_vec();
        body.push(0);
        wide(&self.call(1, parent, &body).unwrap(), 0)
    }

    fn opendir(&mut self, ino: u64) -> u64 {
        let open = self.call(27, ino, &[0; 8]).unwrap();
        let flags = fuser::FopenFlags::from_bits_retain(word(&open, 8));
        assert!(!flags.contains(fuser::FopenFlags::FOPEN_CACHE_DIR));
        wide(&open, 0)
    }

    fn readdir(
        &mut self,
        ino: u64,
        handle: u64,
        offset: u64,
        size: u32,
    ) -> Result<Vec<(Vec<u8>, u64)>, i32> {
        let mut body = [0; 40];
        put(&mut body, 0, handle.to_ne_bytes());
        put(&mut body, 8, offset.to_ne_bytes());
        put(&mut body, 16, size.to_ne_bytes());
        let data = self.call(28, ino, &body)?;
        let mut index = 0;
        let mut names = Vec::new();
        while index < data.len() {
            let cookie = wide(&data, index + 8);
            let len = word(&data, index + 16) as usize;
            let end = index + 24 + len;
            names.push((data[index + 24..end].to_vec(), cookie));
            index = end.next_multiple_of(8);
        }
        Ok(names)
    }

    /// Rename through the mount, so it tracks the moved directory.
    fn rename(&mut self, parent: u64, name: &[u8], new_parent: u64, new_name: &[u8]) {
        let mut body = new_parent.to_ne_bytes().to_vec();
        body.extend_from_slice(name);
        body.push(0);
        body.extend_from_slice(new_name);
        body.push(0);
        self.call(12, parent, &body).unwrap();
    }

    fn finish(mut self) {
        for _ in 0..self.threads {
            self.call(38, 0, &[]).unwrap();
        }
        self.worker.join().unwrap().unwrap();
    }
}

/// Counts backend directory pages and the largest page requested.
struct Counted {
    inner: Arc<dyn Backend>,
    pages: AtomicUsize,
    largest: AtomicUsize,
}

macro_rules! delegate {
    ($(fn $method:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        $(fn $method(&self, $($arg: $ty),*) -> $ret { self.inner.$method($($arg),*) })*
    };
}

impl Backend for Counted {
    delegate! {
        fn info() -> io::Result<Info>;
        fn lookup(parent: Inode, name: &[u8]) -> io::Result<Node>;
        fn forget(ino: Inode, count: u64) -> ();
        fn getattr(ino: Inode) -> io::Result<Node>;
        fn parent(ino: Inode) -> io::Result<Option<Inode>>;
        fn is_linked(ino: Inode) -> io::Result<bool>;
        fn directory_link_count(ino: Inode) -> io::Result<u32>;
        fn open(ino: Inode, write: bool) -> io::Result<()>;
        fn close(ino: Inode) -> ();
        fn read(ino: Inode, offset: u64, size: u32) -> io::Result<Vec<u8>>;
        fn readlink(ino: Inode) -> io::Result<Vec<u8>>;
        fn create(parent: Inode, name: &[u8], kind: Kind, target: Option<&[u8]>, open: Option<bool>) -> io::Result<Node>;
        fn write(ino: Inode, offset: u64, data: &[u8]) -> io::Result<u32>;
        fn setattr(ino: Inode, size: Option<u64>, executable: Option<bool>) -> io::Result<Node>;
        fn rename(parent: Inode, name: &[u8], dest: Inode, new_name: &[u8], no_replace: bool) -> io::Result<()>;
        fn unlink(parent: Inode, name: &[u8], directory: bool) -> io::Result<()>;
        fn fsync(ino: Inode, directory: bool) -> io::Result<()>;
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
    ) -> io::Result<DirectoryPage> {
        self.pages.fetch_add(1, Ordering::Relaxed);
        self.largest.fetch_max(limit, Ordering::Relaxed);
        self.inner.directory_page(ino, after, limit, expected)
    }
}

struct RevocableWorkspace {
    inner: Adapter,
    workspace: Workspace,
    delegate_reads: bool,
    revoked: AtomicBool,
    delegated: AtomicUsize,
    prepared: AtomicUsize,
    entered: mpsc::Sender<mpsc::Sender<()>>,
    forgotten: mpsc::Sender<Inode>,
}

impl Backend for RevocableWorkspace {
    delegate! {
        fn lookup(parent: Inode, name: &[u8]) -> io::Result<Node>;
        fn getattr(ino: Inode) -> io::Result<Node>;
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

    fn info(&self) -> io::Result<Info> {
        if self.revoked.load(Ordering::Acquire) {
            return Err(io::Error::from_raw_os_error(libc::EACCES));
        }
        self.inner.info()
    }

    fn forget(&self, ino: Inode, count: u64) {
        self.inner.forget(ino, count);
        let _ = self.forgotten.send(ino);
    }

    fn read(&self, ino: Inode, offset: u64, size: u32) -> io::Result<Vec<u8>> {
        let bytes = self
            .workspace
            .read_with_base(ino, offset, size, |content, range| {
                let (release, wait) = mpsc::channel();
                self.entered.send(release).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                // An admitted storage fetch can finish even if the mount grant was revoked.
                let bytes = file::read(
                    &**self.workspace.cas(),
                    self.workspace.profile(),
                    content,
                    range.start,
                    range.end - range.start,
                )?;
                self.prepared.fetch_add(1, Ordering::Relaxed);
                Ok(Some(bytes))
            })?;
        Ok(bytes.to_vec())
    }

    fn releases_direct_reads(&self) -> bool {
        self.delegate_reads
    }

    fn read_direct(&self, ino: Inode, offset: u64, size: u32) -> io::Result<(Vec<u8>, Info)> {
        self.delegated.fetch_add(1, Ordering::Relaxed);
        self.info()?;
        let bytes = self.read(ino, offset, size)?;
        Ok((bytes, self.info()?))
    }
}

fn read_request(fh: u64, offset: u64) -> [u8; 40] {
    let mut body = [0; 40];
    put(&mut body, 0, fh.to_ne_bytes());
    put(&mut body, 8, offset.to_ne_bytes());
    put(&mut body, 16, 4096u32.to_ne_bytes());
    put(&mut body, 20, 2u32.to_ne_bytes()); // FUSE_READ_LOCKOWNER marks direct I/O.
    body
}

#[test]
fn uncached_workspace_reads_respect_revocation_edits_and_forget() {
    for delegate_reads in [false, true] {
        for revoke in [false, true] {
            let upstream = MemoryCas::default().into_dyn();
            let profile = Profile::CANDIDATE;
            let tree = Tree::empty(upstream.clone(), profile)
                .unwrap()
                .write(&TreePath::parse("data").unwrap(), b"original", false)
                .unwrap();
            let temp = tempfile::tempdir().unwrap();
            let workspace = Store::open(temp.path(), Some(upstream))
                .unwrap()
                .create(WorkspaceId([1; 16]), profile, tree.root(), true)
                .unwrap();
            let (entered, entries) = mpsc::channel();
            let (forgotten, forgets) = mpsc::channel();
            let backend = Arc::new(RevocableWorkspace {
                inner: Adapter::bind(workspace.clone()).unwrap(),
                workspace: workspace.clone(),
                delegate_reads,
                revoked: AtomicBool::new(false),
                delegated: AtomicUsize::new(0),
                prepared: AtomicUsize::new(0),
                entered,
                forgotten,
            });
            assert_eq!(backend.kernel_cache(), KernelCache::Off);
            let mut wire = Wire::with_threads(backend.clone(), 8);

            let entry = wire.call(1, ROOT, b"data\0").unwrap();
            let ino = wide(&entry, 0);
            // LOOKUP carries seconds and nanoseconds for both entry and attribute TTL.
            assert_eq!(entry[16..40], [0; 24]);
            let attr = wire.call(3, ino, &[0; 16]).unwrap();
            assert_eq!(attr[..12], [0; 12]); // GETATTR attribute TTL.
            let open = wire.call(14, ino, &[0; 8]).unwrap();
            assert_eq!(word(&open, 8), fuser::FopenFlags::FOPEN_DIRECT_IO.bits());
            let fh = wide(&open, 0);

            let whole = wire.send(15, ino, &read_request(fh, 0));
            let tail = wire.send(15, ino, &read_request(fh, 3));
            let releases = [(); 2].map(|()| entries.recv_timeout(Duration::from_secs(5)).unwrap());
            wire.send(2, ino, &1u64.to_ne_bytes()); // FORGET has no reply.
            assert_eq!(forgets.recv_timeout(Duration::from_secs(5)).unwrap(), ino);
            if revoke {
                backend.revoked.store(true, Ordering::Release);
            } else {
                workspace.write(ino, 2, b"new").unwrap();
                workspace.setattr(ino, Some(5), None).unwrap();
                workspace.unlink(ROOT, b"data", false).unwrap();
            }
            for release in releases {
                release.send(()).unwrap();
            }
            let expected = if revoke {
                [(whole, Err(libc::EACCES)), (tail, Err(libc::EACCES))]
            } else {
                [
                    (whole, Ok(b"original".to_vec())),
                    (tail, Ok(b"ginal".to_vec())),
                ]
            };
            let mut replies = [wire.receive(), wire.receive()];
            replies.sort_unstable_by_key(|(unique, _)| *unique);
            assert_eq!(replies, expected);
            assert_eq!(backend.prepared.load(Ordering::Relaxed), 2);
            assert_eq!(
                backend.delegated.load(Ordering::Relaxed),
                usize::from(delegate_reads) * 2
            );
            if !revoke {
                assert_eq!(wire.call(1, ROOT, b"data\0"), Err(libc::ENOENT));
                assert_eq!(wire.call(15, ino, &read_request(fh, 0)).unwrap(), b"ornew");
            }
            let mut release = [0; 24];
            put(&mut release, 0, fh.to_ne_bytes());
            wire.call(18, ino, &release).unwrap();
            wire.finish();
        }
    }
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn name(&mut self) -> Vec<u8> {
        // Short and long names, with bytes on both sides of the ASCII range,
        // so pages end at varied places and new names land everywhere.
        const BYTES: &[u8] = b"!09AZaz~\x80\xc3\xff";
        let longest = if self.below(8) == 0 { 200 } else { 12 };
        let len = 1 + self.below(longest);
        let mut name: Vec<u8> = (0..len).map(|_| BYTES[self.below(BYTES.len())]).collect();
        if name == b"." || name == b".." {
            name.push(b'x');
        }
        name
    }
}

struct Directory {
    ino: u64,
    /// Its current name in the root.
    name: Vec<u8>,
    names: BTreeSet<Vec<u8>>,
    /// Number of binding edits so far.
    edits: u64,
}

#[derive(Default)]
struct Handle {
    directory: usize,
    fh: u64,
    /// Every cookie this handle issued: its name and the edit count then.
    issued: HashMap<u64, (Vec<u8>, u64)>,
    order: Vec<u64>,
    /// Cookies issued since the directory's last edit, and that edit count.
    current: (u64, Vec<u64>),
    recent: VecDeque<u64>,
    last: u64,
}

#[derive(Default)]
struct Tally {
    reads: usize,
    old_unchanged: usize,
    recent_after_edit: usize,
    stale: usize,
    unknown: usize,
    foreign: usize,
    edits: usize,
    moves: usize,
    snapshots: usize,
}

fn forget_new(backend: &dyn Backend, node: io::Result<Node>) {
    backend.forget(node.unwrap().ino, 1);
}

/// Drive random reads, seeks and edits, checking each read against the model.
fn model(
    backend: Arc<dyn Backend>,
    mut directories: Vec<Directory>,
    seed: u64,
    steps: usize,
    mut snapshot: impl FnMut() -> bool,
) -> Tally {
    let counted = Arc::new(Counted {
        inner: backend.clone(),
        pages: AtomicUsize::new(0),
        largest: AtomicUsize::new(0),
    });
    let mut wire = Wire::new(counted.clone());
    let mut random = Random(seed);
    let mut tally = Tally::default();
    for directory in &mut directories {
        assert_eq!(wire.lookup(ROOT, &directory.name), directory.ino);
    }
    let mut handles: Vec<Handle> = Vec::new();
    for copy in 0..2 * directories.len() {
        let directory = copy % directories.len();
        handles.push(Handle {
            directory,
            fh: wire.opendir(directories[directory].ino),
            ..Handle::default()
        });
    }
    let mut renames = 0u64;
    for step in 0..steps {
        // Alternate quiet stretches, where scans run long past 128 names and
        // seek back, with stretches of edits.
        let quiet = (step / 250) % 2 == 0;
        let choice = match random.below(100) {
            choice @ 86..96 if quiet => choice - 86,
            choice => choice,
        };
        if choice < 86 {
            // Read.
            let index = random.below(handles.len());
            let (kind, offset) = {
                let handle = &handles[index];
                let current = &handle.current.1;
                let live = handle.current.0 == directories[handle.directory].edits
                    && current.len() > RECENT;
                match random.below(100) {
                    0..45 => ("next", handle.last),
                    // A position from before the last 128, in an unchanged
                    // listing: the case the raw-name window alone refused.
                    45..65 if live => ("evicted", current[random.below(current.len() - RECENT)]),
                    45..50 => ("restart", random.below(3) as u64),
                    50..75 if !handle.order.is_empty() => {
                        ("any", handle.order[random.below(handle.order.len())])
                    }
                    75..85 if !handle.order.is_empty() => {
                        // An early position, long evicted in a long scan.
                        let early = handle.order.len().min(64);
                        ("early", handle.order[random.below(early)])
                    }
                    85..93 => {
                        // A cookie some other handle issued.
                        let other = &handles[random.below(handles.len())];
                        if other.order.is_empty() {
                            ("restart", 0)
                        } else {
                            ("foreign", other.order[random.below(other.order.len())])
                        }
                    }
                    _ => (
                        "unknown",
                        match random.below(4) {
                            0 => i64::MAX as u64,
                            1 => 3 + random.next() % (1 << 40),
                            2 => handle.order.last().map_or(3, |last| last + 1),
                            _ => handle.order.last().map_or(131, |last| last + 128),
                        },
                    ),
                }
            };
            let size = [512u32, 1024, 4096, 4096, 8192, 65536][random.below(6)];
            let directory = &directories[handles[index].directory];
            let pages = counted.pages.load(Ordering::Relaxed);
            let result = wire.readdir(directory.ino, handles[index].fh, offset, size);
            let used = counted.pages.load(Ordering::Relaxed) - pages;
            assert!(used <= 1, "step {step}: {used} backend pages for one read");
            tally.reads += 1;
            let handle = &mut handles[index];
            let context = format!(
                "seed {seed} step {step} {kind} offset {offset} size {size} dir {}",
                handle.directory
            );
            let known = handle.issued.get(&offset).cloned();
            let after: Option<Vec<u8>> = if offset <= 2 {
                None
            } else if let Some((name, edits)) = known {
                let unchanged = edits == directory.edits;
                let recent = handle.recent.contains(&offset);
                if !unchanged && !recent {
                    assert_eq!(
                        result,
                        Err(libc::ESTALE),
                        "{context}: old position after an edit"
                    );
                    tally.stale += 1;
                    continue;
                }
                if unchanged && !recent {
                    tally.old_unchanged += 1;
                }
                if !unchanged {
                    tally.recent_after_edit += 1;
                }
                Some(name)
            } else {
                assert_eq!(result, Err(libc::ESTALE), "{context}: never issued here");
                assert_eq!(
                    used, 0,
                    "{context}: an unknown cookie must not reach the backend"
                );
                if kind == "foreign" {
                    tally.foreign += 1;
                } else {
                    tally.unknown += 1;
                }
                continue;
            };
            let entries = result.unwrap_or_else(|error| panic!("{context}: errno {error}"));
            let mut entries = entries.as_slice();
            if offset == 0 {
                assert_eq!(entries[0], (b".".to_vec(), 1), "{context}");
                entries = &entries[1..];
            }
            if offset <= 1 {
                assert_eq!(entries[0], (b"..".to_vec(), 2), "{context}");
                entries = &entries[1..];
            }
            let mut expected = directory.names.range::<Vec<u8>, _>((
                after
                    .as_ref()
                    .map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded),
                std::ops::Bound::Unbounded,
            ));
            assert!(entries.len() <= RECENT, "{context}");
            let remaining = expected.clone().count();
            if remaining > 0 {
                assert!(!entries.is_empty(), "{context}: empty page before the end");
            }
            for (name, cookie) in entries {
                assert_eq!(
                    Some(name),
                    expected.next(),
                    "{context}: wrong name after {after:?}"
                );
                assert!(*cookie > 2 && *cookie <= i64::MAX as u64, "{context}");
                if let Some((earlier, _)) = handle.issued.get(cookie) {
                    assert_eq!(
                        earlier, name,
                        "{context}: cookie {cookie} names two entries"
                    );
                } else {
                    handle.order.push(*cookie);
                }
                handle
                    .issued
                    .insert(*cookie, (name.clone(), directory.edits));
                if handle.current.0 != directory.edits {
                    handle.current = (directory.edits, Vec::new());
                }
                handle.current.1.push(*cookie);
                if handle.recent.len() == RECENT {
                    handle.recent.pop_front();
                }
                handle.recent.push_back(*cookie);
                handle.last = *cookie;
            }
            if entries.is_empty() && offset <= 2 {
                handle.last = 0;
            }
        } else if choice < 96 {
            // Edit one directory's bindings.
            let index = random.below(directories.len());
            let existing = |random: &mut Random, directory: &Directory| {
                let at = random.below(directory.names.len().max(1));
                directory.names.iter().nth(at).cloned()
            };
            match random.below(10) {
                0..4 => {
                    let name = random.name();
                    let directory = &mut directories[index];
                    if directory.names.insert(name.clone()) {
                        forget_new(
                            &*backend,
                            backend.create(directory.ino, &name, Kind::File(false), None, None),
                        );
                        directory.edits += 1;
                    }
                }
                4..7 => {
                    let directory = &mut directories[index];
                    if let Some(name) = existing(&mut random, directory) {
                        backend.unlink(directory.ino, &name, false).unwrap();
                        directory.names.remove(&name);
                        directory.edits += 1;
                    }
                }
                7..9 => {
                    // Rename inside the directory, sometimes over a name.
                    let directory = &mut directories[index];
                    let Some(from) = existing(&mut random, directory) else {
                        continue;
                    };
                    let to = if random.below(3) == 0 {
                        existing(&mut random, directory).unwrap()
                    } else {
                        random.name()
                    };
                    if from != to {
                        backend
                            .rename(directory.ino, &from, directory.ino, &to, false)
                            .unwrap();
                        directory.names.remove(&from);
                        directory.names.insert(to);
                        directory.edits += 1;
                    }
                }
                _ => {
                    // Move a name to another directory.
                    let other = (index + 1) % directories.len();
                    let Some(from) = existing(&mut random, &directories[index]) else {
                        continue;
                    };
                    let to = random.name();
                    if other != index && !directories[other].names.contains(&to) {
                        backend
                            .rename(
                                directories[index].ino,
                                &from,
                                directories[other].ino,
                                &to,
                                false,
                            )
                            .unwrap();
                        directories[index].names.remove(&from);
                        directories[index].edits += 1;
                        directories[other].names.insert(to);
                        directories[other].edits += 1;
                    }
                }
            }
            tally.edits += 1;
        } else if choice < 98 {
            // Change a child's contents, or look names up: not a binding edit.
            let directory = &directories[random.below(directories.len())];
            if let Some(name) = directory
                .names
                .iter()
                .nth(random.below(directory.names.len().max(1)))
            {
                let node = backend.lookup(directory.ino, name).unwrap();
                if random.below(2) == 0 {
                    backend.open(node.ino, true).unwrap();
                    backend.write(node.ino, 0, b"changed").unwrap();
                    backend.close(node.ino);
                }
                backend.forget(node.ino, 1);
            }
        } else if choice < 99 {
            // Rename the directory itself, with handles open on it.
            let index = random.below(directories.len());
            renames += 1;
            let name = format!("moved-{renames}").into_bytes();
            wire.rename(ROOT, &directories[index].name.clone(), ROOT, &name);
            directories[index].name = name;
            tally.moves += 1;
        } else if snapshot() {
            tally.snapshots += 1;
        }
    }
    assert!(
        counted.largest.load(Ordering::Relaxed) <= 2 * RECENT,
        "a read asked the backend for more than two blocks"
    );
    wire.finish();
    tally
}

fn memory_fixture(entries: usize) -> (Arc<Memory>, Vec<Directory>) {
    let memory = Arc::new(Memory::new(true));
    let mut directories = Vec::new();
    for index in 0..2 {
        let name = format!("d{index}").into_bytes();
        let node = memory
            .create(ROOT, &name, Kind::Directory, None, None)
            .unwrap();
        memory.forget(node.ino, 1);
        let mut names = BTreeSet::new();
        for entry in 0..entries {
            let child = format!("{entry:05}").into_bytes();
            forget_new(
                &*memory,
                memory.create(node.ino, &child, Kind::File(false), None, None),
            );
            names.insert(child);
        }
        directories.push(Directory {
            ino: node.ino,
            name,
            names,
            edits: 0,
        });
    }
    (memory, directories)
}

type WorkspaceFixture = (tempfile::TempDir, Store, Arc<Adapter>, Vec<Directory>);

/// Two directories, each with `inherited` names from the pinned tree and
/// `added` names created in the journal, and a third made in the journal.
fn workspace_fixture(inherited: usize, added: usize) -> WorkspaceFixture {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), None).unwrap();
    let mut tree = Tree::empty(store.cas().clone(), Profile::CANDIDATE).unwrap();
    for index in 0..2 {
        tree = tree
            .make_directory(&TreePath::parse(format!("d{index}").as_bytes()).unwrap())
            .unwrap();
        for entry in 0..inherited {
            let path = format!("d{index}/{entry:05}");
            tree = tree
                .write(&TreePath::parse(path.as_bytes()).unwrap(), b"base", false)
                .unwrap();
        }
    }
    let workspace = store
        .create(
            WorkspaceId::from_u64(1),
            Profile::CANDIDATE,
            tree.root(),
            true,
        )
        .unwrap();
    let adapter = Arc::new(Adapter::bind(workspace).unwrap());
    let mut directories = Vec::new();
    for index in 0..2 {
        let name = format!("d{index}").into_bytes();
        let node = adapter.lookup(ROOT, &name).unwrap();
        adapter.forget(node.ino, 1);
        let mut names: BTreeSet<Vec<u8>> = (0..inherited)
            .map(|entry| format!("{entry:05}").into_bytes())
            .collect();
        for entry in 0..added {
            let child = format!("{entry:05}.new").into_bytes();
            forget_new(
                &*adapter,
                adapter.create(node.ino, &child, Kind::File(false), None, None),
            );
            names.insert(child);
        }
        directories.push(Directory {
            ino: node.ino,
            name,
            names,
            edits: 0,
        });
    }
    // A directory that exists only in the journal until a snapshot folds it.
    let node = adapter
        .create(ROOT, b"d2", Kind::Directory, None, None)
        .unwrap();
    adapter.forget(node.ino, 1);
    let mut names = BTreeSet::new();
    for entry in 0..inherited / 2 + added {
        let child = format!("{entry:05}.made").into_bytes();
        forget_new(
            &*adapter,
            adapter.create(node.ino, &child, Kind::File(false), None, None),
        );
        names.insert(child);
    }
    directories.push(Directory {
        ino: node.ino,
        name: b"d2".to_vec(),
        names,
        edits: 0,
    });
    (temp, store, adapter, directories)
}

fn assert_covered(tally: &Tally) {
    eprintln!(
        "reads {} old-unchanged {} recent-after-edit {} stale {} unknown {} foreign {} edits {} moves {} snapshots {}",
        tally.reads,
        tally.old_unchanged,
        tally.recent_after_edit,
        tally.stale,
        tally.unknown,
        tally.foreign,
        tally.edits,
        tally.moves,
        tally.snapshots
    );
    assert!(
        tally.old_unchanged > 300,
        "old positions: {}",
        tally.old_unchanged
    );
    assert!(
        tally.recent_after_edit > 20,
        "recent: {}",
        tally.recent_after_edit
    );
    assert!(tally.stale > 20, "stale: {}", tally.stale);
    assert!(tally.unknown > 20 && tally.foreign > 0);
    assert!(tally.edits > 100 && tally.moves > 0);
}

fn steps() -> usize {
    std::env::var("POSITION_MODEL_STEPS")
        .ok()
        .and_then(|steps| steps.parse().ok())
        .unwrap_or(5000)
}

#[test]
fn memory_positions_match_the_model_under_random_seeks_and_edits() {
    for seed in 1..=4 {
        let (memory, directories) = memory_fixture(700);
        let tally = model(memory, directories, seed, steps(), || false);
        assert_covered(&tally);
    }
}

#[test]
fn workspace_positions_match_the_model_under_random_seeks_edits_and_snapshots() {
    for seed in 11..=12 {
        let (_temp, _store, adapter, directories) = workspace_fixture(400, 300);
        let mut cuts = 0u64;
        let backend = adapter.clone();
        let tally = model(adapter, directories, seed, steps(), move || {
            cuts += 1;
            let mut request_id = [7; 16];
            request_id[..8].copy_from_slice(&cuts.to_be_bytes());
            let outcome = backend
                .snapshot(Snapshot {
                    request_id,
                    basis: Basis::Both,
                    durability: Durability::Local,
                })
                .unwrap();
            assert!(matches!(outcome, Outcome::Sealed(_)));
            true
        });
        assert_covered(&tally);
        assert!(tally.snapshots > 0);
    }
}

/// Read to the end from `offset`, as the kernel does, and return the names.
fn drain(wire: &mut Wire, ino: u64, fh: u64, mut offset: u64) -> Vec<(Vec<u8>, u64)> {
    let mut all = Vec::new();
    loop {
        let page = wire.readdir(ino, fh, offset, 4096).unwrap();
        let Some(last) = page.last() else {
            return all;
        };
        offset = last.1;
        all.extend(page.into_iter().filter(|(_, cookie)| *cookie > 2));
    }
}

#[test]
fn a_cookie_means_nothing_on_another_handle_or_directory() {
    let (_temp, _store, adapter, directories) = workspace_fixture(300, 100);
    let mut wire = Wire::new(adapter.clone());
    let (a, b) = (directories[0].ino, directories[1].ino);
    assert_eq!(wire.lookup(ROOT, b"d0"), a);
    assert_eq!(wire.lookup(ROOT, b"d1"), b);
    // Make the two directories differ after the saved position.
    adapter.unlink(b, b"00299", false).unwrap();
    let scanned = wire.opendir(a);
    let fresh = wire.opendir(a);
    let other = wire.opendir(b);
    let all = drain(&mut wire, a, scanned, 0);
    assert_eq!(all.len(), 400);
    let saved = all[10].1;
    // A handle that issued nothing accepts no position, whoever issued it.
    for (ino, fh) in [(a, fresh), (b, other)] {
        assert_eq!(wire.readdir(ino, fh, saved, 4096), Err(libc::ESTALE));
        assert_eq!(wire.readdir(ino, fh, all[399].1, 4096), Err(libc::ESTALE));
    }
    // After its own scan, the other directory reads the value as its own
    // position: its own names, never the first directory's.
    let own = drain(&mut wire, b, other, 0);
    assert_eq!(own.len(), 399);
    let index = own.iter().position(|(_, cookie)| *cookie == saved).unwrap();
    let page = wire.readdir(b, other, saved, 65536).unwrap();
    assert_eq!(page[..], own[index + 1..index + 1 + page.len()]);
    // A handle cannot seek past what it has itself been given.
    let partial = wire.readdir(a, fresh, 0, 512).unwrap();
    let reached = partial.last().unwrap().1;
    assert_eq!(wire.readdir(a, fresh, reached + 1, 4096), Err(libc::ESTALE));
    assert_eq!(wire.readdir(a, fresh, all[399].1, 4096), Err(libc::ESTALE));
    wire.finish();
}

#[test]
fn a_saved_position_survives_renaming_its_directory_and_a_snapshot() {
    let (_temp, _store, adapter, directories) = workspace_fixture(300, 100);
    let mut wire = Wire::new(adapter.clone());
    let ino = directories[0].ino;
    assert_eq!(wire.lookup(ROOT, b"d0"), ino);
    let fh = wire.opendir(ino);
    let all = drain(&mut wire, ino, fh, 0);
    assert_eq!(all.len(), 400);
    let saved = all[5].1;
    wire.rename(ROOT, b"d0", ROOT, b"renamed");
    let outcome = adapter
        .snapshot(Snapshot {
            request_id: [9; 16],
            basis: Basis::Both,
            durability: Durability::Local,
        })
        .unwrap();
    assert!(matches!(outcome, Outcome::Sealed(_)));
    assert_eq!(drain(&mut wire, ino, fh, saved), all[6..]);
    // An edit in the directory fences the old position; a recent one resumes.
    let recent = wire.readdir(ino, fh, all[200].1, 4096).unwrap();
    let boundary = recent[3].clone();
    adapter.unlink(ino, &all[0].0, false).unwrap();
    assert_eq!(wire.readdir(ino, fh, saved, 4096), Err(libc::ESTALE));
    let resumed = wire.readdir(ino, fh, boundary.1, 4096).unwrap();
    assert_eq!(resumed[0].0, recent[4].0);
    wire.finish();
}

/// Directories the kernel still holds answer `GETATTR` as unlinked (`nlink`
/// 0) once removed: one under a parent an edit batch removed, instead of `EIO`
/// from a corrupt journal after a snapshot, and one removed by `RMDIR`, as
/// POSIX requires. The root loses a link for each.
#[test]
fn a_held_directory_under_a_removed_parent_getattrs_after_a_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), None).unwrap();
    let tree = Tree::empty(store.cas().clone(), Profile::CANDIDATE)
        .unwrap()
        .write(&TreePath::parse("a/b/f").unwrap(), b"bytes", false)
        .unwrap();
    let workspace = store
        .create(
            WorkspaceId::from_u64(2),
            Profile::CANDIDATE,
            tree.root(),
            true,
        )
        .unwrap();
    let edits = workspace.clone();
    let adapter = Arc::new(Adapter::bind(workspace).unwrap());
    let mut wire = Wire::new(adapter.clone());
    let a = wire.lookup(ROOT, b"a");
    let b = wire.lookup(a, b"b");
    // FORGET has no reply: release `a` on the backend, as the kernel would.
    adapter.forget(a, 1);
    let made = edits
        .create(
            ROOT,
            b"d",
            covalence_cas_workspace::Kind::Directory,
            None,
            None,
        )
        .unwrap()
        .ino;
    edits.forget(made, 1);
    let d = wire.lookup(ROOT, b"d");
    let nlink = |wire: &mut Wire, ino: u64| word(&wire.call(3, ino, &[0; 16]).unwrap(), 80);
    assert_eq!(nlink(&mut wire, ROOT), 4, "the root, `a` and `d`");
    wire.call(11, ROOT, b"d\0").expect("RMDIR");
    assert_eq!(nlink(&mut wire, d), 0, "nlink after rmdir");
    assert_eq!(nlink(&mut wire, ROOT), 3);
    edits
        .apply(covalence_cas_workspace::ApplyRequest {
            request_id: [1; 16],
            expected_revision: edits.info().unwrap().revision,
            edits: vec![covalence_cas_workspace::ApplyEdit::Remove {
                path: TreePath::parse("a").unwrap(),
            }],
        })
        .unwrap();
    for request in [2, 3] {
        let outcome = adapter
            .snapshot(Snapshot {
                request_id: [request; 16],
                basis: Basis::Both,
                durability: Durability::Local,
            })
            .unwrap();
        assert!(matches!(outcome, Outcome::Sealed(_)));
        let attr = wire
            .call(3, b, &[0; 16])
            .expect("GETATTR of the held directory");
        assert_eq!(wide(&attr, 16), b);
        assert_eq!(word(&attr, 80), 0, "nlink of an unlinked directory");
        assert_eq!(nlink(&mut wire, d), 0, "nlink of a removed directory");
        assert_eq!(nlink(&mut wire, ROOT), 2);
    }
    wire.finish();
}

#[test]
fn two_handles_interleave_through_edits_without_repeats_or_gaps() {
    let (_temp, _store, adapter, directories) = workspace_fixture(600, 400);
    let mut wire = Wire::new(adapter.clone());
    let ino = directories[0].ino;
    assert_eq!(wire.lookup(ROOT, b"d0"), ino);
    let before: BTreeSet<Vec<u8>> = directories[0].names.clone();
    let handles = [wire.opendir(ino), wire.opendir(ino)];
    let mut seen: [Vec<Vec<u8>>; 2] = Default::default();
    let mut offsets = [0u64; 2];
    let mut done = [false; 2];
    let mut removed = BTreeSet::new();
    let mut added = BTreeSet::new();
    let mut round = 0;
    while done != [true, true] {
        for reader in 0..2 {
            if done[reader] {
                continue;
            }
            let size = if (round + reader) % 3 == 0 { 512 } else { 4096 };
            let page = wire
                .readdir(ino, handles[reader], offsets[reader], size)
                .unwrap();
            match page.last() {
                None => done[reader] = true,
                Some(last) => offsets[reader] = last.1,
            }
            seen[reader].extend(
                page.into_iter()
                    .filter(|(_, c)| *c > 2)
                    .map(|(name, _)| name),
            );
        }
        // Between reads: remove one name already passed by the first reader,
        // one far ahead, and add names on both sides.
        if let Some(name) = seen[0].get(round * 3).cloned()
            && removed.insert(name.clone())
        {
            adapter.unlink(ino, &name, false).unwrap();
        }
        let ahead = format!("{:05}", 599usize.saturating_sub(round)).into_bytes();
        if before.contains(&ahead) && !seen[0].contains(&ahead) && removed.insert(ahead.clone()) {
            adapter.unlink(ino, &ahead, false).unwrap();
        }
        for name in [format!("!{round:04}"), format!("~{round:04}")] {
            let name = name.into_bytes();
            forget_new(
                &*adapter,
                adapter.create(ino, &name, Kind::File(false), None, None),
            );
            added.insert(name);
        }
        round += 1;
    }
    for names in &seen {
        // Strictly increasing: no repeat, and no restart.
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
        let names: BTreeSet<&Vec<u8>> = names.iter().collect();
        // Every name present throughout was returned exactly once.
        for name in before.difference(&removed) {
            assert!(
                names.contains(name),
                "missing {:?}",
                String::from_utf8_lossy(name)
            );
        }
        // Nothing was returned that never existed.
        for name in names {
            assert!(before.contains(name) || added.contains(name));
        }
    }
    wire.finish();
}

/// A full scan of 100,000 journalled names, then random and boundary seeks
/// back, each served by one bounded page. Slow in a debug build.
#[test]
#[ignore = "about a minute in a debug build; run with --ignored"]
fn a_hundred_thousand_workspace_names_resume_from_any_saved_position() {
    const N: usize = 100_000;
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), None).unwrap();
    let mut tree = Tree::empty(store.cas().clone(), Profile::CANDIDATE).unwrap();
    for entry in (0..N).step_by(50) {
        let path = format!("{entry:06}");
        tree = tree
            .write(&TreePath::parse(path.as_bytes()).unwrap(), b"", false)
            .unwrap();
    }
    let workspace = store
        .create(
            WorkspaceId::from_u64(1),
            Profile::CANDIDATE,
            tree.root(),
            true,
        )
        .unwrap();
    let adapter = Arc::new(Adapter::bind(workspace).unwrap());
    for entry in (0..N).filter(|entry| entry % 50 != 0) {
        let name = format!("{entry:06}");
        forget_new(
            &*adapter,
            adapter.create(ROOT, name.as_bytes(), Kind::File(false), None, None),
        );
    }
    let counted = Arc::new(Counted {
        inner: adapter.clone(),
        pages: AtomicUsize::new(0),
        largest: AtomicUsize::new(0),
    });
    let mut wire = Wire::new(counted.clone());
    let fh = wire.opendir(ROOT);
    let all = drain(&mut wire, ROOT, fh, 0);
    assert_eq!(all.len(), N);
    for (index, (name, _)) in all.iter().enumerate() {
        assert_eq!(name, format!("{index:06}").as_bytes());
    }
    let mut random = Random(7);
    for index in [0, 126, 127, 128, 129, 255, 256, N - 129, N - 2, N - 1]
        .into_iter()
        .chain((0..2000).map(|_| random.below(N)))
    {
        let pages = counted.pages.load(Ordering::Relaxed);
        let page = wire.readdir(ROOT, fh, all[index].1, 65536).unwrap();
        assert_eq!(counted.pages.load(Ordering::Relaxed), pages + 1);
        assert_eq!(page.len(), 128.min(N - 1 - index));
        assert_eq!(page[..], all[index + 1..index + 1 + page.len()]);
    }
    assert!(counted.largest.load(Ordering::Relaxed) <= 256);
    // One removal fences every position outside the last 128 emitted.
    adapter.unlink(ROOT, b"050000", false).unwrap();
    let pages = counted.pages.load(Ordering::Relaxed);
    assert_eq!(wire.readdir(ROOT, fh, all[10].1, 4096), Err(libc::ESTALE));
    assert_eq!(counted.pages.load(Ordering::Relaxed), pages + 1);
    wire.finish();
}

/// A control-plane removal can detach a directory that still has names and
/// an open handle. The next snapshot does not fold such a directory; it
/// keeps the directory's journal entries, so the listing and the positions
/// saved in it stay valid.
#[test]
fn a_snapshot_keeps_positions_in_a_removed_directory_it_cannot_fold() {
    use covalence_cas_mount::backend::{Apply, Edit};
    let (_temp, _store, adapter, directories) = workspace_fixture(300, 100);
    let mut wire = Wire::new(adapter.clone());
    let ino = directories[0].ino;
    assert_eq!(wire.lookup(ROOT, b"d0"), ino);
    adapter.unlink(ino, b"00001", false).unwrap();
    let fh = wire.opendir(ino);
    let all = drain(&mut wire, ino, fh, 0);
    assert_eq!(all.len(), 399);
    let saved = all[5].1;
    adapter
        .apply(Apply {
            request_id: [3; 16],
            expected_revision: adapter.info().unwrap().revision,
            edits: &[Edit::Remove(b"d0")],
        })
        .unwrap();
    // Removing the directory's own name does not change what it lists.
    assert_eq!(drain(&mut wire, ino, fh, saved), all[6..]);
    let outcome = adapter
        .snapshot(Snapshot {
            request_id: [9; 16],
            basis: Basis::Both,
            durability: Durability::Local,
        })
        .unwrap();
    assert!(matches!(outcome, Outcome::Sealed(_)));
    let seek = wire.readdir(ino, fh, saved, 65536);
    let names = |entries: &[(Vec<u8>, u64)]| -> Vec<Vec<u8>> {
        entries.iter().map(|(name, _)| name.clone()).collect()
    };
    let listed = names(&drain(&mut wire, ino, fh, 0));
    assert_eq!(listed, names(&all), "the snapshot kept the listing");
    let page = seek.unwrap();
    assert_eq!(names(&page), names(&all[6..6 + page.len()]));
    wire.finish();
}

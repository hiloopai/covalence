#![cfg(all(target_os = "linux", feature = "fuse"))]

use std::fs::File;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering::SeqCst};

use covalence_cas_mount::backend::*;
use covalence_cas_mount::control::*;
use covalence_lib_cid::{Cid32, Format};

fn cid(tag: u8) -> Cid32 {
    Cid32::new(Format::DRISL_SHA256, &[tag; 32]).unwrap()
}

fn hex(text: &str) -> Vec<u8> {
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    assert!(rest.is_empty());
    pairs
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn fields(line: &str) -> Vec<&str> {
    line.split('\t').collect()
}

fn errno(name: &str) -> i32 {
    match name {
        "EOPNOTSUPP" => libc::EOPNOTSUPP,
        "EINVAL" => libc::EINVAL,
        "ENOTTY" => libc::ENOTTY,
        "EACCES" => libc::EACCES,
        "EALREADY" => libc::EALREADY,
        "ETIMEDOUT" => libc::ETIMEDOUT,
        "EROFS" => libc::EROFS,
        "EAGAIN" => libc::EAGAIN,
        "EIO" => libc::EIO,
        "EBUSY" => libc::EBUSY,
        "ESTALE" => libc::ESTALE,
        "ENOSPC" => libc::ENOSPC,
        "EDQUOT" => libc::EDQUOT,
        "ENOLINK" => libc::ENOLINK,
        _ => panic!("unknown errno {name}"),
    }
}

#[test]
fn batch_vectors() {
    for line in include_str!("../fixtures/control/batches.tsv")
        .lines()
        .filter(|line| !line.starts_with('#'))
    {
        let fields = fields(line);
        let bytes = hex(fields[1]);
        let result = decode_batch(&bytes);
        if fields[2] == "OK" {
            assert!(result.is_ok(), "{}: {result:?}", fields[0]);
        } else {
            assert_eq!(result.unwrap_err(), errno(fields[2]), "{}", fields[0]);
        }
    }
    assert_eq!(
        decode_batch(&vec![0; MAX_BATCH_BYTES + 1]),
        Err(libc::E2BIG)
    );
}

struct Fixture {
    allowed: AtomicBool,
    handoff_errno: AtomicI32,
    current_fence: AtomicU64,
    rotate_after_check: AtomicBool,
    writable: AtomicBool,
    caps: AtomicU64,
    revision: AtomicU64,
    forks: AtomicU64,
    cuts: AtomicU64,
    waiting: AtomicBool,
    workspace: AtomicU64,
}

impl Fixture {
    fn new() -> Self {
        Self {
            allowed: true.into(),
            handoff_errno: 0.into(),
            current_fence: 1.into(),
            rotate_after_check: false.into(),
            writable: true.into(),
            caps: 7.into(),
            revision: 8.into(),
            forks: 0.into(),
            cuts: 0.into(),
            waiting: true.into(),
            workspace: 1000.into(),
        }
    }
}

macro_rules! unused_file_ops {
    ($(fn $name:ident($($arg:ty),*) -> $out:ty);*;) => {
        $(fn $name(&self, $(_: $arg),*) -> $out { unreachable!("control never calls filesystem methods") })*
    };
}

impl Backend for Fixture {
    fn authorize_handoff(&self) -> io::Result<()> {
        match self.handoff_errno.load(SeqCst) {
            0 => Ok(()),
            code => Err(io::Error::from_raw_os_error(code)),
        }
    }

    fn info(&self) -> io::Result<Info> {
        if !self.allowed.load(SeqCst) {
            return Err(io::Error::from_raw_os_error(libc::EACCES));
        }
        if self.current_fence.load(SeqCst) != 1 {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        if self.rotate_after_check.swap(false, SeqCst) {
            self.current_fence.fetch_add(1, SeqCst);
        }
        Ok(Info {
            workspace_id: self.workspace.load(SeqCst).into(),
            profile: SOURCE_PROFILE,
            origin: cid(1),
            writable: self.writable.load(SeqCst),
            revision: self.revision.load(SeqCst),
        })
    }
    fn control_caps(&self) -> u64 {
        self.caps.load(SeqCst)
    }
    fn fork(&self, _: RequestId, root: ForkAt) -> Result<u64, ControlError> {
        self.forks.fetch_add(1, SeqCst);
        match root {
            ForkAt::Tree(root) if root == cid(1) => Ok(43),
            ForkAt::Receipt(id) if id == [8; 16] => Ok(47),
            _ => Err(ControlError::Io(io::Error::from_raw_os_error(libc::EACCES))),
        }
    }
    fn apply(&self, request: Apply<'_>) -> Result<u64, ControlError> {
        assert_eq!(request.edits, &[Edit::Remove(b"f")]);
        let revision = request.expected_revision;
        self.revision
            .compare_exchange(revision, revision + 1, SeqCst, SeqCst)
            .map(|prior| prior + 1)
            .map_err(|actual| ControlError::Conflict {
                expected: revision,
                actual,
            })
    }
    fn snapshot(&self, request: Snapshot) -> Result<Outcome, ControlError> {
        if self.current_fence.load(SeqCst) != 1 {
            return Err(ControlError::Fenced);
        }
        self.cuts.fetch_add(1, SeqCst);
        match request.request_id[0] {
            40 if self.waiting.swap(false, SeqCst) => {
                return Ok(Outcome::Pending {
                    cut: 9,
                    retry_before: 4_102_444_800,
                });
            }
            41 => return Err(ControlError::Busy { pending: [40; 16] }),
            42 => return Err(ControlError::Fenced),
            43 => return Err(ControlError::Budget),
            44 => return Err(ControlError::NoSpace),
            45 => return Err(ControlError::InvalidLink(cid(2))),
            46 => return Err(ControlError::RequestMismatch),
            47 => return Err(ControlError::Expired),
            _ => (),
        }
        if request.durability == Durability::Hosted {
            return Err(ControlError::Unsupported);
        }
        if request.request_id[0] == 34 {
            return Ok(Outcome::Pending {
                cut: 9,
                retry_before: 1,
            });
        }
        Ok(Outcome::Sealed(Box::new(Receipt {
            request_id: request.request_id,
            profile: SOURCE_PROFILE,
            previous_version: 5,
            version: 6,
            durability: Durability::Synthetic,
            retention: if request.basis == Basis::Previous {
                Retention::Lease(4_102_444_800)
            } else {
                Retention::Pin([0xaa; 16])
            },
            cut: 9,
            tree: cid(2),
            origin: (request.basis != Basis::Previous && request.request_id[0] != 35).then(|| {
                Overlay {
                    basis: cid(1),
                    delta: cid(3),
                }
            }),
            previous: (request.basis != Basis::Origin).then(|| Overlay {
                basis: cid(4),
                delta: cid(5),
            }),
        })))
    }
    unused_file_ops! {
        fn lookup(Inode,&[u8])->io::Result<Node>;
        fn getattr(Inode)->io::Result<Node>;
        fn readdir(Inode,Option<&[u8]>,usize)->io::Result<Vec<(Vec<u8>,Node)>>;
        fn forget(Inode,u64)->();
        fn open(Inode,bool)->io::Result<()>;
        fn close(Inode)->();
        fn read(Inode,u64,u32)->io::Result<Vec<u8>>;
        fn readlink(Inode)->io::Result<Vec<u8>>;
        fn create(Inode,&[u8],Kind,Option<&[u8]>,Option<bool>)->io::Result<Node>;
        fn write(Inode,u64,&[u8])->io::Result<u32>;
        fn setattr(Inode,Option<u64>,Option<bool>)->io::Result<Node>;
        fn rename(Inode,&[u8],Inode,&[u8],bool)->io::Result<()>;
        fn unlink(Inode,&[u8],bool)->io::Result<()>;
        fn fsync(Inode,bool)->io::Result<()>;
    }
}

fn word(frame: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(frame[offset..offset + 8].try_into().unwrap())
}

// Both CLI processes really send SCM_RIGHTS to the shipped socket server. This
// fixture supplies the synthetic state the published vectors ask for, without FUSE.
#[test]
fn external_socket_vectors() {
    use covalence_cas_mount::socket::Server;
    use nix::poll::{PollFd, PollFlags, poll};
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::process::{Command, Stdio};

    let Some(bin_dir) = std::env::var_os("CASFS_TEST_CLIENTS") else {
        // `clients/independent/check.sh` builds the executables and enables this test.
        return;
    };
    let bin_dir = std::path::PathBuf::from(bin_dir);
    for client in ["independent", "casctl"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control");
        let other = dir.path().join("foreign");
        std::fs::create_dir(&other).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let fixture = Arc::new(Fixture::new());
        let engine = Engine::new(uid, 23, fixture.clone());
        let server = Server::bind(&path, File::open(dir.path()).unwrap(), &engine).unwrap();
        let run = |op: &str, cmd: u32, body: &[u8], n: usize, open: &std::path::Path| {
            let mut proc = Command::new(bin_dir.join(client));
            proc.arg("socket").arg(&path);
            if client == "casctl" {
                proc.arg(op);
            } else if op == "REGISTER_BATCH" {
                proc.arg("register");
            } else {
                proc.args(["raw", &cmd.to_string()]).arg(open);
            }
            let mut child = proc
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(body).unwrap();
            for _ in 0..n {
                assert_eq!(
                    poll(
                        &mut [PollFd::new(server.as_fd(), PollFlags::POLLIN)],
                        5000u16
                    )
                    .unwrap(),
                    1,
                    "{client}: no packet for {op}"
                );
                server.serve_one().unwrap();
            }
            child.wait_with_output().unwrap()
        };
        let directory = engine
            .register_destination(uid, 23, File::open(dir.path()).unwrap().into())
            .unwrap();
        let batch = hex("01000100020001000000000066");
        let first = engine.register_batch(uid, 23, batch.clone()).unwrap();
        let second = engine.register_batch(uid, 23, batch).unwrap();
        let mut ticket = None;
        let mut count = 0;
        for line in include_str!("../fixtures/control/v1.tsv")
            .lines()
            .filter(|l| !l.starts_with('#'))
        {
            let fields = fields(line);
            let [name, op, body, expected] = fields[..] else {
                unreachable!()
            };
            // Distinct real UIDs need a privileged mounted harness. casctl also
            // cannot override the socket's acquired root with a foreign FD.
            if name == "wrong-uid" || (name == "wrong-mount" && client == "casctl") {
                continue;
            }
            let cmd = match op {
                "GET_INFO" => GET_INFO,
                "FORK" => FORK,
                "APPLY" => APPLY,
                "SNAPSHOT" => SNAPSHOT,
                "UNKNOWN" => (GET_INFO & !0xff) | 0xff,
                _ => unreachable!(),
            };
            let mut body = hex(body);
            if cmd == FORK && word(&body, 32) == 42 {
                put_word(&mut body, 32, directory);
            }
            if cmd == APPLY {
                match word(&body, 40) {
                    45 => put_word(&mut body, 40, first),
                    46 => put_word(&mut body, 40, second),
                    _ => (),
                }
            }
            fixture.allowed.store(name != "revoked-replay", SeqCst);
            fixture.writable.store(name != "immutable", SeqCst);
            fixture
                .caps
                .store(if name == "no-cap" { 0 } else { 7 }, SeqCst);
            let n = if client == "casctl" && name != "revoked-replay" {
                2
            } else {
                1
            };
            let root = if name == "wrong-mount" {
                &other
            } else {
                dir.path()
            };
            let result = run(op, cmd, &body, n, root);
            if expected.starts_with('E') {
                assert_eq!(
                    result.status.code(),
                    Some(1),
                    "{client}: {name}: {result:?}"
                );
                assert!(result.stdout.is_empty(), "{client}: {name}");
                assert_eq!(
                    result.stderr,
                    format!("errno={}\n", errno(expected)).as_bytes(),
                    "{client}: {name}"
                );
            } else {
                assert!(result.status.success(), "{client}: {name}: {result:?}");
                let mut expected = hex(expected);
                if cmd == FORK {
                    let ticket = *ticket.get_or_insert_with(|| word(&result.stdout, 40));
                    put_word(&mut expected, 40, ticket);
                    if name == "fork" {
                        assert_eq!(engine.take_fork(uid, 23, ticket).unwrap().0, 43);
                    }
                }
                assert_eq!(result.stdout, expected, "{client}: {name}");
            }
            count += 1;
        }
        for line in include_str!("../fixtures/control/batches.tsv")
            .lines()
            .filter(|l| !l.starts_with('#'))
        {
            let fields = fields(line);
            let [name, body, expected] = fields[..] else {
                unreachable!()
            };
            let result = run("REGISTER_BATCH", 1, &hex(body), 2, dir.path());
            if expected == "OK" {
                assert!(result.status.success(), "{client}: {name}: {result:?}");
                assert_eq!(result.stdout.len(), 8, "{client}: {name}");
            } else {
                assert_eq!(
                    result.status.code(),
                    Some(1),
                    "{client}: {name}: {result:?}"
                );
                assert!(result.stdout.is_empty(), "{client}: {name}");
                assert_eq!(
                    result.stderr,
                    format!("errno={}\n", errno(expected)).as_bytes(),
                    "{client}: {name}"
                );
            }
            count += 1;
        }
        println!("{client}: {count} published vectors matched");
    }
}
fn put_word(frame: &mut [u8], offset: usize, number: u64) {
    frame[offset..offset + 8].copy_from_slice(&number.to_le_bytes());
}

#[test]
fn unsupported_snapshot_durability_does_not_capture_a_cut() {
    let backend = Arc::new(Fixture::new());
    let engine = Engine::new(12, 23, backend.clone());
    let mut request = [0; FRAME_SIZE];
    request[..4].copy_from_slice(&[1, 0, 0, 2]);
    request[8] = 1;
    request[32] = 3;
    for unsupported in [3u32, u32::MAX] {
        request[36..40].copy_from_slice(&unsupported.to_le_bytes());
        assert_eq!(
            engine.dispatch(12, 23, SNAPSHOT, &request),
            Err(libc::EOPNOTSUPP)
        );
    }
    assert_eq!(backend.cuts.load(SeqCst), 0);
}

#[test]
fn fence_changes_between_access_and_snapshot_commit() {
    let backend = Arc::new(Fixture::new());
    let engine = Engine::new(12, 23, backend.clone());
    let mut request = [0; FRAME_SIZE];
    request[..4].copy_from_slice(&[1, 0, 0, 2]);
    request[8] = 1;
    request[32] = 3;
    backend.rotate_after_check.store(true, SeqCst);
    assert_eq!(
        engine.dispatch(12, 23, SNAPSHOT, &request),
        Err(libc::ESTALE)
    );
    assert_eq!(backend.current_fence.load(SeqCst), 2);
    assert_eq!(backend.cuts.load(SeqCst), 0);
}

#[test]
fn socket_and_redeemer_share_live_session_authority() {
    use covalence_cas_mount::socket::Server;
    use rustix::net::{
        self, AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags,
        SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketAddrUnix, SocketFlags,
        SocketType,
    };
    use std::io::{IoSlice, IoSliceMut};
    use std::mem::MaybeUninit;
    use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("control");
    let backend = Arc::new(Fixture::new());
    let uid = rustix::process::geteuid().as_raw();
    let engine = Engine::new(uid, 23, backend.clone());
    let server = Server::bind(&path, File::open(dir.path()).unwrap(), &engine).unwrap();
    let exchange = |cmd: u32, body: &[u8], fds: &[BorrowedFd<'_>]| {
        let peer = net::socket_with(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        net::connect(&peer, &SocketAddrUnix::new(&path).unwrap()).unwrap();
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
        let mut send = SendAncillaryBuffer::new(&mut space);
        if !fds.is_empty() {
            assert!(send.push(SendAncillaryMessage::ScmRights(fds)));
        }
        let bytes = net::sendmsg(
            &peer,
            &[IoSlice::new(&cmd.to_le_bytes()), IoSlice::new(body)],
            &mut send,
            SendFlags::NOSIGNAL,
        )
        .unwrap();
        assert_eq!(bytes, 4 + body.len());
        server.serve_one().unwrap();
        let mut packet = [0; 4 + FRAME_SIZE];
        let mut recv = RecvAncillaryBuffer::new(&mut space);
        let msg = net::recvmsg(
            &peer,
            &mut [IoSliceMut::new(&mut packet)],
            &mut recv,
            RecvFlags::CMSG_CLOEXEC,
        )
        .unwrap();
        assert!(
            !msg.flags
                .intersects(net::ReturnFlags::TRUNC | net::ReturnFlags::CTRUNC)
        );
        let mut rights: Vec<OwnedFd> = Vec::new();
        for item in recv.drain() {
            let RecvAncillaryMessage::ScmRights(fds) = item else {
                panic!("unexpected ancillary reply")
            };
            rights.extend(fds);
        }
        (packet[..msg.bytes].to_vec(), rights)
    };
    let (packet, mut rights) = exchange(0, &[], &[]);
    assert_eq!(packet, 0i32.to_le_bytes());
    assert_eq!(rights.len(), 1);
    let root = rights.pop().unwrap();
    let oversized = vec![0; MAX_BATCH_BYTES + 1];
    let (packet, rights) = exchange(REGISTER_BATCH, &oversized, &[root.as_fd()]);
    assert_eq!(packet, libc::EMSGSIZE.to_le_bytes());
    assert!(rights.is_empty());
    assert_eq!(engine.register_batch(uid, 23, oversized), Err(libc::E2BIG));

    let dest = engine
        .register_destination(uid, 23, File::open(dir.path()).unwrap().into())
        .unwrap();
    let mut frame = [0; FRAME_SIZE];
    frame[..4].copy_from_slice(&[1, 0, 0, 2]);
    frame[8] = 88;
    put_word(&mut frame, 32, dest);
    frame[104] = 1;
    frame[112..128].fill(8);
    let result = engine.dispatch(uid, 23, FORK, &frame).unwrap();
    let (replay, rights) = exchange(FORK, &frame, &[root.as_fd()]);
    assert_eq!(replay, [&0i32.to_le_bytes()[..], &result].concat());
    assert!(rights.is_empty());
    let ticket = word(&result, 40);
    for expected in [libc::EACCES, libc::EIO] {
        backend.handoff_errno.store(expected, SeqCst);
        assert!(backend.info().is_ok());
        let (packet, rights) = exchange(0, &[], &[]);
        assert_eq!(packet, expected.to_le_bytes());
        assert!(rights.is_empty());
        assert_eq!(engine.take_fork(uid, 23, ticket).unwrap_err(), expected);
    }
    backend.handoff_errno.store(0, SeqCst);
    for expected in [libc::EACCES, libc::ESTALE] {
        backend
            .current_fence
            .store(if expected == libc::ESTALE { 2 } else { 1 }, SeqCst);
        backend.allowed.store(expected != libc::EACCES, SeqCst);
        for (packet, rights) in [
            exchange(0, &[], &[]),
            exchange(FORK, &frame, &[root.as_fd()]),
        ] {
            assert_eq!(packet, expected.to_le_bytes());
            assert!(rights.is_empty());
        }
        assert_eq!(engine.take_fork(uid, 23, ticket).unwrap_err(), expected);
    }
    assert_eq!(backend.forks.load(SeqCst), 1);
    backend.allowed.store(true, SeqCst);
    backend.current_fence.store(1, SeqCst);
    assert_eq!(engine.take_fork(uid, 23, ticket).unwrap().0, 47);
}

#[test]
fn complete_wire_vectors_and_scoped_replay() {
    let fixture = Arc::new(Fixture::new());
    let engine = Engine::new(12, 23, fixture.clone());
    let directory = engine
        .register_destination(12, 23, File::open(".").unwrap().into())
        .unwrap();
    let batch = hex("01000100020001000000000066");
    let first = engine.register_batch(12, 23, batch.clone()).unwrap();
    let second = engine.register_batch(12, 23, batch).unwrap();
    let foreign = Engine::new(12, 24, fixture.clone());
    let mut fork = None;
    for line in include_str!("../fixtures/control/v1.tsv")
        .lines()
        .filter(|line| !line.starts_with('#'))
    {
        let fields = fields(line);
        let name = fields[0];
        let mut input = hex(fields[2]);
        let cmd = match fields[1] {
            "GET_INFO" => GET_INFO,
            "APPLY" => APPLY,
            "FORK" => FORK,
            "SNAPSHOT" => SNAPSHOT,
            "UNKNOWN" => 0,
            _ => unreachable!(),
        };
        if cmd == FORK && word(&input, 32) == 42 {
            put_word(&mut input, 32, directory);
        }
        if cmd == APPLY {
            match word(&input, 40) {
                45 => put_word(&mut input, 40, first),
                46 => put_word(&mut input, 40, second),
                _ => (),
            }
        }
        fixture.allowed.store(name != "revoked-replay", SeqCst);
        fixture.writable.store(name != "immutable", SeqCst);
        fixture
            .caps
            .store(if name == "no-cap" { 0 } else { 7 }, SeqCst);
        let uid = if name == "wrong-uid" { 13 } else { 12 };
        let mount = if name == "wrong-mount" { 24 } else { 23 };
        if name == "apply" {
            assert_eq!(foreign.dispatch(uid, 24, cmd, &input), Err(libc::ETIMEDOUT));
        }
        let result = engine.dispatch(uid, mount, cmd, &input);
        if fields[3].starts_with('E') {
            assert_eq!(result.unwrap_err(), errno(fields[3]), "{name}");
            continue;
        }
        let result = result.unwrap_or_else(|code| panic!("{name}: {code}"));
        let mut expected = hex(fields[3]);
        if cmd == FORK {
            let (workspace, ticket) =
                *fork.get_or_insert_with(|| (word(&result, 32), word(&result, 40)));
            put_word(&mut expected, 32, workspace);
            put_word(&mut expected, 40, ticket);
            if name == "fork" {
                assert!(matches!(
                    engine.take_fork(13, 23, ticket),
                    Err(libc::EACCES)
                ));
                assert_eq!(engine.take_fork(12, 23, ticket).unwrap().0, workspace);
                assert!(matches!(
                    engine.take_fork(12, 23, ticket),
                    Err(libc::ETIMEDOUT)
                ));
            }
        }
        assert_eq!(result.as_slice(), expected, "{name}");
    }
    assert_eq!(fixture.revision.load(SeqCst), 9);
    assert_eq!(fixture.forks.load(SeqCst), 1);
    assert_eq!(fixture.cuts.load(SeqCst), 16);
}

#[test]
fn fork_from_receipt_and_rebound_workspace() {
    let fixture = Arc::new(Fixture::new());
    let engine = Engine::new(12, 23, fixture.clone());
    let dest = engine
        .register_destination(12, 23, File::open(".").unwrap().into())
        .unwrap();
    let mut frame = [0; FRAME_SIZE];
    frame[..4].copy_from_slice(&[1, 0, 0, 2]);
    frame[8] = 88;
    put_word(&mut frame, 32, dest);
    frame[104] = 1;
    frame[112..128].fill(8);
    let result = engine.dispatch(12, 23, FORK, &frame).unwrap();
    assert_eq!(word(&result, 32), 47);
    fixture.workspace.store(1001, SeqCst);
    assert_eq!(engine.dispatch(12, 23, FORK, &frame), Err(libc::ESTALE));
    assert!(matches!(
        engine.take_fork(12, 23, word(&result, 40)),
        Err(libc::ESTALE)
    ));
}

#[test]
fn destination_registration_rechecks_the_writer_fence() {
    let backend = Arc::new(Fixture::new());
    let engine = Engine::new(12, 23, backend.clone());
    backend.rotate_after_check.store(true, SeqCst);
    assert_eq!(
        engine.register_destination(12, 23, File::open(".").unwrap().into()),
        Err(libc::ESTALE)
    );
}

#[test]
fn registration_limits_and_concurrent_retry() {
    let backend = Arc::new(Fixture::new());
    let engine = Arc::new(Engine::new(12, 23, backend.clone()));
    let batch = hex("01000100020001000000000066");
    assert_eq!(
        engine.register_batch(99, 23, batch.clone()),
        Err(libc::EACCES)
    );
    assert_eq!(
        engine.register_destination(12, 23, File::open("/dev/null").unwrap().into()),
        Err(libc::ENOTDIR)
    );
    for _ in 0..64 {
        engine.register_batch(12, 23, batch.clone()).unwrap();
    }
    assert_eq!(engine.register_batch(12, 23, batch), Err(libc::EDQUOT));
    let mut request = [0; FRAME_SIZE];
    request[..4].copy_from_slice(&[1, 0, 0, 2]);
    request[8] = 1;
    request[32] = 3;
    std::thread::scope(|scope| {
        let callers: Vec<_> = (0..8)
            .map(|_| scope.spawn(|| engine.dispatch(12, 23, SNAPSHOT, &request).unwrap()))
            .collect();
        let replies: Vec<_> = callers
            .into_iter()
            .map(|caller| caller.join().unwrap())
            .collect();
        assert!(replies.windows(2).all(|pair| pair[0] == pair[1]));
    });
    assert_eq!(backend.cuts.load(SeqCst), 1);
}

#![cfg(all(target_os = "linux", fuser_mount_impl = "pure-rust"))]

use std::sync::Mutex;
use std::time::{Duration, Instant};

use fuser::{Config, EagerSession, Filesystem, Session};
use std::fs::OpenOptions;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::mpsc;

struct Lifecycle {
    gate: Mutex<mpsc::Receiver<()>>,
    destroyed: mpsc::Sender<()>,
}

impl Filesystem for Lifecycle {
    fn destroy(&mut self) {
        let _ = self.gate.get_mut().unwrap().recv();
        self.destroyed.send(()).unwrap();
    }
}

fn mounted(path: &Path) -> (EagerSession, mpsc::Sender<()>, mpsc::Receiver<()>) {
    let (release, gate) = mpsc::channel();
    let (destroyed, finished) = mpsc::channel();
    let fs = Lifecycle {
        gate: Mutex::new(gate),
        destroyed,
    };
    let session = Session::new(fs, path, &Config::default())
        .unwrap()
        .spawn_eager()
        .unwrap();
    (session, release, finished)
}

#[test]
fn eager_shutdown_joins_destroy_and_preserves_busy() {
    if !nix::unistd::geteuid().is_root() {
        return;
    }
    for busy in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        let before = path.metadata().unwrap().dev();
        let (session, release, destroyed) = mounted(path);
        let held = busy.then(|| {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH)
                .open(path)
                .unwrap()
        });
        drop(release);
        let result = session.umount_and_join();
        if busy {
            assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EBUSY));
        } else {
            result.unwrap();
        }
        destroyed
            .try_recv()
            .expect("destroy must finish before the shutdown reply");
        assert_eq!(path.metadata().unwrap().dev(), before);
        drop(held);
    }
}

#[test]
fn eager_shutdown_reports_reader_failure_after_detach() {
    if !nix::unistd::geteuid().is_root() {
        return;
    }
    struct FailingDestroy;
    impl Filesystem for FailingDestroy {
        fn destroy(&mut self) {
            panic!("injected destroy failure");
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let before = tmp.path().metadata().unwrap().dev();
    let session = Session::new(FailingDestroy, tmp.path(), &Config::default())
        .unwrap()
        .spawn_eager()
        .unwrap();
    let err = session.umount_and_join().unwrap_err();
    assert_eq!(err.to_string(), "filesystem reader panicked");
    assert_eq!(tmp.path().metadata().unwrap().dev(), before);
}

#[test]
fn eager_shutdown_cannot_claim_success_while_destroy_is_blocked() {
    if !nix::unistd::geteuid().is_root() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let before = tmp.path().metadata().unwrap().dev();
    let (session, release, destroyed) = mounted(tmp.path());
    let start = Instant::now();
    assert_eq!(
        session.umount_and_join().unwrap_err().raw_os_error(),
        Some(libc::ETIMEDOUT)
    );
    assert!(start.elapsed() < Duration::from_secs(8));
    assert_eq!(tmp.path().metadata().unwrap().dev(), before);
    assert!(matches!(
        destroyed.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    drop(release);
    destroyed.recv_timeout(Duration::from_secs(2)).unwrap();
}

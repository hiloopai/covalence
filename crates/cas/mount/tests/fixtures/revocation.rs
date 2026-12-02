//! Native FUSE fixtures for revocation during data preparation and after warm reads.

#[cfg(target_os = "linux")]
#[path = "revocation/dispatch.rs"]
mod dispatch;

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::{fs, os::fd::AsFd as _, path::Path, sync::Arc, thread};

    use covalence_cas_mount::{
        backend::{Backend, Kind},
        memory::Memory,
        service::{serve, stop_fd},
    };

    let stop = stop_fd()?;
    let mut args = std::env::args().skip(1);
    let [Some(base), Some(uid), Some(mode)] = [args.next(), args.next(), args.next()] else {
        return Err("usage: casfs-fixture-revocation DIR UID MODE [THREADS LOSS]".into());
    };
    let base = Path::new(&base);
    let uid = uid.parse()?;
    const MIB: usize = 1 << 20;
    let backend: Arc<dyn Backend> = match mode.as_str() {
        "readonly" => Arc::new(checked(base)?),
        "dispatch" | "dispatch-env" => {
            let threads = args.next().ok_or("missing dispatcher count")?.parse()?;
            let fence_loss = match args.next().as_deref() {
                Some("grant") => false,
                Some("fence") => true,
                _ => return Err("expected grant or fence loss".into()),
            };
            dispatch::fixture(base, threads, fence_loss, mode == "dispatch")?
        }
        "writable" | "slow" | "parallel" => {
            let backend = Arc::new(Memory::new(true));
            if mode == "parallel" {
                let signals = base.join("signals");
                backend.set_read_delay(move |_, offset| {
                    fs::write(signals.join(format!("reading-{offset}")), b"")
                        .expect("signal entry into the backend read");
                    assert!(wait_for(&signals.join(format!("release-{offset}"))));
                    std::time::Duration::ZERO
                });
            }
            if mode == "slow" {
                // Like a remote backend: one read in ten takes 50 to 500 ms, the rest 5 ms.
                let reads = std::sync::atomic::AtomicU64::new(0);
                backend.set_read_delay(move |ino, offset| {
                    let n = reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let mut x =
                        (n ^ ino.rotate_left(32) ^ offset).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    x ^= x >> 29;
                    let ms = if x.is_multiple_of(10) {
                        50 + (x >> 8) % 451
                    } else {
                        5
                    };
                    std::time::Duration::from_millis(ms)
                });
            }
            let ino = backend
                .create(1, b"data", Kind::File(false), None, None)?
                .ino;
            backend.write(ino, 0, &vec![1; MIB])?;
            backend.forget(ino, 1);
            assert_eq!(backend.durable_controls().0, 0);
            let data = backend.clone();
            let revoked = base.join("signals/revoke");
            let applied = base.join("applied");
            thread::spawn(move || {
                if wait_for(&revoked) {
                    data.set_authorized(false);
                    fs::write(applied, b"denied\n").expect("acknowledge fixture revocation");
                }
            });
            backend
        }
        _ => return Err("unknown fixture mode".into()),
    };
    if args.next().is_some() {
        return Err("unexpected fixture argument".into());
    }
    serve(
        backend,
        &base.join("mount"),
        &base.join("socket"),
        uid,
        uid,
        1,
        stop.as_fd(),
    )?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn checked(
    base: &std::path::Path,
) -> Result<covalence_cas_mount::readonly::ReadOnly, Box<dyn std::error::Error>> {
    use std::{
        fs,
        sync::Arc,
        time::{Duration, Instant},
    };

    use covalence_cas_checked::{Error, Legacy, Operation, Scope, View};
    use covalence_cas_memory::MemoryCas;
    use covalence_cas_mount::readonly::ReadOnly;
    use covalence_cas_trait::Cas as _;
    use covalence_cas_vfs::{Path as CasPath, Profile, Tree};
    use covalence_lib_cid::{Blake3, Cid32};

    let cas = MemoryCas::default().into_dyn();
    const MIB: usize = 1 << 20;
    let chunks: Vec<_> = (1..=8).map(|byte| vec![byte; MIB]).collect();
    let data: Vec<Cid32> = chunks
        .iter()
        .map(|chunk| Blake3::of(chunk).into())
        .collect();
    let tree = Tree::empty(cas.clone(), Profile::CANDIDATE)?.write(
        &CasPath::parse("data")?,
        &chunks.concat(),
        false,
    )?;
    let root = Cid32::from(tree.root());
    let reached = base.join("reached");
    let revoked = base.join("revoked");
    let scope = Scope::new(
        "fixture".into(),
        "generated".into(),
        tree.root().to_string(),
        1,
        Instant::now() + Duration::from_secs(3600),
    );
    let view = View::new(
        scope,
        Arc::new(move |_: &Scope, op, key: &Cid32| {
            if op != Operation::Read {
                return Err(Error::Denied);
            }
            // The fifth chunk is admitted while the grant is live. Let its
            // verified bytes reach the mount, even after the controller removes
            // the grant, so only the final live root check discards the reply.
            if *key == data[4] && !revoked.exists() {
                fs::write(&reached, b"fifth chunk\n").map_err(|_| Error::Denied)?;
                if !wait_for(&revoked) {
                    return Err(Error::Denied);
                }
            }
            if *key == root && revoked.exists() {
                return Err(Error::Denied);
            }
            Ok(())
        }),
        Arc::new(Legacy::local(cas)),
    );
    Ok(ReadOnly::new(root, view, 2 << 20)?)
}

#[cfg(target_os = "linux")]
fn wait_for(path: &std::path::Path) -> bool {
    use std::{
        thread,
        time::{Duration, Instant},
    };
    let end = Instant::now() + Duration::from_secs(15);
    while !path.exists() && Instant::now() < end {
        thread::sleep(Duration::from_millis(2));
    }
    path.exists()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::FAILURE
}

//! Serve only generated V2 fixture data through the real immutable mount backend.

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::fd::AsFd as _;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use covalence_cas_checked::{Error, Legacy, Operation, Scope, View};
    use covalence_cas_memory::MemoryCas;
    use covalence_cas_mount::backend::Backend;
    use covalence_cas_mount::readonly::ReadOnly;
    use covalence_cas_mount::service::{serve, stop_fd};
    use covalence_cas_trait::Cas as _;
    use covalence_cas_vfs::{Entry, Path, Profile, Tree};
    use covalence_lib_cid::Cid32;

    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let (count, mount_args) =
        match args.as_slice() {
            [flag, count] if flag == "--bench" => (count, None),
            [mount, socket, uid, count] => (count, Some((mount, socket, uid))),
            _ => return Err(
                "usage: casfs-fixture-source MOUNT SOCKET UID LOOKUP_COUNT | --bench LOOKUP_COUNT"
                    .into(),
            ),
        };
    let count: usize = count.parse()?;
    if count > 2_000_000 {
        return Err("lookup fixture count exceeds 2,000,000".into());
    }
    let cas = MemoryCas::default().into_dyn();
    let profile = Profile::CANDIDATE;
    let hello = Path::parse("hello")?;
    let empty = Path::parse("empty-template")?;
    let template = Tree::empty(cas.clone(), profile)?
        .write(&hello, b"source fixture\n", true)?
        .write(&empty, b"", false)?;
    let blank = template.lookup(&empty)?.ok_or("missing empty template")?;
    // Reuse a subtree to vary path identities without two million payloads.
    let entries = (0..count.min(1000))
        .map(|i| Ok((Path::parse(format!("n{i:04}"))?, blank.clone())))
        .collect::<Result<Vec<_>, covalence_cas_vfs::Error>>()?;
    let group = Tree::build(cas.clone(), profile, entries)?.root();
    let mut entries = Vec::new();
    if count > 1000 && !count.is_multiple_of(1000) {
        return Err("use whole groups of 1000 for multi-group runs".into());
    }
    for i in 0..count.div_ceil(1000) {
        entries.push((
            Path::parse(format!("g{i:04}"))?,
            Entry::Directory { root: group },
        ));
    }
    if count >= 100_000 {
        let wide = (0..100_000)
            .map(|i| Ok((Path::parse(format!("n{i:05}"))?, blank.clone())))
            .collect::<Result<Vec<_>, covalence_cas_vfs::Error>>()?;
        entries.push((
            Path::parse("wide")?,
            Entry::directory(Tree::build(cas.clone(), profile, wide)?.root()),
        ));
    }
    entries.push((
        hello.clone(),
        template.lookup(&hello)?.ok_or("missing source file")?,
    ));
    entries.push((Path::parse("alias")?, Entry::symlink(&b"hello"[..])));
    let tree = Tree::build(cas.clone(), profile, entries)?;
    let scope = Scope::new(
        "fixture".into(),
        "generated".into(),
        tree.root().to_string(),
        1,
        Instant::now() + Duration::from_secs(3600),
    );
    let view = View::new(
        scope,
        Arc::new(|_: &Scope, op, _: &Cid32| match op {
            Operation::Read => Ok(()),
            _ => Err(Error::Denied),
        }),
        Arc::new(Legacy::local(cas)),
    );
    let backend = ReadOnly::new(tree.root().into(), view, 2 << 20)?;
    let Some((mount, socket, uid)) = mount_args else {
        if count == 0 {
            return Err("the lookup benchmark requires at least one name".into());
        }
        let first_dir = backend.lookup(1, b"g0000")?;
        let first = backend.lookup(first_dir.ino, b"n0000")?;
        backend.open(first.ino, false)?;
        backend.forget(first.ino, 1);
        backend.forget(first_dir.ino, 1);

        let names = (0..1000).map(|i| format!("n{i:04}")).collect::<Vec<_>>();
        let mut peak_ino = first.ino;
        let mut held = Vec::with_capacity(1000);
        let start = Instant::now();
        for group in 0..count.div_ceil(1000) {
            let dirname = format!("g{group:04}");
            for name in names.iter().take((count - group * 1000).min(1000)) {
                let dir = backend.lookup(1, dirname.as_bytes())?;
                let file = backend.lookup(dir.ino, name.as_bytes())?;
                assert_eq!(file.size, 0);
                peak_ino = peak_ino.max(file.ino).max(dir.ino);
                held.push((dir.ino, file.ino));
            }
            for (dir, file) in held.drain(..) {
                backend.forget(file, 1);
                backend.forget(dir, 1);
            }
        }
        assert_eq!(backend.getattr(first.ino)?.size, 0);
        backend.close(first.ino);
        assert!(peak_ino <= 1003, "lookup slots did not recycle: {peak_ino}");
        let elapsed = start.elapsed();
        let status = std::fs::read_to_string("/proc/self/status")?;
        let rss = status
            .lines()
            .find(|line| line.starts_with("VmHWM:"))
            .or_else(|| status.lines().find(|line| line.starts_with("VmRSS:")))
            .unwrap();
        println!(
            "{count} distinct lookups with FORGET, {elapsed:.3?}, peak slot {peak_ino}, {rss}"
        );
        return Ok(());
    };
    let uid = uid.parse()?;
    let stop = stop_fd()?;
    serve(
        Arc::new(backend),
        std::path::Path::new(mount),
        std::path::Path::new(socket),
        uid,
        uid,
        1,
        stop.as_fd(),
    )?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("casfs-fixture-source requires Linux");
    std::process::ExitCode::FAILURE
}

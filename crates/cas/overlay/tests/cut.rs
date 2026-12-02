#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path as HostPath;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use covalence_cas_checked::{Legacy, Operation, Scope, View};
use covalence_cas_memory::MemoryCas;
use covalence_cas_overlay::{Base, Error, FsDeltaV1, SpecialFiles, Workspace, harvest};
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{
    Delta, Entry, InodeMetadata, InodeTimes, Path, Profile, Timestamp, Tree, apply,
};
use covalence_lib_cid::Cid32;
use rustix::fs::{CWD, Mode, XattrFlags, mkfifoat, setxattr};
use tempfile::tempdir;

fn path(name: &str) -> Path {
    Path::parse(name).unwrap()
}

fn fixture(profile: Profile) -> Tree {
    Tree::empty(MemoryCas::default().into_dyn(), profile)
        .unwrap()
        .write(&path("gone"), b"removed", false)
        .unwrap()
        .write(&path("old/kept"), b"kept", false)
        .unwrap()
        .write(&path("old/meta"), b"metadata", false)
        .unwrap()
        .write(&path("opaque/hidden"), b"hidden", false)
        .unwrap()
        .write(&path("unchanged"), b"same", false)
        .unwrap()
        .write(&path("replace"), b"file", false)
        .unwrap()
        .write(&path("large"), &vec![0x5a; 150_000], false)
        .unwrap()
}

fn attr(path: &HostPath, key: &str, value: &[u8]) {
    user_attr(path, key, value);
}

fn user_attr(path: &HostPath, key: &str, value: &[u8]) {
    setxattr(
        path,
        format!("user.overlay.{key}").as_str(),
        value,
        XattrFlags::empty(),
    )
    .unwrap();
}

fn trusted_attr(path: &HostPath, key: &str, value: &[u8]) {
    setxattr(
        path,
        format!("trusted.overlay.{key}").as_str(),
        value,
        XattrFlags::empty(),
    )
    .unwrap();
}

fn try_trusted_tempdir() -> Option<tempfile::TempDir> {
    let candidates = [
        std::env::var_os("CAS_OVERLAY_SCRATCH").map(std::path::PathBuf::from),
        Some(std::path::PathBuf::from("/dev/shm")),
    ];
    for base in candidates.into_iter().flatten() {
        let Ok(temp) = tempfile::tempdir_in(base) else {
            continue;
        };
        let probe = temp.path().join(".trusted-probe");
        if fs::create_dir(&probe).is_ok() {
            let supported =
                setxattr(&probe, "trusted.overlay.opaque", b"y", XattrFlags::empty()).is_ok();
            let _ = fs::remove_dir(&probe);
            if supported {
                return Some(temp);
            }
        }
    }
    None
}

#[test]
fn synthetic_upper() {
    for profile in [
        Profile::CANDIDATE,
        Profile::TIMESTAMPS,
        Profile::TIMESTAMPS_32K,
        Profile::WORKER,
    ] {
        let basis = fixture(profile);
        let temp = tempdir().unwrap();
        let upper = temp.path();
        for name in ["opaque", "replace"] {
            fs::create_dir(upper.join(name)).unwrap();
        }
        attr(&upper.join("opaque"), "opaque", b"y");
        for name in ["gone", "absent", "old"] {
            fs::write(upper.join(name), b"").unwrap();
            attr(&upper.join(name), "whiteout", b"");
        }
        fs::write(upper.join("unchanged"), b"same").unwrap();
        fs::write(upper.join("opaque/current"), b"new").unwrap();
        fs::hard_link(upper.join("opaque/current"), upper.join("hardlink")).unwrap();
        symlink("opaque/current", upper.join("replace/alias")).unwrap();
        let stamp = UNIX_EPOCH + Duration::new(12345, 6789);
        fs::File::open(upper.join("opaque"))
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        fs::set_permissions(upper.join("opaque"), fs::Permissions::from_mode(0o710)).unwrap();
        mkfifoat(CWD, upper.join("fifo"), Mode::RUSR).unwrap();
        assert!(matches!(
            harvest(&basis, upper, SpecialFiles::Error, true),
            Err(Error::SpecialFile { .. })
        ));
        let cut = harvest(&basis, upper, SpecialFiles::Skip, true).unwrap();
        assert_eq!(cut.skipped, [path("fifo")]);
        for name in ["gone", "absent", "old", "opaque/hidden", "fifo"] {
            assert!(cut.result.lookup(&path(name)).unwrap().is_none(), "{name}");
        }
        assert_eq!(
            cut.result.content(&path("hardlink")).unwrap(),
            cut.result.content(&path("opaque/current")).unwrap()
        );
        let meta = cut
            .result
            .subtree(&path("opaque"))
            .unwrap()
            .directory_metadata()
            .unwrap();
        assert_eq!(meta.mode, profile.has_modes().then_some(0o710));
        if profile.has_timestamps() {
            assert_eq!(meta.times.mtime.to_system_time(), Some(stamp));
        } else {
            let delta: Delta = cut.delta.into();
            for edit in delta.edits(basis.cas().clone()).unwrap() {
                assert_ne!(edit.unwrap().0, path("unchanged"));
            }
        }
        if !profile.has_timestamps() {
            assert_eq!(
                cut.delta,
                harvest(&basis, upper, SpecialFiles::Skip, true)
                    .unwrap()
                    .delta
            );
        }
        assert_eq!(
            FsDeltaV1::decode(&cut.delta.encode())
                .unwrap()
                .restore(&basis)
                .unwrap()
                .root(),
            cut.result.root()
        );
    }
}

#[test]
fn synthetic_trusted_redirect_and_metacopy() {
    let Some(_probe) = try_trusted_tempdir() else {
        return;
    };
    for profile in [
        Profile::CANDIDATE,
        Profile::TIMESTAMPS,
        Profile::TIMESTAMPS_32K,
        Profile::WORKER,
    ] {
        let basis = fixture(profile);
        let temp = try_trusted_tempdir().unwrap();
        let upper = temp.path();
        for name in ["new", "absolute", "opaque", "replace"] {
            fs::create_dir(upper.join(name)).unwrap();
        }
        trusted_attr(&upper.join("new"), "redirect", b"old");
        trusted_attr(&upper.join("absolute"), "redirect", b"/old");
        trusted_attr(&upper.join("opaque"), "opaque", b"y");
        for name in ["gone", "absent", "old", "new/meta", "absolute/meta"] {
            fs::write(upper.join(name), b"").unwrap();
        }
        for name in ["gone", "old", "absent"] {
            trusted_attr(&upper.join(name), "whiteout", b"");
        }
        for name in ["new/meta", "absolute/meta"] {
            trusted_attr(&upper.join(name), "metacopy", b"");
            fs::set_permissions(upper.join(name), fs::Permissions::from_mode(0o711)).unwrap();
        }
        fs::write(upper.join("unchanged"), b"same").unwrap();
        fs::write(upper.join("opaque/current"), b"new").unwrap();
        fs::hard_link(upper.join("opaque/current"), upper.join("hardlink")).unwrap();
        symlink("new/meta", upper.join("replace/alias")).unwrap();
        let stamp = UNIX_EPOCH + Duration::new(12345, 6789);
        fs::File::open(upper.join("new"))
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        fs::set_permissions(upper.join("new"), fs::Permissions::from_mode(0o710)).unwrap();
        let cut = harvest(&basis, upper, SpecialFiles::Skip, false).unwrap();
        for name in ["new", "absolute"] {
            assert_eq!(
                &cut.result.read(&path(&format!("{name}/kept"))).unwrap()[..],
                b"kept"
            );
            assert_eq!(
                &cut.result.read(&path(&format!("{name}/meta"))).unwrap()[..],
                b"metadata"
            );
        }
    }
}

#[test]
fn userxattr_ignores_forged_redirect_and_metacopy() {
    let basis = fixture(Profile::CANDIDATE);
    let temp = tempdir().unwrap();
    let upper = temp.path();

    // Forged directory redirect in user.overlay.redirect must not expose lower `old/kept`.
    fs::create_dir(upper.join("forged_dir")).unwrap();
    user_attr(&upper.join("forged_dir"), "redirect", b"/old");

    // Forged file metacopy + redirect in user.overlay.* must not splice lower content
    // or blank out the actual upper file bytes.
    fs::write(upper.join("forged_meta"), b"actual upper payload").unwrap();
    user_attr(&upper.join("forged_meta"), "metacopy", b"");
    user_attr(&upper.join("forged_meta"), "redirect", b"/old/kept");

    // Forged empty file with user.overlay.metacopy overwriting `unchanged` must be
    // harvested as an empty upper file, not keeping `unchanged`'s lower content.
    fs::write(upper.join("unchanged"), b"").unwrap();
    user_attr(&upper.join("unchanged"), "metacopy", b"");

    let cut = harvest(&basis, upper, SpecialFiles::Error, true).unwrap();
    assert!(
        cut.result
            .lookup(&path("forged_dir/kept"))
            .unwrap()
            .is_none(),
        "forged user.overlay.redirect must not pull lower subtree"
    );
    assert_eq!(
        &cut.result.read(&path("forged_meta")).unwrap()[..],
        b"actual upper payload",
        "forged user.overlay.metacopy must not override upper file content"
    );
    assert_eq!(
        &cut.result.read(&path("unchanged")).unwrap()[..],
        b"",
        "forged user.overlay.metacopy on empty upper file must not retain basis bytes"
    );
}

#[test]
fn trusted_mode_does_not_fallback_to_user_xattrs() {
    let basis = fixture(Profile::CANDIDATE);
    let temp = tempdir().unwrap();
    let upper = temp.path();

    // Set only user.overlay.* xattrs (opaque, whiteout, redirect, metacopy).
    fs::create_dir(upper.join("opaque")).unwrap();
    user_attr(&upper.join("opaque"), "opaque", b"y");

    fs::write(upper.join("gone"), b"").unwrap();
    user_attr(&upper.join("gone"), "whiteout", b"");

    fs::create_dir(upper.join("new")).unwrap();
    user_attr(&upper.join("new"), "redirect", b"old");

    let cut = harvest(&basis, upper, SpecialFiles::Error, false).unwrap();
    // In trusted mode (`user_xattr: false`), `user.overlay.opaque` on `opaque` is ignored,
    // so `opaque/hidden` from basis remains visible.
    assert_eq!(
        &cut.result.read(&path("opaque/hidden")).unwrap()[..],
        b"hidden"
    );
    // `user.overlay.whiteout` on `gone` is ignored, so `gone` becomes a 0-byte regular file
    // rather than being deleted.
    assert_eq!(&cut.result.read(&path("gone")).unwrap()[..], b"");
    // `user.overlay.redirect` on `new` is ignored.
    assert!(cut.result.lookup(&path("new/kept")).unwrap().is_none());
}

fn fuse_base(tree: &Tree) -> Base {
    let scope = Scope::new(
        "fixture".into(),
        "generated".into(),
        "snapshot".into(),
        1,
        Instant::now() + Duration::from_secs(3600),
    );
    let view = View::new(
        scope,
        Arc::new(|_: &Scope, op, _: &Cid32| match op {
            Operation::Read => Ok(()),
            _ => Err(covalence_cas_checked::Error::Denied),
        }),
        Arc::new(Legacy::local(tree.cas().clone())),
    );
    Base::Fuse {
        view,
        max_block_bytes: 2 << 20,
    }
}

fn lower(tree: &Tree) -> Base {
    if std::env::var_os("CAS_OVERLAY_BASE").as_deref() == Some("fuse".as_ref()) {
        fuse_base(tree)
    } else {
        Base::Composefs
    }
}

#[test]
fn composefs_rejects_timestamp_profiles_before_mounting() {
    let target = tempdir().unwrap();
    let scratch = tempdir().unwrap();
    for profile in [
        Profile::TIMESTAMPS,
        Profile::TIMESTAMPS_32K,
        Profile::WORKER,
    ] {
        let outcome = Workspace::mount(
            fixture(profile),
            Base::Composefs,
            target.path(),
            scratch.path(),
            false,
        );
        assert!(
            matches!(outcome, Err(Error::InvalidConfig { reason }) if reason.contains("EROFS") && reason.contains("Base::Fuse"))
        );
        assert!(fs::read_dir(scratch.path()).unwrap().next().is_none());
    }
}

#[test]
fn candidate_harvest_uses_the_owner_execute_bit() {
    let basis = Tree::empty(MemoryCas::default().into_dyn(), Profile::CANDIDATE).unwrap();
    let upper = tempdir().unwrap();
    for (name, mode) in [
        ("other", 0o641),
        ("group", 0o650),
        ("owner", 0o700),
        ("all", 0o755),
    ] {
        let file = upper.path().join(name);
        fs::write(&file, b"payload").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
    }
    let cut = harvest(&basis, upper.path(), SpecialFiles::Error, true).unwrap();
    for (name, expected) in [
        ("other", false),
        ("group", false),
        ("owner", true),
        ("all", true),
    ] {
        assert!(
            matches!(cut.result.lookup(&path(name)).unwrap(), Some(Entry::File { executable, .. }) if executable == expected)
        );
    }
}

#[test]
#[ignore = "requires an isolated Linux mount namespace with FUSE and OverlayFS"]
fn mounted_fuse_preserves_copy_up_times() {
    let scratch = std::env::var_os("CAS_OVERLAY_SCRATCH").expect("path to ext4 or tmpfs");
    let times = InodeTimes {
        atime: Timestamp::new(1_700_000_001, 123).unwrap(),
        mtime: Timestamp::new(1_700_000_002, 456).unwrap(),
        ctime: Timestamp::new(1_700_000_003, 789).unwrap(),
    };
    let file = path("file");
    for profile in [Profile::WORKER, Profile::TIMESTAMPS_32K] {
        let mode = profile.has_modes().then_some(0o640);
        let payload = vec![3; 2 * profile.chunk_size() as usize + 1];
        let basis = Tree::empty(MemoryCas::default().into_dyn(), profile)
            .unwrap()
            .write(&file, &payload, false)
            .unwrap();
        let entry = basis.lookup(&file).unwrap().unwrap();
        let basis = basis
            .edit_with_metadata([(file.clone(), Some((entry, InodeMetadata { times, mode })))])
            .unwrap();
        let target = tempdir().unwrap();
        let mut workspace = Workspace::mount(
            basis.clone(),
            fuse_base(&basis),
            target.path(),
            HostPath::new(&scratch),
            false,
        )
        .unwrap();
        let mounted = target.path().join("file");
        let before = fs::metadata(&mounted).unwrap();
        assert_eq!(before.mode() & 0o777, u32::from(mode.unwrap_or(0o644)));
        assert_eq!(
            (before.atime(), before.atime_nsec() as u32),
            times.atime.parts()
        );
        assert_eq!(
            (before.mtime(), before.mtime_nsec() as u32),
            times.mtime.parts()
        );
        assert_eq!(
            (before.ctime(), before.ctime_nsec() as u32),
            times.ctime.parts()
        );
        let new_mode = if profile.has_modes() { 0o600 } else { 0o755 };
        fs::set_permissions(&mounted, fs::Permissions::from_mode(new_mode)).unwrap();
        let cut = workspace
            .cut(fuse_base(&basis), SpecialFiles::Error)
            .unwrap();
        let (entry, metadata) = cut.result.lookup_with_metadata(&file).unwrap().unwrap();
        assert_eq!(metadata.times.atime, times.atime);
        assert_eq!(metadata.times.mtime, times.mtime);
        assert_eq!(metadata.mode, mode.map(|_| new_mode as u16));
        assert!(
            matches!(entry, Entry::File { executable, .. } if executable == !profile.has_modes())
        );
        assert_eq!(&cut.result.read(&file).unwrap()[..], payload);
        assert_eq!(
            apply(&basis, &cut.delta.into()).unwrap().root(),
            cut.result.root()
        );
        let remounted = fs::metadata(&mounted).unwrap();
        assert_eq!(remounted.mode() & 0o777, new_mode);
        assert_eq!(
            (remounted.atime(), remounted.atime_nsec() as u32),
            times.atime.parts()
        );
        assert_eq!(
            (remounted.mtime(), remounted.mtime_nsec() as u32),
            times.mtime.parts()
        );
        let second = workspace
            .cut(fuse_base(&cut.result), SpecialFiles::Error)
            .unwrap();
        let delta = Delta::from(second.delta);
        assert!(
            delta.is_empty(),
            "{profile} no-op cut emitted {:?}",
            delta
                .edits(second.result.cas().clone())
                .unwrap()
                .collect::<Vec<_>>()
        );
        assert_eq!(second.result.root(), cut.result.root());
        workspace.unmount().unwrap();
    }
}

#[test]
#[ignore = "requires an isolated Linux mount namespace with mount authority"]
fn mounted_epochs_and_posix() {
    let scratch = std::env::var_os("CAS_OVERLAY_SCRATCH").expect("path to ext4 or tmpfs");
    let target = tempdir().unwrap();
    let directory = target.path();
    let basis = fixture(Profile::CANDIDATE);
    let mut workspace = Workspace::mount(
        basis.clone(),
        lower(&basis),
        directory,
        HostPath::new(&scratch),
        false,
    )
    .unwrap();

    assert_eq!(
        fs::read(directory.join("large")).unwrap(),
        vec![0x5a; 150_000]
    );
    assert!(
        workspace
            .cut(lower(&basis), SpecialFiles::Error)
            .unwrap()
            .delta
            == basis.diff(&basis).unwrap().1.into()
    );

    fs::remove_file(directory.join("gone")).unwrap();
    fs::rename(directory.join("old"), directory.join("new")).unwrap();
    fs::remove_dir_all(directory.join("opaque")).unwrap();
    fs::create_dir(directory.join("opaque")).unwrap();
    fs::write(directory.join("opaque/current"), b"fresh").unwrap();
    fs::hard_link(directory.join("opaque/current"), directory.join("hardlink")).unwrap();
    fs::write(directory.join("hardlink"), b"changed").unwrap();
    assert_eq!(
        fs::read(directory.join("opaque/current")).unwrap(),
        b"changed"
    );
    symlink("new/kept", directory.join("alias")).unwrap();
    let cut = workspace.cut(lower(&basis), SpecialFiles::Error).unwrap();
    let restored = FsDeltaV1::decode(&cut.delta.encode())
        .unwrap()
        .restore(&basis)
        .unwrap();
    assert_eq!(restored.root(), cut.result.root());
    for name in ["gone", "old", "opaque/hidden"] {
        assert!(!directory.join(name).exists(), "{name}");
    }
    for (name, content) in [
        ("alias", &b"kept"[..]),
        ("new/meta", b"metadata"),
        ("hardlink", b"changed"),
        ("opaque/current", b"changed"),
    ] {
        assert_eq!(fs::read(directory.join(name)).unwrap(), content);
    }
    fs::write(directory.join("second"), b"next epoch").unwrap();
    let second = workspace.cut(lower(&basis), SpecialFiles::Error).unwrap();
    assert_eq!(
        second.delta.restore(&restored).unwrap().root(),
        second.result.root()
    );
    assert_eq!(fs::read(directory.join("second")).unwrap(), b"next epoch");
    workspace.unmount().unwrap();

    let mut restored_mount = Workspace::mount(
        restored.clone(),
        lower(&restored),
        directory,
        HostPath::new(&scratch),
        false,
    )
    .unwrap();
    assert_eq!(fs::read(directory.join("alias")).unwrap(), b"kept");
    assert!(!directory.join("second").exists());
    if let Some(tests) = std::env::var_os("CAS_OVERLAY_PJDFSTEST") {
        let status = std::process::Command::new("prove")
            .arg("-r")
            .arg(tests)
            .current_dir(directory)
            .status()
            .unwrap();
        assert!(status.success(), "upstream pjdfstest failed");
    }
    restored_mount.unmount().unwrap();
}

#[test]
#[ignore = "requires OverlayFS and tmpfs mount authority in a private namespace"]
fn kernel_upper_whiteout() {
    use rustix::mount::{MountFlags, UnmountFlags, mount, unmount};

    let stage = tempdir().unwrap();
    mount("tmpfs", stage.path(), "tmpfs", MountFlags::empty(), None).unwrap();
    let lower = stage.path().join("lower");
    let upper = stage.path().join("upper");
    let work = stage.path().join("work");
    let merged = stage.path().join("merged");
    let basis = fixture(Profile::CANDIDATE);
    covalence_cas_vfs::host::restore(&basis, &lower).unwrap();
    for dir in [&upper, &work, &merged] {
        fs::create_dir(dir).unwrap();
    }
    let options = std::ffi::CString::new(format!(
        "lowerdir={},upperdir={},workdir={},userxattr",
        lower.display(),
        upper.display(),
        work.display(),
    ))
    .unwrap();
    mount(
        "overlay",
        &merged,
        "overlay",
        MountFlags::empty(),
        Some(options.as_c_str()),
    )
    .unwrap();
    fs::remove_file(merged.join("gone")).unwrap();
    fs::remove_dir_all(merged.join("opaque")).unwrap();
    fs::create_dir(merged.join("opaque")).unwrap();
    fs::write(merged.join("opaque/current"), b"new data").unwrap();
    fs::hard_link(merged.join("opaque/current"), merged.join("hardlink")).unwrap();
    symlink("hardlink", merged.join("alias")).unwrap();
    let cut = harvest(&basis, &upper, SpecialFiles::Error, true).unwrap();
    unmount(&merged, UnmountFlags::empty()).unwrap();
    unmount(stage.path(), UnmountFlags::empty()).unwrap();

    assert!(cut.result.lookup(&path("gone")).unwrap().is_none());
    assert!(cut.result.lookup(&path("opaque/hidden")).unwrap().is_none());
    assert_eq!(
        &cut.result.read(&path("opaque/current")).unwrap()[..],
        b"new data"
    );
    assert_eq!(
        cut.result.content(&path("hardlink")).unwrap(),
        cut.result.content(&path("opaque/current")).unwrap()
    );
    assert_eq!(cut.delta.restore(&basis).unwrap().root(), cut.result.root());
}

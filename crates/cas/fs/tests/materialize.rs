#![cfg(not(target_family = "wasm"))]

use std::{fs, io};

use covalence_blob_verify::{Expected, HashFn};
use covalence_cas_fs::materialize::Mode;

#[test]
fn one_stream_independent_copies_and_no_publication_on_failure() -> io::Result<()> {
    for hash in [HashFn::Blake3, HashFn::Sha256] {
        let dir = tempfile::tempdir()?;
        let paths = [dir.path().join("a"), dir.path().join("b")];
        let bytes = vec![7; 200_003];
        let expected = Expected::of(hash, &bytes);
        fs::write(&paths[0], "old")?;
        for bad in ["digest", "short", "long", "late"] {
            let result = Mode::Preserve.verified(&paths, expected, |sink| {
                sink.write_all(&bytes[1..])?;
                assert_eq!(fs::read(&paths[0])?, b"old");
                assert!(!paths[1].exists());
                match bad {
                    "digest" => sink.write_all(&[8]),
                    "short" => Ok(()),
                    "long" => {
                        sink.write_all(&[7])?;
                        assert!(sink.write_all(&[7]).is_err());
                        Ok(()) // Even an ignored overrun must prevent publication.
                    }
                    _ => {
                        sink.write_all(&[7])?;
                        Err(io::Error::other("failed trailer"))
                    }
                }
            });
            assert!(result.is_err(), "{bad}");
            assert_eq!(fs::read(&paths[0])?, b"old");
            assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        }
        assert_eq!(
            Mode::Preserve.verified(&paths, expected, |sink| {
                for chunk in bytes.chunks(8191) {
                    sink.write_all(chunk)?;
                }
                Ok(())
            })?,
            2
        );
        assert_eq!(fs::read(&paths[0])?, bytes);
        fs::write(&paths[0], "new")?;
        assert_eq!(fs::read(&paths[1])?, bytes);
    }
    Ok(())
}

#[test]
fn create_only_loses_a_race_without_touching_the_winner() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = [dir.path().join("a"), dir.path().join("b")];
    let empty = Expected::of(HashFn::Sha256, b"");
    assert_eq!(
        Mode::CreateReadOnly.verified(&paths, empty, |_| fs::write(&paths[0], "winner"))?,
        1
    );
    assert_eq!(fs::read(&paths[0])?, b"winner");
    assert!(fs::metadata(&paths[1])?.permissions().readonly());
    assert_eq!(fs::read_dir(dir.path())?.count(), 2);
    Ok(())
}

#[cfg(unix)]
#[test]
fn replacements_are_private_until_commit() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("target");
    fs::write(&path, "old")?;
    fs::set_permissions(&path, PermissionsExt::from_mode(0o640))?;
    let mut staged = Mode::Preserve.stage(&path)?;
    staged.writer().write_all(b"new")?;
    let temp = fs::read_dir(dir.path())?
        .flatten()
        .find(|entry| entry.path() != path)
        .unwrap();
    assert_eq!(temp.metadata()?.permissions().mode() & 0o777, 0o600);
    staged.commit()?;
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o640);
    assert_eq!(fs::read(&path)?, b"new");
    Ok(())
}

#[test]
fn batch_names_are_flat_and_cannot_replace_another_writer() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let folder = covalence_cas_fs::materialize::Folder::open(dir.path())?;
    for bad in ["", ".", "..", "../outside", "nested/name", "/absolute"] {
        assert!(folder.stage_missing(bad).is_err());
        assert!(folder.stage(bad).is_err());
    }
    let mut first = folder.stage_missing("block")?.unwrap();
    let second = folder.stage_missing("block")?.unwrap();
    first.writer().write_all(b"complete")?;
    assert!(!dir.path().join("block").exists());
    assert!(first.commit()?);
    assert!(!second.commit()?);
    assert!(folder.stage_missing("block")?.is_none());
    // A stale listing may say the destination is absent. The atomic
    // create, not the listing, still decides who owns the name.
    let mut late = folder.stage("block")?;
    late.writer().write_all(b"stale")?;
    assert!(!late.commit()?);
    assert_eq!(fs::read(dir.path().join("block"))?, b"complete");
    Ok(())
}

#[cfg(unix)]
#[test]
fn named_create_only_writes_through_the_original_descriptor() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("dest");
    let mut staged = Mode::CreateReadOnly.stage(&dest)?;
    let temp = fs::read_dir(dir.path())?.next().unwrap()?;
    assert_eq!(temp.metadata()?.permissions().mode() & 0o377, 0);
    staged.writer().write_all(b"complete")?;
    assert!(!dest.exists());
    assert!(staged.commit()?);
    assert_eq!(fs::read(&dest)?, b"complete");
    assert!(fs::metadata(&dest)?.permissions().readonly());
    Ok(())
}

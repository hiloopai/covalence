//! Native object reads agree with Git's loose and packed storage.
use std::{fs, path::Path, process::Command, sync::Arc};

use covalence_cas_trait::{Get, GetExt};
use covalence_git_gix::Odb;
use covalence_lib_cid::{Cid, GitSha1, GitSha256, Hashed};

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn digest(hex: &str) -> Vec<u8> {
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn prepare(path: &Path, format: &str) -> String {
    git(path, &["init", &format!("--object-format={format}")]);
    fs::write(path.join("a"), "hello\n").unwrap();
    git(path, &["add", "."]);
    git(
        path,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "object fixture",
        ],
    );
    git(path, &["rev-parse", "HEAD:a"])
}

#[test]
fn loose_and_packed_sha1() {
    let dir = tempfile::tempdir().unwrap();
    let id = Cid::<GitSha1>::new(GitSha1::FORMAT, &digest(&prepare(dir.path(), "sha1"))).unwrap();
    for packed in [false, true] {
        if packed {
            git(dir.path(), &["gc", "--prune=now"]);
            let hex = git(dir.path(), &["rev-parse", "HEAD:a"]);
            assert!(
                !dir.path()
                    .join(".git/objects")
                    .join(&hex[..2])
                    .join(&hex[2..])
                    .exists()
            );
        }
        let odb: Arc<dyn Get<Cid<GitSha1>> + Send + Sync> =
            Arc::new(Odb::open(dir.path().join(".git/objects")).unwrap());
        assert_eq!(
            odb.get_fact(&id).unwrap().unwrap().bytes(),
            "blob 6\0hello\n"
        );
        let absent = Cid::<GitSha1>::of(b"blob 7\0missing");
        assert!(odb.get(&absent).unwrap().is_none());
    }
}

#[test]
fn loose_and_packed_sha256() {
    let dir = tempfile::tempdir().unwrap();
    let id =
        Cid::<GitSha256>::new(GitSha256::FORMAT, &digest(&prepare(dir.path(), "sha256"))).unwrap();
    for packed in [false, true] {
        if packed {
            git(dir.path(), &["gc", "--prune=now"]);
            let hex = git(dir.path(), &["rev-parse", "HEAD:a"]);
            assert!(
                !dir.path()
                    .join(".git/objects")
                    .join(&hex[..2])
                    .join(&hex[2..])
                    .exists()
            );
        }
        let odb = Odb::open_sha256(dir.path().join(".git/objects")).unwrap();
        assert_eq!(
            odb.get_fact(&id).unwrap().unwrap().bytes(),
            "blob 6\0hello\n"
        );
        assert!(
            odb.get(&Cid::<GitSha1>::of(b"blob 6\0hello\n"))
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn invalid_object_directory_is_an_io_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(Odb::open(dir.path().join("absent")).is_err());
    let file = dir.path().join("file");
    fs::write(&file, "not a directory").unwrap();
    assert!(Odb::open(file).is_err());
}

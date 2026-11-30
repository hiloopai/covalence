//! Helpers that drive stock `git`, for tests that compare against it.
//!
//! Enabled by the `testing` feature. Every command ignores inherited `GIT_*`
//! settings and user configuration, and uses a fixed identity and dates, so
//! the objects a test writes have the same IDs on every machine.
//!
//! The helpers panic on failure: they are for tests, where a broken fixture
//! should stop the test.

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use crate::{Kind, MemoryObjects, ObjectFormat};

/// A `git` command in `dir` that ignores inherited `GIT_*` settings and user
/// configuration, never starts background maintenance, and has a fixed
/// author, committer and dates.
pub fn command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "maintenance.auto")
        .env("GIT_CONFIG_VALUE_0", "false")
        .env("GIT_CONFIG_KEY_1", "gc.auto")
        .env("GIT_CONFIG_VALUE_1", "0")
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "C")
        .env("GIT_COMMITTER_EMAIL", "c@example.com")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .env("LC_ALL", "C");
    command
}

/// Run `git` in `dir` with `stdin`, returning its stdout.
///
/// # Panics
///
/// If `git` cannot be started or exits unsuccessfully.
pub fn git(dir: &Path, args: &[&str], stdin: &[u8]) -> Vec<u8> {
    let mut child = command(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("git is on PATH");
    let mut input = child.stdin.take().expect("stdin is piped");
    // Write on another thread: git may fill its stdout pipe before it has
    // read all of its stdin.
    let stdin = stdin.to_vec();
    let writer = std::thread::spawn(move || {
        // Git may exit without reading everything, closing the pipe.
        let _ = input.write_all(&stdin);
    });
    let output = child.wait_with_output().expect("git ran");
    writer.join().expect("the writer does not panic");
    assert!(output.status.success(), "git {args:?} failed");
    output.stdout
}

/// As [`git`], returning stdout as text without its trailing newline.
///
/// # Panics
///
/// As [`git`], or if stdout is not UTF-8.
pub fn git_text(dir: &Path, args: &[&str], stdin: &[u8]) -> String {
    let stdout = String::from_utf8(git(dir, args, stdin)).expect("UTF-8 output");
    stdout.trim_end().into()
}

/// Make `dir` an empty repository of `format`, with `git init`.
pub fn init(dir: &Path, format: ObjectFormat) {
    git(dir, &["init", "-q", "--object-format", format.name()], b"");
}

/// Every object of the repository at `dir`, loose or packed, as `git
/// cat-file --batch-all-objects` reads them. Each object is checked to hash
/// to the ID Git gives it.
///
/// # Panics
///
/// As [`git`], if its output is malformed, or if an object does not hash to
/// its ID.
pub fn load(dir: &Path, format: ObjectFormat) -> MemoryObjects {
    let args = ["cat-file", "--batch-all-objects", "--batch"];
    let output = git(dir, &args, b"");
    let mut store = MemoryObjects::new(format);
    let mut rest = &output[..];
    while !rest.is_empty() {
        let end = rest.iter().position(|&b| b == b'\n').expect("a header");
        let header = std::str::from_utf8(&rest[..end]).expect("a text header");
        let mut fields = header.split(' ');
        let (id, kind, len) = (fields.next(), fields.next(), fields.next());
        let id = format.from_hex(id.expect("an ID")).expect("an object ID");
        let kind = Kind::from_name(kind.expect("a kind").as_bytes()).expect("an object kind");
        let len: usize = len.expect("a length").parse().expect("a decimal length");
        let content = &rest[end + 1..end + 1 + len];
        assert_eq!(rest[end + 1 + len], b'\n', "a newline ends each object");
        store
            .insert_claimed(id, kind, content.to_vec().into())
            .expect("the object hashes to its ID");
        rest = &rest[end + 2 + len..];
    }
    store
}

/// The path of the checked-in fixture `name`; see `fixtures/README.md` in
/// this crate for what each file holds.
pub fn fixture(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(name)
}

/// Every object of the pack file at `pack`, read by stock Git: the pack is
/// unpacked into a temporary repository with `git unpack-objects`, then read
/// as [`load`] does. The pack must be self-contained (not thin).
///
/// # Panics
///
/// As [`load`], or if the pack cannot be read.
pub fn load_pack(pack: &Path, format: ObjectFormat) -> MemoryObjects {
    let dir = tempfile_dir();
    init(&dir.0, format);
    let bytes = std::fs::read(pack).expect("a readable pack");
    git(&dir.0, &["unpack-objects", "-q"], &bytes);
    load(&dir.0, format)
}

/// A directory under the system's temporary directory, removed on drop.
struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tempfile_dir() -> TempDir {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        "covalence-git-object-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let path = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&path).expect("a temporary directory");
    TempDir(path)
}

/// The first query oracle: three commits derived from the public Covalence repository
/// and what stock Git answers about them. The fixtures `oracle-trees.pack`
/// (the commits and their trees) and `oracle-full.pack` (those and their
/// blobs) hold the objects.
pub mod oracle {
    /// The three commits: a merge, its second parent, and their common
    /// parent, a root commit.
    pub const COMMITS: [&str; 3] = [
        "ba95e0398f7564cf4b11f909f3cc3c0088da17b5",
        "891b7f48f0d4af07b458ee26e5f8551c9dc927e0",
        "0a248af1142b4075de514e3bee44760f1db9c865",
    ];
    /// The distinct root trees of the commits, sorted: the merge and its
    /// second parent share the first.
    pub const ROOTS: [&str; 2] = [
        "8f55893b56379b502efe5934f226ec82096f0dfc",
        "a5fe27ae635fb0842ac21bc39b09b9c364301862",
    ];
    /// The number of distinct directory trees under the roots, roots
    /// included.
    pub const DIRECTORIES: usize = 74;
    /// SHA-256 over the sorted raw IDs of those directory trees.
    pub const DIRECTORY_SET_SHA256: &str =
        "d7c08cdd8e33b4a6a34753a5c1b9dbf1c35a971e6b3d6282b6dfe3767c0c36bb";
    /// The one tree at path `crates` in all three commits.
    pub const AT_CRATES: &str = "793ba2d050d0976afaeea7b758a35a9a6b760d4f";
    /// The number of objects in `oracle-trees.pack`: 3 commits and 74 trees.
    pub const TREES_PACK_OBJECTS: usize = 77;
    /// The number of objects in `oracle-full.pack`: those and 147 blobs.
    pub const FULL_PACK_OBJECTS: usize = 224;
}

//! Objects written by `git` round-trip byte-exactly; malformed ones are rejected.

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use covalence_lib_cid::{Cid, Fact, Git, GitSha1, GitSha256, Hashed};
use covalence_lib_git::{
    Entry, Error, Kind, Mode, encode_block, encode_tree, parse_block, parse_commit, parse_tag,
    parse_tree, split_headers,
};

/// A git command in `dir` that ignores inherited `GIT_*` settings and user config.
fn command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}

/// Run git in `dir` with a fixed identity, returning trimmed stdout.
fn git(dir: &Path, args: &[&str], stdin: &[u8]) -> String {
    let mut child = command(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "C")
        .env("GIT_COMMITTER_EMAIL", "c@example.com")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "git {args:?} failed");
    String::from_utf8(output.stdout).unwrap().trim_end().into()
}

/// Read an object's content with `git cat-file`, check its ID, and return it.
fn content<S: Hashed>(dir: &Path, kind: Kind, id: &str) -> Vec<u8> {
    let raw = command(dir)
        .args(["cat-file", kind.as_str(), id])
        .output()
        .unwrap()
        .stdout;
    let block = encode_block(kind, &raw);
    assert_eq!(parse_block(&block), Ok((kind, &raw[..])));
    let fact = Fact::<Cid<S>>::of(block.into());
    assert_eq!(hex::encode(fact.claim().digest()), id);
    raw
}

fn hex<S: Hashed>(hex: &str) -> Cid<S> {
    Cid::new(S::FORMAT, &hex::decode(hex).unwrap()).unwrap()
}

fn round_trip<S: Hashed>(object_format: &str, empty_blob: &str)
where
    Cid<S>: Into<Cid<Git>>,
{
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    git(dir, &["init", "-q", "--object-format", object_format], b"");

    let empty = git(dir, &["hash-object", "-w", "--stdin"], b"");
    assert_eq!(empty, empty_blob);
    assert_eq!(hex::encode(Cid::<S>::of(b"blob 0\0").digest()), empty);
    let blob = git(dir, &["hash-object", "-w", "--stdin"], b"hello\n");
    content::<S>(dir, Kind::Blob, &blob);

    // `a/` sorts after `a-` and `a.b` but before `a0`.
    let empty_tree = git(dir, &["mktree"], b"");
    let submodule = "1".repeat(2 * size_of::<S::Digest>());
    let listing = format!(
        "100755 blob {blob}\ta0\n040000 tree {empty_tree}\ta\n100644 blob {empty}\ta.b\n\
         120000 blob {blob}\ta-\n160000 commit {submodule}\tsub\n"
    );
    let tree = git(dir, &["mktree", "--missing"], listing.as_bytes());
    let raw = content::<S>(dir, Kind::Tree, &tree);
    let entries = parse_tree::<S>(&raw).unwrap();
    let names: Vec<_> = entries.iter().map(|e| e.name).collect();
    assert_eq!(names, [&b"a-"[..], b"a.b", b"a", b"a0", b"sub"]);
    assert_eq!(entries[2].mode, Mode::TREE);
    assert_eq!(entries[2].id, hex(&empty_tree));
    let reversed: Vec<_> = entries.iter().rev().cloned().collect();
    assert_eq!(encode_tree(&reversed).unwrap(), raw);

    let first = git(dir, &["commit-tree", &tree, "-m", "first"], b"");
    let second = git(dir, &["commit-tree", &empty_tree, "-m", "second"], b"");
    let merge = git(
        dir,
        &[
            "commit-tree",
            &tree,
            "-p",
            &first,
            "-p",
            &second,
            "-m",
            "merge",
        ],
        b"",
    );
    let commit = parse_commit::<S>(&content::<S>(dir, Kind::Commit, &merge)).unwrap();
    assert_eq!(commit.tree, hex(&tree));
    assert_eq!(commit.parents, [hex(&first), hex(&second)]);
    let root = parse_commit::<S>(&content::<S>(dir, Kind::Commit, &first)).unwrap();
    assert!(root.parents.is_empty());

    // Further headers, a value continued over several lines, and a message
    // with a blank line of its own.
    let text = format!(
        "tree {tree}\nparent {first}\nauthor A <a@example.com> 0 +0000\n\
         committer C <c@example.com> 0 +0000\nencoding ISO-8859-1\n\
         gpgsig -----BEGIN-----\n \n abc\n -----END-----\n\nsigned\n\nbody\n"
    );
    let signed = git(
        dir,
        &["hash-object", "-t", "commit", "-w", "--stdin"],
        text.as_bytes(),
    );
    let raw = content::<S>(dir, Kind::Commit, &signed);
    let commit = parse_commit::<S>(&raw).unwrap();
    assert_eq!(commit.parents, [hex(&first)]);
    let (headers, message) = split_headers(&raw);
    let headers: Vec<_> = headers.map(Result::unwrap).collect();
    let names: Vec<_> = headers.iter().map(|&(name, _)| name).collect();
    assert_eq!(
        names,
        [
            &b"tree"[..],
            b"parent",
            b"author",
            b"committer",
            b"encoding",
            b"gpgsig"
        ]
    );
    assert_eq!(headers[5].1, b"-----BEGIN-----\n \n abc\n -----END-----");
    assert_eq!(message, Some(&b"signed\n\nbody\n"[..]));

    let text =
        format!("object {merge}\ntype commit\ntag v1\ntagger T <t@example.com> 0 +0000\n\nv1\n");
    let tag = git(dir, &["mktag"], text.as_bytes());
    let parsed = parse_tag::<S>(&content::<S>(dir, Kind::Tag, &tag)).unwrap();
    assert_eq!((parsed.object, parsed.kind), (hex(&merge), Kind::Commit));
}

#[test]
fn sha1_objects_round_trip() {
    round_trip::<GitSha1>("sha1", "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
}

#[test]
fn sha256_objects_round_trip() {
    round_trip::<GitSha256>(
        "sha256",
        "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813",
    );
}

#[test]
fn rejects_malformed_blocks() {
    assert_eq!(parse_block(b"blobs 0\0"), Err(Error::UnknownKind));
    assert_eq!(parse_block(b"Blob 0\0"), Err(Error::UnknownKind));
    assert_eq!(parse_block(b"blob 01\0x"), Err(Error::Length));
    assert_eq!(parse_block(b"blob +1\0x"), Err(Error::Length));
    assert_eq!(parse_block(b"blob 2\0x"), Err(Error::Length));
    assert_eq!(parse_block(b"blob 0\0x"), Err(Error::Length));
    assert_eq!(parse_block(b"blob 0"), Err(Error::Header));
}

#[test]
fn rejects_malformed_trees() {
    let entry = |mode: &str, name: &str, width: usize| {
        let mut bytes = format!("{mode} {name}\0").into_bytes();
        bytes.extend(std::iter::repeat_n(7, width));
        bytes
    };
    let parse = |content: &[u8]| parse_tree::<GitSha1>(content).map(|_| ());
    assert_eq!(parse(&entry("040000", "a", 20)), Err(Error::Mode));
    assert_eq!(parse(&entry("100648", "a", 20)), Err(Error::Mode));
    assert_eq!(parse(&entry("", "a", 20)), Err(Error::Mode));
    assert_eq!(parse(&entry("100644", "a", 19)), Err(Error::Id));
    assert_eq!(parse(&entry("100644", "", 20)), Err(Error::Name));
    assert_eq!(parse(&entry("100644", "a/b", 20)), Err(Error::Name));
    assert_eq!(parse(&entry("100644", ".", 20)), Err(Error::Name));
    assert_eq!(parse(&entry("40000", "..", 20)), Err(Error::Name));
    assert!(parse(&entry("100644", "...", 20)).is_ok());
    let unsorted = [entry("100644", "b", 20), entry("100644", "a", 20)].concat();
    assert_eq!(parse(&unsorted), Err(Error::Order));
    let duplicate = [entry("100644", "a", 20), entry("40000", "a", 20)].concat();
    assert_eq!(parse(&duplicate), Err(Error::Order));
    // `a-b` sorts between a file `a` and a subtree `a`.
    let apart = [
        entry("100644", "a", 20),
        entry("100644", "a-b", 20),
        entry("40000", "a", 20),
    ];
    assert_eq!(parse(&apart.concat()), Err(Error::Order));
    assert!(parse(&apart[1..].concat()).is_ok());
    // A SHA-1 tree read as SHA-256 runs past its entry.
    let sha256 = |content: &[u8]| parse_tree::<GitSha256>(content).map(|_| ());
    assert_eq!(sha256(&entry("100644", "a", 20)), Err(Error::Id));

    // The parser ends a name at its first NUL, so the encoder must not write one.
    let nul = Entry {
        mode: Mode::FILE,
        name: b"a\0b",
        id: Cid::<GitSha256>::of(b""),
    };
    assert_eq!(encode_tree(std::slice::from_ref(&nul)), Err(Error::Name));
    // `.` and `..` would escape the tree as paths.
    for name in [&b"."[..], b".."] {
        let entry = Entry {
            name,
            ..nul.clone()
        };
        assert_eq!(encode_tree(&[entry]), Err(Error::Name));
    }
}

#[test]
fn splits_headers() {
    let (headers, message) = split_headers(b"a 1\nb 2\n\nc\n");
    assert_eq!(headers.count(), 2);
    assert_eq!(message, Some(&b"c\n"[..]));
    assert_eq!(split_headers(b"a 1\n").1, None);
    assert_eq!(split_headers(b"a 1\n\n").1, Some(&b""[..]));
    assert_eq!(split_headers(b"\na 1\n").0.count(), 0);

    let headers = |text: &'static [u8]| split_headers(text).0.collect::<Vec<_>>();
    assert_eq!(headers(b"a \n"), [Ok((&b"a"[..], &b""[..]))]);
    // A value with no newline, a line with no name or no value, and a
    // continuation with no header end the headers with an error.
    for bad in [&b"a 1"[..], b" 1\n", b"a\n", b"a\n 1\n"] {
        assert_eq!(headers(bad), [Err(Error::HeaderLine)], "{bad:?}");
    }
    assert_eq!(
        headers(b"a 1\nb\nc 3\n"),
        [Ok((&b"a"[..], &b"1"[..])), Err(Error::HeaderLine)]
    );

    let sha1 = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
    let commit = format!("tree {sha1}\nauthor A\ncommitter C\nbad\n\nm\n");
    assert_eq!(
        parse_commit::<GitSha1>(commit.as_bytes()),
        Err(Error::HeaderLine)
    );
    let tag = format!("object {sha1}\ntype blob\ntag v\n x\n");
    let continued = split_headers(tag.as_bytes()).0.last();
    assert_eq!(continued, Some(Ok((&b"tag"[..], &b"v\n x"[..]))));
    assert!(parse_tag::<GitSha1>(tag.as_bytes()).is_ok());
}

#[test]
fn rejects_malformed_ids() {
    let sha1 = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
    let commit = |tree: &str| format!("tree {tree}\nauthor A\ncommitter C\n\nm\n").into_bytes();
    assert!(parse_commit::<GitSha1>(&commit(sha1)).is_ok());
    assert_eq!(parse_commit::<GitSha256>(&commit(sha1)), Err(Error::Id));
    let upper = sha1.to_ascii_uppercase();
    assert_eq!(parse_commit::<GitSha1>(&commit(&upper)), Err(Error::Id));
    let no_author = format!("tree {sha1}\ncommitter C\n\nm\n").into_bytes();
    let missing = Err(Error::Field { field: "author" });
    assert_eq!(parse_commit::<GitSha1>(&no_author), missing);
    let tag = format!("object {sha1}\ntype note\ntag v\n\n").into_bytes();
    let bad_type = Err(Error::Field { field: "type" });
    assert_eq!(parse_tag::<GitSha1>(&tag), bad_type);
}

#[test]
fn keeps_mode_bits() {
    // Early Git wrote group-writable files as `100664`; git.git has such trees.
    let mut raw = b"100664 a\0".to_vec();
    raw.extend([7; 20]);
    let entries = parse_tree::<GitSha1>(&raw).unwrap();
    assert_eq!(entries[0].mode, Mode(0o100664));
    assert_eq!(encode_tree(&entries).unwrap(), raw);

    let git = |mode: u32| Mode(mode).to_git();
    assert_eq!(git(0o100664), Mode::FILE);
    assert_eq!(git(0o100744), Mode::EXECUTABLE);
    assert_eq!(git(0o120777), Mode::SYMLINK);
    assert_eq!(git(0o40755), Mode::TREE);
    assert_eq!(git(0o160000), Mode::SUBMODULE);
}

//! Packs written by `git pack-objects`, with offset and reference deltas,
//! resolve to exactly the objects `git cat-file` reads, and their indexes
//! find what `git show-index` lists; malformed packs, entries and deltas
//! fail, and delta chains stay within their budget.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use covalence_git_pack::{
    Content, Error, Idx, MAX_DEPTH, ObjectFormat, Pack, ReadAt, Resolved, apply_delta,
};
use covalence_lib_cid::{Cid, Git};
use covalence_lib_git::Kind;
use flate2::{Compression, write::ZlibEncoder};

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
        .env("GIT_CONFIG_NOSYSTEM", "1")
        // No background maintenance repacking the repository mid-test.
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "maintenance.auto")
        .env("GIT_CONFIG_VALUE_0", "false")
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_COMMITTER_NAME", "C")
        .env("GIT_COMMITTER_EMAIL", "c@example.com");
    command
}

/// Run git in `dir` with `stdin`, returning stdout.
fn git(dir: &Path, args: &[&str], stdin: &[u8]) -> Vec<u8> {
    let mut child = command(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "git {args:?} failed");
    output.stdout
}

/// The name `git` gives `format`.
fn name(format: ObjectFormat) -> &'static str {
    match format {
        ObjectFormat::Sha1 => "sha1",
        ObjectFormat::Sha256 => "sha256",
    }
}

/// A repository whose history has many similar versions of a few files, so
/// that packing makes long delta chains.
fn repo(format: ObjectFormat) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    git(path, &["init", "-q", "--object-format", name(format)], b"");
    let mut text: Vec<String> = (0..400).map(|i| format!("line {i}\n")).collect();
    for round in 0..60 {
        text[round * 5] = format!("changed in round {round}\n");
        text.insert(round * 3, format!("inserted in round {round}\n"));
        fs::create_dir_all(path.join("dir/sub")).unwrap();
        fs::write(path.join("a.txt"), text.concat()).unwrap();
        fs::write(path.join("dir/b.txt"), text[..200].concat()).unwrap();
        fs::write(path.join("dir/sub/c.txt"), format!("round {round}\n")).unwrap();
        git(path, &["add", "."], b"");
        git(
            path,
            &["commit", "-q", "-m", &format!("round {round}")],
            b"",
        );
    }
    git(path, &["tag", "-a", "v1", "-m", "v1"], b"");
    dir
}

/// Every object of the repository at `dir`: its kind and content, by ID.
fn objects(dir: &Path, format: ObjectFormat) -> HashMap<Cid<Git>, Resolved> {
    let out = git(dir, &["cat-file", "--batch-all-objects", "--batch"], b"");
    let mut out = BufReader::new(&out[..]);
    let mut objects = HashMap::new();
    let mut header = String::new();
    while out.read_line(&mut header).unwrap() > 0 {
        let fields: Vec<_> = header.split_whitespace().collect();
        let kind = Kind::from_name(fields[1].as_bytes()).unwrap();
        let mut content = vec![0; fields[2].parse::<usize>().unwrap() + 1];
        out.read_exact(&mut content).unwrap();
        content.pop();
        let id = format.id(&hex::decode(fields[0]).unwrap());
        objects.insert(id, (kind, content));
        header.clear();
    }
    objects
}

/// The offsets and IDs `git show-index` lists for the index at `idx`.
fn show_index(dir: &Path, idx: &Path, format: ObjectFormat) -> Vec<(u64, Cid<Git>)> {
    let arg = format!("--object-format={}", name(format));
    let out = git(dir, &["show-index", &arg], &fs::read(idx).unwrap());
    let out = String::from_utf8(out).unwrap();
    let mut listed: Vec<_> = out
        .lines()
        .map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            let id = format.id(&hex::decode(fields[1]).unwrap());
            (fields[0].parse().unwrap(), id)
        })
        .collect();
    listed.sort_by_key(|&(_, id)| id);
    listed
}

/// The pack and index `git pack-objects` writes at `base` from `args`.
fn pack_objects(dir: &Path, base: &Path, args: &[&str]) -> (PathBuf, PathBuf) {
    let list = git(dir, &["rev-list", "--objects", "--all"], b"");
    let base = base.to_str().unwrap();
    let args = [
        &["pack-objects", "-q", "--window=50", "--depth=50"],
        args,
        &[base],
    ]
    .concat();
    let hash = String::from_utf8(git(dir, &args, &list)).unwrap();
    let path = format!("{base}-{}", hash.trim());
    (format!("{path}.pack").into(), format!("{path}.idx").into())
}

/// The object with `id`, read through `idx` within `depth` deltas, with bases
/// from the same pack.
fn read<R: ReadAt>(
    pack: &Pack<R>,
    idx: &Idx<R>,
    id: &Cid<Git>,
    depth: usize,
) -> Result<Option<Resolved>, Error> {
    let Some(offset) = idx.find(id)? else {
        return Ok(None);
    };
    pack.object(offset, depth, &|base, left| read(pack, idx, base, left))
        .map(Some)
}

/// How many entries of `pack` are offset and reference deltas, and the
/// longest chain of offset deltas.
fn deltas<R: ReadAt>(pack: &Pack<R>, offsets: &[u64]) -> (usize, usize, usize) {
    let (mut ofs, mut refs, mut depth) = (0, 0, 0);
    for &offset in offsets {
        let mut at = offset;
        let mut chain = 0;
        while let Content::OfsDelta { base } = pack.entry(at).unwrap().content {
            (at, chain) = (base, chain + 1);
        }
        depth = depth.max(chain);
        match pack.entry(offset).unwrap().content {
            Content::OfsDelta { .. } => ofs += 1,
            Content::RefDelta { .. } => refs += 1,
            Content::Object(_) => {}
        }
    }
    (ofs, refs, depth)
}

/// Check every object of the pack at `path` and its index against `git`,
/// returning [`deltas`].
fn check(
    dir: &Path,
    (path, idx_path): &(PathBuf, PathBuf),
    format: ObjectFormat,
    expected: &HashMap<Cid<Git>, Resolved>,
) -> (usize, usize, usize) {
    let pack = Pack::open(File::open(path).unwrap(), format).unwrap();
    let idx = Idx::open(File::open(idx_path).unwrap(), format).unwrap();
    assert_eq!(pack.count() as usize, expected.len());
    assert_eq!(idx.count() as usize, expected.len());

    // The index lists what `git show-index` lists, in order.
    let listed = show_index(dir, idx_path, format);
    #[cfg(feature = "gix")]
    {
        let cached = covalence_git_pack::CachedPack::open(path, format).unwrap();
        let external = covalence_git_object::MemoryObjects::new(format);
        let remote = pack.objects(&idx, &external).unwrap();
        for ((local, ranged), (_, id)) in cached.objects().zip(remote).zip(&listed) {
            let (claimed, object) = local.unwrap();
            assert_eq!(ranged.unwrap(), (claimed, object.clone()));
            assert_eq!(claimed, *id);
            let (kind, content) = &expected[id];
            assert_eq!(object.kind, *kind);
            assert_eq!(&object.content[..], content);
        }
    }
    let indexed: Vec<_> = (0..idx.count())
        .map(|i| (idx.offset(i).unwrap(), idx.id(i).unwrap()))
        .collect();
    assert_eq!(indexed, listed);
    let offsets: Vec<_> = listed.iter().map(|&(offset, _)| offset).collect();
    assert_eq!(idx.offsets().unwrap(), offsets);

    for &(offset, id) in &listed {
        assert_eq!(idx.find(&id).unwrap(), Some(offset));
        // Bases come from the same pack, through its index.
        assert_eq!(
            read(&pack, &idx, &id, MAX_DEPTH).unwrap().as_ref(),
            Some(&expected[&id])
        );
        // Or from anywhere; here, from the objects `git` read.
        let anywhere = pack.object(offset, MAX_DEPTH, &|base, _| {
            Ok(expected.get(base).cloned())
        });
        assert_eq!(&anywhere.unwrap(), &expected[&id], "{id:?}");
    }
    assert_eq!(
        idx.find(&format.id(&[0xff; 32][..format.id_len()]))
            .unwrap(),
        None
    );
    let other = match format {
        ObjectFormat::Sha1 => ObjectFormat::Sha256,
        ObjectFormat::Sha256 => ObjectFormat::Sha1,
    };
    assert_eq!(
        idx.find(&other.id(&[0; 32][..other.id_len()])).unwrap(),
        None
    );
    deltas(&pack, &offsets)
}

fn packs(format: ObjectFormat) {
    let dir = repo(format);
    let expected = objects(dir.path(), format);
    let out = tempfile::tempdir().unwrap();

    let ofs = pack_objects(
        dir.path(),
        &out.path().join("ofs"),
        &["--delta-base-offset"],
    );
    let (ofs_deltas, ref_deltas, depth) = check(dir.path(), &ofs, format, &expected);
    assert!(
        ofs_deltas > 0 && ref_deltas == 0 && depth > 1,
        "no delta chains"
    );

    // Without `--delta-base-offset`, deltas name their bases by ID.
    // Entries past 4096 bytes have 8-byte offsets in the index.
    let refs = pack_objects(
        dir.path(),
        &out.path().join("ref"),
        &["--index-version=2,4096"],
    );
    let (ofs_deltas, ref_deltas, _) = check(dir.path(), &refs, format, &expected);
    assert!(ofs_deltas == 0 && ref_deltas > 0, "no reference deltas");
}

#[test]
fn sha1_packs() {
    packs(ObjectFormat::Sha1);
}

#[test]
fn sha256_packs() {
    packs(ObjectFormat::Sha256);
}

#[test]
fn rejects_malformed_packs() {
    let format = ObjectFormat::Sha1;
    let dir = repo(format);
    let expected = objects(dir.path(), format);
    let out = tempfile::tempdir().unwrap();
    let (path, idx) = pack_objects(
        dir.path(),
        &out.path().join("p"),
        &["--delta-base-offset", "--index-version=2,4096"],
    );
    let bytes = fs::read(path).unwrap();
    let idx = fs::read(idx).unwrap();
    assert!(Pack::open(bytes[..11].to_vec(), format).is_err());
    let mut bad = bytes.clone();
    bad[0] = b'X';
    assert!(matches!(
        Pack::open(bad, format),
        Err(Error::Malformed { .. })
    ));

    // Cut off anywhere, the last entries are missing: an error, not a panic,
    // and never a wrong object.
    let index = Idx::open(&idx[..], format).unwrap();
    let small = 8 + 256 * 4 + index.count() as usize * (20 + 8) + 2 * 20;
    assert!(idx.len() > small, "no 8-byte offsets");
    let entries: Vec<_> = (0..index.count())
        .map(|i| (index.offset(i).unwrap(), index.id(i).unwrap()))
        .collect();
    for len in (bytes.len() / 2..bytes.len() / 2 + 64).chain(13..40) {
        // Too short to hold a checksum, the pack does not open.
        let Ok(cut) = Pack::open(bytes[..len].to_vec(), format) else {
            assert!(len < 12 + 20, "{len}");
            continue;
        };
        let mut errors = 0;
        for (offset, id) in &entries {
            match cut.object(*offset, MAX_DEPTH, &|_, _| Ok(None)) {
                Ok(found) => assert_eq!(&found, &expected[id], "{len}"),
                Err(_) => errors += 1,
            }
        }
        assert!(errors > 0, "{len}");
    }

    // A cut index fails to open, or reads only what it holds.
    for len in (0..1100).chain(idx.len() - 64..idx.len()) {
        let Ok(cut) = Idx::open(&idx[..len], format) else {
            continue;
        };
        for (i, (offset, id)) in (0..).zip(&entries) {
            if let Ok(found) = cut.find(id) {
                assert_eq!(found, Some(*offset), "{len}");
            }
            if let Ok(found) = cut.offset(i) {
                assert_eq!(found, *offset, "{len}");
            }
        }
        if let Ok(offsets) = cut.offsets() {
            assert!(offsets.iter().eq(entries.iter().map(|(o, _)| o)), "{len}");
        }
    }
    // An index whose counts decrease is malformed.
    let mut bad = idx.clone();
    bad[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(matches!(
        Idx::open(&bad[..], format),
        Err(Error::Idx { .. })
    ));
}

#[test]
fn rejects_malformed_deltas() {
    let base = b"hello world";
    // Base size 11, result size 5: copy 5 bytes at offset 6.
    let delta = [11, 5, 0x91, 6, 5];
    assert_eq!(apply_delta(base, &delta).unwrap(), b"world");
    let insert = [11, 3, 3, b'a', b'b', b'c'];
    assert_eq!(apply_delta(base, &insert).unwrap(), b"abc");
    // Base size 11, plus a bit past bit 63, which Git would drop.
    let mut wide = vec![0x8b];
    wide.extend([0x80; 8]);
    wide.extend([0x02, 5, 0x91, 6, 5]);
    for bad in [
        &[10, 5, 0x91, 6, 5][..], // wrong base size
        &[11, 5, 0x91, 7, 5],     // copies past the base
        &[11, 6, 0x91, 6, 5],     // result too short
        &[11, 4, 0x91, 6, 5],     // result too long
        &[11, 3, 0],              // reserved instruction
        &[11, 3, 4, b'a', b'b'],  // insert past the end
        &[11],                    // no result size
        &wide,                    // base size past 64 bits
    ] {
        assert!(
            matches!(apply_delta(base, bad), Err(Error::Delta)),
            "{bad:?}"
        );
    }
}

/// `data`, zlib-compressed.
fn zlib(data: &[u8]) -> Vec<u8> {
    let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(data).unwrap();
    z.finish().unwrap()
}

/// An entry header: its type and inflated size.
fn header(kind: u8, mut size: u64) -> Vec<u8> {
    let mut bytes = vec![kind << 4 | (size & 0x0f) as u8];
    size >>= 4;
    while size > 0 {
        *bytes.last_mut().unwrap() |= 0x80;
        bytes.push((size & 0x7f) as u8);
        size >>= 7;
    }
    bytes
}

/// An offset delta's distance back to its base.
fn distance(mut distance: u64) -> Vec<u8> {
    let mut bytes = vec![(distance & 0x7f) as u8];
    distance >>= 7;
    while distance > 0 {
        distance -= 1;
        bytes.push(0x80 | (distance & 0x7f) as u8);
        distance >>= 7;
    }
    bytes.reverse();
    bytes
}

/// A SHA-1 pack of `entries`, each written whole, with a zero checksum, and
/// where each entry starts.
fn hand_pack(entries: &[Vec<u8>]) -> (Pack<Vec<u8>>, Vec<u64>) {
    let mut pack = b"PACK\0\0\0\x02".to_vec();
    pack.extend(u32::try_from(entries.len()).unwrap().to_be_bytes());
    let mut offsets = Vec::new();
    for entry in entries {
        offsets.push(pack.len() as u64);
        pack.extend(entry);
    }
    pack.extend([0; 20]);
    (Pack::open(pack, ObjectFormat::Sha1).unwrap(), offsets)
}

/// The object at `offset`, with no reference bases.
fn alone(pack: &Pack<Vec<u8>>, offset: u64, depth: usize) -> Result<Resolved, Error> {
    pack.object(offset, depth, &|_, _| Ok(None))
}

/// The object at `offset`, a reference delta read as its own base.
fn cyclic(pack: &Pack<Vec<u8>>, offset: u64, depth: usize) -> Result<Resolved, Error> {
    pack.object(offset, depth, &|_, left| {
        cyclic(pack, offset, left).map(Some)
    })
}

/// A delta copying the whole of a 5-byte base.
const COPY: [u8; 4] = [5, 5, 0x90, 5];

#[test]
fn thin_reference_requires_the_named_external_base() {
    use covalence_git_object::{Absence, Error as ObjectError, Lookup, Object, Objects, Oid};

    let format = ObjectFormat::Sha1;
    let base = Object::new(Kind::Blob, b"hello".as_slice());
    let result = Object::new(Kind::Blob, b"hello!".as_slice());
    let delta = [5, 6, 0x90, 5, 1, b'!'];
    let reference = [
        header(7, delta.len() as u64),
        base.id(format).digest().to_vec(),
        zlib(&delta),
    ]
    .concat();
    let (pack, _) = hand_pack(&[reference]);
    let id = result.id(format);
    let mut idx = b"\xfftOc\0\0\0\x02".to_vec();
    for first in 0..=255 {
        idx.extend(u32::from(first >= id.digest()[0]).to_be_bytes());
    }
    idx.extend(id.digest());
    idx.extend([0; 4]);
    idx.extend(12_u32.to_be_bytes());
    idx.extend([0; 40]);
    let idx = Idx::open(idx, format).unwrap();
    struct External(Lookup);
    impl Objects for External {
        fn format(&self) -> ObjectFormat {
            ObjectFormat::Sha1
        }
        fn get(&self, _: &Oid) -> Result<Lookup, ObjectError> {
            Ok(self.0.clone())
        }
    }
    let read = |reply| {
        pack.objects(&idx, &External(reply))
            .unwrap()
            .next()
            .unwrap()
    };
    assert_eq!(read(Lookup::Found(base)).unwrap(), (id, result));
    assert!(matches!(
        read(Lookup::Absent(Absence::Denied)),
        Err(Error::MissingBase { .. })
    ));
    assert!(matches!(
        read(Lookup::Found(Object::new(Kind::Blob, b"wrong".as_slice()))),
        Err(Error::Base {
            source: ObjectError::Corrupt { .. }
        })
    ));
}

#[test]
fn rejects_malformed_entries() {
    let hello = [header(3, 5), zlib(b"hello")].concat();
    let (pack, offsets) = hand_pack(std::slice::from_ref(&hello));
    let found = (Kind::Blob, b"hello".to_vec());
    assert_eq!(alone(&pack, offsets[0], 0).unwrap(), found);

    // A blob of size 4, plus 2^64, which Git would drop.
    let mut wide = vec![0xb4];
    wide.extend([0x80; 8]);
    wide.push(0x10);
    wide.extend(zlib(b"four"));
    let ofs = |d: u64| [header(6, 4), distance(d), zlib(&COPY)].concat();
    let mut overflow = header(6, 4);
    overflow.extend([0xff; 10]);
    overflow.push(0x7f);
    overflow.extend(zlib(&COPY));
    for (bad, what) in [
        ([header(5, 5), zlib(b"hello")].concat(), "reserved type"),
        ([header(0, 5), zlib(b"hello")].concat(), "invalid type"),
        (wide, "size past 64 bits"),
        (ofs(0), "zero distance"),
        (ofs(1000), "distance past the start"),
        (overflow, "distance past 64 bits"),
    ] {
        let (pack, offsets) = hand_pack(&[hello.clone(), bad]);
        let read = alone(&pack, offsets[1], MAX_DEPTH);
        assert!(matches!(read, Err(Error::Malformed { .. })), "{what}");
    }

    let mut bad_adler = hello.clone();
    *bad_adler.last_mut().unwrap() ^= 1;
    for (bad, what) in [
        ([header(3, 6), zlib(b"hello")].concat(), "size too large"),
        ([header(3, 4), zlib(b"hello")].concat(), "size too small"),
        (bad_adler, "bad Adler-32"),
    ] {
        let (pack, offsets) = hand_pack(&[bad]);
        let read = alone(&pack, offsets[0], MAX_DEPTH);
        assert!(matches!(read, Err(Error::Inflate { .. })), "{what}");
    }
}

#[test]
fn bounds_delta_chains() {
    // "hello", then two offset deltas, each copying the whole of its base.
    let hello = [header(3, 5), zlib(b"hello")].concat();
    let first = [header(6, 4), distance(hello.len() as u64), zlib(&COPY)].concat();
    let second = [header(6, 4), distance(first.len() as u64), zlib(&COPY)].concat();
    let (pack, offsets) = hand_pack(&[hello, first, second]);
    let found = (Kind::Blob, b"hello".to_vec());
    assert_eq!(alone(&pack, offsets[2], 2).unwrap(), found);
    assert!(matches!(
        alone(&pack, offsets[2], 1),
        Err(Error::TooDeep { offset }) if offset == offsets[1]
    ));

    // A reference delta that is its own base: reading the base from the pack
    // with the budget left stops when the budget runs out.
    let id = ObjectFormat::Sha1.id(&[7; 20]);
    let cycle = [header(7, 4), vec![7; 20], zlib(&COPY)].concat();
    let (pack, offsets) = hand_pack(&[cycle]);
    assert!(matches!(
        cyclic(&pack, offsets[0], 100),
        Err(Error::TooDeep { .. })
    ));
    assert!(matches!(
        alone(&pack, offsets[0], MAX_DEPTH),
        Err(Error::MissingBase { .. })
    ));
    // A base from elsewhere is asked for by ID, with the budget left.
    let elsewhere = pack.object(offsets[0], 1, &|base, left| {
        assert_eq!((base, left), (&id, 0));
        Ok(Some(found.clone()))
    });
    assert_eq!(elsewhere.unwrap(), found);
}

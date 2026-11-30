//! Object IDs, parsing and the in-memory store agree with stock `git`, for
//! SHA-1 and SHA-256.

use covalence_git_object::{
    Absence, CollisionResistance, Error, Kind, Lookup, MemoryObjects, Mode, Object, ObjectFormat,
    Objects, TreeEntry, encode_tree, parse_commit, parse_tag, parse_tree, sha1_checked, testing,
    to_hex,
};

/// The SHAttered pair: different bytes with the same SHA-1.
const SHATTERED: [&[u8]; 2] = [
    include_bytes!("../../../lib/cid/tests/shattered/1.bin"),
    include_bytes!("../../../lib/cid/tests/shattered/2.bin"),
];

const FORMATS: [ObjectFormat; 2] = [ObjectFormat::Sha1, ObjectFormat::Sha256];

#[test]
fn formats() {
    for format in FORMATS {
        assert_eq!(ObjectFormat::from_name(format.name()), Some(format));
        let id = format.hash_object(Kind::Blob, b"");
        assert_eq!(id.digest().len(), format.id_len());
        assert_eq!(ObjectFormat::of(&id), format);
        assert_eq!(id.format(), format.cid_format());
        assert_eq!(format.from_hex(&to_hex(&id)).unwrap(), id);
        assert_eq!(format.try_id(id.digest()), Some(id));
        assert_eq!(format.try_id(&[0; 21]), None);
        format.expect(&id).unwrap();
    }
    assert_eq!(ObjectFormat::from_name("sha3"), None);
    assert_eq!(
        ObjectFormat::Sha1.collision_resistance(),
        CollisionResistance::Broken
    );
    assert_eq!(
        ObjectFormat::Sha256.collision_resistance(),
        CollisionResistance::Strong
    );
    // An ID of one format is never one of the other.
    let sha1 = ObjectFormat::Sha1.hash_object(Kind::Blob, b"");
    let sha256 = ObjectFormat::Sha256.hash_object(Kind::Blob, b"");
    assert_ne!(sha1.to_bytes()[..4], sha256.to_bytes()[..4]);
    assert!(matches!(
        ObjectFormat::Sha256.expect(&sha1),
        Err(Error::Format { .. })
    ));
}

#[test]
fn hex_is_lowercase_and_exact() {
    let format = ObjectFormat::Sha1;
    let hex = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
    assert_eq!(to_hex(&format.from_hex(hex).unwrap()), hex);
    for bad in [
        &hex[..39],
        &hex.to_uppercase(),
        &format!("{hex}00"),
        "",
        &hex.replace('e', "g"),
    ] {
        assert!(matches!(format.from_hex(bad), Err(Error::Hex { .. })));
    }
    // A SHA-1 ID is not a SHA-256 ID, whatever its text.
    assert!(matches!(
        ObjectFormat::Sha256.from_hex(hex),
        Err(Error::Hex { .. })
    ));
}

#[test]
fn checked_hash_agrees_except_on_attacks() {
    for format in FORMATS {
        for content in [&b""[..], b"hello\n", &[0u8; 4096]] {
            assert_eq!(
                format.hash_object_checked(Kind::Blob, content).unwrap(),
                format.hash_object(Kind::Blob, content)
            );
        }
    }
    // As raw bytes the two prefixes share a SHA-1, and detection flags both.
    let [first, second] = SHATTERED;
    assert_ne!(first, second);
    let flagged = SHATTERED.map(|bytes| sha1_checked(&[bytes]).unwrap_err().digest);
    assert_eq!(flagged[0], flagged[1]);
    assert_eq!(
        hex::encode(flagged[0]),
        "f92d74e3874587aaf443d1db961d4e26dde13e9c"
    );
    // Split anywhere, the message is the same.
    assert_eq!(
        sha1_checked(&[&first[..100], &first[100..]])
            .unwrap_err()
            .digest,
        flagged[0]
    );
    // As Git blobs their IDs differ, because the block header changes the
    // hash's starting state.
    let ids = SHATTERED.map(|bytes| ObjectFormat::Sha1.hash_object(Kind::Blob, bytes));
    assert_ne!(ids[0], ids[1]);
    for bytes in SHATTERED {
        ObjectFormat::Sha256
            .hash_object_checked(Kind::Blob, bytes)
            .unwrap();
    }
}

#[test]
fn memory_store_checks_claims() {
    let mut store = MemoryObjects::new(ObjectFormat::Sha1);
    assert!(store.is_empty());
    let id = store.insert(Kind::Blob, "hello\n".into());
    assert_eq!(to_hex(&id), "ce013625030ba8dba906f756967f9e9ca394464a");
    assert_eq!(store.len(), 1);
    assert_eq!(
        store.get(&id).unwrap(),
        Lookup::Found(Object::new(Kind::Blob, "hello\n"))
    );
    assert_eq!(store.native(&id).unwrap(), None);
    // The same content as another kind, or other content, is not this ID.
    assert!(matches!(
        store.insert_claimed(id, Kind::Tree, "hello\n".into()),
        Err(Error::Corrupt { .. })
    ));
    assert!(matches!(
        store.insert_claimed(id, Kind::Blob, "jello\n".into()),
        Err(Error::Corrupt { .. })
    ));
    store
        .insert_claimed(id, Kind::Blob, "hello\n".into())
        .unwrap();
    let other = ObjectFormat::Sha256.hash_object(Kind::Blob, b"hello\n");
    assert!(matches!(store.get(&other), Err(Error::Format { .. })));
    assert!(matches!(
        store.insert_claimed(other, Kind::Blob, "hello\n".into()),
        Err(Error::Format { .. })
    ));

    let absent = ObjectFormat::Sha1.hash_object(Kind::Blob, b"never stored");
    assert_eq!(
        store.get(&absent).unwrap(),
        Lookup::Absent(Absence::Missing)
    );
    store.mark_absent(id, Absence::Denied);
    assert_eq!(store.get(&id).unwrap(), Lookup::Absent(Absence::Denied));
    assert!(store.is_empty());
    // Storing the object again makes it readable.
    store.insert(Kind::Blob, "hello\n".into());
    assert!(store.get(&id).unwrap().found().is_some());
    assert_eq!(store.ids().collect::<Vec<_>>(), [&id]);
}

/// A repository with every kind of object and tree entry, written by stock
/// Git, read back whole and parsed.
#[test]
fn agrees_with_stock_git() {
    for format in FORMATS {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        testing::init(dir, format);
        let blob = testing::git_text(dir, &["hash-object", "-w", "--stdin"], b"hello\n");
        let empty_tree = testing::git_text(dir, &["mktree"], b"");
        let submodule = "1".repeat(2 * format.id_len());
        // A non-UTF-8 name, and `a/` sorting after `a-` and `a.b` but before `a0`.
        let mut listing = Vec::new();
        for line in [
            format!("100755 blob {blob}\ta0"),
            format!("040000 tree {empty_tree}\ta"),
            format!("100644 blob {blob}\ta.b"),
            format!("120000 blob {blob}\ta-"),
            format!("160000 commit {submodule}\tsub"),
        ] {
            listing.extend_from_slice(line.as_bytes());
            listing.push(0);
        }
        listing.extend_from_slice(format!("100644 blob {blob}\t").as_bytes());
        listing.extend_from_slice(b"caf\xe9\n\0");
        let tree = testing::git_text(dir, &["mktree", "-z", "--missing"], &listing);
        let first = testing::git_text(dir, &["commit-tree", &tree, "-m", "first"], b"");
        let second = testing::git_text(dir, &["commit-tree", &empty_tree, "-m", "second"], b"");
        let merge = testing::git_text(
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
        let tag = testing::git_text(dir, &["tag", "-a", "-m", "tagged", "v1", &merge], b"");
        assert_eq!(tag, "");
        let tag = testing::git_text(dir, &["rev-parse", "refs/tags/v1"], b"");

        let store = testing::load(dir, format);
        assert_eq!(store.format(), format);
        // blob, empty tree, tree, three commits and the tag.
        assert_eq!(store.len(), 7);
        let read = |hex: &str, kind: Kind| {
            let id = format.from_hex(hex).unwrap();
            let object = store.get(&id).unwrap().found().unwrap();
            assert_eq!(object.kind, kind);
            assert_eq!(object.id(format), id);
            assert_eq!(
                format.hash_object_checked(kind, &object.content).unwrap(),
                id
            );
            assert_eq!(
                covalence_lib_git::parse_block(&object.to_block()).unwrap(),
                (kind, &object.content[..])
            );
            object
        };

        let object = read(&tree, Kind::Tree);
        let entries = parse_tree(format, &object.content).unwrap();
        let names: Vec<_> = entries.iter().map(|entry| entry.name).collect();
        assert_eq!(
            names,
            [&b"a-"[..], b"a.b", b"a", b"a0", b"caf\xe9\n", b"sub"]
        );
        let modes: Vec<_> = entries.iter().map(|entry| entry.mode).collect();
        assert_eq!(
            modes,
            [
                Mode::SYMLINK,
                Mode::FILE,
                Mode::TREE,
                Mode::EXECUTABLE,
                Mode::FILE,
                Mode::SUBMODULE
            ]
        );
        assert_eq!(entries[2].id, format.from_hex(&empty_tree).unwrap());
        assert_eq!(entries[5].id, format.from_hex(&submodule).unwrap());
        // Encoding sorts into Git's order and gives back the same bytes.
        let reversed: Vec<TreeEntry<'_>> = entries.iter().rev().copied().collect();
        assert_eq!(encode_tree(format, &reversed).unwrap(), object.content);
        // An entry of the other format does not encode.
        let other = FORMATS[usize::from(format == ObjectFormat::Sha1)];
        let foreign = TreeEntry {
            mode: Mode::FILE,
            name: b"x",
            id: other.hash_object(Kind::Blob, b""),
        };
        assert!(matches!(
            encode_tree(format, &[foreign]),
            Err(Error::Format { .. })
        ));
        // Content of the other format's width does not parse.
        assert!(parse_tree(other, &object.content).is_err());

        let commit = parse_commit(format, &read(&merge, Kind::Commit).content).unwrap();
        assert_eq!(commit.tree, format.from_hex(&tree).unwrap());
        assert_eq!(
            commit.parents,
            [
                format.from_hex(&first).unwrap(),
                format.from_hex(&second).unwrap()
            ]
        );
        let root = parse_commit(format, &read(&first, Kind::Commit).content).unwrap();
        assert!(root.parents.is_empty());

        let tagged = parse_tag(format, &read(&tag, Kind::Tag).content).unwrap();
        assert_eq!(tagged.object, format.from_hex(&merge).unwrap());
        assert_eq!(tagged.kind, Kind::Commit);
        assert!(matches!(
            parse_tag(format, b"object zz\n"),
            Err(Error::Parse { .. })
        ));
    }
}

/// The checked-in packs hold the oracle's objects, as stock Git reads them.
#[test]
fn oracle_fixtures() {
    use testing::oracle;
    let format = ObjectFormat::Sha1;
    let trees = testing::load_pack(&testing::fixture("oracle-trees.pack"), format);
    let full = testing::load_pack(&testing::fixture("oracle-full.pack"), format);
    assert_eq!(trees.len(), oracle::TREES_PACK_OBJECTS);
    assert_eq!(full.len(), oracle::FULL_PACK_OBJECTS);
    let mut roots = Vec::new();
    for commit in oracle::COMMITS {
        let id = format.from_hex(commit).unwrap();
        let object = trees.get(&id).unwrap().found().unwrap();
        assert_eq!(full.get(&id).unwrap().found().unwrap(), object);
        roots.push(to_hex(&parse_commit(format, &object.content).unwrap().tree));
    }
    roots.sort();
    roots.dedup();
    assert_eq!(roots, oracle::ROOTS);
    let count = |store: &MemoryObjects, kind| store.iter().filter(|(_, o)| o.kind == kind).count();
    assert_eq!(count(&trees, Kind::Tree), oracle::DIRECTORIES);
    assert_eq!(count(&trees, Kind::Blob), 0);
    assert_eq!(count(&full, Kind::Tree), oracle::DIRECTORIES);
    assert_eq!(count(&full, Kind::Blob), 147);
}

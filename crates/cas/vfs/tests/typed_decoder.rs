//! The checked single-block decoder and the weaker outgoing-link extractor.

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{Cas, Get, Put};
use covalence_cas_vfs::{
    Content, Delta, Edit, Entry, Error, FileLink, Path, Profile, Tree,
    closure::{self, DecodedBlock, Edge, Kind, Record},
    file,
};
use covalence_lib_cid::{Bdasl, Cid, Cid32, Codec, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

fn small() -> Profile {
    Profile::new(4, 1).unwrap()
}

fn cid(codec: Codec, bytes: &[u8]) -> Cid<Bdasl> {
    Cid::<Bdasl>::of(codec, HashFn::Blake3, bytes)
}

fn record(kind: &str, field: &str, items: Vec<Value>) -> Value {
    Value::Map(
        [
            ("$type".into(), Value::String(kind.into())),
            (field.into(), Value::List(items)),
        ]
        .into(),
    )
}

fn key(bytes: &[u8]) -> Value {
    Value::Bytes(Bytes::copy_from_slice(bytes))
}

fn leaf(entries: &[(&[u8], Value)]) -> Value {
    record(
        "vc.cov.prolly.leaf",
        "entries",
        entries
            .iter()
            .map(|(name, value)| Value::List(vec![key(name), value.clone()]))
            .collect(),
    )
}

fn branch(children: &[(&[u8], i64, Cid<Bdasl>)]) -> Value {
    record(
        "vc.cov.prolly.branch",
        "children",
        children
            .iter()
            .map(|&(first, count, link)| {
                Value::List(vec![key(first), Value::Integer(count), Value::Link(link)])
            })
            .collect(),
    )
}

fn index(children: &[(i64, Cid<Bdasl>)]) -> Value {
    record(
        "vc.cov.fs.x1.file",
        "children",
        children
            .iter()
            .map(|&(length, link)| Value::List(vec![Value::Integer(length), Value::Link(link)]))
            .collect(),
    )
}

fn edge(cid: Cid<Bdasl>, kind: Kind) -> Edge {
    Edge { cid, kind }
}

fn assert_edges(profile: Profile, name: Cid<Bdasl>, bytes: &[u8], kind: Kind, edges: &[Edge]) {
    let block = closure::decode(profile, Some(kind), name, bytes).unwrap();
    assert_eq!(block.kind(), kind);
    assert_eq!(block.strong_links(), edges);
    assert_eq!(
        closure::shape(profile, name, bytes).unwrap(),
        (kind, edges.to_vec())
    );
    assert_eq!(
        closure::links(name, bytes).unwrap(),
        edges.iter().map(|edge| edge.cid).collect::<Vec<_>>()
    );
}

fn assert_malformed(result: Result<DecodedBlock<'_>, Error>, name: Cid<Bdasl>, case: &str) {
    let error = result.err();
    assert!(
        matches!(error, Some(Error::Malformed { cid, .. }) if cid == name),
        "{case}: {error:?}"
    );
}

#[test]
fn the_cid_codec_not_the_payload_selects_raw_or_record() {
    let profile = Profile::new(8, 1).unwrap();
    let target = cid(Codec::Raw, &[0; 256]);
    let bytes = index(&[(256, target); 2]).encode().unwrap();
    let raw = cid(Codec::Raw, &bytes);
    let structured = cid(Codec::Drisl, &bytes);
    assert_eq!(raw.digest(), structured.digest());

    let decoded = closure::decode(profile, None, raw, &bytes).unwrap();
    assert!(matches!(decoded.record(), Record::Raw(payload) if *payload == bytes.as_slice()));
    assert_edges(profile, raw, &bytes, Kind::Raw, &[]);
    assert_edges(
        profile,
        structured,
        &bytes,
        Kind::Index,
        &[edge(target, Kind::Raw); 2],
    );
    for (name, expected) in [(raw, Kind::Index), (structured, Kind::Map)] {
        assert_malformed(
            closure::decode(profile, Some(expected), name, &bytes),
            name,
            "known kind differs from what the caller expected",
        );
    }
}

#[test]
fn link_extraction_does_not_authenticate_bytes_but_decoding_does() {
    let profile = small();
    let target = cid(Codec::Raw, &[0; 16]);
    let bytes = index(&[(16, target), (16, target)]).encode().unwrap();
    for (codec, payload, links) in [
        (Codec::Raw, b"wrong block".as_slice(), vec![]),
        (Codec::Drisl, bytes.as_slice(), vec![target, target]),
    ] {
        let name = cid(codec, b"different bytes");
        assert_eq!(closure::links(name, payload).unwrap(), links);
        assert!(matches!(
            closure::decode(profile, None, name, payload),
            Err(Error::HashMismatch { cid }) if cid == name
        ));
        assert!(matches!(
            closure::shape(profile, name, payload),
            Err(Error::HashMismatch { cid }) if cid == name
        ));
    }
}

#[test]
fn leaf_preserves_entry_payloads_and_only_the_cid_fields_are_strong_links() {
    let profile = small();
    let flat = cid(Codec::Raw, &[0; 16]);
    let manifest = cid(Codec::Drisl, b"not fetched");
    let directory = cid(Codec::Drisl, &leaf(&[]).encode().unwrap());
    let executable = Entry::File {
        executable: true,
        content: Content {
            size: 16,
            link: FileLink::try_from(flat).unwrap(),
        },
    };
    let file = Entry::File {
        executable: false,
        content: Content {
            size: 17,
            link: FileLink::try_from(manifest).unwrap(),
        },
    };
    let expected = [
        ("a", executable.clone()),
        ("b", Entry::symlink(Bytes::from_static(b"../\xff"))),
        ("c", Entry::Directory { root: directory }),
        ("d", file),
        ("e", executable),
    ];
    let wire: Vec<_> = expected
        .iter()
        .map(|(name, entry)| (name.as_bytes(), entry.to_value()))
        .collect();
    let bytes = leaf(&wire).encode().unwrap();
    let name = cid(Codec::Drisl, &bytes);
    let block = closure::decode(profile, None, name, &bytes).unwrap();
    let Record::MapLeaf(entries) = block.record() else {
        panic!("expected a typed map leaf");
    };
    assert_eq!(
        entries.as_slice(),
        &expected.map(|(path, entry)| (Path::parse(path).unwrap(), Some(entry)))
    );
    assert_edges(
        profile,
        name,
        &bytes,
        Kind::Map,
        &[
            edge(flat, Kind::Raw),
            edge(directory, Kind::Map),
            edge(manifest, Kind::Index),
            edge(flat, Kind::Raw),
        ],
    );
}

#[test]
fn locally_valid_map_nodes_still_need_their_traversal_context() {
    let profile = small();
    let cas = MemoryCas::default().into_dyn();
    let empty = Tree::empty(cas.clone(), profile).unwrap().root();
    let path = Path::parse("dir/child").unwrap();
    let bytes = leaf(&[(path.key(), Value::Null)]).encode().unwrap();
    let name = cid(Codec::Drisl, &bytes);
    let block = closure::decode(profile, Some(Kind::Map), name, &bytes).unwrap();
    let Record::MapLeaf(entries) = block.record() else {
        panic!("expected a typed map leaf");
    };
    assert_eq!(entries.as_slice(), [(path.clone(), None)]);
    assert_edges(profile, name, &bytes, Kind::Map, &[]);

    cas.put(bytes.into()).unwrap();
    let delta = Delta {
        profile,
        basis: empty,
        result: empty,
        changes: name,
    };
    let edits = delta
        .edits(cas.clone())
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(edits, [(path.clone(), Edit::Remove)]);
    assert!(matches!(
        Tree::open(cas.clone(), profile, name).list(&Path::root(), None, 1),
        Err(Error::MalformedEntry { .. })
    ));

    let bytes = branch(&[(path.key(), 7, empty)]).encode().unwrap();
    let name = cid(Codec::Drisl, &bytes);
    let block = closure::decode(profile, Some(Kind::Map), name, &bytes).unwrap();
    let Record::MapBranch(children) = block.record() else {
        panic!("expected a typed map branch");
    };
    let [child] = children.as_slice() else {
        panic!("expected one child");
    };
    assert_eq!(
        (&child.first_key, child.count, child.cid),
        (&path, 7, empty)
    );
    assert_edges(profile, name, &bytes, Kind::Map, &[edge(empty, Kind::Map)]);
    cas.put(bytes.into()).unwrap();
    assert!(matches!(
        Tree::open(cas, profile, name).verify(),
        Err(Error::Map { .. })
    ));
}

#[test]
fn a_single_child_index_can_be_a_canonical_tail_but_not_a_file_root() {
    let profile = small();
    let cas = MemoryCas::default();
    let chunk = cid(Codec::Raw, &[0; 16]);
    let tail_chunk = cid(Codec::Raw, &[0]);
    let content = file::store(&cas, profile, &[0; 33]).unwrap();
    let root = content.link.cid();
    let root_bytes = cas.get(&Cid32::from(root)).unwrap().unwrap();
    let tail_bytes = index(&[(1, tail_chunk)]).encode().unwrap();
    let tail = cid(Codec::Drisl, &tail_bytes);
    let full = cid(Codec::Drisl, &index(&[(16, chunk); 2]).encode().unwrap());
    let decoded = closure::decode(profile, None, root, &root_bytes).unwrap();
    let Record::Index(children) = decoded.record() else {
        panic!("expected a typed index");
    };
    assert_eq!(
        children
            .iter()
            .map(|entry| (entry.length, entry.link))
            .collect::<Vec<_>>(),
        [
            (32, FileLink::try_from(full).unwrap()),
            (1, FileLink::try_from(tail).unwrap()),
        ]
    );
    assert_edges(
        profile,
        root,
        &root_bytes,
        Kind::Index,
        &[edge(full, Kind::Index), edge(tail, Kind::Index)],
    );
    assert_edges(
        profile,
        tail,
        &tail_bytes,
        Kind::Index,
        &[edge(tail_chunk, Kind::Raw)],
    );
    file::verify(&cas, profile, content).unwrap();
    assert!(matches!(
        file::resolve(&cas, profile, FileLink::try_from(tail).unwrap()),
        Err(Error::Malformed { cid, .. }) if cid == tail
    ));
}

#[test]
fn delta_preserves_semantic_roles_and_emits_repeated_edges_in_wire_order() {
    let profile = small();
    let basis = cid(Codec::Drisl, b"basis");
    let result = cid(Codec::Drisl, b"result");
    let delta = Delta {
        profile,
        basis,
        result,
        changes: result,
    };
    let bytes = delta.encode();
    let name = delta.cid();
    let block = closure::decode(profile, Some(Kind::Delta), name, &bytes).unwrap();
    assert!(matches!(block.record(), Record::Delta(value) if *value == delta));
    assert_edges(
        profile,
        name,
        &bytes,
        Kind::Delta,
        &[
            edge(result, Kind::Map),
            edge(basis, Kind::Map),
            edge(result, Kind::Map),
        ],
    );
    assert!(matches!(
        closure::decode(Profile::CANDIDATE, Some(Kind::Delta), name, &bytes),
        Err(Error::ProfileMismatch { expected: Profile::CANDIDATE, found }) if found == profile
    ));
}

#[test]
fn extractable_records_can_fail_local_canonical_checks() {
    let profile = small();
    let raw = cid(Codec::Raw, b"raw");
    let map = cid(Codec::Drisl, b"map");
    let keys: Vec<_> = (0..1025)
        .map(|number| format!("{number:04}").into_bytes())
        .collect();
    let wide_leaf: Vec<_> = keys
        .iter()
        .map(|key| (key.as_slice(), Value::Null))
        .collect();
    let wide_branch: Vec<_> = keys.iter().map(|key| (key.as_slice(), 1, map)).collect();
    for (case, value, links) in [
        ("empty index", index(&[]), vec![]),
        (
            "too many index children",
            index(&[(16, raw); 3]),
            vec![raw; 3],
        ),
        (
            "short nonfinal chunk",
            index(&[(15, raw), (2, raw)]),
            vec![raw; 2],
        ),
        (
            "oversized final chunk",
            index(&[(16, raw), (17, raw)]),
            vec![raw; 2],
        ),
        (
            "mixed index child kinds",
            index(&[(16, raw), (1, map)]),
            vec![raw, map],
        ),
        (
            "nonfinal index child length is not a full level span",
            index(&[(31, map), (1, map)]),
            vec![map; 2],
        ),
        (
            "index length sum outside i64",
            index(&[(1 << 62, map); 2]),
            vec![map; 2],
        ),
        ("too many leaf entries", leaf(&wide_leaf), vec![]),
        (
            "too many branch children",
            branch(&wide_branch),
            vec![map; 1025],
        ),
        (
            "branch count overflow",
            branch(&[(b"a", i64::MAX, map), (b"b", i64::MAX, map), (b"c", 2, map)]),
            vec![map; 3],
        ),
        (
            "unordered branch keys",
            branch(&[(b"b", 1, map), (b"a", 1, map)]),
            vec![map; 2],
        ),
        (
            "duplicate leaf keys",
            leaf(&[(b"a", Value::Null), (b"a", Value::Null)]),
            vec![],
        ),
    ] {
        let bytes = value.encode().unwrap();
        let name = cid(Codec::Drisl, &bytes);
        assert_eq!(closure::links(name, &bytes).unwrap(), links, "{case}");
        assert_malformed(closure::decode(profile, None, name, &bytes), name, case);
        assert!(
            matches!(
                closure::shape(profile, name, &bytes),
                Err(Error::Malformed { .. })
            ),
            "{case}"
        );
    }

    let bytes = [0; 17];
    let name = cid(Codec::Raw, &bytes);
    assert!(closure::links(name, &bytes).unwrap().is_empty());
    assert_malformed(
        closure::decode(profile, Some(Kind::Raw), name, &bytes),
        name,
        "raw block over the profile limit",
    );
    assert_edges(Profile::CANDIDATE, name, &bytes, Kind::Raw, &[]);
}

#[test]
fn unknown_type_is_not_a_known_kind_mismatch_or_bad_drisl() {
    let profile = small();
    let target = cid(Codec::Raw, b"target");
    let unknown = "vc.cov.fs.x2.index";
    let bytes = record(unknown, "children", vec![Value::Link(target)])
        .encode()
        .unwrap();
    let name = cid(Codec::Drisl, &bytes);
    assert_eq!(closure::links(name, &bytes).unwrap(), [target]);
    assert!(matches!(
        closure::decode(profile, Some(Kind::Index), name, &bytes),
        Err(Error::Unsupported { what: "record type", found }) if found == unknown
    ));

    let mut bytes = leaf(&[]).encode().unwrap();
    assert_eq!(bytes.pop(), Some(0x80));
    bytes.extend([0x98, 0]);
    let name = cid(Codec::Drisl, &bytes);
    assert!(matches!(
        closure::links(name, &bytes),
        Err(Error::Malformed { .. })
    ));
    assert_malformed(
        closure::decode(profile, None, name, &bytes),
        name,
        "nonminimal DRISL array length",
    );
}

//! What a reader must reject: names, entries, files, delta records and
//! change maps that are malformed or not canonical, each with its class of
//! error, and a few valid ones as controls.
//!
//! The cases are built here, checked against this crate, and written to
//! `tests/golden/invalid.golden.json` so that another implementation can
//! check its reader against the same bytes. Run with `COVALENCE_FS_BLESS=1`
//! to write the file after a deliberate change.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::{self as prolly, Map};
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, Put, ready};
use covalence_cas_vfs::{
    Delta, Entry, Error, FileLink, Invalid, Path, Profile, Tree, apply, file, is_name,
};
use covalence_lib_cid::{Bdasl, Cid, Cid32, Codec, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use serde_json::{Value as Json, json};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A store that remembers every block put, and can lose or corrupt one.
#[derive(Default)]
struct Blocks {
    cas: MemoryCas,
    put: Mutex<BTreeMap<Cid<Bdasl>, Bytes>>,
    lost: Mutex<HashSet<[u8; 32]>>,
    corrupt: Mutex<HashMap<[u8; 32], Bytes>>,
}

impl Blocks {
    fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Store a raw block.
    fn raw(&self, bytes: &[u8]) -> Cid<Bdasl> {
        self.block(Codec::Raw, bytes.to_vec())
    }

    /// Store a record.
    fn record(&self, value: &Value) -> Cid<Bdasl> {
        self.block(Codec::Drisl, value.encode().unwrap())
    }

    fn block(&self, codec: Codec, bytes: Vec<u8>) -> Cid<Bdasl> {
        let cid = Cid::<Bdasl>::of(codec, HashFn::Blake3, &bytes);
        let _: Cid32 = self.cas.put(bytes.clone().into()).unwrap();
        self.put.lock().unwrap().insert(cid, bytes.into());
        cid
    }

    /// Make the store answer that it lacks `cid`.
    fn lose(&self, cid: Cid<Bdasl>) {
        self.lost.lock().unwrap().insert(*cid.digest());
    }

    /// Make the store answer `bytes` for `cid`.
    fn corrupt(&self, cid: Cid<Bdasl>, bytes: &[u8]) {
        let bytes = Bytes::copy_from_slice(bytes);
        self.corrupt.lock().unwrap().insert(*cid.digest(), bytes);
    }

    /// The blocks a reader of this store sees, by CID.
    fn json(&self) -> Json {
        let (lost, corrupt) = (self.lost.lock().unwrap(), self.corrupt.lock().unwrap());
        let mut blocks = serde_json::Map::new();
        for (cid, bytes) in self.put.lock().unwrap().iter() {
            if lost.contains(cid.digest()) {
                continue;
            }
            let bytes = corrupt.get(cid.digest()).unwrap_or(bytes);
            blocks.insert(cid.to_string(), hex(bytes).into());
        }
        blocks.into()
    }
}

impl Get for Blocks {
    fn get_unchecked(&self, key: &Cid32) -> Result<Option<Bytes>, CasError> {
        let Some(blake3) = key.raw_blake3() else {
            return Ok(None);
        };
        if self.lost.lock().unwrap().contains(blake3.digest()) {
            return Ok(None);
        }
        if let Some(bytes) = self.corrupt.lock().unwrap().get(blake3.digest()) {
            return Ok(Some(bytes.clone()));
        }
        self.cas.get_unchecked(key)
    }
}

impl AsyncGet for Blocks {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid32) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Blocks {
    fn put(&self, bytes: Bytes) -> Result<Cid32, CasError> {
        // Blocks the crate stores are records unless they are file chunks;
        // which, the cases below do not depend on: they name blocks by the
        // links that reach them.
        let key = self.cas.put(bytes.clone())?;
        let mut put = self.put.lock().unwrap();
        let raw = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, &bytes);
        let known = put.contains_key(&raw) || put.contains_key(&raw.with_codec(Codec::Drisl));
        if !known {
            let record = Value::decode(&bytes).is_ok_and(|value| matches!(value, Value::Map(_)));
            let codec = if record { Codec::Drisl } else { Codec::Raw };
            put.insert(raw.with_codec(codec), bytes);
        }
        Ok(key)
    }
}

impl AsyncPut for Blocks {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid32> {
        ready(self.put(bytes))
    }
}

impl Cas for Blocks {}

/// The class of an error, as the golden file names it.
fn class(error: &Error) -> String {
    let class = match error {
        Error::Name { .. } => "name",
        Error::Entry { .. } | Error::MalformedEntry { .. } => "entry",
        Error::Malformed { .. } => "malformed",
        Error::Unsupported { .. } => "unsupported",
        Error::Missing { .. } => "missing",
        Error::Cas { .. } => "hash",
        Error::Map { source } => match source {
            prolly::Error::Missing { .. } => "missing",
            prolly::Error::Cas { .. } => "hash",
            prolly::Error::Malformed { .. } => "map",
            other => panic!("unexpected map error {other}"),
        },
        Error::ProfileMismatch { .. } => "profile-mismatch",
        Error::BasisMismatch { .. } => "basis-mismatch",
        Error::ResultMismatch { .. } => "result-mismatch",
        Error::MalformedChange { .. } => "malformed-change",
        Error::InvalidDelta { reason, .. } => match reason {
            Invalid::EditBelowEdit => "invalid-delta:edit-below-edit",
            Invalid::MissingParent => "invalid-delta:missing-parent",
            Invalid::ParentNotDirectory => "invalid-delta:parent-not-directory",
            Invalid::RemoveAbsent => "invalid-delta:remove-absent",
            Invalid::SetEqual => "invalid-delta:set-equal",
            Invalid::SetDirectoryOverDirectory => "invalid-delta:set-directory-over-directory",
            other => panic!("unexpected reason {other:?}"),
        },
        other => panic!("unexpected error {other}"),
    };
    class.to_owned()
}

fn outcome<T>(result: Result<T, Error>) -> String {
    result.map_or_else(|error| class(&error), |_| "ok".to_owned())
}

/// 16-byte chunks and four children to an index node.
fn small() -> Profile {
    Profile::new(4, 2).unwrap()
}

fn int(value: i64) -> Value {
    Value::Integer(value)
}

fn list<const N: usize>(items: [Value; N]) -> Value {
    Value::List(items.into())
}

fn record<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::Map(fields.map(|(key, value)| (key.to_owned(), value)).into())
}

/// An index node over `children`, each a length and a link.
fn index(children: &[(i64, Cid<Bdasl>)]) -> Value {
    let children = children
        .iter()
        .map(|&(length, link)| list([int(length), Value::Link(link)]));
    record([
        ("$type", Value::String("vc.cov.fs.x1.file".into())),
        ("children", Value::List(children.collect())),
    ])
}

#[derive(Default)]
struct Cases(Vec<Json>);

impl Cases {
    /// Record a case, after checking that this crate gives `expected`.
    fn push(&mut self, what: &str, name: &str, expected: &str, actual: String, mut inputs: Json) {
        assert_eq!(actual, expected, "{what}: {name}");
        let case = inputs.as_object_mut().unwrap();
        case.insert("what".into(), what.into());
        case.insert("name".into(), name.into());
        case.insert("expect".into(), expected.into());
        self.0.push(inputs);
    }
}

fn names(cases: &mut Cases) {
    let long = [b'n'; 256];
    let valid: [&[u8]; 7] = [
        b"a",
        b"...",
        b".a",
        b"a b",
        b"\x01",
        b"caf\xe9-\xff",
        &long[..255],
    ];
    let invalid: [&[u8]; 8] = [b"", b".", b"..", b"a/b", b"/", b"a\0b", b"\0", &long];
    for (names, expected) in [(&valid[..], "ok"), (&invalid[..], "name")] {
        for name in names {
            let actual = if is_name(name) { "ok" } else { "name" };
            let shown = format!(
                "{} bytes starting {:?}",
                name.len(),
                Bytes::copy_from_slice(&name[..name.len().min(8)])
            );
            cases.push(
                "name",
                &shown,
                expected,
                actual.into(),
                json!({"hex": hex(name)}),
            );
        }
    }
}

fn entries(cases: &mut Cases) {
    let profile = small();
    let raw = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"content");
    let node = raw.with_codec(Codec::Drisl);
    let sha = Cid::<Bdasl>::of(Codec::Raw, HashFn::Sha256, b"content");
    let empty = Value::Link(Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b""));
    let (raw, node, sha) = (Value::Link(raw), Value::Link(node), Value::Link(sha));
    let target = |len: usize| Value::Bytes(vec![b't'; len].into());
    let all: Vec<(&str, &str, Value)> = vec![
        (
            "a file of one chunk",
            "ok",
            list([int(0), raw.clone(), int(16)]),
        ),
        (
            "an empty executable",
            "ok",
            list([int(1), empty.clone(), int(0)]),
        ),
        (
            "a file of more than one chunk",
            "ok",
            list([int(0), node.clone(), int(17)]),
        ),
        (
            "the largest size",
            "ok",
            list([int(1), node.clone(), int(i64::MAX)]),
        ),
        (
            "a link with a one-byte target",
            "ok",
            list([int(2), target(1)]),
        ),
        (
            "a link with a 4095-byte target",
            "ok",
            list([int(2), target(4095)]),
        ),
        (
            "a link whose target is not UTF-8",
            "ok",
            list([int(2), Value::Bytes(Bytes::from_static(b"\xff/.."))]),
        ),
        ("a directory", "ok", list([int(3), node.clone()])),
        ("not a list", "entry", int(0)),
        (
            "null, which is an edit and not an entry",
            "entry",
            Value::Null,
        ),
        ("an empty list", "entry", list([])),
        (
            "a file without a size",
            "entry",
            list([int(0), raw.clone()]),
        ),
        (
            "a file with an extra item",
            "entry",
            list([int(0), raw.clone(), int(1), int(0)]),
        ),
        (
            "a directory with a size",
            "entry",
            list([int(3), node.clone(), int(0)]),
        ),
        (
            "an unknown kind",
            "entry",
            list([int(4), raw.clone(), int(1)]),
        ),
        (
            "a negative kind",
            "entry",
            list([int(-1), raw.clone(), int(1)]),
        ),
        (
            "a kind that is a string",
            "entry",
            list([Value::String("file".into()), raw.clone(), int(1)]),
        ),
        (
            "a negative size",
            "entry",
            list([int(0), raw.clone(), int(-1)]),
        ),
        (
            "a raw link for more than one chunk",
            "entry",
            list([int(0), raw.clone(), int(17)]),
        ),
        (
            "an index link for one chunk",
            "entry",
            list([int(0), node.clone(), int(16)]),
        ),
        (
            "an index link for an empty file",
            "entry",
            list([int(0), node.clone(), int(0)]),
        ),
        (
            "an empty file that links to a block that is not the empty one",
            "entry",
            list([int(0), raw.clone(), int(0)]),
        ),
        (
            "a boolean where an entry belongs",
            "entry",
            Value::Bool(true),
        ),
        (
            "a negative integer where an entry belongs",
            "entry",
            int(-1),
        ),
        (
            "a SHA-256 link",
            "entry",
            list([int(0), sha.clone(), int(1)]),
        ),
        (
            "a link given as bytes",
            "entry",
            list([
                int(0),
                Value::Bytes(Bytes::from_static(b"\x01\x55\x1e\x20")),
                int(1),
            ]),
        ),
        (
            "a size that is a string",
            "entry",
            list([int(0), raw.clone(), Value::String("1".into())]),
        ),
        ("an empty target", "entry", list([int(2), target(0)])),
        ("a 4096-byte target", "entry", list([int(2), target(4096)])),
        (
            "a target with a zero byte",
            "entry",
            list([int(2), Value::Bytes(Bytes::from_static(b"a\0b"))]),
        ),
        (
            "a target that is a string",
            "entry",
            list([int(2), Value::String("target".into())]),
        ),
        (
            "a directory with a raw link",
            "entry",
            list([int(3), raw.clone()]),
        ),
        (
            "a directory with a SHA-256 link",
            "entry",
            list([int(3), sha.clone()]),
        ),
    ];
    for (name, expected, value) in all {
        let actual = outcome(Entry::from_value(profile, &value));
        let inputs = json!({"profile": profile.to_string(), "hex": hex(&value.encode().unwrap())});
        cases.push("entry", name, expected, actual, inputs);
    }
}

/// A file case: what `build` stores, read as a file of `size` bytes.
fn file_case(
    cases: &mut Cases,
    name: &str,
    expected: &str,
    size: u64,
    build: impl FnOnce(&Blocks) -> Cid<Bdasl>,
) {
    let (profile, blocks) = (small(), Blocks::new());
    let cid = build(&blocks);
    let link = FileLink::try_from(cid).unwrap();
    let content = covalence_cas_vfs::Content { link, size };
    let actual = outcome(file::verify(&*blocks, profile, content));
    let read = file::read_all(&*blocks, profile, content);
    assert_eq!(
        outcome(read),
        actual,
        "file: {name}: a full read and a check disagree"
    );
    let inputs = json!({
        "profile": profile.to_string(),
        "link": link.to_string(),
        "size": size,
        "blocks": blocks.json(),
    });
    cases.push("file", name, expected, actual, inputs);
}

fn files(cases: &mut Cases) {
    let data: Vec<u8> = (0..80).collect();
    let stored = |size: usize| {
        let data = data.clone();
        move |blocks: &Blocks| {
            file::store(blocks, small(), &data[..size])
                .unwrap()
                .link
                .cid()
        }
    };
    for size in [0, 16, 17, 64, 65] {
        file_case(
            cases,
            &format!("{size} bytes, as stored"),
            "ok",
            size as u64,
            stored(size),
        );
    }
    file_case(
        cases,
        "no bytes, linked to a block that is not the empty one",
        "entry",
        0,
        |b| b.raw(&data[..1]),
    );
    file_case(
        cases,
        "a map node where an index node belongs",
        "malformed",
        20,
        |b| {
            b.record(&record([
                ("$type", Value::String("vc.cov.prolly.leaf".into())),
                ("entries", Value::List(vec![])),
            ]))
        },
    );
    file_case(cases, "17 bytes in one raw block", "entry", 17, |b| {
        b.raw(&data[..17])
    });
    file_case(cases, "16 bytes under an index node", "entry", 16, |b| {
        let chunks = [(8, b.raw(&data[..8])), (8, b.raw(&data[8..16]))];
        b.record(&index(&chunks))
    });
    file_case(
        cases,
        "a raw block shorter than the size",
        "malformed",
        16,
        |b| b.raw(&data[..15]),
    );
    file_case(
        cases,
        "a raw block longer than the size",
        "malformed",
        15,
        |b| b.raw(&data[..16]),
    );
    file_case(cases, "17 bytes cut as 8, 8 and 1", "malformed", 17, |b| {
        let chunks = [
            (8, b.raw(&data[..8])),
            (8, b.raw(&data[8..16])),
            (1, b.raw(&data[16..17])),
        ];
        b.record(&index(&chunks))
    });
    file_case(cases, "17 bytes cut as 1 and 16", "malformed", 17, |b| {
        b.record(&index(&[(1, b.raw(&data[..1])), (16, b.raw(&data[1..17]))]))
    });
    file_case(
        cases,
        "an index that holds less than the size",
        "malformed",
        18,
        |b| {
            b.record(&index(&[
                (16, b.raw(&data[..16])),
                (1, b.raw(&data[16..17])),
            ]))
        },
    );
    file_case(
        cases,
        "an index that holds more than the size",
        "malformed",
        17,
        |b| {
            b.record(&index(&[
                (16, b.raw(&data[..16])),
                (2, b.raw(&data[16..18])),
            ]))
        },
    );
    file_case(
        cases,
        "a chunk shorter than its parent records",
        "malformed",
        20,
        |b| {
            b.record(&index(&[
                (16, b.raw(&data[..16])),
                (4, b.raw(&data[16..19])),
            ]))
        },
    );
    file_case(
        cases,
        "a chunk longer than its parent records",
        "malformed",
        20,
        |b| {
            b.record(&index(&[
                (16, b.raw(&data[..16])),
                (4, b.raw(&data[16..21])),
            ]))
        },
    );
    file_case(
        cases,
        "a level-1 node that links to a record",
        "malformed",
        20,
        |b| {
            let chunk = b.raw(&data[16..20]).with_codec(Codec::Drisl);
            b.record(&index(&[(16, b.raw(&data[..16])), (4, chunk)]))
        },
    );
    file_case(
        cases,
        "a root with one child, over a node that would do",
        "malformed",
        20,
        |b| {
            let node = b.record(&index(&[
                (16, b.raw(&data[..16])),
                (4, b.raw(&data[16..20])),
            ]));
            b.record(&index(&[(20, node)]))
        },
    );
    file_case(
        cases,
        "a level-2 node that links to chunks",
        "malformed",
        65,
        |b| {
            let chunks: Vec<_> = data[..65]
                .chunks(16)
                .map(|chunk| (chunk.len() as i64, b.raw(chunk)))
                .collect();
            // Five children: one too many for a level-1 node, and raw links
            // where a level-2 node has records.
            b.record(&index(&chunks))
        },
    );
    file_case(cases, "a length of zero", "malformed", 20, |b| {
        b.record(&index(&[
            (16, b.raw(&data[..16])),
            (4, b.raw(&data[16..20])),
            (0, b.raw(b"")),
        ]))
    });
    file_case(
        cases,
        "an index node with another field",
        "malformed",
        20,
        |b| {
            let Value::Map(mut node) =
                index(&[(16, b.raw(&data[..16])), (4, b.raw(&data[16..20]))])
            else {
                unreachable!()
            };
            node.insert("size".into(), int(20));
            b.record(&Value::Map(node))
        },
    );
    file_case(
        cases,
        "an index node without children",
        "malformed",
        20,
        |b| {
            b.record(&record([(
                "$type",
                Value::String("vc.cov.fs.x1.file".into()),
            )]))
        },
    );
    file_case(
        cases,
        "a child that is not a list of two",
        "malformed",
        20,
        |b| {
            let chunk = Value::Link(b.raw(&data[..16]));
            let children = Value::List(vec![
                list([int(16), chunk.clone(), int(0)]),
                list([int(4), chunk]),
            ]);
            b.record(&record([
                ("$type", Value::String("vc.cov.fs.x1.file".into())),
                ("children", children),
            ]))
        },
    );
    file_case(
        cases,
        "a record of a type this format does not define",
        "unsupported",
        20,
        |b| {
            let Value::Map(mut node) =
                index(&[(16, b.raw(&data[..16])), (4, b.raw(&data[16..20]))])
            else {
                unreachable!()
            };
            node.insert("$type".into(), Value::String("vc.cov.fs.x2.file".into()));
            b.record(&Value::Map(node))
        },
    );
    file_case(cases, "a record without a type", "malformed", 20, |b| {
        b.record(&record([("children", Value::List(vec![]))]))
    });
    file_case(
        cases,
        "a DRISL list where a node should be",
        "malformed",
        20,
        |b| b.block(Codec::Drisl, list([int(1)]).encode().unwrap()),
    );
    file_case(
        cases,
        "bytes that are not DRISL: map keys out of order",
        "malformed",
        20,
        |b| {
            // {"children": [], "$type": "vc.cov.fs.x1.file"}: the longer key first.
            let mut bytes = vec![0xa2, 0x68];
            bytes.extend_from_slice(b"children");
            bytes.extend_from_slice(&[0x80, 0x65]);
            bytes.extend_from_slice(b"$type");
            bytes.push(0x71);
            bytes.extend_from_slice(b"vc.cov.fs.x1.file");
            b.block(Codec::Drisl, bytes)
        },
    );
    file_case(cases, "a missing chunk", "missing", 20, |b| {
        let last = b.raw(&data[16..20]);
        b.lose(last);
        b.record(&index(&[(16, b.raw(&data[..16])), (4, last)]))
    });
    file_case(cases, "a missing index node", "missing", 65, |b| {
        let link = file::store(b, small(), &data[..65]).unwrap().link.cid();
        let root = Value::decode(&b.put.lock().unwrap()[&link]).unwrap();
        b.lose(root.links().next().unwrap());
        link
    });
    file_case(
        cases,
        "a chunk whose bytes do not hash to its link",
        "hash",
        20,
        |b| {
            let last = b.raw(&data[16..20]);
            b.corrupt(last, b"evil");
            b.record(&index(&[(16, b.raw(&data[..16])), (4, last)]))
        },
    );
}

fn delta_records(cases: &mut Cases) {
    let link = |text: &[u8]| Value::Link(Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, text));
    let raw = Value::Link(Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"changes"));
    let fields = |profile: &str, kind: &str| {
        BTreeMap::from([
            ("$type".to_owned(), Value::String(kind.into())),
            ("profile".to_owned(), Value::String(profile.into())),
            ("basisTree".to_owned(), link(b"basis")),
            ("resultTree".to_owned(), link(b"result")),
            ("changes".to_owned(), link(b"changes")),
        ])
    };
    let good = || fields("vc.cov.fs.x1.source.c20.f10", "vc.cov.fs.x1.delta");
    let with = |edit: &dyn Fn(&mut BTreeMap<String, Value>)| {
        let mut record = good();
        edit(&mut record);
        Value::Map(record)
    };
    let all: Vec<(&str, &str, Value)> = vec![
        ("a delta record", "ok", Value::Map(good())),
        (
            "a delta of a comparison profile",
            "ok",
            Value::Map(fields("vc.cov.fs.x1.source.c4.f2", "vc.cov.fs.x1.delta")),
        ),
        (
            "a record of a type this format does not define",
            "unsupported",
            Value::Map(fields("vc.cov.fs.x1.source.c20.f10", "vc.cov.fs.x2.delta")),
        ),
        (
            "a file index node where a delta record belongs",
            "malformed",
            index(&[(16, Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"chunk"))]),
        ),
        (
            "a map node where a delta record belongs",
            "malformed",
            record([
                ("$type", Value::String("vc.cov.prolly.leaf".into())),
                ("entries", Value::List(vec![])),
            ]),
        ),
        (
            "a profile of another generation",
            "unsupported",
            Value::Map(fields("vc.cov.fs.v1.source.c20.f10", "vc.cov.fs.x1.delta")),
        ),
        (
            "a profile without a fan-out",
            "unsupported",
            Value::Map(fields("vc.cov.fs.x1.source.c20", "vc.cov.fs.x1.delta")),
        ),
        (
            "a profile with a leading zero",
            "unsupported",
            Value::Map(fields("vc.cov.fs.x1.source.c020.f10", "vc.cov.fs.x1.delta")),
        ),
        (
            "a profile with a chunk size out of range",
            "unsupported",
            Value::Map(fields("vc.cov.fs.x1.source.c31.f10", "vc.cov.fs.x1.delta")),
        ),
        (
            "a profile with a fan-out of one",
            "unsupported",
            Value::Map(fields("vc.cov.fs.x1.source.c20.f0", "vc.cov.fs.x1.delta")),
        ),
        (
            "no type",
            "malformed",
            with(&|record| drop(record.remove("$type"))),
        ),
        (
            "no profile",
            "malformed",
            with(&|record| drop(record.remove("profile"))),
        ),
        (
            "no basis",
            "malformed",
            with(&|record| drop(record.remove("basisTree"))),
        ),
        (
            "no result",
            "malformed",
            with(&|record| drop(record.remove("resultTree"))),
        ),
        (
            "no changes",
            "malformed",
            with(&|record| drop(record.remove("changes"))),
        ),
        (
            "another field",
            "malformed",
            with(&|record| drop(record.insert("cut".into(), int(1)))),
        ),
        (
            "changes that link to a raw block",
            "malformed",
            with(&|record| drop(record.insert("changes".into(), raw.clone()))),
        ),
        (
            "a basis given as bytes",
            "malformed",
            with(&|record| drop(record.insert("basisTree".into(), Value::Bytes(Bytes::new())))),
        ),
        (
            "a profile that is not a string",
            "malformed",
            with(&|record| drop(record.insert("profile".into(), int(1)))),
        ),
        ("a list", "malformed", list([int(1)])),
    ];
    for (name, expected, value) in all {
        let bytes = value.encode().unwrap();
        let decoded = Delta::decode(&bytes);
        if let Ok(delta) = &decoded {
            assert_eq!(delta.encode(), bytes, "{name}");
        }
        cases.push(
            "delta",
            name,
            expected,
            outcome(decoded),
            json!({"hex": hex(&bytes)}),
        );
    }
}

/// The basis of the replay cases:
///
/// ```text
/// dir/        a directory
/// dir/inner/  an empty directory
/// dir/x       a file, "x"
/// file        a file, "f"
/// link        a symbolic link to "file"
/// ```
fn basis(blocks: &Arc<Blocks>) -> Tree {
    let cas: Arc<dyn Cas> = blocks.clone();
    let tree = Tree::empty(cas, small()).unwrap();
    let path = |text: &str| Path::parse(text).unwrap();
    tree.write(&path("dir/x"), b"x", false)
        .unwrap()
        .make_directory(&path("dir/inner"))
        .unwrap()
        .write(&path("file"), b"f", false)
        .unwrap()
        .insert(&path("link"), Entry::symlink("file"))
        .unwrap()
}

/// What a replay case changes from the valid one.
#[derive(Default)]
struct Replay {
    /// The profile the reader has for the basis, if not the delta's.
    reader: Option<Profile>,
    /// The basis the delta declares, if not the tree's root.
    declared_basis: Option<Cid<Bdasl>>,
    /// The result the delta declares, if not what the edits build.
    declared_result: Option<Cid<Bdasl>>,
    /// A block to lose once everything is stored.
    lose: Option<fn(&Tree, &Delta) -> Cid<Bdasl>>,
}

/// A replay case: the change map `changes` builds, applied to the basis.
fn replay_case(
    cases: &mut Cases,
    name: &str,
    expected: &str,
    replay: Replay,
    changes: impl FnOnce(&Arc<Blocks>, &Tree) -> Cid<Bdasl>,
) {
    let blocks = Blocks::new();
    let tree = basis(&blocks);
    let changes = changes(&blocks, &tree);
    // The result the edits build, where they can be replayed at all.
    let honest = Delta {
        profile: small(),
        basis: tree.root(),
        result: tree.root(),
        changes,
    };
    let built = match apply(&tree, &honest) {
        Err(Error::ResultMismatch { found, .. }) => found,
        _ => tree.root(),
    };
    let delta = Delta {
        basis: replay.declared_basis.unwrap_or(tree.root()),
        result: replay.declared_result.unwrap_or(built),
        ..honest
    };
    let cid = blocks.record(&Value::decode(&delta.encode()).unwrap());
    if let Some(lose) = replay.lose {
        blocks.lose(lose(&tree, &delta));
    }
    let reader = replay.reader.unwrap_or(small());
    let cas: Arc<dyn Cas> = blocks.clone();
    let on = Tree::open(cas.clone(), reader, tree.root());
    let result = Delta::load(&*cas, cid).and_then(|delta| apply(&on, &delta));
    let mut inputs = json!({
        "profile": reader.to_string(),
        "basis": tree.root().to_string(),
        "delta": cid.to_string(),
        "blocks": blocks.json(),
    });
    if let Ok(result) = &result {
        result.verify().unwrap();
        inputs["result"] = result.root().to_string().into();
    }
    cases.push("apply", name, expected, outcome(result), inputs);
}

fn replays(cases: &mut Cases) {
    fn key(text: &str) -> Bytes {
        Path::parse(text).unwrap().key().clone()
    }
    /// A change map with these edits, which must be in key order.
    fn map(blocks: &Arc<Blocks>, edits: Vec<(Bytes, Value)>) -> Cid<Bdasl> {
        let cas: Arc<dyn Cas> = blocks.clone();
        Map::build(cas, edits).unwrap().root()
    }
    let file = |blocks: &Arc<Blocks>, text: &str| {
        Entry::file(file::store(&**blocks, small(), text.as_bytes()).unwrap()).to_value()
    };
    let entry = |tree: &Tree, text: &str| {
        let entry = tree.lookup(&Path::parse(text).unwrap()).unwrap();
        entry.unwrap().to_value()
    };
    let empty_directory = |tree: &Tree| entry(tree, "dir/inner");
    let other = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"another tree");

    // Valid replays, as controls.
    replay_case(
        cases,
        "set, remove and add entries",
        "ok",
        Replay::default(),
        |b, tree| {
            let moved = entry(tree, "dir");
            let edits = vec![
                (key("dir"), Value::Null),
                (key("file"), file(b, "changed")),
                (key("moved"), moved),
            ];
            map(b, edits)
        },
    );
    replay_case(cases, "no changes", "ok", Replay::default(), |b, _| {
        map(b, vec![])
    });
    replay_case(
        cases,
        "edits under a directory that stays",
        "ok",
        Replay::default(),
        |b, tree| {
            let edits = vec![
                (key("dir/inner"), file(b, "now a file")),
                (key("dir/x"), Value::Null),
                (key("dir/y"), empty_directory(tree)),
            ];
            map(b, edits)
        },
    );
    replay_case(
        cases,
        "a change of only the executable bit",
        "ok",
        Replay::default(),
        |b, tree| {
            let content = tree.content(&Path::parse("file").unwrap()).unwrap();
            map(
                b,
                vec![(key("file"), Entry::executable(content).to_value())],
            )
        },
    );

    // The record and the tree do not fit.
    let one_edit = |b: &Arc<Blocks>, _: &Tree| map(b, vec![(key("file"), file(b, "changed"))]);
    let wrong_basis = Replay {
        declared_basis: Some(other),
        ..Replay::default()
    };
    replay_case(
        cases,
        "a delta that starts from another tree",
        "basis-mismatch",
        wrong_basis,
        one_edit,
    );
    let wrong_profile = Replay {
        reader: Some(Profile::CANDIDATE),
        ..Replay::default()
    };
    replay_case(
        cases,
        "a delta of another profile than the tree",
        "profile-mismatch",
        wrong_profile,
        one_edit,
    );
    let wrong_result = Replay {
        declared_result: Some(other),
        ..Replay::default()
    };
    replay_case(
        cases,
        "a delta that declares another result",
        "result-mismatch",
        wrong_result,
        one_edit,
    );
    let same_result = |b: &Arc<Blocks>, _: &Tree| map(b, vec![]);
    replay_case(
        cases,
        "no changes, declaring another result",
        "result-mismatch",
        Replay {
            declared_result: Some(other),
            ..Replay::default()
        },
        same_result,
    );

    // Change maps that are not canonical for the basis.
    let invalid = |reason: &str| format!("invalid-delta:{reason}");
    replay_case(
        cases,
        "an edit under a path that is set",
        &invalid("edit-below-edit"),
        Replay::default(),
        |b, _| {
            map(
                b,
                vec![(key("dir"), file(b, "n")), (key("dir/x"), Value::Null)],
            )
        },
    );
    replay_case(
        cases,
        "an edit under a path that is removed",
        &invalid("edit-below-edit"),
        Replay::default(),
        |b, _| {
            map(
                b,
                vec![(key("dir"), Value::Null), (key("dir/x"), Value::Null)],
            )
        },
    );
    replay_case(
        cases,
        "an edit two levels under a path that is removed",
        &invalid("edit-below-edit"),
        Replay::default(),
        |b, _| {
            map(
                b,
                vec![
                    (key("dir"), Value::Null),
                    (key("dir/inner/y"), file(b, "y")),
                ],
            )
        },
    );
    replay_case(
        cases,
        "an edit under a directory that the basis lacks",
        &invalid("missing-parent"),
        Replay::default(),
        |b, _| map(b, vec![(key("new/x"), file(b, "x"))]),
    );
    replay_case(
        cases,
        "an edit under a file",
        &invalid("parent-not-directory"),
        Replay::default(),
        |b, _| map(b, vec![(key("file/x"), file(b, "x"))]),
    );
    replay_case(
        cases,
        "an edit under a symbolic link",
        &invalid("parent-not-directory"),
        Replay::default(),
        |b, _| map(b, vec![(key("link/x"), file(b, "x"))]),
    );
    replay_case(
        cases,
        "a removal of a path that the basis lacks",
        &invalid("remove-absent"),
        Replay::default(),
        |b, _| map(b, vec![(key("dir/none"), Value::Null)]),
    );
    replay_case(
        cases,
        "an entry the basis already has",
        &invalid("set-equal"),
        Replay::default(),
        |b, tree| map(b, vec![(key("file"), entry(tree, "file"))]),
    );
    replay_case(
        cases,
        "a directory over a directory",
        &invalid("set-directory-over-directory"),
        Replay::default(),
        |b, tree| map(b, vec![(key("dir"), empty_directory(tree))]),
    );

    // Change maps that are not maps of paths to edits.
    replay_case(
        cases,
        "the key of the root path",
        "malformed-change",
        Replay::default(),
        |b, _| map(b, vec![(Bytes::new(), file(b, "x"))]),
    );
    for (name, key) in [
        ("a key with an empty name", &b"dir\0\0x"[..]),
        ("a key that ends with the separator", b"dir\0"),
        ("a key with the name `.`", b"dir\0."),
        ("a key with the name `..`", b".."),
        ("a key with a slash in a name", b"dir/x"),
    ] {
        replay_case(
            cases,
            name,
            "malformed-change",
            Replay::default(),
            |b, _| map(b, vec![(Bytes::copy_from_slice(key), file(b, "x"))]),
        );
    }
    replay_case(
        cases,
        "a key with a 256-byte name",
        "malformed-change",
        Replay::default(),
        |b, _| map(b, vec![(Bytes::from(vec![b'n'; 256]), file(b, "x"))]),
    );
    replay_case(
        cases,
        "a value that is neither null nor an entry",
        "malformed-change",
        Replay::default(),
        |b, _| map(b, vec![(key("file"), Value::Bool(false))]),
    );
    replay_case(
        cases,
        "a value that is an entry of no kind",
        "malformed-change",
        Replay::default(),
        |b, _| map(b, vec![(key("file"), list([int(7)]))]),
    );
    replay_case(
        cases,
        "a file entry whose link does not fit its size",
        "malformed-change",
        Replay::default(),
        |b, tree| {
            let content = tree.content(&Path::parse("file").unwrap()).unwrap();
            map(
                b,
                vec![(
                    key("file"),
                    list([int(0), Value::Link(content.link.cid()), int(17)]),
                )],
            )
        },
    );

    // Change maps that are not canonical maps.
    let leaf = |entries: Vec<Value>| {
        record([
            ("$type", Value::String("vc.cov.prolly.leaf".into())),
            ("entries", Value::List(entries)),
        ])
    };
    replay_case(
        cases,
        "a change map whose keys are out of order",
        "map",
        Replay::default(),
        |b, _| {
            let edit = |text: &str| list([Value::Bytes(key(text)), Value::Null]);
            b.record(&leaf(vec![edit("file"), edit("dir")]))
        },
    );
    replay_case(
        cases,
        "a change map with a key twice",
        "map",
        Replay::default(),
        |b, _| {
            let edit = || list([Value::Bytes(key("file")), Value::Null]);
            b.record(&leaf(vec![edit(), edit()]))
        },
    );
    replay_case(
        cases,
        "a change map that is a file index node",
        "map",
        Replay::default(),
        |b, _| {
            b.record(&index(&[
                (16, b.raw(b"0123456789abcdef")),
                (1, b.raw(b"g")),
            ]))
        },
    );

    // Blocks the replica lacks.
    let lose = |lose: fn(&Tree, &Delta) -> Cid<Bdasl>| Replay {
        lose: Some(lose),
        ..Replay::default()
    };
    replay_case(
        cases,
        "the basis is missing",
        "missing",
        lose(|tree, _| tree.root()),
        one_edit,
    );
    replay_case(
        cases,
        "the change map is missing",
        "missing",
        lose(|_, delta| delta.changes),
        one_edit,
    );
    replay_case(
        cases,
        "a directory on the way to an edit is missing",
        "missing",
        lose(|tree, _| tree.subtree(&Path::parse("dir").unwrap()).unwrap().root()),
        |b, _| map(b, vec![(key("dir/x"), Value::Null)]),
    );
}

#[test]
fn invalid_cases() {
    let mut cases = Cases::default();
    names(&mut cases);
    entries(&mut cases);
    files(&mut cases);
    delta_records(&mut cases);
    replays(&mut cases);

    let report = json!({
        "description": "Inputs a reader must accept (`expect` is `ok`) or reject with the given class of error. See README.md for the kinds of case.",
        "cases": cases.0,
    });
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/invalid.golden.json");
    if std::env::var_os("COVALENCE_FS_BLESS").is_some() {
        let mut text = serde_json::to_string_pretty(&report).unwrap();
        text.push('\n');
        fs::write(&path, text).unwrap();
        return;
    }
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}; bless to create it", path.display()));
    let golden: Json = serde_json::from_str(&text).unwrap();
    let names = |report: &Json| -> Vec<String> {
        let cases = report["cases"].as_array().unwrap();
        cases
            .iter()
            .map(|case| format!("{}: {}", case["what"], case["name"]))
            .collect()
    };
    assert_eq!(names(&golden), names(&report), "the list of cases changed");
    for (golden, built) in golden["cases"].as_array().unwrap().iter().zip(&cases.0) {
        assert_eq!(golden, built, "{}: {}", built["what"], built["name"]);
    }
}

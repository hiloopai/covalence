//! The pinned CID and DRISL vectors of the lower crates, replayed through
//! this crate's boundary.
//!
//! `covalence-lib-cid` and `covalence-lib-dasl` replay these vectors against
//! their parsers. This file feeds the same inputs to what this crate builds
//! on those parsers: its typed links, the readers of its records and the
//! closure walk. The vectors are read where they are kept:
//!
//! - `lib/dasl/tests/vectors/cid-vectors.jsonl`, 258 rows (43 inputs, each
//!   parsed as six storages), and `dasl-vectors.jsonl`, 440 rows of which 377
//!   are DRISL bytes. A Lean model generates both.
//! - `lib/dasl/tests/fixtures/*.json`, the public DASL test suite, read as
//!   `lib/dasl/tests/fixtures.rs` reads it: 85 vectors.
//! - `lib/cid/tests/shattered`, two files with one SHA-1.
//!
//! `SPEC.md` says what a reader does with them: a link is a raw or DRISL
//! BLAKE3 CID and nothing else (1.1); a block is first decoded as DRISL and
//! then read as what belongs in its place (1.2); checking a hash, decoding a
//! type and trusting equal digests are three operations (4.5).
//!
//! *Not DRISL* below is the sense of SPEC 1.2: bytes that the codec of this
//! workspace rejects. That takes in two kinds of value that DRISL has and
//! the workspace rejects on purpose, floats and integers outside i64.
//!
//! The two tests at the end pin gaps between `SPEC.md` and this crate that
//! the vectors brought out, and that are closed.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly as prolly;
use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, GetExt, Put, ready,
};
use covalence_cas_vfs::{
    Content, Delta, Edit, Entry, Error, FileLink, ManifestCid, Path, Profile, Tree, apply, changes,
    closure, diff, file,
};
use covalence_lib_cid::{
    self as cid, Bdasl, Blake3, Cid, Cid32, Cid64, CidFormat, Codec, Fact, Git, GitSha1, GitSha256,
    HashFn, Multicodec, Packed32, Packed64, storage,
};
use covalence_lib_dasl::{self as dasl, Value};
use covalence_lib_data::Bytes;
use serde_json::Value as Json;

const CID_VECTORS: &str = include_str!("../../../lib/dasl/tests/vectors/cid-vectors.jsonl");
const DASL_VECTORS: &str = include_str!("../../../lib/dasl/tests/vectors/dasl-vectors.jsonl");

/// The fixtures of the DASL test suite, in the order `fixtures.rs` of
/// `covalence-lib-dasl` reads them.
const FIXTURES: [(&str, &str); 11] = [
    (
        "map_keys.json",
        include_str!("../../../lib/dasl/tests/fixtures/map_keys.json"),
    ),
    (
        "utf8.json",
        include_str!("../../../lib/dasl/tests/fixtures/utf8.json"),
    ),
    (
        "short_form.json",
        include_str!("../../../lib/dasl/tests/fixtures/short_form.json"),
    ),
    (
        "integer_range.json",
        include_str!("../../../lib/dasl/tests/fixtures/integer_range.json"),
    ),
    (
        "cid.json",
        include_str!("../../../lib/dasl/tests/fixtures/cid.json"),
    ),
    (
        "tags.json",
        include_str!("../../../lib/dasl/tests/fixtures/tags.json"),
    ),
    (
        "floats.json",
        include_str!("../../../lib/dasl/tests/fixtures/floats.json"),
    ),
    (
        "indefinite.json",
        include_str!("../../../lib/dasl/tests/fixtures/indefinite.json"),
    ),
    (
        "concat.json",
        include_str!("../../../lib/dasl/tests/fixtures/concat.json"),
    ),
    (
        "simple.json",
        include_str!("../../../lib/dasl/tests/fixtures/simple.json"),
    ),
    (
        "numeric_reduction.json",
        include_str!("../../../lib/dasl/tests/fixtures/numeric_reduction.json"),
    ),
];

/// The fixtures that `fixtures.rs` rejects by name, whatever the suite says
/// of them. Seven names, eight vectors:
///
/// - five are valid DRISL by the suite, and this workspace rejects them on
///   purpose: two integers outside i64 and three 64-bit floats;
/// - two are bignums (tags 2 and 3) that the suite accepts for CBOR-Core
///   and not for DASL;
/// - one is a 16-bit float that the suite rejects too. It shares the name
///   `64-bit floats only` with one of the 64-bit floats.
const REJECTED: [&str; 7] = [
    "largest CBOR integer, 2^64-1",
    "smallest CBOR integer, -(2^64)",
    "smallest unsigned bigint",
    "highest negative bigint",
    "64-bit floats only",
    "zero float64",
    "64-bit subnormal number",
];

/// The SHAttered pair: different bytes with the same SHA-1.
const SHATTERED: [&[u8]; 2] = [
    include_bytes!("../../../lib/cid/tests/shattered/1.bin"),
    include_bytes!("../../../lib/cid/tests/shattered/2.bin"),
];

/// 16-byte chunks and four children to an index node: `c4.f2`.
fn small() -> Profile {
    Profile::new(4, 2).unwrap()
}

fn path(text: &str) -> Path {
    Path::parse(text).unwrap()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The bytes that `text` writes in hex, in either case.
fn unhex(text: &str) -> Vec<u8> {
    let digit = |digit: u8| match digit {
        b'0'..=b'9' => digit - b'0',
        b'a'..=b'f' => digit - b'a' + 10,
        b'A'..=b'F' => digit - b'A' + 10,
        _ => panic!("not hex: {text}"),
    };
    assert!(text.len().is_multiple_of(2), "half a byte: {text}");
    let pairs = text.as_bytes().chunks(2);
    pairs
        .map(|pair| digit(pair[0]) << 4 | digit(pair[1]))
        .collect()
}

/// One JSON object for each line of a vector file.
fn rows(text: &str) -> Vec<Json> {
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// A text field of a vector, if the vector has it.
fn field<'a>(vector: &'a Json, key: &str) -> Option<&'a str> {
    vector.get(key).map(|value| value.as_str().unwrap())
}

// ---------------------------------------------------------------------------
// DRISL written by hand, from the table of SPEC 1.2. The codec's encoder
// cannot write a link that is not a link, and these tests need to.
// ---------------------------------------------------------------------------

/// A head: `major` with `argument`, in the fewest bytes.
fn head(major: u8, argument: u64) -> Vec<u8> {
    let major = major << 5;
    match argument {
        0..24 => vec![major | argument as u8],
        24..=0xff => vec![major | 24, argument as u8],
        0x100..=0xffff => [&[major | 25][..], &(argument as u16).to_be_bytes()].concat(),
        0x1_0000..=0xffff_ffff => [&[major | 26][..], &(argument as u32).to_be_bytes()].concat(),
        _ => [&[major | 27][..], &argument.to_be_bytes()].concat(),
    }
}

fn uint(value: u64) -> Vec<u8> {
    head(0, value)
}

fn bytes(value: &[u8]) -> Vec<u8> {
    [&head(2, value.len() as u64)[..], value].concat()
}

fn text(value: &str) -> Vec<u8> {
    [&head(3, value.len() as u64)[..], value.as_bytes()].concat()
}

/// A list of encoded items.
fn list(items: &[Vec<u8>]) -> Vec<u8> {
    [head(4, items.len() as u64), items.concat()].concat()
}

/// A map of encoded values, its keys in DRISL order: by length, then
/// bytewise.
fn map(fields: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut fields = fields.to_vec();
    fields.sort_by_key(|(key, _)| (key.len(), *key));
    let pairs = fields.iter().map(|(key, value)| [text(key), value.clone()]);
    [
        head(5, fields.len() as u64),
        pairs.flatten().collect::<Vec<_>>().concat(),
    ]
    .concat()
}

/// What a link to the binary CID `cid` would be: tag 42 around a byte string
/// that holds a zero byte and `cid`, whatever `cid` is.
fn link(cid: &[u8]) -> Vec<u8> {
    [head(6, 42), bytes(&[&[0][..], cid].concat())].concat()
}

/// A delta record (SPEC 8.1) with these encoded values where its three links
/// belong.
fn delta_record(profile: Profile, basis: &[u8], result: &[u8], changes: &[u8]) -> Vec<u8> {
    map(&[
        ("$type", text("vc.cov.fs.x1.delta")),
        ("profile", text(&profile.to_string())),
        ("basisTree", basis.to_vec()),
        ("resultTree", result.to_vec()),
        ("changes", changes.to_vec()),
    ])
}

/// A map leaf (SPEC 5.2) with one entry: this encoded value under `name`.
fn leaf(value: &[u8]) -> Vec<u8> {
    let entry = list(&[bytes(b"name"), value.to_vec()]);
    map(&[
        ("$type", text("vc.cov.prolly.leaf")),
        ("entries", list(&[entry])),
    ])
}

/// The CID of a record with these bytes: `01 71 1e 20`, then their BLAKE3
/// digest (SPEC 1.1).
fn record_cid(bytes: &[u8]) -> Cid<Bdasl> {
    let digest = blake3::hash(bytes);
    Cid::from_bytes(&[&[0x01, 0x71, 0x1e, 0x20][..], digest.as_bytes()].concat()).unwrap()
}

/// A store that holds `blocks`.
fn store_of(blocks: &[&[u8]]) -> Arc<dyn Cas> {
    let cas = MemoryCas::default();
    for block in blocks {
        let _: Cid32 = cas.put(Bytes::copy_from_slice(block)).unwrap();
    }
    cas.into_dyn()
}

/// What the directory whose root is the block `node` holds under `name`,
/// read under `profile`.
fn lookup(profile: Profile, node: &[u8]) -> Result<Option<Entry>, Error> {
    let tree = Tree::open(store_of(&[node]), profile, record_cid(node));
    tree.lookup(&path("name"))
}

/// The first edit of the change map whose root is the block `node`.
fn first_edit(node: &[u8]) -> Result<Option<(Path, Edit)>, Error> {
    let delta = Delta {
        profile: Profile::CANDIDATE,
        basis: record_cid(b"a basis"),
        result: record_cid(b"a result"),
        changes: record_cid(node),
    };
    delta.edits(store_of(&[node]))?.next().transpose()
}

/// A store that records the keys it is asked for, and that can be made to
/// answer every read with the same bytes.
#[derive(Default)]
struct Recording {
    cas: MemoryCas,
    reads: Mutex<Vec<Cid32>>,
    answer: Option<Bytes>,
}

impl Recording {
    fn answering(bytes: &[u8]) -> Self {
        Recording {
            answer: Some(Bytes::copy_from_slice(bytes)),
            ..Recording::default()
        }
    }

    fn take(&self) -> Vec<Cid32> {
        std::mem::take(&mut self.reads.lock().unwrap())
    }
}

impl Get for Recording {
    fn get_unchecked(&self, key: &Cid32) -> Result<Option<Bytes>, CasError> {
        self.reads.lock().unwrap().push(*key);
        match &self.answer {
            Some(bytes) => Ok(Some(bytes.clone())),
            None => self.cas.get_unchecked(key),
        }
    }
}

impl AsyncGet for Recording {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid32) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Recording {
    fn put(&self, bytes: Bytes) -> Result<Cid32, CasError> {
        self.cas.put(bytes)
    }
}

impl AsyncPut for Recording {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid32> {
        ready(self.put(bytes))
    }
}

impl Cas for Recording {}

// ---------------------------------------------------------------------------
// The places of the format that hold a link, and what each makes of one.
// ---------------------------------------------------------------------------

/// What a reader made of a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// It read the block as what belongs there.
    Taken,
    /// `Error::Malformed`, naming the block.
    Malformed,
    /// `Error::Map` around the map reader's `Malformed`, naming the block:
    /// not a map node.
    NotANode,
    /// `Error::MalformedEntry`, naming the directory: a node whose value is
    /// not an entry.
    NotAnEntry,
    /// `Error::MalformedChange`, naming the change map: a node whose value
    /// is not an edit.
    NotAnEdit,
}

/// The verdict of a read of block `block`. A refusal must name that block.
fn verdict(result: Result<(), Error>, block: Cid<Bdasl>) -> Verdict {
    match result {
        Ok(()) => Verdict::Taken,
        Err(Error::Malformed { cid, .. }) if cid == block => Verdict::Malformed,
        Err(Error::Map {
            source: prolly::Error::Malformed { cid },
        }) if cid == block => Verdict::NotANode,
        Err(Error::MalformedEntry { directory, .. }) if directory == block => Verdict::NotAnEntry,
        Err(Error::MalformedChange { changes, .. }) if changes == block => Verdict::NotAnEdit,
        Err(other) => panic!("unexpected error reading {block}: {other:?}"),
    }
}

/// What each place that holds a link made of one, and one place that holds
/// none.
#[derive(Debug, PartialEq, Eq)]
struct Places {
    /// A link anywhere in a record, for the closure walk (SPEC 11).
    closure: Verdict,
    /// `basisTree`, `resultTree` and `changes` of a delta record (SPEC 8.1).
    delta: [Verdict; 3],
    /// A directory entry, `[3, link]` (SPEC 5.1).
    directory: Verdict,
    /// A file entry of at most one chunk, `[0, link, 1]`.
    small_file: Verdict,
    /// A file entry of more than one chunk: `[0, link, 17]` with 16-byte
    /// chunks.
    large_file: Verdict,
    /// An entry that a change map sets (SPEC 8.2).
    edit: Verdict,
    /// A child of an index node of level 1: a chunk (SPEC 4.2).
    chunk: Verdict,
    /// A child of an index node of level 2: an index node.
    index: Verdict,
    /// A child of a map branch (SPEC 5.2).
    branch: Verdict,
    /// A sixth field of a delta record, where no link belongs: the record
    /// has its five fields and no other.
    stray: Verdict,
}

impl Places {
    /// The number of places that took the link.
    fn taken(&self) -> usize {
        let Places {
            closure,
            delta: [basis, result, changes],
            directory,
            small_file,
            large_file,
            edit,
            chunk,
            index,
            branch,
            stray,
        } = *self;
        let all = [
            closure, basis, result, changes, directory, small_file, large_file, edit, chunk, index,
            branch, stray,
        ];
        all.iter().filter(|&&place| place == Verdict::Taken).count()
    }
}

/// What a link is to this format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    /// Not a DRISL link at all: a block that holds it is not DRISL.
    NotALink,
    /// A DRISL link with a SHA-256 digest. DRISL has it; this format does
    /// not.
    Sha256,
    /// A raw BLAKE3 CID: a chunk, or the flat CID of a small file.
    Flat,
    /// A DRISL BLAKE3 CID: a record.
    Record,
}

/// The kind of the binary CID `cid`, by its four header bytes (SPEC 1.1 and
/// 1.2) and its length.
fn kind_of(cid: &[u8]) -> Kind {
    match cid.split_at_checked(4) {
        Some(([0x01, 0x55, 0x1e, 0x20], digest)) if digest.len() == 32 => Kind::Flat,
        Some(([0x01, 0x71, 0x1e, 0x20], digest)) if digest.len() == 32 => Kind::Record,
        Some(([0x01, 0x55 | 0x71, 0x12, 0x20], digest)) if digest.len() == 32 => Kind::Sha256,
        _ => Kind::NotALink,
    }
}

/// The kind of link that `bytes` encode: `d8 2a 58 25 00`, then a 36-byte
/// binary CID (the table of SPEC 1.2), or not a link.
fn link_kind(bytes: &[u8]) -> Kind {
    match bytes.strip_prefix(&[0xd8, 0x2a, 0x58, 0x25, 0x00]) {
        Some(cid) => kind_of(cid),
        None => Kind::NotALink,
    }
}

impl Kind {
    /// What every place makes of a link of this kind, as `SPEC.md` has it.
    ///
    /// - A block that holds something that is not a link is not DRISL, and
    ///   its reader refuses the block (step 1 of SPEC 1.2).
    /// - A SHA-256 link is DRISL and belongs nowhere: each place refuses it
    ///   by its own rule (step 2).
    /// - A raw BLAKE3 link is a chunk or a small file (4.1, 5.1), and a
    ///   record link is everything else: an index node, a large file, a
    ///   directory, a map node, and the three links of a delta (8.1). The
    ///   closure walk takes both (11).
    fn places(self) -> Places {
        use Verdict::{Malformed, NotANode, NotAnEdit, NotAnEntry, Taken};
        let not_drisl = Places {
            closure: Malformed,
            delta: [Malformed; 3],
            directory: NotANode,
            small_file: NotANode,
            large_file: NotANode,
            edit: NotANode,
            chunk: Malformed,
            index: Malformed,
            branch: NotANode,
            // No link belongs in a field that a record does not have.
            stray: Malformed,
        };
        // A branch with a child of the wrong kind stays `NotANode`: the map
        // reader has one report for every node it refuses (SPEC 10).
        let belongs_nowhere = Places {
            directory: NotAnEntry,
            small_file: NotAnEntry,
            large_file: NotAnEntry,
            edit: NotAnEdit,
            ..not_drisl
        };
        match self {
            Kind::NotALink => not_drisl,
            Kind::Sha256 => belongs_nowhere,
            Kind::Flat => Places {
                closure: Taken,
                small_file: Taken,
                chunk: Taken,
                ..belongs_nowhere
            },
            Kind::Record => Places {
                closure: Taken,
                delta: [Taken; 3],
                directory: Taken,
                large_file: Taken,
                edit: Taken,
                index: Taken,
                branch: Taken,
                ..belongs_nowhere
            },
        }
    }
}

/// Put the encoded `link` in every place of the format that holds a link,
/// and in one that holds none, and read each place back through this crate.
///
/// Each block is written by hand around `link`, so `link` need not be a
/// link. Each block must be DRISL exactly when `link` is, which shows a
/// refusal to be of the first step of SPEC 1.2 or of the second.
fn places(link: &[u8]) -> Places {
    let cid = match Value::decode(link) {
        Ok(Value::Link(cid)) => Some(cid),
        Ok(other) => panic!("{other:?} where a link belongs"),
        Err(_) => None,
    };
    let block = |bytes: Vec<u8>| {
        let drisl = Value::decode(&bytes).is_ok();
        assert_eq!(drisl, cid.is_some(), "{}", hex(&bytes));
        (record_cid(&bytes), bytes)
    };
    let another = self::link(&record_cid(b"another record").to_bytes());
    let name = path("name");

    let closure = {
        let (at, bytes) = block(link.to_vec());
        let links = closure::links(at, &bytes);
        verdict(
            links.map(|links| assert_eq!(Some(links), cid.map(|cid| vec![cid]))),
            at,
        )
    };

    let delta = [0, 1, 2].map(|field| {
        let mut links = [another.clone(), another.clone(), another.clone()];
        links[field] = link.to_vec();
        let [basis, result, changes] = &links;
        let (at, bytes) = block(delta_record(Profile::CANDIDATE, basis, result, changes));
        let delta = Delta::decode(&bytes);
        let read = |delta: Delta| [delta.basis, delta.result, delta.changes][field];
        verdict(delta.map(|delta| assert_eq!(Some(read(delta)), cid)), at)
    });

    // A directory of one entry, read under `profile`.
    let entry = |profile: Profile, entry: Vec<u8>| {
        let (root, bytes) = block(leaf(&entry));
        (lookup(profile, &bytes), root)
    };
    let directory = {
        let (found, root) = entry(Profile::CANDIDATE, list(&[uint(3), link.to_vec()]));
        verdict(
            found.map(|found| assert_eq!(found, cid.map(Entry::directory))),
            root,
        )
    };
    let file_of = |size: u64| {
        let (found, root) = entry(small(), list(&[uint(0), link.to_vec(), uint(size)]));
        let check = |found: Option<Entry>| {
            let content = found.and_then(|entry| entry.as_file()).unwrap();
            assert_eq!((Some(content.link.cid()), content.size), (cid, size));
            // One chunk is a flat CID, more are a manifest (SPEC 4.4).
            assert_eq!(content.link.as_flat().is_some(), size <= 16);
        };
        verdict(found.map(check), root)
    };
    let (small_file, large_file) = (file_of(1), file_of(17));

    let edit = {
        let (changes, bytes) = block(leaf(&list(&[uint(3), link.to_vec()])));
        let set = cid.map(|cid| (name.clone(), Edit::Set(Entry::directory(cid))));
        let first = first_edit(&bytes);
        verdict(first.map(|first| assert_eq!(first, set)), changes)
    };

    // An index node of two children of these lengths, read under `c4.f2`
    // as the root of a file of their sum.
    let node = |lengths: [u64; 2]| {
        let children = lengths.map(|length| list(&[uint(length), link.to_vec()]));
        let (at, bytes) = block(map(&[
            ("$type", text("vc.cov.fs.x1.file")),
            ("children", list(&children)),
        ]));
        let link = FileLink::Manifest(ManifestCid::new(at).unwrap());
        let size = lengths.iter().sum();
        let resolved = file::resolve(&*store_of(&[&bytes]), small(), link);
        verdict(
            resolved.map(|content| assert_eq!(content, Content { link, size })),
            at,
        )
    };
    // 17 bytes are two chunks under one node. 65 bytes are five chunks:
    // two nodes of level 1 under one of level 2.
    let (chunk, index) = (node([16, 1]), node([64, 1]));

    let branch = {
        let child = |key: &[u8]| list(&[bytes(key), uint(1), link.to_vec()]);
        let (root, bytes) = block(map(&[
            ("$type", text("vc.cov.prolly.branch")),
            ("children", list(&[child(b"a"), child(b"z")])),
        ]));
        let tree = Tree::open(store_of(&[&bytes]), Profile::CANDIDATE, root);
        match tree.lookup(&name) {
            // The store has the branch alone. It was read as a branch, and
            // the child that would hold the name was asked for.
            Err(Error::Map {
                source: prolly::Error::Missing { cid: child },
            }) => {
                assert_eq!(Some(child), cid);
                Verdict::Taken
            }
            other => verdict(other.map(|found| assert_eq!(found, None)), root),
        }
    };

    let stray = {
        let (at, bytes) = block(map(&[
            ("$type", text("vc.cov.fs.x1.delta")),
            ("profile", text(&Profile::CANDIDATE.to_string())),
            ("basisTree", another.clone()),
            ("resultTree", another.clone()),
            ("changes", another.clone()),
            ("stray", link.to_vec()),
        ]));
        verdict(Delta::decode(&bytes).map(drop), at)
    };

    Places {
        closure,
        delta,
        directory,
        small_file,
        large_file,
        edit,
        chunk,
        index,
        branch,
        stray,
    }
}

/// What the readers of a record make of a block with these bytes: the
/// closure walk, which gives the block's links, and the readers of a delta
/// record, of an index node and of a map node.
fn readers(bytes: &[u8]) -> (Result<Vec<Cid<Bdasl>>, Verdict>, [Verdict; 3]) {
    let at = record_cid(bytes);
    let cas = store_of(&[bytes]);
    let links = closure::links(at, bytes).map_err(|error| verdict(Err(error), at));
    let delta = verdict(Delta::decode(bytes).map(drop), at);
    let manifest = FileLink::Manifest(ManifestCid::new(at).unwrap());
    let index = file::resolve(&*cas, Profile::CANDIDATE, manifest);
    let index = verdict(index.map(drop), at);
    let node = Tree::open(cas, Profile::CANDIDATE, at).lookup(&path("name"));
    (links, [delta, index, verdict(node.map(drop), at)])
}

/// What the three typed readers say of a block that is not theirs to read.
const NOT_A_RECORD_OF_THIS_FORMAT: [Verdict; 3] =
    [Verdict::Malformed, Verdict::Malformed, Verdict::NotANode];

// ---------------------------------------------------------------------------
// The CID vectors.
// ---------------------------------------------------------------------------

/// The input of a CID vector: a binary CID, or the text of one.
#[derive(Debug, PartialEq, Eq)]
enum Input<'a> {
    Bytes(Vec<u8>),
    Text(&'a str),
}

/// One input of `cid-vectors.jsonl`, with the model's row for each storage
/// it parsed the input as.
struct CidInput<'a> {
    name: &'a str,
    input: Input<'a>,
    rows: BTreeMap<&'a str, &'a Json>,
}

/// The inputs of `cid-vectors.jsonl`, in order. The six rows of an input
/// follow one another.
fn cid_inputs(vectors: &[Json]) -> Vec<CidInput<'_>> {
    let mut inputs: Vec<CidInput> = Vec::new();
    for row in vectors {
        let name = field(row, "name").unwrap();
        let input = match (field(row, "input"), field(row, "input_text")) {
            (Some(hex), None) => Input::Bytes(unhex(hex)),
            (None, Some(text)) => Input::Text(text),
            _ => panic!("no input: {row}"),
        };
        let format = field(row, "format").unwrap();
        match inputs.last_mut() {
            Some(last) if last.name == name && last.input == input => {
                assert!(last.rows.insert(format, row).is_none(), "{row}");
            }
            _ => inputs.push(CidInput {
                name,
                input,
                rows: BTreeMap::from([(format, row)]),
            }),
        }
    }
    for input in &inputs {
        let formats: Vec<_> = input.rows.keys().copied().collect();
        let all = ["blake3_raw", "cid32", "cid64", "dasl", "git", "sha256_raw"];
        assert_eq!(formats, all, "{}", input.name);
    }
    inputs
}

impl CidInput<'_> {
    fn parse<S: CidFormat>(&self) -> Result<Cid<S>, cid::Error> {
        match &self.input {
            Input::Bytes(bytes) => Cid::from_bytes(bytes),
            Input::Text(text) => text.parse(),
        }
    }

    /// Whether the model reads the input as exactly one CIDv1, whatever
    /// storage holds it: its widest storage takes it, or refuses it only
    /// for its codes or the length of its digest.
    fn is_one_cid(&self) -> bool {
        let class = field(self.rows["cid64"], "error");
        !matches!(class, Some("Text" | "Length" | "Malformed"))
    }

    /// Parse the input as `S` and check the answer against the model's row
    /// for `format`: the same CID, with the same text, bytes and codes, or a
    /// rejection of the same class. Returns the CID if there is one.
    ///
    /// The model has two classes that Rust has not: `Header` and `Length`,
    /// for a storage of one layout. Rust says `Malformed` for bytes that are
    /// not one CIDv1 and `Unsupported` for a CID the storage does not hold,
    /// as the replay in `covalence-lib-dasl` has it.
    fn replay<S: CidFormat>(&self, format: &str) -> Option<Cid<S>> {
        let row = self.rows[format];
        let context = format!("`{}` as {format}", self.name);
        match (field(row, "error"), self.parse::<S>()) {
            (None, Ok(cid)) => {
                assert_eq!(Some(&cid.to_string()[..]), field(row, "text"), "{context}");
                let bytes = unhex(field(row, "bytes").unwrap());
                assert_eq!(cid.to_bytes(), bytes, "{context}");
                assert_eq!(Some(cid.codec().0), row["codec"].as_u64(), "{context}");
                assert_eq!(Some(cid.hash().0), row["hash"].as_u64(), "{context}");
                Some(cid)
            }
            (Some(class), Err(error)) => {
                let expected = match class {
                    "Header" | "Length" if self.is_one_cid() => "Unsupported",
                    "Header" | "Length" => "Malformed",
                    class => class,
                };
                let actual = match &error {
                    cid::Error::Text => "Text",
                    cid::Error::Malformed => "Malformed",
                    cid::Error::Unsupported { .. } => "Unsupported",
                    other => panic!("{context}: unexpected error {other:?}"),
                };
                assert_eq!(actual, expected, "{context}");
                if let ("Unsupported", cid::Error::Unsupported { format, len }) = (class, &error) {
                    let found = [format.codec.0, format.hash.0, *len as u64].map(Some);
                    let model = ["codec", "hash", "len"].map(|key| row[key].as_u64());
                    assert_eq!(found, model, "{context}");
                }
                None
            }
            (model, rust) => panic!("{context}: the model says {model:?}, Rust {rust:?}"),
        }
    }
}

/// **Generic CIDs carry unfamiliar codes; the link profile does not.**
///
/// All 258 rows are replayed, the 43 of the `git` storage among them, which
/// the replay in `covalence-lib-dasl` skips. Then, for each of the 16 inputs
/// that some storage holds:
///
/// - `Cid64` holds it, and `Cid32` if its digest is at most 32 bytes,
///   whatever its codes: four inputs have a code that `covalence-lib-cid`
///   has no name for.
/// - `Cid<Bdasl>`, the type of every link of this crate, holds it exactly
///   when its header is raw or DRISL, SHA-256 or BLAKE3, 32 bytes.
/// - This crate's handles take the BLAKE3 ones of those and no other
///   (SPEC 1.1): a raw one is a flat CID, a DRISL one a manifest, a
///   directory root, the name of a delta record.
///
/// | Class | Inputs | `FileLink` | `ManifestCid` |
/// | --- | --- | --- | --- |
/// | raw BLAKE3 | 1 | `Flat` | `Error::Entry` |
/// | DRISL BLAKE3 | 1 | `Manifest` | ok |
/// | raw SHA-256 | 2 (one as text) | `Error::Entry` | `Error::Entry` |
/// | DRISL SHA-256 | 1 | `Error::Entry` | `Error::Entry` |
/// | outside the link profile | 11 | no `Cid<Bdasl>` to try | |
#[test]
fn generic_cids_carry_unfamiliar_codes_and_links_do_not() {
    let vectors = rows(CID_VECTORS);
    let inputs = cid_inputs(&vectors);
    assert_eq!((vectors.len(), inputs.len()), (258, 43));
    let profile = Profile::CANDIDATE;
    let nothing = MemoryCas::default().into_dyn();

    let mut held = BTreeMap::<&str, usize>::new();
    let mut classes = BTreeMap::<&str, Vec<&str>>::new();
    let mut unnamed = BTreeMap::<u64, &str>::new();
    for input in &inputs {
        let name = input.name;
        let link = input.replay::<Bdasl>("dasl");
        let flat = input.replay::<storage::Blake3>("blake3_raw");
        let sha256 = input.replay::<storage::Sha256>("sha256_raw");
        let cid32 = input.replay::<Packed32>("cid32");
        let cid64 = input.replay::<Packed64>("cid64");
        let git = input.replay::<Git>("git");
        let accepted = [
            ("dasl", link.is_some()),
            ("blake3_raw", flat.is_some()),
            ("sha256_raw", sha256.is_some()),
            ("cid32", cid32.is_some()),
            ("cid64", cid64.is_some()),
            ("git", git.is_some()),
        ];
        for (format, _) in accepted.iter().filter(|(_, accepted)| *accepted) {
            *held.entry(format).or_default() += 1;
        }
        // The widest storage holds whatever a narrower one holds.
        let Some(wide) = cid64 else {
            assert!(accepted.iter().all(|(_, accepted)| !accepted), "{name}");
            continue;
        };

        // A generic CID holds any codes, and any digest that fits.
        let (codec, hash, len) = (wide.codec(), wide.hash(), wide.digest().len());
        for code in [codec, hash] {
            if code.name().is_none() {
                unnamed.insert(code.0, name);
            }
        }
        assert_eq!(cid32.is_some(), len <= 32, "{name}");
        assert_eq!(cid32.map(Cid64::from).unwrap_or(wide), wide, "{name}");

        // The link profile holds four headers.
        let in_profile = matches!((codec.0, hash.0, len), (0x55 | 0x71, 0x12 | 0x1e, 32));
        assert_eq!(link.is_some(), in_profile, "{name}");
        match Cid::<Bdasl>::try_from(wide) {
            Ok(cast) => assert_eq!(Some(cast), link, "{name}"),
            Err(error) => {
                let unsupported = matches!(error, cid::Error::Unsupported { .. });
                assert!(!in_profile && unsupported, "{name}: {error:?}");
            }
        }
        let Some(link) = link else {
            // No handle of this crate can be made: each takes a `Cid<Bdasl>`
            // or a `Blake3`, and the input is neither.
            assert_eq!(flat, None, "{name}");
            classes
                .entry("outside the link profile")
                .or_default()
                .push(name);
            continue;
        };

        // This crate's handles take the BLAKE3 half of the profile.
        let is_entry_error = |error: &Error| matches!(error, Error::Entry { .. });
        let file_link = FileLink::try_from(link);
        let manifest = ManifestCid::new(link);
        let directory = Entry::directory(link).check(profile);
        // The links of a block named `link` that holds `null`.
        let walked = closure::links(link, &[0xf6]);
        // A delta record and a directory named `link`, on a store that has
        // nothing: what is admitted as a name is then missing.
        let delta = Delta::load(&*nothing, link);
        let listed = Tree::open(nothing.clone(), profile, link).lookup(&path("name"));
        let class = match (codec, hash) {
            (Multicodec::RAW, Multicodec::BLAKE3) => {
                let flat = flat.expect("a raw BLAKE3 CID is a flat CID");
                assert_eq!(file_link.unwrap(), FileLink::Flat(flat));
                assert!(is_entry_error(&manifest.unwrap_err()));
                assert!(is_entry_error(&directory.unwrap_err()));
                // A raw block links to nothing, whatever it holds (SPEC 11).
                assert_eq!(walked.unwrap(), []);
                assert_eq!(verdict(delta.map(drop), link), Verdict::Malformed);
                assert_eq!(verdict(listed.map(drop), link), Verdict::Malformed);
                "raw BLAKE3"
            }
            (Multicodec::DAG_CBOR, Multicodec::BLAKE3) => {
                let manifest = manifest.unwrap();
                assert_eq!(manifest.cid(), link);
                assert_eq!(file_link.unwrap(), FileLink::Manifest(manifest));
                directory.unwrap();
                assert_eq!(walked.unwrap(), []);
                assert!(matches!(delta, Err(Error::Missing { cid }) if cid == link));
                let missing = listed.unwrap_err().missing_block();
                assert_eq!(missing, Some(link));
                "DRISL BLAKE3"
            }
            (_, Multicodec::SHA2_256) => {
                assert_eq!(flat, None);
                assert!(is_entry_error(&file_link.unwrap_err()));
                assert!(is_entry_error(&manifest.unwrap_err()));
                assert!(is_entry_error(&directory.unwrap_err()));
                assert_eq!(verdict(walked.map(drop), link), Verdict::Malformed);
                assert_eq!(verdict(delta.map(drop), link), Verdict::Malformed);
                assert_eq!(verdict(listed.map(drop), link), Verdict::Malformed);
                match codec {
                    Multicodec::RAW => "raw SHA-256",
                    _ => "DRISL SHA-256",
                }
            }
            other => panic!("{name}: {other:?} in the link profile"),
        };
        classes.entry(class).or_default().push(name);
    }

    let held: Vec<_> = held.into_iter().collect();
    let rows_held = [
        ("blake3_raw", 1),
        ("cid32", 14),
        ("cid64", 16),
        ("dasl", 5),
        ("git", 2),
        ("sha256_raw", 2),
    ];
    assert_eq!(held, rows_held);
    let unnamed: Vec<_> = unnamed.into_iter().collect();
    let codes = [
        (0x00, "empty digest"),
        (0x70, "codec 0x70"),
        (0x300, "two-byte codec"),
        ((1 << 63) - 1, "codec 2^63 - 1"),
    ];
    assert_eq!(unnamed, codes);
    let outside = [
        "codec 0x70",
        "hash 0x11",
        "sha-512",
        "20-byte digest",
        "empty digest",
        "two-byte codec",
        "git sha-1",
        "git sha-256",
        "git sha-1 with 32 bytes",
        "codec 2^63 - 1",
        "sha-512 text",
    ];
    let classes: Vec<_> = classes
        .iter()
        .map(|(class, names)| (*class, &names[..]))
        .collect();
    let expected: [(&str, &[&str]); 5] = [
        ("DRISL BLAKE3", &["drisl blake3"]),
        ("DRISL SHA-256", &["drisl sha-256"]),
        ("outside the link profile", &outside),
        ("raw BLAKE3", &["raw blake3"]),
        ("raw SHA-256", &["raw sha-256", "text"]),
    ];
    assert_eq!(classes, expected);
}

/// **Malformed CID encodings never become links.**
///
/// Each of the 29 binary inputs of `cid-vectors.jsonl` is wrapped as a link
/// would be (tag 42, a byte string, a zero byte, the input) and put in every
/// place of the format that holds a link. The 25 that the model's `dasl`
/// storage rejects are not links in DRISL, so each block that holds one is
/// not DRISL and its reader refuses it whole. The other four are the
/// controls: the two BLAKE3 ones are taken where they belong, and the two
/// SHA-256 ones nowhere.
///
/// | What is wrong with the encoding | Vectors |
/// | --- | --- |
/// | the version | `version 0`, `version 2`, `CIDv0` |
/// | a varint | `non-minimal codec varint`, `ten-byte varint`, `truncated varint` |
/// | the digest length | `length 0x1f`, `length 0x21` |
/// | cut short | `empty`, `one byte`, `35 bytes`, `digest shorter than its length` |
/// | trailing bytes | `37 bytes`, `digest longer than its length` |
/// | nothing: a CID of another profile | 11, such as `codec 0x70`, `sha-512`, `git sha-1` |
///
/// The 14 text inputs cover the text form: another case, base or prefix,
/// padding, a path, trailing bits. A record holds no text, so the only way
/// from text to a link is to parse it as the type of a link.
#[test]
fn malformed_cid_encodings_never_become_links() {
    let vectors = rows(CID_VECTORS);
    let inputs = cid_inputs(&vectors);

    let mut kinds = BTreeMap::<Kind, usize>::new();
    let mut refused = BTreeMap::<&str, Vec<&str>>::new();
    let mut model_classes = BTreeMap::<&str, usize>::new();
    let mut texts = BTreeMap::<&str, usize>::new();
    for input in &inputs {
        let name = input.name;
        let model = field(input.rows["dasl"], "error");
        let bytes = match &input.input {
            Input::Bytes(bytes) => bytes,
            Input::Text(_) => {
                let parsed = input.parse::<Bdasl>();
                assert_eq!(parsed.is_ok(), model.is_none(), "{name}");
                // None of the texts is a flat CID, the other type of a link.
                assert!(input.parse::<storage::Blake3>().is_err(), "{name}");
                let class = match parsed {
                    Ok(link) => {
                        let refused = FileLink::try_from(link);
                        assert!(matches!(refused, Err(Error::Entry { .. })), "{name}");
                        "a SHA-256 CID"
                    }
                    Err(_) => "no CID of the link profile",
                };
                *texts.entry(class).or_default() += 1;
                continue;
            }
        };

        // The headers of SPEC 1.1 and 1.2 and the model agree on what a
        // link is.
        let kind = kind_of(bytes);
        assert_eq!(kind == Kind::NotALink, model.is_some(), "{name}");
        let wrapped = link(bytes);
        assert_eq!(link_kind(&wrapped), kind, "{name}");
        *kinds.entry(kind).or_default() += 1;

        match (Value::decode(&wrapped), model) {
            (Ok(Value::Link(cid)), None) => assert_eq!(cid.to_bytes(), *bytes, "{name}"),
            // The codec refuses the link for its CID: bytes that are not one
            // CIDv1, or a CID that the link profile does not hold.
            (Err(dasl::Error::Cid { source }), Some(model)) => {
                let class = match source {
                    cid::Error::Malformed => "not one CIDv1",
                    cid::Error::Unsupported { .. } => "a CID of another profile",
                    other => panic!("{name}: unexpected error {other:?}"),
                };
                let another_profile = matches!(source, cid::Error::Unsupported { .. });
                assert_eq!(another_profile, input.is_one_cid(), "{name}");
                refused.entry(class).or_default().push(name);
                *model_classes.entry(model).or_default() += 1;
            }
            (codec, model) => panic!("{name}: the model says {model:?}, the codec {codec:?}"),
        }
        assert_eq!(places(&wrapped), kind.places(), "{name}");
    }

    let kinds: Vec<_> = kinds.into_iter().collect();
    let expected = [
        (Kind::NotALink, 25),
        (Kind::Sha256, 2),
        (Kind::Flat, 1),
        (Kind::Record, 1),
    ];
    assert_eq!(kinds, expected);
    let not_one_cid = [
        "empty",
        "one byte",
        "35 bytes",
        "37 bytes",
        "version 0",
        "version 2",
        "length 0x1f",
        "length 0x21",
        "CIDv0",
        "non-minimal codec varint",
        "ten-byte varint",
        "truncated varint",
        "digest shorter than its length",
        "digest longer than its length",
    ];
    let another_profile = [
        "codec 0x70",
        "hash 0x11",
        "sha-512",
        "65-byte digest",
        "20-byte digest",
        "empty digest",
        "two-byte codec",
        "git sha-1",
        "git sha-256",
        "git sha-1 with 32 bytes",
        "codec 2^63 - 1",
    ];
    assert_eq!(refused["not one CIDv1"], not_one_cid);
    assert_eq!(refused["a CID of another profile"], another_profile);
    assert_eq!(refused.len(), 2);
    let model_classes: Vec<_> = model_classes.into_iter().collect();
    assert_eq!(model_classes, [("Header", 8), ("Length", 17)]);
    let texts: Vec<_> = texts.into_iter().collect();
    let expected = [("a SHA-256 CID", 1), ("no CID of the link profile", 13)];
    assert_eq!(texts, expected);
}

// ---------------------------------------------------------------------------
// The DRISL vectors.
// ---------------------------------------------------------------------------

/// The file of the Lean model's DRISL vectors.
const LEAN: &str = "dasl-vectors.jsonl";

/// Why the codec must reject a vector.
#[derive(Debug, PartialEq, Eq)]
enum Rejection {
    /// The Lean model rejects it, with this class of error.
    Model(String),
    /// The DASL test suite rejects it for DASL.
    Suite,
    /// The suite has it as valid DRISL, and this workspace rejects it on
    /// purpose: a float, or an integer outside i64.
    OnPurpose,
    /// It is in [`REJECTED`] and neither of the two above: the suite
    /// rejects it too, or accepts it for another CBOR profile only.
    ByName,
}

/// A DRISL vector: bytes, and what the replays of `covalence-lib-dasl`
/// expect of the codec for them.
struct Drisl {
    /// The file the vector is from.
    file: &'static str,
    name: String,
    bytes: Vec<u8>,
    /// `Ok` if the codec must accept the bytes, with the links of the value
    /// in order. `Err` if it must reject them.
    expected: Result<Vec<Cid<Bdasl>>, Rejection>,
}

/// The rows of `dasl-vectors.jsonl` that give DRISL bytes: 377 of its 440.
/// The others give JSON text, which no reader of this crate takes.
fn lean_vectors() -> Vec<Drisl> {
    let vector = |row: &Json| {
        let bytes = unhex(field(row, "drisl")?);
        let expected = match field(row, "error") {
            Some(class) => Err(Rejection::Model(class.to_owned())),
            None => {
                // DRISL is canonical: what the model accepts, it encodes as
                // the same bytes.
                assert_eq!(field(row, "encoded"), field(row, "drisl"), "{row}");
                let links = row["links"].as_array().unwrap().iter();
                Ok(links
                    .map(|link| link.as_str().unwrap().parse().unwrap())
                    .collect())
            }
        };
        Some(Drisl {
            file: LEAN,
            name: field(row, "name").unwrap().to_owned(),
            bytes,
            expected,
        })
    };
    rows(DASL_VECTORS).iter().filter_map(vector).collect()
}

/// The bytes of the Lean model's DRISL vector `name`.
fn lean_bytes(name: &str) -> Vec<u8> {
    let vectors = lean_vectors();
    let mut named = vectors.iter().filter(|vector| vector.name == name);
    let (Some(vector), None) = (named.next(), named.next()) else {
        panic!("not one vector named {name}");
    };
    vector.bytes.clone()
}

/// The vectors of the DASL test suite that `fixtures.rs` of
/// `covalence-lib-dasl` checks, chosen as it chooses them:
///
/// - a vector named in [`REJECTED`] must be rejected;
/// - of the others, only those tagged `basic`, `dag-cbor` or `dasl-cid` are
///   DASL rules;
/// - a `roundtrip` vector must be accepted and an `invalid_in` one rejected;
///   an `invalid_out` one says what cannot be encoded, and is skipped.
fn fixture_vectors() -> Vec<Drisl> {
    let mut vectors = Vec::new();
    for (file, text) in FIXTURES {
        let fixtures: Vec<Json> = serde_json::from_str(text).unwrap();
        for fixture in &fixtures {
            let name = field(fixture, "name").unwrap();
            let bytes = unhex(field(fixture, "data").unwrap());
            let mut tags = fixture["tags"].as_array().unwrap().iter();
            let dasl =
                tags.any(|tag| matches!(tag.as_str(), Some("basic" | "dag-cbor" | "dasl-cid")));
            let rejected = REJECTED.contains(&name);
            let expected = match field(fixture, "type").unwrap() {
                "roundtrip" if rejected && dasl => Err(Rejection::OnPurpose),
                _ if rejected => Err(Rejection::ByName),
                _ if !dasl => continue,
                "roundtrip" => Ok(fixture_links(&bytes)),
                "invalid_in" => Err(Rejection::Suite),
                "invalid_out" => continue,
                other => panic!("unknown fixture type {other}"),
            };
            vectors.push(Drisl {
                file,
                name: name.to_owned(),
                bytes,
                expected,
            });
        }
    }
    vectors
}

/// The links of a fixture that must be accepted. The suite does not list
/// them: a fixture with a link is that link alone, and no other fixture
/// holds the bytes of tag 42.
fn fixture_links(bytes: &[u8]) -> Vec<Cid<Bdasl>> {
    match bytes.strip_prefix(&[0xd8, 0x2a, 0x58, 0x25, 0x00]) {
        Some(cid) => vec![Cid::from_bytes(cid).unwrap()],
        None => {
            let tagged = bytes.windows(2).any(|pair| pair == [0xd8, 0x2a]);
            assert!(!tagged, "a link that is not listed: {}", hex(bytes));
            Vec::new()
        }
    }
}

/// The class of a DRISL vector of the Lean model, by its name. The first
/// 263 vectors are a grid: each major type with arguments at the edges of
/// each head width, in every width that holds them.
fn lean_class(name: &str) -> &'static str {
    if let Some(grid) = name.strip_prefix("major ") {
        let numbers = grid.split(' ').filter_map(|word| word.parse::<u64>().ok());
        let [major, argument, width] = numbers.collect::<Vec<_>>()[..] else {
            panic!("not a grid vector: {name}");
        };
        let minimal = match argument {
            0..24 => 0,
            24..=0xff => 1,
            0x100..=0xffff => 2,
            0x1_0000..=0xffff_ffff => 4,
            _ => 8,
        };
        return match major {
            _ if width > minimal => "head not minimal",
            0 | 1 if argument > i64::MAX as u64 => "integer outside i64",
            // A string, list or map of 65535 items or more, with nothing
            // after its head.
            2..=5 if argument >= 0xffff => "length past the end",
            6 if argument != 42 => "tag other than 42",
            6 => "link",
            _ => "minimal head",
        };
    }
    /// What follows tag 42 in the vectors that are named for it.
    const PAYLOADS: [&str; 18] = [
        "empty payload",
        "zero byte only",
        "no zero prefix",
        "prefix 1",
        "two zero bytes",
        "version 0",
        "version 2",
        "codec 0x70",
        "codec 0x78 (git-raw)",
        "hash 0x11 (sha-1)",
        "hash 0x13 (sha-512)",
        "digest length 0x1f",
        "digest length 0x21",
        "35-byte CID",
        "37-byte CID",
        "CIDv0",
        "truncated payload",
        "payload length in two bytes",
    ];
    match name {
        "integer 2^63" | "integer -2^63-1" => "integer outside i64",
        "largest integer" | "smallest integer" => "i64 bounds",
        "tag 0" | "tag 2 (bignum)" | "tag 43" | "tag 6 over a link" => "tag other than 42",
        "empty input" | "two values" | "truncated list" | "truncated text" => "not one whole value",
        "link as a map value" | "two links in order" => "link",
        "missing value" => "map keys",
        "break" => "indefinite or reserved",
        _ if name.contains("float") => "float",
        _ if name.starts_with("simple value") => "simple value",
        _ if name.starts_with("reserved") || name.starts_with("indefinite") => {
            "indefinite or reserved"
        }
        _ if name.starts_with("depth ") || name.contains(" lists around ") => "depth",
        _ if name.starts_with("tag 42 ") || PAYLOADS.contains(&name) => "tag 42 that is not a link",
        _ if name.ends_with(" link") => "link",
        _ if name.ends_with("keys") || name.ends_with(" key") || name.ends_with(" key first") => {
            "map keys"
        }
        _ if name.contains("utf-") => "text",
        other => panic!("a vector without a class: {other}"),
    }
}

/// Whether `value` is an entry under `profile`: one of the four lists of
/// SPEC 5.1, with a link of the kind its size requires, read off that
/// section and not off this crate.
fn is_entry(profile: Profile, value: &Value) -> bool {
    let kind = |link: &Cid<Bdasl>| kind_of(&link.to_bytes());
    let Value::List(items) = value else {
        return false;
    };
    // The raw CID of the empty byte string, the one link of an empty file.
    let empty = [&[0x01, 0x55, 0x1e, 0x20][..], blake3::hash(b"").as_bytes()].concat();
    match &items[..] {
        [
            Value::Integer(0 | 1),
            Value::Link(link),
            Value::Integer(size),
        ] => match u64::try_from(*size) {
            Ok(0) => link.to_bytes() == empty,
            Ok(size) if size <= profile.chunk_size() => kind(link) == Kind::Flat,
            Ok(_) => kind(link) == Kind::Record,
            Err(_) => false,
        },
        [Value::Integer(2), Value::Bytes(target)] => {
            (1..=4095).contains(&target.len()) && !target.contains(&0)
        }
        [Value::Integer(3), Value::Link(link)] => kind(link) == Kind::Record,
        _ => false,
    }
}

/// **DRISL vectors at this crate's boundary.**
///
/// Every DRISL vector of the Lean model (377) and every vector of the DASL
/// test suite that `covalence-lib-dasl` checks (85) is given, as a block, to
/// the four readers of a record: the closure walk and the readers of a delta
/// record, an index node and a map node.
///
/// - Where the codec rejects the bytes, the block is not DRISL, and every
///   reader refuses it as malformed (step 1 of SPEC 1.2).
/// - Where it accepts them, the closure walk gives the vector's links if
///   all are BLAKE3 and refuses the block if one is SHA-256, which DRISL
///   has and this format does not (step 2). No vector is a record of this
///   format, so the three typed readers refuse them all. None is an entry,
///   and none but `null` an edit: a directory and a change map refuse each
///   as a value.
///
/// The Lean vectors by name, with the model's class of error:
///
/// | Class | Vectors | Accepted | Rejected as |
/// | --- | ---: | ---: | --- |
/// | minimal head | 46 | 46 | |
/// | head not minimal | 171 | 0 | `Malformed` |
/// | integer outside i64 | 6 | 0 | `Malformed` |
/// | length past the end | 28 | 0 | `Malformed` |
/// | tag other than 42 | 17 | 0 | `Malformed` |
/// | tag 42 that is not a link | 24 | 0 | 13 `Cid`, 11 `Malformed` |
/// | link | 7 | 7 | |
/// | float | 13 | 0 | 9 `Float`, 2 `Malformed`, 2 `TooDeep` |
/// | map keys | 13 | 5 | `Malformed` |
/// | simple value | 26 | 3 | `Malformed` |
/// | indefinite or reserved | 10 | 0 | `Malformed` |
/// | depth | 6 | 3 | `TooDeep` |
/// | text | 4 | 1 | `Malformed` |
/// | not one whole value | 4 | 0 | `Malformed` |
/// | i64 bounds | 2 | 2 | |
/// | all | 377 | 67 | 283 `Malformed`, 13 `Cid`, 9 `Float`, 5 `TooDeep` |
///
/// Four of the float vectors are rejected for what comes first: unsorted
/// keys, a tag 42 that is not over bytes, or depth. Three vectors of
/// `head not minimal` are tag 42 in two, four and eight bytes, and
/// `float in a CID tag` is one more tag 42 that is not a link: 28 in all.
///
/// The DASL test suite by file:
///
/// | File | Checked | Accepted | What is rejected |
/// | --- | ---: | ---: | --- |
/// | `map_keys.json` | 5 | 2 | keys that are not text, not sorted, repeated |
/// | `utf8.json` | 4 | 3 | text that is not UTF-8 |
/// | `short_form.json` | 30 | 6 | 24 heads that are not minimal |
/// | `integer_range.json` | 10 | 4 | 2 integers outside i64, 4 bignums |
/// | `cid.json` | 12 | 2 | 10 tags 42 that are not links |
/// | `tags.json` | 2 | 0 | tags other than 42 |
/// | `floats.json` | 14 | 0 | 14 floats |
/// | `indefinite.json` | 4 | 0 | indefinite lengths |
/// | `concat.json` | 1 | 0 | two values |
/// | `simple.json` | 3 | 1 | simple values other than `null` |
/// | `numeric_reduction.json` | 0 | 0 | (rules of other CBOR profiles) |
/// | all | 85 | 18 | 45 `Malformed`, 14 `Float`, 8 `Cid` |
#[test]
fn drisl_vectors_at_the_fs_boundary() {
    let (lean, fixtures) = (lean_vectors(), fixture_vectors());
    assert_eq!((lean.len(), fixtures.len()), (377, 85));
    let profile = Profile::CANDIDATE;

    let mut classes = BTreeMap::<&str, [usize; 2]>::new();
    let mut refusals = BTreeMap::<(&str, &str), usize>::new();
    let mut on_purpose = Vec::new();
    let mut by_name = Vec::new();
    let mut walks = BTreeMap::<&str, usize>::new();
    let mut placed = BTreeMap::<&str, usize>::new();
    let mut entries = 0;
    for vector in lean.iter().chain(&fixtures) {
        let name = &vector.name[..];
        let context = format!("{} `{name}`: {}", vector.file, hex(&vector.bytes));
        let (source, class) = match vector.file {
            LEAN => ("Lean", lean_class(name)),
            file => ("DASL suite", file),
        };
        let tally = classes.entry(class).or_default();
        tally[0] += 1;

        let (links, typed) = readers(&vector.bytes);
        // No vector is a delta record, an index node or a map node. Their
        // readers refuse the ones that are not DRISL at the first step and
        // the others at the second.
        assert_eq!(typed, NOT_A_RECORD_OF_THIS_FORMAT, "{context}");
        match (&vector.expected, Value::decode(&vector.bytes)) {
            (Err(rejection), Err(error)) => {
                let class = match &error {
                    dasl::Error::Malformed { .. } => "Malformed",
                    dasl::Error::Cid { .. } => "Cid",
                    dasl::Error::Float => "Float",
                    dasl::Error::TooDeep => "TooDeep",
                    other => panic!("{context}: unexpected error {other:?}"),
                };
                match rejection {
                    Rejection::Model(model) => assert_eq!(class, model, "{context}"),
                    Rejection::OnPurpose => on_purpose.push((name, hex(&vector.bytes), class)),
                    Rejection::ByName => by_name.push((name, class)),
                    Rejection::Suite => {}
                }
                *refusals.entry((source, class)).or_default() += 1;
                // Not DRISL: there is no value to list the links of.
                assert_eq!(links, Err(Verdict::Malformed), "{context}");
            }
            (Ok(expected), Ok(value)) => {
                tally[1] += 1;
                // A value's links are `Cid<Bdasl>`: BLAKE3, or SHA-256.
                let kinds = expected.iter().map(|link| kind_of(&link.to_bytes()));
                let foreign = kinds.filter(|&kind| kind == Kind::Sha256).count();
                let walk = match (expected.len(), foreign) {
                    (0, _) => "no link",
                    (_, 0) => "BLAKE3 links",
                    _ => "a SHA-256 link",
                };
                *walks.entry(walk).or_default() += 1;
                if foreign == 0 {
                    assert_eq!(links.as_ref(), Ok(expected), "{context}");
                } else {
                    assert_eq!(links, Err(Verdict::Malformed), "{context}");
                }

                let entry = Entry::from_value(profile, &value);
                assert_eq!(entry.is_ok(), is_entry(profile, &value), "{context}");
                let refused = matches!(entry, Err(Error::Entry { .. }));
                assert!(entry.is_ok() || refused, "{context}: {entry:?}");
                entries += usize::from(entry.is_ok());

                // The value where an entry belongs and where an edit
                // belongs: under a name, in a leaf of a directory and of a
                // change map. `null` is the one edit that is not an entry.
                let node = leaf(&vector.bytes);
                let at = record_cid(&node);
                let held = lookup(profile, &node).map(|held| assert_eq!(held, entry.ok()));
                let removal = Some((path("name"), Edit::Remove));
                let edit = first_edit(&node).map(|edit| assert_eq!(edit, removal));
                let found = [verdict(held, at), verdict(edit, at)];
                let (place, expected) = match value {
                    // The leaf is three levels around the value, and so is
                    // deeper than DRISL goes: it is refused whole.
                    _ if Value::decode(&node).is_err() => ("too deep", [Verdict::NotANode; 2]),
                    Value::Null => ("null", [Verdict::NotAnEntry, Verdict::Taken]),
                    _ => ("other", [Verdict::NotAnEntry, Verdict::NotAnEdit]),
                };
                assert_eq!(found, expected, "{context}");
                *placed.entry(place).or_default() += 1;
            }
            (model, codec) => panic!("{context}: the vector says {model:?}, the codec {codec:?}"),
        }
    }

    let lean_classes = [
        ("minimal head", [46, 46]),
        ("head not minimal", [171, 0]),
        ("integer outside i64", [6, 0]),
        ("length past the end", [28, 0]),
        ("tag other than 42", [17, 0]),
        ("tag 42 that is not a link", [24, 0]),
        ("link", [7, 7]),
        ("float", [13, 0]),
        ("map keys", [13, 5]),
        ("simple value", [26, 3]),
        ("indefinite or reserved", [10, 0]),
        ("depth", [6, 3]),
        ("text", [4, 1]),
        ("not one whole value", [4, 0]),
        ("i64 bounds", [2, 2]),
    ];
    // `numeric_reduction.json` has no vector that is a DASL rule.
    let fixture_files = [
        ("map_keys.json", [5, 2]),
        ("utf8.json", [4, 3]),
        ("short_form.json", [30, 6]),
        ("integer_range.json", [10, 4]),
        ("cid.json", [12, 2]),
        ("tags.json", [2, 0]),
        ("floats.json", [14, 0]),
        ("indefinite.json", [4, 0]),
        ("concat.json", [1, 0]),
        ("simple.json", [3, 1]),
    ];
    let expected: BTreeMap<_, _> = lean_classes.into_iter().chain(fixture_files).collect();
    assert_eq!(classes, expected);

    let refusals: Vec<_> = refusals.into_iter().collect();
    let expected = [
        (("DASL suite", "Cid"), 8),
        (("DASL suite", "Float"), 14),
        (("DASL suite", "Malformed"), 45),
        (("Lean", "Cid"), 13),
        (("Lean", "Float"), 9),
        (("Lean", "Malformed"), 283),
        (("Lean", "TooDeep"), 5),
    ];
    assert_eq!(refusals, expected);

    // The valid DRISL that this workspace rejects on purpose: of the suite,
    // two integers outside i64 and three floats, each in 64 bits.
    let on_purpose: Vec<_> = on_purpose
        .iter()
        .map(|(name, bytes, class)| (*name, &bytes[..], *class))
        .collect();
    let expected = [
        (
            "largest CBOR integer, 2^64-1",
            "1bffffffffffffffff",
            "Malformed",
        ),
        (
            "smallest CBOR integer, -(2^64)",
            "3bffffffffffffffff",
            "Malformed",
        ),
        ("64-bit floats only", "fb3ff8000000000000", "Float"),
        ("zero float64", "fb0000000000000000", "Float"),
        ("64-bit subnormal number", "fb0000000000000001", "Float"),
    ];
    assert_eq!(on_purpose, expected);
    // The rest of the list of names: two bignums and a 16-bit float.
    let expected = [
        ("smallest unsigned bigint", "Malformed"),
        ("highest negative bigint", "Malformed"),
        ("64-bit floats only", "Float"),
    ];
    assert_eq!(by_name, expected);

    // Of the 85 accepted values, ten hold a link: eight of the model's and
    // two of the suite's. Six of the ten hold a SHA-256 one.
    let walks: Vec<_> = walks.into_iter().collect();
    let expected = [("BLAKE3 links", 4), ("a SHA-256 link", 6), ("no link", 75)];
    assert_eq!(walks, expected);
    // None of the 85 is one of the four entry shapes of SPEC 5.1. The test
    // below makes entries of the vectors' links.
    assert_eq!(entries, 0);
    // So a directory refuses each of them as its value, by the rule for
    // entries, and a change map by the rule for edits, save the two `null`s
    // (one of the model's, one of the suite's). Three values are 126 deep.
    let placed: Vec<_> = placed.into_iter().collect();
    assert_eq!(placed, [("null", 2), ("other", 80), ("too deep", 3)]);
}

/// **The vectors' links make entries only as SPEC 5.1 says.**
///
/// No vector is an entry, so the entry reader is shown to say yes with
/// values built around the four link vectors of the Lean model: each link in
/// each entry shape, and in lists that are not entries. The empty file has
/// one link, which no vector is, so the two CIDs of the empty byte string
/// are tried with them.
#[test]
fn vector_links_make_entries_only_as_section_5_1_says() {
    // 16-byte chunks: a file of 16 bytes is one block, and one of 17 is not.
    let profile = small();
    let empty = Cid::<Bdasl>::from(Blake3::of(b""));
    let mut links: Vec<(&str, Vec<u8>)> = [
        "raw sha-256 link",
        "raw blake3 link",
        "drisl sha-256 link",
        "drisl blake3 link",
    ]
    .map(|name| (name, lean_bytes(name)))
    .into();
    links.push(("the empty block", link(&empty.to_bytes())));
    let as_record = empty.with_codec(Codec::Drisl);
    links.push(("the empty block as a record", link(&as_record.to_bytes())));

    let mut made = Vec::new();
    let mut tried = 0;
    for (name, link) in &links {
        let negative = head(1, 0);
        let shapes = [
            ("[0, link, 0]", list(&[uint(0), link.clone(), uint(0)])),
            ("[0, link, 16]", list(&[uint(0), link.clone(), uint(16)])),
            ("[1, link, 17]", list(&[uint(1), link.clone(), uint(17)])),
            ("[3, link]", list(&[uint(3), link.clone()])),
            // Not entries, whatever the link.
            ("[0, link]", list(&[uint(0), link.clone()])),
            ("[0, link, -1]", list(&[uint(0), link.clone(), negative])),
            ("[2, link]", list(&[uint(2), link.clone()])),
            ("[3, link, 0]", list(&[uint(3), link.clone(), uint(0)])),
            ("[4, link]", list(&[uint(4), link.clone()])),
            ("link", link.clone()),
        ];
        for (shape, bytes) in shapes {
            let value = Value::decode(&bytes).unwrap();
            let entry = Entry::from_value(profile, &value);
            assert_eq!(entry.is_ok(), is_entry(profile, &value), "{shape}, {name}");
            tried += 1;
            match entry {
                // Two entries are equal when their encodings are, and the
                // encoding is the bytes it was read from.
                Ok(entry) => {
                    assert_eq!(entry.to_value().encode().unwrap(), bytes);
                    made.push((shape, *name));
                }
                Err(error) => assert!(matches!(error, Error::Entry { .. }), "{error:?}"),
            }
        }
    }
    // An entry says nothing of what its link names, only of its kind: the
    // empty block passes for a file of 16 bytes until the file is read.
    let expected = [
        ("[0, link, 16]", "raw blake3 link"),
        ("[1, link, 17]", "drisl blake3 link"),
        ("[3, link]", "drisl blake3 link"),
        ("[0, link, 0]", "the empty block"),
        ("[0, link, 16]", "the empty block"),
        ("[1, link, 17]", "the empty block as a record"),
        ("[3, link]", "the empty block as a record"),
    ];
    assert_eq!((tried, &made[..]), (60, &expected[..]));

    // A symbolic link holds no link: its target is bytes. The accepted
    // vectors that are scalars are not entries; `null` is an edit.
    let target = Value::decode(&list(&[uint(2), bytes(b"target")])).unwrap();
    assert_eq!(
        Entry::from_value(profile, &target).unwrap(),
        Entry::symlink("target")
    );
    for name in ["simple value 20", "simple value 21", "simple value 22"] {
        let value = Value::decode(&lean_bytes(name)).unwrap();
        let entry = Entry::from_value(profile, &value);
        assert!(matches!(entry, Err(Error::Entry { .. })), "{name}");
    }
}

/// **Every DRISL vector that begins with tag 42, in every place a link
/// belongs.**
///
/// 33 vectors of the Lean model and the 12 of `cid.json` begin with tag 42,
/// in one of its four head widths. 38 of them are not links: their payload
/// is not a byte string, has no zero byte, is cut short, is not one CIDv1,
/// or is a CID of another profile (a Git object ID among them); or the tag
/// or the length is not minimal. Each is put where a link belongs, and read
/// back: the block is not DRISL, and is refused whole. The seven links are
/// the controls.
#[test]
fn tag_42_vectors_are_links_only_where_the_format_admits_them() {
    let tag_42: [&[u8]; 4] = [
        &[0xd8, 42],
        &[0xd9, 0, 42],
        &[0xda, 0, 0, 0, 42],
        &[0xdb, 0, 0, 0, 0, 0, 0, 0, 42],
    ];
    let (lean, fixtures) = (lean_vectors(), fixture_vectors());
    let mut kinds = BTreeMap::<(&str, Kind), Vec<&str>>::new();
    for vector in lean.iter().chain(&fixtures) {
        if !tag_42.iter().any(|head| vector.bytes.starts_with(head)) {
            continue;
        }
        let context = format!("{} `{}`", vector.file, vector.name);
        // The table of SPEC 1.2 and the vectors agree on what a link is.
        let kind = link_kind(&vector.bytes);
        assert_eq!(
            kind == Kind::NotALink,
            vector.expected.is_err(),
            "{context}"
        );
        assert_eq!(places(&vector.bytes), kind.places(), "{context}");
        let names = kinds.entry((vector.file, kind)).or_default();
        names.push(&vector.name);
    }

    let count = |file, kind| kinds.get(&(file, kind)).map_or(0, Vec::len);
    let counted = [Kind::NotALink, Kind::Sha256, Kind::Flat, Kind::Record]
        .map(|kind| (count(LEAN, kind), count("cid.json", kind)));
    assert_eq!(counted, [(28, 10), (3, 1), (1, 1), (1, 0)]);
    assert_eq!(kinds.len(), 7, "{:?}", kinds.keys());
    // The rejected ones of the model are the class `tag 42 that is not a
    // link`, tag 42 in the wider heads of the grid, and one float vector.
    let not_links = &kinds[&(LEAN, Kind::NotALink)];
    let classes = |class| {
        let named = not_links.iter().filter(|name| lean_class(name) == class);
        named.count()
    };
    assert_eq!(classes("tag 42 that is not a link"), 24);
    assert_eq!(classes("head not minimal"), 3);
    assert_eq!(classes("float"), 1);
    assert!(not_links.contains(&"codec 0x78 (git-raw)"));
    assert!(not_links.contains(&"hash 0x11 (sha-1)"));
}

/// **The links of a record come in encoding order, with repeats**
/// (SPEC 11).
///
/// The two vectors of the Lean model that hold a link in a list or a map
/// hold a SHA-256 one, so the closure walk refuses both. The order is shown
/// with the BLAKE3 link vectors in the same shapes. The hand encoder of
/// this file writes those two vectors byte for byte.
#[test]
fn links_come_in_encoding_order() {
    let link_of = |name: &str| {
        let bytes = lean_bytes(name);
        match Value::decode(&bytes) {
            Ok(Value::Link(cid)) => (bytes, cid),
            other => panic!("{name} is not a link: {other:?}"),
        }
    };
    let (record, record_link) = link_of("drisl blake3 link");
    let (flat, flat_link) = link_of("raw blake3 link");
    let (sha256, _) = link_of("raw sha-256 link");
    let walk = |block: &[u8]| closure::links(record_cid(block), block);

    let two = list(&[record.clone(), sha256.clone()]);
    assert_eq!(two, lean_bytes("two links in order"));
    assert_eq!(
        verdict(walk(&two).map(drop), record_cid(&two)),
        Verdict::Malformed
    );
    let three = list(&[record.clone(), flat.clone(), record.clone()]);
    assert_eq!(walk(&three).unwrap(), [record_link, flat_link, record_link]);

    let value = map(&[("l", sha256)]);
    assert_eq!(value, lean_bytes("link as a map value"));
    assert_eq!(
        verdict(walk(&value).map(drop), record_cid(&value)),
        Verdict::Malformed
    );
    // DRISL orders keys by length first: `b` comes before `aa`.
    let nested = list(&[record, flat.clone()]);
    let keyed = map(&[("aa", flat), ("b", nested)]);
    assert_eq!(walk(&keyed).unwrap(), [record_link, flat_link, flat_link]);
}

// ---------------------------------------------------------------------------
// Three separate operations (SPEC 4.5).
// ---------------------------------------------------------------------------

/// Whether a read failed because the store's bytes do not hash to the CID
/// that was asked for.
fn is_hash_failure(error: &Error) -> bool {
    let source = match error {
        Error::Cas { source } => source,
        Error::Map {
            source: prolly::Error::Cas { source },
        } => source,
        _ => return false,
    };
    match source {
        CasError::Check { source } => matches!(**source, cid::Error::Mismatch),
        _ => false,
    }
}

/// **Checking a hash decodes nothing** (SPEC 4.5, the first operation).
///
/// A CID's codec says how to read bytes, not that they are well formed: a
/// fact holds for a DRISL CID over bytes that are not DRISL, a store hands
/// the block out checked, and it is the typed readers that refuse it.
#[test]
fn checking_a_hash_decodes_nothing() {
    // One vector for each rule of SPEC 1.2 that makes a block not DRISL, in
    // the order of that list, and one that is no value at all.
    let not_drisl = [
        "major 0 argument 0 width 1", // a head that is not minimal
        "indefinite list",
        "integer key", // a key that is not text
        "unsorted keys",
        "duplicate keys",
        "invalid utf-8",
        "tag 43",
        "codec 0x78 (git-raw)", // a link that is not one of the four CIDs
        "float64",
        "simple value 23",
        "integer 2^63",
        "depth 127 lists",
        "two values", // trailing bytes
        "empty input",
    ];
    for name in not_drisl {
        let bytes = Bytes::from(lean_bytes(name));
        assert!(Value::decode(&bytes).is_err(), "{name}");
        let block = record_cid(&bytes);

        // The hash check passes: it says that these are the bytes the CID
        // names, and nothing of what they are.
        let fact = Fact::new(block, bytes.clone()).unwrap();
        assert_eq!(fact.claim().codec(), Multicodec::DAG_CBOR, "{name}");
        let other = Bytes::from([&bytes[..], &[0]].concat());
        let mismatch = Fact::new(block, other);
        assert!(matches!(mismatch, Err(cid::Error::Mismatch)), "{name}");
        // A store vouches for the same and no more.
        let cas = MemoryCas::default();
        let _: Cid32 = cas.put(bytes.clone()).unwrap();
        let stored = cas.get_fact(&Cid32::from(block)).unwrap().unwrap();
        assert_eq!(stored.claim(), &Cid32::from(block), "{name}");
        assert_eq!(stored.bytes(), &bytes, "{name}");

        // Decoding is the readers' work, and each refuses the block as
        // malformed: not as missing, and not as failing its hash.
        let (links, typed) = readers(&bytes);
        assert_eq!(links, Err(Verdict::Malformed), "{name}");
        assert_eq!(typed, NOT_A_RECORD_OF_THIS_FORMAT, "{name}");
        let loaded = Delta::load(&cas, block);
        assert_eq!(verdict(loaded.map(drop), block), Verdict::Malformed);
        let walked = closure::walk(&cas, [block], |_| false).next().unwrap();
        assert_eq!(verdict(walked.map(drop), block), Verdict::Malformed);

        // The same bytes under the raw codec are a block like any other:
        // the digest is the same, and a raw block is not decoded.
        let flat = block.raw_blake3().unwrap();
        assert_eq!(flat, Blake3::of(&bytes), "{name}");
        assert_eq!(closure::links(flat.into(), &bytes).unwrap(), [], "{name}");
        let link = FileLink::Flat(flat);
        let size = bytes.len() as u64;
        let content = file::resolve(&cas, Profile::CANDIDATE, link).unwrap();
        assert_eq!(content, Content { link, size }, "{name}");
    }
}

/// **Decoding a type checks no hash** (SPEC 4.5, the second operation).
///
/// The decoders take bytes and values, not a store, and read nothing: the
/// links of what they decode need not name anything. That a block is the one
/// that was asked for is the hash check's to say, where the block is read
/// from a store: a record that is well formed, in the place of another, is
/// refused there and not by its decoder.
#[test]
fn decoding_a_type_checks_no_hash() {
    let profile = Profile::CANDIDATE;
    let [basis, result, changes] =
        ["a basis", "a result", "the changes"].map(|seed| record_cid(seed.as_bytes()));
    let link_to = |cid: Cid<Bdasl>| link(&cid.to_bytes());

    // A delta record and an entry decode with no store in sight, and their
    // links name blocks that are nowhere.
    let record = delta_record(
        profile,
        &link_to(basis),
        &link_to(result),
        &link_to(changes),
    );
    let delta = Delta::decode(&record).unwrap();
    let expected = Delta {
        profile,
        basis,
        result,
        changes,
    };
    assert_eq!(delta, expected);
    // The record written by hand is the one this crate writes.
    assert_eq!(
        (delta.encode(), delta.cid()),
        (record.clone(), record_cid(&record))
    );
    let entry = Value::decode(&list(&[uint(3), link_to(basis)])).unwrap();
    assert_eq!(
        Entry::from_value(profile, &entry).unwrap(),
        Entry::directory(basis)
    );

    // Three well-formed records, each on a store that answers every read
    // with it: under its own CID each reader takes it, and under any other
    // CID the read fails its hash check before a decoder sees the bytes.
    let other = record_cid(b"another record");
    let name = path("name");

    let store = Recording::answering(&record);
    assert_eq!(Delta::load(&store, delta.cid()).unwrap(), delta);
    assert!(is_hash_failure(&Delta::load(&store, other).unwrap_err()));
    // The store was asked for `other`, and what it gave decodes.
    assert!(store.take().contains(&other.into()));
    assert_eq!(Delta::decode(&record).unwrap(), delta);

    let directory = leaf(&list(&[uint(3), link_to(basis)]));
    let store: Arc<dyn Cas> = Arc::new(Recording::answering(&directory));
    let tree = Tree::open(store.clone(), profile, record_cid(&directory));
    assert_eq!(tree.lookup(&name).unwrap(), Some(Entry::directory(basis)));
    let tree = Tree::open(store, profile, other);
    assert!(is_hash_failure(&tree.lookup(&name).unwrap_err()));

    let chunk = link(&Cid::<Bdasl>::from(Blake3::of(b"a chunk")).to_bytes());
    let children = [16, 1].map(|length| list(&[uint(length), chunk.clone()]));
    let index = map(&[
        ("$type", text("vc.cov.fs.x1.file")),
        ("children", list(&children)),
    ]);
    let store = Recording::answering(&index);
    let manifest = |cid| FileLink::Manifest(ManifestCid::new(cid).unwrap());
    let resolved = file::resolve(&store, small(), manifest(record_cid(&index)));
    assert_eq!(resolved.unwrap().size, 17);
    let resolved = file::resolve(&store, small(), manifest(other));
    assert!(is_hash_failure(&resolved.unwrap_err()));

    // The closure walk reads through the same check.
    let walked = closure::walk(&store, [other], |_| false).next().unwrap();
    assert!(is_hash_failure(&walked.unwrap_err()));
}

/// **Equal digests are trusted for BLAKE3 only** (SPEC 4.5, the third
/// operation).
///
/// - Equal subtree roots below the input roots are not read: a store that
///   records its reads shows it.
/// - A block is stored once.
/// - A SHA-256 link is DRISL, and is refused in every place where a link
///   belongs, so no two things can compare equal by a digest that is not
///   BLAKE3.
#[test]
fn equal_digests_are_trusted_for_blake3_only() {
    let profile = Profile::CANDIDATE;
    let store = Arc::new(Recording::default());
    let cas: Arc<dyn Cas> = store.clone();
    let empty = Tree::empty(cas.clone(), profile).unwrap();
    let basis = empty
        .write(&path("shared/a"), b"a", false)
        .unwrap()
        .write(&path("shared/deep/b"), b"b", false)
        .unwrap()
        .write(&path("top"), b"1", false)
        .unwrap();
    let result = basis.write(&path("top"), b"2", false).unwrap();
    let shared = basis.subtree(&path("shared")).unwrap().root();
    assert_eq!(result.subtree(&path("shared")).unwrap().root(), shared);
    let top = result.lookup(&path("top")).unwrap().unwrap();

    // Handles that have read nothing yet.
    let open = |tree: &Tree| Tree::open(cas.clone(), profile, tree.root());
    let listed = |basis: &Tree, result: &Tree| {
        store.take();
        let edits: Result<Vec<_>, Error> = changes(basis, result).unwrap().collect();
        let reads: BTreeSet<Cid32> = store.take().into_iter().collect();
        (edits.unwrap(), reads)
    };

    // The two roots differ, and are read. `shared` has one root on both
    // sides: it is not read, and nor is anything under it.
    let (edits, reads) = listed(&open(&basis), &open(&result));
    assert_eq!(edits, [(path("top"), Edit::Set(top))]);
    let roots = BTreeSet::from([basis.root().into(), result.root().into()]);
    assert_eq!(reads, roots);
    assert!(!reads.contains(&shared.into()));
    // One root on both sides: no changes, and only the root block is checked.
    let (edits, reads) = listed(&open(&basis), &open(&basis));
    assert_eq!(
        (edits, reads),
        (Vec::new(), BTreeSet::from([basis.root().into()]))
    );

    // A block is stored once: the same bytes again add nothing.
    let blocks = store.cas.len();
    let again = file::store(&*cas, profile, b"a").unwrap();
    assert_eq!(again.link, FileLink::Flat(Blake3::of(b"a")));
    assert_eq!(store.cas.len(), blocks);

    // The four link vectors of the Lean model: one digest under each of the
    // four headers that DRISL admits. The SHA-256 ones are taken nowhere.
    let links = [
        ("raw sha-256 link", Kind::Sha256, 0),
        ("drisl sha-256 link", Kind::Sha256, 0),
        ("raw blake3 link", Kind::Flat, 3),
        ("drisl blake3 link", Kind::Record, 9),
    ];
    for (name, kind, taken) in links {
        let link = lean_bytes(name);
        assert!(matches!(Value::decode(&link), Ok(Value::Link(_))), "{name}");
        assert_eq!(link_kind(&link), kind, "{name}");
        let found = places(&link);
        assert_eq!(found, kind.places(), "{name}");
        assert_eq!(found.taken(), taken, "{name}");
    }

    // Nor can a writer put one in: an entry is checked before it is written.
    for codec in [Codec::Raw, Codec::Drisl] {
        let sha256 = Cid::<Bdasl>::of(codec, HashFn::Sha256, b"a directory");
        let entry = Entry::directory(sha256);
        assert!(matches!(entry.check(profile), Err(Error::Entry { .. })));
        let inserted = basis.insert(&path("d"), entry);
        assert!(matches!(inserted, Err(Error::Entry { .. })));
    }
}

// ---------------------------------------------------------------------------
// Git object IDs.
// ---------------------------------------------------------------------------

/// **Git SHA-1 stays behind its adapter.**
///
/// A Git object ID is a CID (`git-raw`, SHA-1 or SHA-256) in the storages of
/// `covalence-lib-cid` that are made for it, and a fact holds for it. SHA-1
/// is not collision resistant: the SHAttered pair is two byte strings with
/// one SHA-1 CID, so there an equal digest is not equal content.
///
/// None of that reaches this format. A Git CID is not a `Cid<Bdasl>`, the
/// type of every link; a tag-42 link that holds one does not decode; and the
/// two SHAttered files, stored here, are two files.
#[test]
fn git_sha1_stays_behind_its_adapter() {
    // The adapter's storage holds the two Git vectors of the Lean model and
    // no other of the 43 inputs.
    let vectors = rows(CID_VECTORS);
    let inputs = cid_inputs(&vectors);
    let held = inputs.iter().filter_map(|input| {
        let git = input.replay::<Git>("git")?;
        Some((input.name, git))
    });
    let held: Vec<_> = held.collect();
    let names: Vec<_> = held.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, ["git sha-1", "git sha-256"]);
    for (name, git) in held {
        assert_eq!(git.codec(), Multicodec::GIT_RAW, "{name}");
        // Each is one of the two typed IDs.
        let sha1 = Cid::<GitSha1>::try_from(git).is_ok();
        let sha256 = Cid::<GitSha256>::try_from(git).is_ok();
        let lengths = (git.hash(), git.digest().len());
        assert_eq!((sha1, sha256), (name == "git sha-1", name == "git sha-256"));
        assert_eq!(sha1, lengths == (Multicodec::SHA1, 20), "{name}");
        assert_eq!(sha256, lengths == (Multicodec::SHA2_256, 32), "{name}");

        // It is not a link: no conversion, and no encoding as one. The
        // SHA-256 one has the hash and the length of a DASL CID, and is
        // refused for its codec.
        let cast = Cid::<Bdasl>::try_from(Cid32::from(git));
        assert!(
            matches!(cast, Err(cid::Error::Unsupported { .. })),
            "{name}"
        );
        let wrapped = link(&git.to_bytes());
        let decoded = Value::decode(&wrapped);
        let unsupported = matches!(
            decoded,
            Err(dasl::Error::Cid {
                source: cid::Error::Unsupported { .. }
            })
        );
        assert!(unsupported, "{name}");
        assert_eq!(places(&wrapped), Kind::NotALink.places(), "{name}");
    }

    // A fact holds for the ID of a framed object: the blob of `hello\n`,
    // whose ID Git prints as ce013625030ba8dba906f756967f9e9ca394464a.
    let frame = |content: &[u8]| {
        let header = format!("blob {}\0", content.len());
        Bytes::from([header.as_bytes(), content].concat())
    };
    let blob = frame(b"hello\n");
    let id = Cid::<GitSha1>::of(&blob);
    assert_eq!(hex(id.digest()), "ce013625030ba8dba906f756967f9e9ca394464a");
    Fact::new(id, blob.clone()).unwrap();
    Fact::new(Cid::<Git>::sha1(&blob), blob.clone()).unwrap();
    Fact::new(Cid::<Git>::sha256(&blob), blob.clone()).unwrap();
    let mismatch = Fact::new(id, frame(b"hello"));
    assert!(matches!(mismatch, Err(cid::Error::Mismatch)));

    // The SHAttered pair: one SHA-1 CID is a fact of two different byte
    // strings. Under SHA-256 and under BLAKE3 they have two names.
    let [first, second] = SHATTERED;
    assert_ne!(first, second);
    assert_eq!((first.len(), second.len()), (320, 320));
    let ids = SHATTERED.map(Cid::<GitSha1>::of);
    assert_eq!(ids[0], ids[1]);
    assert_eq!(
        hex(ids[0].digest()),
        "f92d74e3874587aaf443d1db961d4e26dde13e9c"
    );
    let facts = SHATTERED.map(|bytes| Fact::new(ids[0], Bytes::from_static(bytes)).unwrap());
    assert_eq!(facts[0].claim(), facts[1].claim());
    assert_ne!(facts[0].bytes(), facts[1].bytes());
    assert_ne!(Cid::<Git>::sha256(first), Cid::<Git>::sha256(second));
    assert_ne!(Blake3::of(first), Blake3::of(second));
    // The pair collides as bare bytes. Framed as Git blobs, the two have
    // different IDs, the header having changed what is hashed: the pair
    // shows that SHA-1 collides, and is not two Git objects with one ID.
    assert_ne!(
        Cid::<GitSha1>::of(&frame(first)),
        Cid::<GitSha1>::of(&frame(second))
    );

    // Stored as files of this format, the two are two files: two flat CIDs,
    // two entries, two roots, and a delta between them that says so.
    let profile = Profile::CANDIDATE;
    let cas = MemoryCas::default().into_dyn();
    let contents = SHATTERED.map(|bytes| file::store(&*cas, profile, bytes).unwrap());
    for (content, bytes) in contents.iter().zip(SHATTERED) {
        let link = FileLink::Flat(Blake3::of(bytes));
        assert_eq!(*content, Content { link, size: 320 });
    }
    assert_ne!(contents[0].link, contents[1].link);
    let entries = contents.map(Entry::file);
    assert_ne!(entries[0], entries[1]);
    assert_ne!(entries[0].to_value(), entries[1].to_value());

    let at = path("pdf");
    let empty = Tree::empty(cas.clone(), profile).unwrap();
    let trees = SHATTERED.map(|bytes| empty.write(&at, bytes, false).unwrap());
    assert_ne!(trees[0].root(), trees[1].root());
    for (tree, (entry, bytes)) in trees.iter().zip(entries.iter().zip(SHATTERED)) {
        assert_eq!(tree.lookup(&at).unwrap().as_ref(), Some(entry));
        assert_eq!(tree.read(&at).unwrap(), bytes);
    }
    let (_, delta) = diff(&trees[0], &trees[1]).unwrap();
    assert!(!delta.is_empty());
    let edits: Result<Vec<_>, Error> = delta.edits(cas.clone()).unwrap().collect();
    assert_eq!(
        edits.unwrap(),
        [(at.clone(), Edit::Set(entries[1].clone()))]
    );
    assert_eq!(apply(&trees[0], &delta).unwrap().root(), trees[1].root());

    // Cut into 16-byte chunks, each is 20 chunks under an index: the two
    // manifests differ too, and each file still has its own flat CID.
    let cut = SHATTERED.map(|bytes| file::store(&*cas, small(), bytes).unwrap());
    assert!(
        cut.iter()
            .all(|content| content.link.as_manifest().is_some())
    );
    assert_ne!(cut[0].link, cut[1].link);
    for (content, bytes) in cut.iter().zip(SHATTERED) {
        let flat = file::flat(&*cas, small(), *content).unwrap();
        assert_eq!(flat, Blake3::of(bytes));
    }
    // The files are the same up to byte 192. The 12 chunks of those bytes
    // are in both files' closures, one block each: there equal BLAKE3
    // digests are equal content. The chunk after them is two blocks.
    assert_eq!(first[..192], second[..192]);
    assert_ne!(first[192..208], second[192..208]);
    let blocks = cut.map(|content| {
        let walk = closure::walk(&*cas, [content.link.cid()], |_| false);
        let cids = walk.map(|block| block.unwrap().0);
        cids.collect::<BTreeSet<Cid<Bdasl>>>()
    });
    let chunk = |bytes: &[u8]| Cid::<Bdasl>::from(Blake3::of(bytes));
    let shared = first[..192].chunks(16).map(chunk);
    assert_eq!(shared.filter(|cid| blocks[0].contains(cid)).count(), 12);
    let both = blocks[0].intersection(&blocks[1]).count();
    assert!((12..blocks[0].len()).contains(&both), "{both}");
    assert!(blocks[0].contains(&chunk(&first[192..208])));
    assert!(!blocks[1].contains(&chunk(&first[192..208])));
}

// ---------------------------------------------------------------------------
// Gaps that the vectors brought out, now closed.
// ---------------------------------------------------------------------------

/// A root that is not a record CID names no tree, and is refused before
/// anything is compared.
///
/// A tree is opened without a read, and two trees with one root are never
/// read: `changes`, `diff` and `apply` take them to be equal. For a root
/// that is not a record CID (a SHA-256 CID, or a raw one) that would be
/// trust in a digest this format does not trust (SPEC 4.5), and `diff` would
/// store a delta record whose `basisTree` and `resultTree` are not record
/// CIDs (SPEC 1.1 and 8.1), which `Delta::load` refuses. It did, until the
/// root was checked first.
#[test]
fn a_root_that_is_no_record_cid_is_not_trusted() {
    let profile = Profile::CANDIDATE;
    let roots = [
        Cid::<Bdasl>::of(Codec::Drisl, HashFn::Sha256, b"a directory"),
        Cid::<Bdasl>::of(Codec::Raw, HashFn::Sha256, b"a directory"),
        Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"a directory"),
    ];
    for root in roots {
        let cas = MemoryCas::default().into_dyn();
        let tree = Tree::open(cas.clone(), profile, root);
        // A read refuses the root, and so does an entry.
        let read = tree.lookup(&path("name"));
        assert_eq!(verdict(read.map(drop), root), Verdict::Malformed);
        let entry = Entry::directory(root).check(profile);
        assert!(matches!(entry, Err(Error::Entry { .. })));

        // And so does comparing the tree with itself, which reads nothing.
        let listed = changes(&tree, &tree).and_then(|edits| edits.collect::<Result<Vec<_>, _>>());
        let written = diff(&tree, &tree);
        let replayed = written
            .as_ref()
            .map(|(_, delta)| apply(&tree, delta).map(|tree| tree.root()));
        let context = format!(
            "root {root}\n  changes: {listed:?}\n  diff: {written:?}\n  \
             apply of that delta: {replayed:?}"
        );
        // The least a writer owes: what `diff` stores, `Delta::load` reads.
        if let Ok((cid, _)) = &written {
            let reloaded = Delta::load(&*cas, *cid);
            assert!(
                reloaded.is_ok(),
                "diff stored a delta record that Delta::load refuses: {reloaded:?}\n  {context}"
            );
        }
        // And what SPEC 4.5 has: a digest is trusted only where it is the
        // BLAKE3 digest of a record, so there is nothing to compare here.
        assert!(
            listed.is_err() && written.is_err(),
            "a root that is not a record CID was trusted\n  {context}"
        );
    }
}

/// The readers of a delta record and of an index node say whether a block
/// is not DRISL or is a DRISL value that is not a record of theirs.
///
/// SPEC 1.2 has a reader work in two steps, and asks an implementation to
/// say which failed. The closure walk does, and so do the readers of entries
/// and edits, where the two steps are two kinds of error. `Delta::decode`
/// and the index reader give `Error::Malformed` for both, with a reason for
/// each: for `f90000`, a float, which is not DRISL here, and for `00`, the
/// integer 0, which is DRISL and is not a record of theirs.
#[test]
fn record_readers_report_not_drisl_apart_from_not_a_record() {
    let not_drisl = lean_bytes("float16");
    let not_a_map = lean_bytes("major 0 argument 0 width 0");
    assert!(Value::decode(&not_drisl).is_err());
    assert_eq!(Value::decode(&not_a_map).unwrap(), Value::Integer(0));
    let reason = |result: Result<(), Error>| match result {
        Err(Error::Malformed { reason, .. }) => reason,
        other => panic!("not refused as malformed: {other:?}"),
    };

    // The control: the closure walk tells the two steps apart. Its second
    // step is the rule that a link is BLAKE3.
    let walk = |bytes: &[u8]| reason(closure::links(record_cid(bytes), bytes).map(drop));
    assert_ne!(walk(&not_drisl), walk(&lean_bytes("raw sha-256 link")));

    let delta = |bytes: &[u8]| reason(Delta::decode(bytes).map(drop));
    let index = |bytes: &[u8]| {
        let link = FileLink::Manifest(ManifestCid::new(record_cid(bytes)).unwrap());
        reason(file::resolve(&*store_of(&[bytes]), Profile::CANDIDATE, link).map(drop))
    };
    let reports = [
        ("Delta::decode", delta(&not_drisl), delta(&not_a_map)),
        ("file::resolve", index(&not_drisl), index(&not_a_map)),
    ];
    for (reader, first_step, second_step) in reports {
        assert_ne!(
            first_step, second_step,
            "{reader} reports a block that is not DRISL and a DRISL value that is not a map alike"
        );
    }
}

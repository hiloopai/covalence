//! Regression tests for filesystem tree edits, file I/O, and delta replay.
//!
//! The fixed cases cover invalid inputs, canonical encoding, and replay
//! limits. The generated cases compare trees, deltas, and file reads with
//! independent models built from the filesystem specification.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ops::Range,
    sync::{Arc, Mutex},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::{self as prolly, Map};
use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, Op, Put, ready,
};
use covalence_cas_vfs::{
    Content, Delta, Edit, Entry, Error, FileLink, Invalid, Path, Profile, Tree, apply, changes,
    closure, compose, compose_limited, diff, diff_limited, file, project,
};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Cid32, Codec, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

const PROFILE: Profile = Profile::CANDIDATE;

fn path(text: &str) -> Path {
    Path::parse(text).unwrap()
}

/// 16-byte chunks and a fan-out of 4: several index levels in a few bytes.
fn small() -> Profile {
    Profile::new(4, 2).unwrap()
}

fn link(cid: Cid<Bdasl>) -> FileLink {
    FileLink::try_from(cid).unwrap()
}

fn content(cid: Cid<Bdasl>, size: u64) -> Content {
    Content {
        link: link(cid),
        size,
    }
}

/// A store that records the keys it is asked to read, and counts the blocks
/// it is asked to store.
#[derive(Default)]
struct Recording {
    cas: MemoryCas,
    reads: Mutex<Vec<Cid32>>,
    puts: Mutex<usize>,
    /// If set, the number of blocks the store still takes before it fails.
    room: Mutex<Option<usize>>,
}

impl Recording {
    /// The keys read since the last call.
    fn take(&self) -> Vec<Cid32> {
        std::mem::take(&mut self.reads.lock().unwrap())
    }

    /// The number of blocks put since the last call, new to the store or not.
    fn take_puts(&self) -> usize {
        std::mem::take(&mut self.puts.lock().unwrap())
    }
}

impl Get for Recording {
    fn get_unchecked(&self, key: &Cid32) -> Result<Option<Bytes>, CasError> {
        self.reads.lock().unwrap().push(*key);
        self.cas.get_unchecked(key)
    }
}

impl AsyncGet for Recording {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid32) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Recording {
    fn put(&self, bytes: Bytes) -> Result<Cid32, CasError> {
        *self.puts.lock().unwrap() += 1;
        if let Some(room) = self.room.lock().unwrap().as_mut() {
            *room = room.checked_sub(1).ok_or_else(|| Op::Put.unsupported())?;
        }
        self.cas.put(bytes)
    }
}

impl AsyncPut for Recording {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid32> {
        ready(self.put(bytes))
    }
}

impl Cas for Recording {
    fn has(&self, key: &Cid32) -> Result<bool, CasError> {
        self.cas.has(key)
    }
}

/// Store `bytes` and return their raw CID.
fn raw_block(cas: &dyn Cas, bytes: &[u8]) -> Cid<Bdasl> {
    let _: Cid32 = cas.put(Bytes::copy_from_slice(bytes)).unwrap();
    Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, bytes)
}

/// Store the encoding of `value` and return its record CID.
fn record_block(cas: &dyn Cas, value: &Value) -> Cid<Bdasl> {
    let bytes = value.encode().unwrap();
    let _: Cid32 = cas.put(bytes.clone().into()).unwrap();
    Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes)
}

/// A record `{"$type": kind, field: items}`.
fn record(kind: &str, field: &str, items: Vec<Value>) -> Value {
    Value::Map(BTreeMap::from([
        ("$type".to_owned(), Value::String(kind.to_owned())),
        (field.to_owned(), Value::List(items)),
    ]))
}

/// A file index node with these children, canonical or not.
fn index(children: &[(i64, Cid<Bdasl>)]) -> Value {
    let children = children
        .iter()
        .map(|&(length, link)| Value::List(vec![Value::Integer(length), Value::Link(link)]));
    record("vc.cov.fs.x1.file", "children", children.collect())
}

/// The bytes of block `cid` on `cas`.
fn bytes_of(cas: &dyn Cas, cid: Cid<Bdasl>) -> Bytes {
    cas.get(&cid.into()).unwrap().unwrap()
}

// ---------------------------------------------------------------------------
// Fixed delta and file I/O regression cases.
// ---------------------------------------------------------------------------

/// R1. `closure::copy` used to skip a record that the target "had", and a
/// store finds bytes by their hash whatever the codec. A file whose content
/// is byte for byte the map node of a directory, copied first, made the copy
/// skip that directory's children: the copy reported success and the replica
/// could not read `d/inner`. Decided: only raw blocks are skipped, and the
/// links of every record are visited (SPEC 11).
#[test]
fn r1_copy_is_complete_when_a_file_holds_the_bytes_of_a_directory_node() {
    let cas = MemoryCas::default().into_dyn();
    let empty = Tree::empty(cas.clone(), PROFILE).unwrap();
    // A directory `d` with a file in it.
    let tree = empty.write(&path("d/inner"), b"payload", false).unwrap();
    let d = tree.subtree(&path("d")).unwrap().root();
    // A file `a`, sorting before `d`, whose content is the map node of `d`.
    let node = bytes_of(&*cas, d);
    let tree = tree.write(&path("a"), &node, false).unwrap();
    tree.verify().unwrap();
    assert_eq!(
        tree.content(&path("a")).unwrap().link.cid(),
        d.with_codec(Codec::Raw),
        "the file and the directory node are one block under two codecs"
    );

    let replica = MemoryCas::default().into_dyn();
    let copied = closure::copy(&*cas, &*replica, [tree.root()]).unwrap();
    // The root, the node of `d` (once: it is also the file) and `inner`.
    assert_eq!(copied.blocks, 3);
    let mounted = Tree::open(replica.clone(), PROFILE, tree.root());
    mounted.verify().unwrap();
    assert_eq!(mounted.read(&path("d/inner")).unwrap(), "payload");
    assert_eq!(mounted.read(&path("a")).unwrap(), node);
    // Nothing is left for a second copy.
    let again = closure::copy(&*cas, &*replica, [tree.root()]).unwrap();
    assert_eq!(again, closure::Copied::default());
}

/// R1b. The same across calls: the bytes of a directory node arrive as the
/// content of a file of an unrelated tree, and a later copy of the tree that
/// has the directory used to skip everything under it.
#[test]
fn r1b_copy_is_complete_after_an_earlier_copy_brought_the_bytes_as_a_file() {
    let cas = MemoryCas::default().into_dyn();
    let empty = Tree::empty(cas.clone(), PROFILE).unwrap();
    let victim = empty.write(&path("d/inner"), b"payload", false).unwrap();
    let d = victim.subtree(&path("d")).unwrap().root();
    // An unrelated tree that holds the node's bytes as a file.
    let poison = empty
        .write(&path("blob"), &bytes_of(&*cas, d), false)
        .unwrap();

    let replica = MemoryCas::default().into_dyn();
    closure::copy(&*cas, &*replica, [poison.root()]).unwrap();
    Tree::open(replica.clone(), PROFILE, poison.root())
        .verify()
        .unwrap();
    assert!(replica.has(&d.into()).unwrap(), "the replica has the bytes");
    let copied = closure::copy(&*cas, &*replica, [victim.root()]).unwrap();
    // The victim's root and `inner`: the node of `d` is there already.
    assert_eq!(copied.blocks, 2);
    let mounted = Tree::open(replica.clone(), PROFILE, victim.root());
    mounted.verify().unwrap();
    assert_eq!(mounted.read(&path("d/inner")).unwrap(), "payload");
}

/// R1c. The same for a file index: a small file whose content is the root
/// index node of a larger file must not make a copy skip the larger file's
/// chunks.
#[test]
fn r1c_copy_is_complete_when_a_file_holds_the_bytes_of_an_index_node() {
    let cas = MemoryCas::default().into_dyn();
    // 256-byte chunks: an index node of two children fits in one.
    let profile = Profile::new(8, 2).unwrap();
    let bytes: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8).collect();
    let large = file::store(&*cas, profile, &bytes).unwrap();
    let node = bytes_of(&*cas, large.link.cid());
    assert!(node.len() as u64 <= profile.chunk_size());
    let empty = Tree::empty(cas.clone(), profile).unwrap();
    let tree = empty
        .write(&path("a"), &node, false)
        .unwrap()
        .insert(&path("b"), Entry::file(large))
        .unwrap();

    for roots in [vec![tree.root()], vec![tree.root(), large.link.cid()]] {
        let replica = MemoryCas::default().into_dyn();
        closure::copy(&*cas, &*replica, roots).unwrap();
        let mounted = Tree::open(replica, profile, tree.root());
        mounted.verify().unwrap();
        assert_eq!(mounted.read(&path("b")).unwrap(), bytes);
    }
}

/// R2. `apply` succeeds on a replica that lacks what an entry of the change
/// map links to. Decided: by design, replay builds directories and does not
/// read new content (SPEC 8.4, last paragraph). What the replica still lacks
/// is found by walking the result: `Tree::verify` names it, and a copy of the
/// result's root from the source repairs the replica. Before the fix of R1
/// that copy sent nothing, because the replica "had" the result's root.
#[test]
fn r2_replay_without_new_content_is_found_by_verify_and_repaired_by_copy() {
    let cas = MemoryCas::default().into_dyn();
    let empty = Tree::empty(cas.clone(), PROFILE).unwrap();
    let basis = empty.write(&path("keep"), b"keep", false).unwrap();
    let result = basis
        .write(&path("new"), b"new content", false)
        .unwrap()
        .write(&path("dir/deep"), b"deep content", false)
        .unwrap();
    let (cid, delta) = diff(&basis, &result).unwrap();
    let new_file = result.content(&path("new")).unwrap().link.cid();
    let new_directory = result.subtree(&path("dir")).unwrap().root();

    let replica = MemoryCas::default().into_dyn();
    closure::copy(&*cas, &*replica, [basis.root()]).unwrap();
    // The record and the change map arrive. What the edits link to does not.
    for block in [delta.changes, cid] {
        let _: Cid32 = replica.put(bytes_of(&*cas, block)).unwrap();
    }
    assert!(!replica.has(&new_file.into()).unwrap());
    assert!(!replica.has(&new_directory.into()).unwrap());

    // Replay succeeds and builds the declared result.
    let loaded = Delta::load(&*replica, cid).unwrap();
    assert_eq!(loaded, delta);
    let replayed = apply(&Tree::open(replica.clone(), PROFILE, basis.root()), &loaded).unwrap();
    assert_eq!(replayed.root(), result.root());

    // The replica holds the root without all that is under it, and a walk of
    // the result names a block it lacks.
    let lacking = replayed.verify().unwrap_err();
    let missing = lacking.missing_block().expect("verify names the block");
    assert!(
        [new_file, new_directory].contains(&missing),
        "{missing} is not what the replica lacks"
    );
    let walked = closure::walk(&*replica, [result.root()], |_| false)
        .find_map(Result::err)
        .expect("the closure is incomplete");
    assert!(walked.missing_block().is_some());

    // A copy of the result's root repairs it, although the replica has the
    // root: the new file, the new directory and the file in it.
    let copied = closure::copy(&*cas, &*replica, [result.root()]).unwrap();
    assert_eq!(copied.blocks, 3);
    replayed.verify().unwrap();
    assert_eq!(replayed.read(&path("new")).unwrap(), "new content");
    assert_eq!(replayed.read(&path("dir/deep")).unwrap(), "deep content");
}

/// A map node `{name: value}` stored by hand, so that it can hold what the
/// crate refuses to write.
fn directory_of(cas: &Arc<dyn Cas>, name: &str, value: Value) -> Cid<Bdasl> {
    let entries = [(Bytes::copy_from_slice(name.as_bytes()), value)];
    Map::build(cas.clone(), entries).unwrap().root()
}

/// R3. An entry `[0, <any raw link>, 0]` was accepted and read as an empty
/// file: reads of no bytes never looked at the link, so two encodings named
/// one file. Decided: an empty file's only link is the raw CID of the empty
/// byte string, checked without reading a block (SPEC 4.3, 5.1).
#[test]
fn r3_an_empty_file_links_to_the_empty_block_and_no_other() {
    let cas = MemoryCas::default().into_dyn();
    let empty = Tree::empty(cas.clone(), PROFILE).unwrap();
    let stored = file::store(&*cas, PROFILE, b"not empty at all").unwrap();
    let gone = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"never stored");
    for wrong in [stored.link.cid(), gone] {
        let content = content(wrong, 0);
        let entry = Entry::file(content);
        let is_entry_error = |error: &Error| matches!(error, Error::Entry { .. });
        assert!(is_entry_error(&entry.check(PROFILE).unwrap_err()));
        let decoded = Entry::from_value(PROFILE, &entry.to_value());
        assert!(is_entry_error(&decoded.unwrap_err()));

        // Reads, checks and rewrites of the file.
        let cas = &*cas;
        let results = [
            file::read(cas, PROFILE, content, 0, 0).map(drop),
            file::read(cas, PROFILE, content, 0, 1).map(drop),
            file::read_all(cas, PROFILE, content).map(drop),
            file::verify(cas, PROFILE, content),
            file::flat(cas, PROFILE, content).map(drop),
            file::verify_flat(cas, PROFILE, content, Blake3::of(b"")),
            file::rechunk(cas, PROFILE, content, small()).map(drop),
            file::overwrite(cas, PROFILE, content, 0, b"").map(drop),
        ];
        for (i, result) in results.into_iter().enumerate() {
            let error = result.expect_err("a wrong link for an empty file is accepted");
            assert!(is_entry_error(&error), "operation {i}: {error}");
        }

        // Writing it into a tree.
        let inserted = empty.insert(&path("f"), entry.clone());
        assert!(is_entry_error(&inserted.unwrap_err()));
        let built = Tree::build(empty.cas().clone(), PROFILE, [(path("f"), entry.clone())]);
        assert!(is_entry_error(&built.unwrap_err()));

        // Reading it from a directory that holds it.
        let root = directory_of(empty.cas(), "f", entry.to_value());
        let tree = Tree::open(empty.cas().clone(), PROFILE, root);
        let is_malformed_entry = |error: Error| matches!(error, Error::MalformedEntry { .. });
        assert!(is_malformed_entry(tree.lookup(&path("f")).unwrap_err()));
        assert!(is_malformed_entry(tree.read(&path("f")).unwrap_err()));
        assert!(is_malformed_entry(tree.verify().unwrap_err()));
        assert!(is_malformed_entry(
            tree.list(&Path::root(), None, 10).unwrap_err()
        ));
        let walked: Result<Vec<_>, _> = tree.walk().unwrap().collect();
        assert!(is_malformed_entry(walked.unwrap_err()));

        // And from a change map.
        let delta = Delta {
            profile: PROFILE,
            basis: empty.root(),
            result: root,
            changes: directory_of(empty.cas(), "f", entry.to_value()),
        };
        let edits: Result<Vec<_>, _> = delta.edits(empty.cas().clone()).unwrap().collect();
        assert!(matches!(edits, Err(Error::MalformedChange { .. })));
        assert!(matches!(
            apply(&empty, &delta),
            Err(Error::MalformedChange { .. })
        ));
    }

    // The one link an empty file has, and the tree it makes.
    let canonical = Entry::file(Content {
        link: FileLink::Flat(Blake3::of(b"")),
        size: 0,
    });
    canonical.check(PROFILE).unwrap();
    let written = empty.write(&path("f"), b"", false).unwrap();
    assert_eq!(written.lookup(&path("f")).unwrap(), Some(canonical.clone()));
    assert_eq!(
        empty.insert(&path("f"), canonical).unwrap().root(),
        written.root()
    );
    // A manifest is not it either.
    let manifest = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"");
    assert!(Entry::file(content(manifest, 0)).check(PROFILE).is_err());
}

/// R4. The documentation of `closure::walk` said that a block comes before
/// the blocks it links to. That is false when a block is shared: it comes
/// where it is first reached. Decided: the documentation now says so. Each
/// block comes once, after some block that links to it unless it is a root.
#[test]
fn r4_walk_yields_each_block_once_where_it_is_first_reached() {
    let cas = MemoryCas::default().into_dyn();
    let empty = Tree::empty(cas.clone(), PROFILE).unwrap();
    let tree = empty
        .write(&path("a"), b"shared", false)
        .unwrap()
        .write(&path("b/copy"), b"shared", false)
        .unwrap()
        .write(&path("b/other"), b"other", false)
        .unwrap();
    let shared = tree.content(&path("a")).unwrap().link.cid();
    let b = tree.subtree(&path("b")).unwrap().root();
    let blocks: Vec<_> = closure::walk(&*cas, [tree.root()], |_| false)
        .map(Result::unwrap)
        .collect();
    let order: Vec<_> = blocks.iter().map(|(cid, _)| *cid).collect();
    let position = |cid| order.iter().position(|seen| *seen == cid).unwrap();

    // Each block once.
    assert_eq!(order.iter().collect::<HashSet<_>>().len(), order.len());
    assert_eq!(order.len(), 4);
    // The root first, and every other block after one that links to it.
    assert_eq!(order[0], tree.root());
    for (i, (cid, _)) in blocks.iter().enumerate().skip(1) {
        let linked = blocks[..i]
            .iter()
            .any(|(from, bytes)| closure::links(*from, bytes).unwrap().contains(cid));
        assert!(linked, "{cid} comes before every block that links to it");
    }
    // `b` links to the shared block, and comes after it: the block was first
    // reached through `a`.
    assert!(position(shared) < position(b));

    // A skipped block is not yielded, and nothing is reached through it.
    let skipped: Vec<_> = closure::walk(&*cas, [tree.root()], |cid| *cid == b)
        .map(|block| block.unwrap().0)
        .collect();
    assert_eq!(skipped, [tree.root(), shared]);
}

/// R5. `file::verify` kept one set of checked blocks for each index node, so
/// it read a chunk once for every node that links to it: a few blocks could
/// cost many reads. Decided: one set for the whole file, so the reads are at
/// most the blocks the file is stored in (SPEC 4.3, last paragraph).
#[test]
fn r5_verify_reads_a_shared_chunk_once() {
    let recording = Arc::new(Recording::default());
    let cas: Arc<dyn Cas> = recording.clone();
    let profile = small();
    let chunks: Vec<_> = (0..4u8).map(|i| raw_block(&*cas, &[i; 16])).collect();
    // Four level-1 nodes, each the same four chunks in another order.
    let nodes: Vec<_> = (0..4)
        .map(|shift| {
            let children: Vec<_> = (0..4).map(|i| (16, chunks[(i + shift) % 4])).collect();
            (64, record_block(&*cas, &index(&children)))
        })
        .collect();
    let root = record_block(&*cas, &index(&nodes));
    let content = content(root, 256);
    let stored = recording.cas.len();
    assert_eq!(stored, 9);
    recording.take();
    file::verify(&*cas, profile, content).unwrap();
    let reads = recording.take();
    assert_eq!(reads.len(), stored, "each block is read once");
    assert_eq!(reads.iter().collect::<HashSet<_>>().len(), stored);

    // A whole node that repeats is read once too: 16 times the same level-1
    // node under four equal level-2 nodes is three index nodes and a chunk.
    let chunk = raw_block(&*cas, &[7; 16]);
    let level1 = record_block(&*cas, &index(&[(16, chunk); 4]));
    let level2 = record_block(&*cas, &index(&[(64, level1); 4]));
    let level3 = record_block(&*cas, &index(&[(256, level2); 4]));
    let repeated = file::store(&*cas, profile, &[7; 1024]).unwrap();
    assert_eq!(repeated.link.cid(), level3);
    recording.take();
    file::verify(&*cas, profile, repeated).unwrap();
    assert_eq!(recording.take().len(), 4);
}

/// R6. Which error a record of the wrong kind gives. Decided (SPEC 10):
/// where a file index node or a delta record belongs, a `$type` this format
/// does not define is `Error::Unsupported`, and a record of this format of
/// another kind is `Error::Malformed`. Where a map node belongs, anything
/// else is malformed, as the map reader reports it: `Error::Map`. Before, a
/// map node read as a file index was "unsupported", as if another reader
/// could make a file of it.
#[test]
fn r6_unsupported_is_a_type_of_another_format_and_malformed_a_record_out_of_place() {
    let cas = MemoryCas::default().into_dyn();
    let size = PROFILE.chunk_size() + 1;
    let raw = raw_block(&*cas, &[0; 16]);
    let future = record("vc.cov.fs.x2.file", "children", vec![]);
    let leaf = Map::build(cas.clone(), [("k".into(), Value::Null)]).unwrap();
    let index_node = index(&[(16, raw)]);
    let empty = Tree::empty(cas.clone(), PROFILE).unwrap();
    let (delta_cid, delta) = diff(&empty, &empty).unwrap();

    // Where a file index node belongs.
    let as_file = |cid| file::read(&*cas, PROFILE, content(cid, size), 0, 1);
    let unknown = as_file(record_block(&*cas, &future)).unwrap_err();
    assert!(
        matches!(&unknown, Error::Unsupported { what: "record type", found } if found == "vc.cov.fs.x2.file"),
        "{unknown}"
    );
    for known in [leaf.root(), delta_cid] {
        let error = as_file(known).unwrap_err();
        assert!(
            matches!(error, Error::Malformed { cid, .. } if cid == known),
            "{error}"
        );
        assert!(matches!(
            file::resolve(&*cas, PROFILE, link(known)),
            Err(Error::Malformed { .. })
        ));
    }

    // Where a delta record belongs.
    let unknown = Delta::decode(&future.encode().unwrap()).unwrap_err();
    assert!(matches!(unknown, Error::Unsupported { .. }), "{unknown}");
    let unknown = Delta::load(&*cas, record_block(&*cas, &future)).unwrap_err();
    assert!(matches!(unknown, Error::Unsupported { .. }), "{unknown}");
    for known in [
        index_node.encode().unwrap(),
        bytes_of(&*cas, leaf.root()).to_vec(),
    ] {
        let error = Delta::decode(&known).unwrap_err();
        assert!(matches!(error, Error::Malformed { .. }), "{error}");
    }
    // A delta record of a profile of another family is unsupported too.
    let foreign = Value::Map(BTreeMap::from([
        (
            "$type".to_owned(),
            Value::String("vc.cov.fs.x1.delta".into()),
        ),
        (
            "profile".to_owned(),
            Value::String("vc.cov.fs.x1.posix.c20.f10".into()),
        ),
        ("basisTree".to_owned(), Value::Link(delta.basis)),
        ("resultTree".to_owned(), Value::Link(delta.result)),
        ("changes".to_owned(), Value::Link(delta.changes)),
    ]));
    let error = Delta::decode(&foreign.encode().unwrap()).unwrap_err();
    assert!(
        matches!(
            error,
            Error::Unsupported {
                what: "profile",
                ..
            }
        ),
        "{error}"
    );

    // Where a map node belongs: malformed, from the map reader, whatever the
    // `$type`.
    let future_leaf = record("vc.cov.prolly.leaf2", "entries", vec![]);
    for other in [
        record_block(&*cas, &future_leaf),
        record_block(&*cas, &index_node),
        delta_cid,
    ] {
        let error = Tree::open(cas.clone(), PROFILE, other)
            .lookup(&path("x"))
            .unwrap_err();
        let is_map_error = matches!(
            &error,
            Error::Map { source: prolly::Error::Malformed { cid } } if *cid == other
        );
        assert!(is_map_error, "{error}");
        assert_eq!(error.missing_block(), None);
    }
}

/// R7. A link has exactly one CID encoding under SPEC 1.2. Its bytes
/// consist of `d8 2a 58 25 00` followed by the 36-byte CID.
#[test]
fn r7_a_link_has_one_encoding() {
    let cid = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"x");
    let good = Value::Link(cid).encode().unwrap();
    assert_eq!(&good[..5], &[0xd8, 0x2a, 0x58, 0x25, 0x00]);
    assert_eq!(Value::decode(&good).unwrap(), Value::Link(cid));
    let binary = cid.to_bytes();
    assert_eq!(&binary[..4], &[0x01, 0x55, 0x1e, 0x20]);

    // The version as a two-byte varint.
    let mut long = vec![0xd8, 0x2a, 0x58, 0x26, 0x00, 0x81, 0x00];
    long.extend_from_slice(&binary[1..]);
    assert!(Value::decode(&long).is_err());
    // The codec as a two-byte varint.
    let mut long = vec![0xd8, 0x2a, 0x58, 0x26, 0x00, 0x01, 0xd5, 0x00];
    long.extend_from_slice(&binary[2..]);
    assert!(Value::decode(&long).is_err());
    // The digest length as a two-byte varint.
    let mut long = vec![0xd8, 0x2a, 0x58, 0x26, 0x00, 0x01, 0x55, 0x1e, 0xa0, 0x00];
    long.extend_from_slice(&binary[4..]);
    assert!(Value::decode(&long).is_err());
    // Without the leading zero byte, and with another byte in its place.
    let mut bare = vec![0xd8, 0x2a, 0x58, 0x24];
    bare.extend_from_slice(&binary);
    assert!(Value::decode(&bare).is_err());
    let mut other = good.clone();
    other[4] = 0x01;
    assert!(Value::decode(&other).is_err());
    // The byte string's length in a longer head.
    let mut wide = vec![0xd8, 0x2a, 0x59, 0x00, 0x25, 0x00];
    wide.extend_from_slice(&binary);
    assert!(Value::decode(&wide).is_err());
    // The tag in a longer head, and another tag.
    let mut tagged = vec![0xd9, 0x00, 0x2a];
    tagged.extend_from_slice(&good[2..]);
    assert!(Value::decode(&tagged).is_err());
    let mut tagged = good.clone();
    tagged[1] = 0x2b;
    assert!(Value::decode(&tagged).is_err());
    // A digest that is too short or too long, another codec, another hash.
    for (header, digest) in [
        ([0x01, 0x55, 0x1e, 0x1f], 31),
        ([0x01, 0x55, 0x1e, 0x21], 33),
        ([0x01, 0x70, 0x1e, 0x20], 32),
        ([0x01, 0x55, 0x11, 0x14], 20),
        ([0x01, 0x55, 0x13, 0x20], 32),
    ] {
        let mut link = vec![0xd8, 0x2a, 0x58, 1 + 4 + digest as u8, 0x00];
        link.extend_from_slice(&header);
        link.extend(std::iter::repeat_n(7, digest));
        assert!(Value::decode(&link).is_err(), "{header:x?}");
    }

    // A SHA-256 link, a boolean and a negative integer are DRISL (step 1 of
    // SPEC 1.2), and are rejected by the rule of the place they are in
    // (step 2).
    let sha256 = Cid::<Bdasl>::of(Codec::Raw, HashFn::Sha256, b"x");
    assert_eq!(
        Value::decode(&Value::Link(sha256).encode().unwrap()).unwrap(),
        Value::Link(sha256)
    );
    assert_eq!(Value::decode(&[0xf5]).unwrap(), Value::Bool(true));
    assert_eq!(Value::decode(&[0x20]).unwrap(), Value::Integer(-1));
    let file = |link, size| Value::List(vec![Value::Integer(0), Value::Link(link), size]);
    for value in [
        Value::Bool(true),
        Value::Integer(-1),
        file(sha256, Value::Integer(1)),
        file(cid, Value::Integer(-1)),
        file(cid, Value::Bool(true)),
        Value::List(vec![Value::Integer(3), Value::Link(sha256)]),
        Value::List(vec![
            Value::Integer(3),
            Value::Link(cid.with_codec(Codec::Drisl).with_codec(Codec::Raw)),
        ]),
    ] {
        let error = Entry::from_value(PROFILE, &value).unwrap_err();
        assert!(matches!(error, Error::Entry { .. }), "{value:?}: {error}");
    }
}

/// R8. A few blocks can stand for a tree with exponentially many paths: a
/// directory that holds the directory below it under two names. `changes`
/// yields one edit for each path that differs, as SPEC 8.3 defines, so its
/// output is not bounded by the blocks it reads. This was an observation, and
/// the decision was to document that a caller bounds untrusted work. What
/// can be relied on is that `changes` is lazy: the caller can stop, and the
/// first edits cost only the blocks on the way to them.
#[test]
fn r8_a_few_blocks_stand_for_many_paths_and_changes_is_lazy() {
    let recording = Arc::new(Recording::default());
    let cas: Arc<dyn Cas> = recording.clone();
    let empty = Tree::empty(cas.clone(), PROFILE).unwrap();
    let depth = 10;
    let tower = |bytes: &[u8]| {
        let mut tree = empty.write(&path("f"), bytes, false).unwrap();
        for _ in 0..depth {
            let below = Entry::directory(tree.root());
            let both = [(path("l"), below.clone()), (path("r"), below)];
            tree = Tree::build(cas.clone(), PROFILE, both).unwrap();
        }
        tree
    };
    let (old, new) = (tower(b"old"), tower(b"new"));
    let blocks = closure::walk(&*cas, [old.root(), new.root()], |_| false).count();
    assert_eq!(blocks, 2 * (depth + 2));

    // One edit for each of the 2^depth paths, from 24 blocks.
    let old = Tree::open(cas.clone(), PROFILE, old.root());
    let new = Tree::open(cas.clone(), PROFILE, new.root());
    assert_eq!(changes(&old, &new).unwrap().count(), 1 << depth);

    // The first edit is found after reading one path of each tree.
    let old = Tree::open(cas.clone(), PROFILE, old.root());
    let new = Tree::open(cas.clone(), PROFILE, new.root());
    recording.take();
    let first = changes(&old, &new).unwrap().next().unwrap().unwrap();
    assert_eq!(first.0.depth(), depth + 1);
    assert!(matches!(first.1, Edit::Set(Entry::File { .. })));
    assert!(recording.take().len() <= 2 * (depth + 1));

    // A check of the whole tree does not walk every path: a directory that
    // occurs several times is checked once.
    recording.take();
    new.verify().unwrap();
    assert!(recording.take().len() <= 4 * (depth + 2));
}

// ---------------------------------------------------------------------------
// A model of trees, written from SPEC.md, for randomized comparison.
// ---------------------------------------------------------------------------

/// SplitMix64, so that the cases are the same on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.below(den) < num
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

type Name = Vec<u8>;
type Names = Vec<Name>;
type Dir = BTreeMap<Name, Node>;
/// An edit of the model: the names of a path, and what to set there.
type ModelEdit = (Names, Option<Node>);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
    File(Vec<u8>, bool),
    Link(Vec<u8>),
    Dir(Dir),
}

/// Names that sort in ways that separate path-key order from other orders.
const NAMES: &[&[u8]] = &[
    b"a", b"b", b"a\x01", b"a.", b"ab", b"A", b"\xff", b"a b", b"c", b"...", b"a\x01b",
];

fn random_node(rng: &mut Rng, depth: usize) -> Node {
    match rng.below(if depth == 0 { 3 } else { 7 }) {
        0 | 1 => {
            let len = rng.below(3);
            let bytes = (0..len).map(|_| b'x' + rng.below(2) as u8).collect();
            Node::File(bytes, rng.chance(1, 4))
        }
        2 => Node::Link(vec![b't' + rng.below(2) as u8]),
        _ => Node::Dir(random_dir(rng, depth - 1)),
    }
}

fn random_dir(rng: &mut Rng, depth: usize) -> Dir {
    let count = rng.below(5);
    (0..count)
        .map(|_| (rng.pick(NAMES).to_vec(), random_node(rng, depth)))
        .collect()
}

fn entry_of(cas: &Arc<dyn Cas>, profile: Profile, node: &Node) -> Entry {
    match node {
        Node::File(bytes, executable) => Entry::File {
            executable: *executable,
            content: file::store(&**cas, profile, bytes).unwrap(),
        },
        Node::Link(target) => Entry::symlink(target.clone()),
        Node::Dir(dir) => Entry::directory(store_dir(cas, profile, dir)),
    }
}

/// The root of a model directory, built bottom up with the map builder and
/// not with this crate's tree builder.
fn store_dir(cas: &Arc<dyn Cas>, profile: Profile, dir: &Dir) -> Cid<Bdasl> {
    let entries: Vec<_> = dir
        .iter()
        .map(|(name, node)| {
            let value = entry_of(cas, profile, node).to_value();
            (Bytes::from(name.clone()), value)
        })
        .collect();
    Map::build(cas.clone(), entries).unwrap().root()
}

fn get<'a>(dir: &'a Dir, names: &[Name]) -> Option<&'a Node> {
    let (first, rest) = names.split_first()?;
    let node = dir.get(first)?;
    if rest.is_empty() {
        return Some(node);
    }
    match node {
        Node::Dir(dir) => get(dir, rest),
        _ => None,
    }
}

/// Set or remove, creating directories on the way to a set.
fn put(dir: &mut Dir, names: &[Name], node: Option<Node>) {
    let (first, rest) = names.split_first().unwrap();
    if rest.is_empty() {
        match node {
            Some(node) => drop(dir.insert(first.clone(), node)),
            None => drop(dir.remove(first)),
        }
        return;
    }
    if node.is_none() && !dir.contains_key(first) {
        return;
    }
    let child = dir
        .entry(first.clone())
        .or_insert_with(|| Node::Dir(Dir::new()));
    let Node::Dir(child) = child else {
        panic!("a parent is not a directory");
    };
    put(child, rest, node);
}

fn key_of(names: &[Name]) -> Vec<u8> {
    names.join(&0u8)
}

fn to_path(names: &[Name]) -> Path {
    Path::from_names(names).unwrap()
}

/// A path that often names something in `dir`.
fn random_names(rng: &mut Rng, dir: &Dir) -> Names {
    let mut names = Names::new();
    let mut here = Some(dir);
    let depth = 1 + rng.below(4);
    for _ in 0..depth {
        let existing: Vec<&Name> = here.map(|dir| dir.keys().collect()).unwrap_or_default();
        let name = if !existing.is_empty() && rng.chance(2, 3) {
            (*rng.pick(&existing)).clone()
        } else {
            rng.pick(NAMES).to_vec()
        };
        here = match here.and_then(|dir| dir.get(&name)) {
            Some(Node::Dir(dir)) => Some(dir),
            _ => None,
        };
        names.push(name);
    }
    names
}

/// SPEC 8.3.
fn model_changes(b: &Dir, r: &Dir, prefix: &mut Names, out: &mut Vec<ModelEdit>) {
    let names: BTreeSet<&Name> = b.keys().chain(r.keys()).collect();
    for name in names {
        prefix.push(name.clone());
        match (b.get(name), r.get(name)) {
            (old, new) if old == new => {}
            (Some(Node::Dir(old)), Some(Node::Dir(new))) => model_changes(old, new, prefix, out),
            (_, None) => out.push((prefix.clone(), None)),
            (_, Some(new)) => out.push((prefix.clone(), Some(new.clone()))),
        }
        prefix.pop();
    }
}

/// Whether one of the sorted, distinct `keys` lies under another.
fn nested(keys: &[Vec<u8>]) -> bool {
    keys.iter().any(|key| {
        keys.iter()
            .any(|other| other.len() > key.len() && other.starts_with(key) && other[key.len()] == 0)
    })
}

/// Whether a name on the way to `names` is, in `dir`, something that is not
/// a directory.
fn through_a_file(dir: &Dir, names: &[Name]) -> bool {
    (1..names.len()).any(|len| {
        matches!(
            get(dir, &names[..len]),
            Some(Node::File(..) | Node::Link(_))
        )
    })
}

/// The edits of the model as this crate's edits, with their content stored.
fn given(cas: &Arc<dyn Cas>, profile: Profile, edits: &[ModelEdit]) -> Vec<(Path, Option<Entry>)> {
    edits
        .iter()
        .map(|(names, node)| {
            let entry = node.as_ref().map(|node| entry_of(cas, profile, node));
            (to_path(names), entry)
        })
        .collect()
}

/// m1. `Tree::edit` against the model: lenient edits build the tree that the
/// map builder makes of the edited model, or fail where the documentation
/// says they do.
#[test]
fn m1_edit_against_the_model() {
    let cas = MemoryCas::default().into_dyn();
    let profile = small();
    let mut rng = Rng(1);
    let (mut compared, mut rejected) = (0, 0);
    for case in 0..2500 {
        let mut model = random_dir(&mut rng, 3);
        let root = store_dir(&cas, profile, &model);
        let tree = Tree::open(cas.clone(), profile, root);
        let count = rng.below(6);
        let edits: Vec<ModelEdit> = (0..count)
            .map(|_| {
                let names = random_names(&mut rng, &model);
                let node = (!rng.chance(1, 3)).then(|| random_node(&mut rng, 2));
                (names, node)
            })
            .collect();
        let mut keys: Vec<_> = edits.iter().map(|(names, _)| key_of(names)).collect();
        keys.sort();
        let duplicate = keys.windows(2).any(|pair| pair[0] == pair[1]);
        let blocked = edits.iter().any(|(names, _)| through_a_file(&model, names));
        let edited = tree.edit(given(&cas, profile, &edits));
        if duplicate || nested(&keys) || blocked {
            rejected += 1;
            let error = edited.expect_err("edits that conflict are accepted");
            let expected = matches!(error, Error::Conflict { .. } | Error::NotADirectory { .. });
            assert!(expected, "case {case}: {error}: {edits:?} on {model:?}");
            continue;
        }
        compared += 1;
        for (names, node) in &edits {
            put(&mut model, names, node.clone());
        }
        let edited = edited.unwrap_or_else(|error| panic!("case {case}: {error}: {edits:?}"));
        let expected = store_dir(&cas, profile, &model);
        assert_eq!(edited.root(), expected, "case {case}: {edits:?}");
    }
    assert!(compared > 500 && rejected > 100, "{compared} {rejected}");
}

/// m2. `changes`, `diff` and `apply` against the model: the change map is
/// the one SPEC 8.3 defines, and replaying it gives the result.
#[test]
fn m2_diff_and_apply_against_the_model() {
    let cas = MemoryCas::default().into_dyn();
    let profile = small();
    let mut rng = Rng(2);
    let mut total = 0;
    for case in 0..2000 {
        let basis = random_dir(&mut rng, 3);
        let mut result = if rng.chance(1, 4) {
            random_dir(&mut rng, 3)
        } else {
            basis.clone()
        };
        for _ in 0..rng.below(5) {
            let names = random_names(&mut rng, &result);
            if through_a_file(&result, &names) {
                continue;
            }
            let node = (!rng.chance(1, 3)).then(|| random_node(&mut rng, 2));
            put(&mut result, &names, node);
        }
        let b = Tree::open(cas.clone(), profile, store_dir(&cas, profile, &basis));
        let r = Tree::open(cas.clone(), profile, store_dir(&cas, profile, &result));
        let mut expected = Vec::new();
        model_changes(&basis, &result, &mut Names::new(), &mut expected);
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(names, node)| {
                let edit = match node {
                    Some(node) => Edit::Set(entry_of(&cas, profile, &node)),
                    None => Edit::Remove,
                };
                (to_path(&names), edit)
            })
            .collect();
        let lazy: Vec<_> = changes(&b, &r).unwrap().map(Result::unwrap).collect();
        assert_eq!(lazy, expected, "case {case}");
        let (cid, delta) = diff(&b, &r).unwrap();
        let stored: Vec<_> = delta
            .edits(cas.clone())
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(stored, expected, "case {case}");
        assert_eq!(Delta::load(&*cas, cid).unwrap(), delta);
        assert_eq!(delta.is_empty(), expected.is_empty());
        total += stored.len();
        assert_eq!(apply(&b, &delta).unwrap().root(), r.root(), "case {case}");
    }
    assert!(total > 1000, "{total}");
}

/// SPEC 8.4: whether `edits`, sorted by key and distinct, are the canonical
/// change map for `basis`.
fn model_canonical(basis: &Dir, edits: &[ModelEdit]) -> Result<(), &'static str> {
    let keys: Vec<_> = edits.iter().map(|(names, _)| key_of(names)).collect();
    if nested(&keys) {
        return Err("edit below edit");
    }
    for (names, node) in edits {
        for len in 1..names.len() {
            match get(basis, &names[..len]) {
                Some(Node::Dir(_)) => {}
                _ => return Err("parent"),
            }
        }
        match (get(basis, names), node) {
            (None, None) => return Err("remove absent"),
            (Some(old), Some(new)) if old == new => return Err("set equal"),
            (Some(Node::Dir(_)), Some(Node::Dir(_))) => return Err("directory over directory"),
            _ => {}
        }
    }
    Ok(())
}

/// m3. `apply` accepts a change map exactly when it is the canonical one for
/// its basis (SPEC 8.4), and what it accepts is what `diff` makes (law 7).
#[test]
fn m3_apply_rejects_what_is_not_canonical() {
    let cas = MemoryCas::default().into_dyn();
    let profile = small();
    let mut rng = Rng(3);
    let (mut accepted, mut rejected) = (0, 0);
    for case in 0..3500 {
        let basis = random_dir(&mut rng, 3);
        let b = Tree::open(cas.clone(), profile, store_dir(&cas, profile, &basis));
        // Some edits: canonical ones for a random result, then perhaps
        // disturbed; or random ones.
        let mut edits: BTreeMap<Vec<u8>, ModelEdit> = BTreeMap::new();
        if rng.chance(2, 3) {
            let mut result = basis.clone();
            for _ in 0..1 + rng.below(4) {
                let names = random_names(&mut rng, &result);
                if through_a_file(&result, &names) {
                    continue;
                }
                let node = (!rng.chance(1, 3)).then(|| random_node(&mut rng, 2));
                put(&mut result, &names, node);
            }
            let mut canonical = Vec::new();
            model_changes(&basis, &result, &mut Names::new(), &mut canonical);
            for (names, node) in canonical {
                edits.insert(key_of(&names), (names, node));
            }
        }
        for _ in 0..rng.below(3) {
            let names = random_names(&mut rng, &basis);
            let node = match rng.below(4) {
                0 => None,
                // What the basis has there, or has above it.
                1 => get(&basis, &names).cloned(),
                _ => Some(random_node(&mut rng, 2)),
            };
            edits.insert(key_of(&names), (names, node));
        }
        let edits: Vec<_> = edits.into_values().collect();
        let verdict = model_canonical(&basis, &edits);
        // What the edits would build if they were simply carried out.
        let mut result = basis.clone();
        let mut carried = true;
        for (names, node) in &edits {
            if through_a_file(&result, names) {
                carried = false;
                break;
            }
            put(&mut result, names, node.clone());
        }
        let result_root = if carried {
            store_dir(&cas, profile, &result)
        } else {
            b.root()
        };
        let entries: Vec<_> = edits
            .iter()
            .map(|(names, node)| {
                let value = match node {
                    Some(node) => entry_of(&cas, profile, node).to_value(),
                    None => Value::Null,
                };
                (Bytes::from(key_of(names)), value)
            })
            .collect();
        let delta = Delta {
            profile,
            basis: b.root(),
            result: result_root,
            changes: Map::build(cas.clone(), entries).unwrap().root(),
        };
        let applied = apply(&b, &delta);
        match verdict {
            Ok(()) => {
                accepted += 1;
                let tree = applied
                    .unwrap_or_else(|error| panic!("case {case}: {error}: {edits:?} on {basis:?}"));
                assert_eq!(tree.root(), result_root);
                // Uniqueness: it is the delta `diff` makes.
                let (_, direct) = diff(&b, &tree).unwrap();
                assert_eq!(direct, delta, "case {case}");
            }
            Err(why) => {
                rejected += 1;
                assert!(
                    matches!(applied, Err(Error::InvalidDelta { .. })),
                    "case {case}: the model says {why}, apply says {:?}: {edits:?} on {basis:?}",
                    applied.as_ref().map(Tree::root)
                );
            }
        }
    }
    assert!(accepted > 500 && rejected > 500, "{accepted} {rejected}");
}

/// m4. Wide directories: maps of several nodes, edited, compared with the
/// map builder, and taken there and back by deltas.
#[test]
fn m4_wide_directories() {
    let cas = MemoryCas::default().into_dyn();
    let profile = small();
    let mut rng = Rng(4);
    let file = |rng: &mut Rng| Node::File(vec![b'0' + rng.below(4) as u8], false);
    for case in 0..30 {
        let mut model = Dir::new();
        let width = 50 + rng.below(700);
        for d in 0..1 + rng.below(3) {
            let mut dir = Dir::new();
            for _ in 0..width {
                let name = format!("n{:04}", rng.below(2000)).into_bytes();
                dir.insert(name, file(&mut rng));
            }
            model.insert(format!("d{d}").into_bytes(), Node::Dir(dir));
        }
        let mut tree = Tree::open(cas.clone(), profile, store_dir(&cas, profile, &model));
        for _round in 0..4 {
            let mut edits: BTreeMap<Vec<u8>, ModelEdit> = BTreeMap::new();
            for _ in 0..rng.below(120) {
                let d = format!("d{}", rng.below(4)).into_bytes();
                let n = format!("n{:04}", rng.below(2000)).into_bytes();
                let names = vec![d, n];
                let node = rng.chance(1, 2).then(|| file(&mut rng));
                edits.insert(key_of(&names), (names, node));
            }
            let edits: Vec<_> = edits.into_values().collect();
            let before = tree.clone();
            tree = tree.edit(given(&cas, profile, &edits)).unwrap();
            for (names, node) in edits {
                put(&mut model, &names, node);
            }
            assert_eq!(tree.root(), store_dir(&cas, profile, &model), "case {case}");
            let (_, delta) = diff(&before, &tree).unwrap();
            assert_eq!(apply(&before, &delta).unwrap().root(), tree.root());
            let (_, back) = diff(&tree, &before).unwrap();
            assert_eq!(apply(&tree, &back).unwrap().root(), before.root());
        }
        tree.verify().unwrap();
    }
}

// ---------------------------------------------------------------------------
// Files: the layout of SPEC 4.1 written out independently, and shapes that
// are not canonical.
// ---------------------------------------------------------------------------

/// SPEC 4.1, with its own grouping.
fn spec_link(cas: &dyn Cas, profile: Profile, bytes: &[u8]) -> Cid<Bdasl> {
    let (c, f) = (profile.chunk_size() as usize, profile.fanout());
    if bytes.len() <= c {
        return raw_block(cas, bytes);
    }
    let mut items: Vec<(i64, Cid<Bdasl>)> = bytes
        .chunks(c)
        .map(|chunk| (chunk.len() as i64, raw_block(cas, chunk)))
        .collect();
    while items.len() > 1 {
        items = items
            .chunks(f)
            .map(|group| {
                let length = group.iter().map(|item| item.0).sum();
                (length, record_block(cas, &index(group)))
            })
            .collect();
    }
    items[0].1
}

/// f1. The layout, reads, overwrites, the flat CID and a change of profile
/// against SPEC 4.1 written out independently, at every size around the
/// cutoffs of several profiles.
#[test]
fn f1_layout_reads_and_overwrites() {
    let mut rng = Rng(5);
    for (chunk_bits, fanout_bits) in [(0, 1), (1, 1), (2, 1), (2, 2), (4, 2), (3, 3)] {
        let profile = Profile::new(chunk_bits, fanout_bits).unwrap();
        let (c, f) = (profile.chunk_size() as usize, profile.fanout());
        let mut sizes: Vec<usize> = (0..=70).collect();
        for power in 1..4 {
            let full = c * f.pow(power);
            if full <= 5000 {
                sizes.extend([full - 1, full, full + 1, 2 * full, 2 * full + 1]);
            }
        }
        for size in sizes {
            let cas = MemoryCas::default();
            let bytes: Vec<u8> = (0..size).map(|_| rng.below(4) as u8).collect();
            let expected = spec_link(&cas, profile, &bytes);
            let stored = file::store(&cas, profile, &bytes).unwrap();
            assert_eq!((stored.link.cid(), stored.size), (expected, size as u64));
            assert_eq!(stored.link.as_flat().is_some(), size <= c);
            // In pieces.
            let mut writer = file::Writer::new(&cas, profile);
            let mut rest = &bytes[..];
            while !rest.is_empty() {
                let take = 1 + rng.below(rest.len().min(3 * c + 1));
                writer.write(&rest[..take]).unwrap();
                writer.write(&[]).unwrap();
                rest = &rest[take..];
            }
            assert_eq!(writer.finish().unwrap(), stored, "{profile} {size}");
            file::verify(&cas, profile, stored).unwrap();
            assert_eq!(file::read_all(&cas, profile, stored).unwrap(), bytes);
            assert_eq!(file::resolve(&cas, profile, stored.link).unwrap(), stored);
            // The flat CID names the bytes, whatever the profile.
            let flat = Blake3::of(&bytes);
            assert_eq!(file::flat(&cas, profile, stored).unwrap(), flat);
            file::verify_flat(&cas, profile, stored, flat).unwrap();
            let other = Profile::new(1, 2).unwrap();
            let moved = file::rechunk(&cas, profile, stored, other).unwrap();
            assert_eq!(moved.link.cid(), spec_link(&cas, other, &bytes));
            assert_eq!(file::flat(&cas, other, moved).unwrap(), flat);
            let wrong = Blake3::of(b"other bytes");
            assert!(matches!(
                file::verify_flat(&cas, profile, stored, wrong),
                Err(Error::FlatMismatch { expected, found }) if expected == wrong && found == flat
            ));
            // A flat blob of any length becomes the same file; one longer
            // than a chunk is not a file until it is cut.
            raw_block(&cas, &bytes);
            assert_eq!(file::import_flat(&cas, profile, flat).unwrap(), stored);
            let resolved = file::resolve(&cas, profile, FileLink::Flat(flat));
            assert_eq!(resolved.is_ok(), size <= c, "{profile} {size}");
            assert!(matches!(
                file::import_flat(&cas, profile, wrong),
                Err(Error::Missing { cid }) if cid == wrong.into()
            ));
            for _ in 0..6 {
                let offset = rng.below(size + 2);
                let len = rng.below(size + 3);
                let end = (offset + len).min(size);
                let expected = if offset < end {
                    &bytes[offset..end]
                } else {
                    &[][..]
                };
                let read = file::read(&cas, profile, stored, offset as u64, len as u64);
                assert_eq!(read.unwrap(), expected, "{profile} {size} {offset} {len}");
                // Overwrite.
                let data: Vec<u8> = (offset..end).map(|_| 9).collect();
                let over = file::overwrite(&cas, profile, stored, offset as u64, &data);
                if offset <= size {
                    let mut patched = bytes.clone();
                    patched[offset..end.max(offset)].copy_from_slice(&data);
                    let over = over.unwrap();
                    assert_eq!(over.link.cid(), spec_link(&cas, profile, &patched));
                } else {
                    assert!(matches!(over, Err(Error::Entry { .. })));
                }
            }
            let past = file::overwrite(&cas, profile, stored, size as u64, &[1]);
            assert!(matches!(past, Err(Error::Entry { .. })));
            let nothing = file::read(&cas, profile, stored, u64::MAX, u64::MAX);
            assert_eq!(nothing.unwrap(), "");
        }
    }
}

/// An index over `bytes` of `level`, cut at random or as the layout cuts.
fn shape(rng: &mut Rng, cas: &dyn Cas, profile: Profile, bytes: &[u8], level: u32) -> Cid<Bdasl> {
    if level == 0 {
        return raw_block(cas, bytes);
    }
    let (c, f) = (profile.chunk_size() as usize, profile.fanout());
    let span = c * f.pow(level - 1);
    let mut parts: Vec<&[u8]> = bytes.chunks(span).collect();
    match rng.below(12) {
        // Move a boundary.
        0 if bytes.len() >= 2 => {
            let cut = 1 + rng.below(bytes.len() - 1);
            parts = vec![&bytes[..cut], &bytes[cut..]];
        }
        // Cut the last part in two.
        1 => {
            if let Some(last) = parts.pop() {
                if last.len() >= 2 {
                    let cut = 1 + rng.below(last.len() - 1);
                    parts.extend([&last[..cut], &last[cut..]]);
                } else {
                    parts.push(last);
                }
            }
        }
        // An empty child at the end.
        2 => parts.push(&[]),
        _ => {}
    }
    let children: Vec<_> = parts
        .iter()
        .map(|part| {
            // Now and then a child of another level.
            let below = match rng.below(40) {
                0 => level.saturating_sub(2),
                1 => level,
                _ => level - 1,
            };
            let mut link = shape(rng, cas, profile, part, below);
            if rng.chance(1, 60) {
                let codec = if rng.chance(1, 2) {
                    Codec::Raw
                } else {
                    Codec::Drisl
                };
                link = link.with_codec(codec);
            }
            (part.len() as i64, link)
        })
        .collect();
    record_block(cas, &index(&children))
}

/// f2. Of all the indexes over some bytes, only the one SPEC 4.1 defines is
/// accepted; and whatever a partial read of another accepts, it returns the
/// right bytes.
#[test]
fn f2_only_the_canonical_index_is_accepted() {
    let mut rng = Rng(6);
    let (mut canonical, mut other) = (0, 0);
    for (chunk_bits, fanout_bits) in [(0, 1), (1, 1), (2, 1), (2, 2), (1, 2)] {
        let profile = Profile::new(chunk_bits, fanout_bits).unwrap();
        for case in 0..3000 {
            let cas = MemoryCas::default();
            let size = 1 + rng.below(40);
            let bytes: Vec<u8> = (0..size).map(|_| rng.below(3) as u8).collect();
            let expected = file::store(&cas, profile, &bytes).unwrap();
            let mut height = 0;
            while (profile.chunk_size() as usize) * profile.fanout().pow(height) < size {
                height += 1;
            }
            let level = match rng.below(10) {
                0 => height + 1,
                1 => height.saturating_sub(1),
                _ => height,
            };
            let cid = shape(&mut rng, &cas, profile, &bytes, level);
            let content = content(cid, size as u64);
            let verified = file::verify(&cas, profile, content);
            let read = file::read_all(&cas, profile, content);
            assert_eq!(verified.is_ok(), read.is_ok(), "{profile} case {case}");
            let flat = file::flat(&cas, profile, content);
            assert_eq!(verified.is_ok(), flat.is_ok(), "{profile} case {case}");
            if content.link == expected.link {
                canonical += 1;
                verified.unwrap();
                assert_eq!(read.unwrap(), bytes);
                assert_eq!(flat.unwrap(), Blake3::of(&bytes));
            } else {
                other += 1;
                assert!(
                    verified.is_err(),
                    "{profile} case {case}: {size} bytes accepted under {cid}, not {}",
                    expected.link
                );
                // Whatever a partial read accepts, it returns the right bytes.
                for offset in 0..size {
                    if let Ok(read) = file::read(&cas, profile, content, offset as u64, 3) {
                        let end = (offset + 3).min(size);
                        assert_eq!(read, &bytes[offset..end], "{profile} case {case}");
                    }
                }
                // And a link to it resolves to no file, or to one of another
                // length whose root this happens to be.
                if let Ok(resolved) = file::resolve(&cas, profile, content.link) {
                    assert!(file::verify(&cas, profile, resolved).is_err());
                }
            }
        }
    }
    assert!(canonical > 1000 && other > 1000, "{canonical} {other}");
}

// ---------------------------------------------------------------------------
// `file::edit`: resize and patches, against the edited bytes stored whole.
// ---------------------------------------------------------------------------

/// The bytes under a full node of `level`, a chunk being level 0.
fn span_of(profile: Profile, level: u32) -> u128 {
    (profile.chunk_size() as u128) << (u32::from(profile.fanout_bits()) * level)
}

/// SPEC 4.1: the height of the index of `size` bytes.
fn height_of(profile: Profile, size: u64) -> u32 {
    (0..).find(|&h| span_of(profile, h) >= size.into()).unwrap()
}

/// The ranges that `patches` write, merged where they meet.
fn merged(patches: &[(u64, Vec<u8>)]) -> Vec<Range<u64>> {
    let mut ranges: Vec<_> = patches
        .iter()
        .filter(|(_, data)| !data.is_empty())
        .map(|(offset, data)| *offset..*offset + data.len() as u64)
        .collect();
    ranges.sort_by_key(|range| range.start);
    let mut merged: Vec<Range<u64>> = Vec::new();
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// The number of blocks of an old file of `old` bytes that an edit to `new`
/// bytes writing `dirty` has to read, as the documentation of `file::edit`
/// counts them: a node is read when the bytes at its place change, a chunk
/// only if some of its old bytes stay, and the first node of each level of
/// an index that gets shorter.
fn blocks_to_read(profile: Profile, old: u64, new: u64, dirty: &[Range<u64>]) -> usize {
    let (old_height, new_height) = (height_of(profile, old), height_of(profile, new));
    let touched = |range: &Range<u64>| {
        dirty
            .iter()
            .any(|d| d.start < range.end && range.start < d.end)
    };
    let covered = |range: &Range<u64>| {
        let whole = |d: &Range<u64>| d.start <= range.start && range.end <= d.end;
        range.start < range.end && dirty.iter().any(whole)
    };
    let mut count = 0;
    for level in 0..=old_height {
        let span = span_of(profile, level);
        let mut start = 0u64;
        while start < old {
            let old_len = span.min((old - start).into()) as u64;
            if level > new_height {
                // On the way down to the new root's place.
                count += usize::from(start == 0);
            } else if start < new || start == 0 {
                let new_len = span.min((new - start).into()) as u64;
                let range = start..start + new_len;
                let changed = new_len != old_len || touched(&range);
                count += usize::from(changed && !(level == 0 && covered(&range)));
            }
            match u64::try_from(u128::from(start) + span) {
                Ok(next) => start = next,
                Err(_) => break,
            }
        }
    }
    count
}

/// f3. `file::edit` against the edited bytes stored whole, with resizes
/// across index heights and patches that overlap, meet and reach the end; and
/// the blocks it reads against the documented cost.
#[test]
fn f3_edit_is_the_edited_bytes_stored_whole() {
    edit_cases(7, 300);
}

fn edit_cases(seed: u64, cases: usize) {
    let mut rng = Rng(seed);
    let mut heights = BTreeSet::new();
    for (chunk_bits, fanout_bits) in [(0, 1), (1, 1), (2, 1), (2, 2), (4, 2), (3, 3), (0, 3)] {
        let profile = Profile::new(chunk_bits, fanout_bits).unwrap();
        let (c, f) = (profile.chunk_size() as usize, profile.fanout());
        // Sizes at the cutoffs of the layout, and between them.
        let mut cutoffs = vec![0, 1, c - 1, c, c + 1];
        cutoffs.extend(
            (1..=6)
                .map(|power| c * f.pow(power))
                .filter(|&full| full <= 600),
        );
        let size = |rng: &mut Rng| match rng.below(3) {
            0 => (*rng.pick(&cutoffs) + rng.below(3)).saturating_sub(rng.below(3)),
            1 => rng.below(4 * c + 2),
            _ => rng.below(300),
        };
        for case in 0..cases {
            let recording = Recording::default();
            let old_size = size(&mut rng);
            let old: Vec<u8> = (0..old_size).map(|_| 1 + rng.below(250) as u8).collect();
            let stored = file::store(&recording, profile, &old).unwrap();
            let new_size = match rng.below(4) {
                0 => old_size,
                1 => (old_size + rng.below(3 * c + 1)).saturating_sub(rng.below(3 * c + 1)),
                _ => size(&mut rng),
            };
            let mut patches: Vec<(u64, Vec<u8>)> = Vec::new();
            for _ in 0..rng.below(4) {
                let offset = match (rng.below(4), patches.last()) {
                    // Where the last patch ended, or inside it.
                    (0, Some((start, data))) => *start as usize + rng.below(data.len() + 1),
                    _ => rng.below(new_size + 1),
                };
                let len = match rng.below(3) {
                    0 => rng.below(3),
                    1 => rng.below(2 * c + 2),
                    _ => rng.below(new_size + 1),
                };
                let len = len.min(new_size - offset);
                let data = (0..len).map(|_| rng.below(3) as u8).collect();
                patches.push((offset as u64, data));
            }
            let mut expected = old.clone();
            expected.resize(new_size, 0);
            for (offset, data) in &patches {
                let offset = *offset as usize;
                expected[offset..offset + data.len()].copy_from_slice(data);
            }
            let given: Vec<(u64, &[u8])> = patches.iter().map(|(o, d)| (*o, &d[..])).collect();
            let what = format!("{profile} case {case}: {old_size} to {new_size}, {patches:?}");

            let (reads_before, _) = (recording.take(), recording.take_puts());
            drop(reads_before);
            let edited = file::edit(&recording, profile, stored, new_size as u64, &given);
            let edited = edited.unwrap_or_else(|error| panic!("{what}: {error}"));
            let reads = recording.take().len();
            // The content the edited bytes get when stored whole.
            let whole = file::store(&MemoryCas::default(), profile, &expected).unwrap();
            assert_eq!(edited, whole, "{what}");
            assert_eq!(edited.link.cid(), spec_link(&recording, profile, &expected));
            // And all of it is in the store the edit was made on.
            file::verify(&recording, profile, edited).unwrap_or_else(|e| panic!("{what}: {e}"));
            let read = file::read_all(&recording, profile, edited).unwrap();
            assert_eq!(read, expected, "{what}");
            // The cost: only what changes is read.
            // Nothing is read for an edit that changes nothing, nor to cut a
            // file to no bytes.
            let unchanged = new_size == old_size && merged(&patches).is_empty();
            let allowed = match unchanged || new_size == 0 {
                true => 0,
                false => {
                    blocks_to_read(profile, old_size as u64, new_size as u64, &merged(&patches))
                }
            };
            assert_eq!(reads, allowed, "{what}");
            heights.insert((
                height_of(profile, old_size as u64),
                height_of(profile, new_size as u64),
            ));
        }
    }
    // Indexes that got taller and shorter by several levels were among them.
    assert!(heights.iter().any(|(old, new)| old + 3 <= *new));
    assert!(heights.iter().any(|(old, new)| new + 3 <= *old));
}

/// The content link of a file of `size` bytes that are zero but for the runs
/// of `data`, each at its offset: SPEC 4.1 by recursion on places, with each
/// shape of an all-zero node built once. `level` is the level of the node at
/// `start` that holds `len` bytes.
fn sparse_link(
    cas: &dyn Cas,
    profile: Profile,
    data: &[(u64, &[u8])],
    zeros: &mut HashMap<(u32, u64), Cid<Bdasl>>,
    (level, start, len): (u32, u64, u64),
) -> Cid<Bdasl> {
    let end = start + len;
    let written =
        |&&(offset, bytes): &&(u64, &[u8])| offset < end && start < offset + bytes.len() as u64;
    let empty = !data.iter().any(|run| written(&run));
    if empty && let Some(link) = zeros.get(&(level, len)) {
        return *link;
    }
    let link = if level == 0 {
        let mut chunk = vec![0; len as usize];
        for &(offset, bytes) in data.iter().filter(written) {
            let (from, to) = (offset.max(start), (offset + bytes.len() as u64).min(end));
            chunk[(from - start) as usize..(to - start) as usize]
                .copy_from_slice(&bytes[(from - offset) as usize..(to - offset) as usize]);
        }
        raw_block(cas, &chunk)
    } else {
        let span = span_of(profile, level - 1) as u64;
        let children: Vec<_> = (0..len.div_ceil(span))
            .map(|i| {
                let length = span.min(len - i * span);
                let place = (level - 1, start + i * span, length);
                (length as i64, sparse_link(cas, profile, data, zeros, place))
            })
            .collect();
        record_block(cas, &index(&children))
    };
    if empty {
        zeros.insert((level, len), link);
    }
    link
}

/// The content of `size` bytes that are zero but for the runs of `data`.
fn sparse(cas: &dyn Cas, profile: Profile, size: u64, data: &[(u64, &[u8])]) -> Content {
    let root = (height_of(profile, size), 0, size);
    let cid = sparse_link(cas, profile, data, &mut HashMap::new(), root);
    content(cid, size)
}

/// f4. `file::edit` on files far longer than memory: a run of new zero bytes
/// costs one chunk and one index node of each shape, sizes up to 2^63 - 1
/// are laid out as SPEC 4.1 says, and 2^63 is refused.
#[test]
fn f4_edit_extends_with_zeros_up_to_the_largest_size() {
    let max = (1u64 << 63) - 1;
    // Profiles whose largest index has a root of 2, 2, 8, 4 and 8 children,
    // and the candidate among them.
    for (chunk_bits, fanout_bits) in [(4, 2), (0, 1), (3, 3), (12, 7), (20, 10)] {
        let profile = Profile::new(chunk_bits, fanout_bits).unwrap();
        let recording = Recording::default();
        let other = MemoryCas::default();
        let c = profile.chunk_size();
        let empty = file::store(&recording, profile, b"").unwrap();
        let head = b"the head of the file";
        let small = file::store(&recording, profile, head).unwrap();
        // The megabyte chunks of the candidate are slow to hash in a debug
        // build: it gets the largest size only.
        let sizes: &[u64] = match chunk_bits {
            20 => &[max],
            _ => &[c + 15, 1 << 40, (1 << 62) + 12345, max - 1, max],
        };
        for &size in sizes {
            let what = format!("{profile} {size}");
            let height = height_of(profile, size);
            // From nothing: all zeros.
            recording.take_puts();
            let zeros = file::edit(&recording, profile, empty, size, &[]).unwrap();
            let puts = recording.take_puts();
            assert_eq!(zeros, sparse(&other, profile, size, &[]), "{what}");
            // A full and a last node for each level, and their chunks.
            assert!(
                puts <= 2 * (height as usize + 1),
                "{what}: {puts} blocks stored"
            );
            file::verify(&recording, profile, zeros).unwrap();
            let read = file::read(&recording, profile, zeros, size - 3, 10).unwrap();
            assert_eq!(read, &[0; 3][..], "{what}");

            // From a short file, with patches in the middle and at the end.
            let middle = size / 2;
            let patches: &[(u64, &[u8])] = &[(middle, b"middle"), (size - 3, b"end")];
            recording.take();
            let edited = file::edit(&recording, profile, small, size, patches).unwrap();
            let reads = recording.take().len();
            let kept = &head[..head.len().min(size as usize)];
            let mut data = vec![(0, kept)];
            data.extend_from_slice(patches);
            assert_eq!(edited, sparse(&other, profile, size, &data), "{what}");
            // Of the old file, only what changes is read.
            let owned: Vec<_> = patches.iter().map(|(o, d)| (*o, d.to_vec())).collect();
            let allowed = blocks_to_read(profile, head.len() as u64, size, &merged(&owned));
            assert_eq!(reads, allowed, "{what}");
            file::verify(&recording, profile, edited).unwrap();
            if size > 1 << 20 {
                let read = |offset, len| file::read(&recording, profile, edited, offset, len);
                assert_eq!(read(0, 20).unwrap(), &head[..], "{what}");
                assert_eq!(read(middle - 1, 8).unwrap(), &b"\0middle\0"[..], "{what}");
                assert_eq!(read(size - 4, 100).unwrap(), &b"\0end"[..], "{what}");
            }
            let resolved = file::resolve(&recording, profile, edited.link).unwrap();
            assert_eq!(resolved, edited, "{what}");

            // Cut back to the head, where the patches are past it, and to
            // nothing.
            if size > 1 << 20 {
                let cut = file::edit(&recording, profile, edited, head.len() as u64, &[]);
                assert_eq!(cut.unwrap(), small, "{what}");
            }
            assert_eq!(
                file::edit(&recording, profile, edited, 0, &[]).unwrap(),
                empty
            );
        }
        // 2^63 bytes are not a file.
        for content in [empty, small] {
            let too_large = file::edit(&recording, profile, content, max + 1, &[]);
            assert!(matches!(too_large, Err(Error::TooLarge)), "{profile}");
            let past = file::edit(&recording, profile, content, max, &[(max, b"x")]);
            assert!(matches!(past, Err(Error::Entry { .. })), "{profile}");
            let wraps = file::edit(&recording, profile, content, max, &[(u64::MAX, b"x")]);
            assert!(matches!(wraps, Err(Error::Entry { .. })), "{profile}");
        }
    }
}

// ---------------------------------------------------------------------------
// Checks of canonical edits, encoding and replay.
// ---------------------------------------------------------------------------

/// c1. Checks that need no block come before any read: the profile and the
/// basis of a delta (SPEC 8.4, step 1), the kind of a content link, the link
/// of an empty file and the CID of a delta record.
#[test]
fn c1_checks_that_need_no_block_are_made_before_any_read() {
    let recording = Arc::new(Recording::default());
    let cas: Arc<dyn Cas> = recording.clone();
    let empty = Tree::empty(cas.clone(), PROFILE).unwrap();
    let basis = empty.write(&path("a"), b"1", false).unwrap();
    let result = basis.write(&path("b"), b"2", false).unwrap();
    let (cid, delta) = diff(&basis, &result).unwrap();
    let other = Tree::empty(cas.clone(), small()).unwrap();
    recording.take();

    // A delta of another profile, and one that starts from another tree.
    let foreign = Tree::open(cas.clone(), small(), basis.root());
    assert!(matches!(
        apply(&foreign, &delta),
        Err(Error::ProfileMismatch { .. })
    ));
    assert!(matches!(
        apply(&result, &delta),
        Err(Error::BasisMismatch { .. })
    ));
    assert!(matches!(
        changes(&basis, &other),
        Err(Error::ProfileMismatch { .. })
    ));
    assert!(matches!(
        diff(&basis, &other),
        Err(Error::ProfileMismatch { .. })
    ));
    let swapped = Delta {
        profile: small(),
        ..delta
    };
    assert!(matches!(
        compose(cas.clone(), &delta, &swapped),
        Err(Error::ProfileMismatch { .. })
    ));
    assert!(matches!(
        compose(cas.clone(), &delta, &delta),
        Err(Error::BasisMismatch { .. })
    ));
    // A delta record is not named by a raw CID.
    assert!(matches!(
        Delta::load(&*cas, cid.with_codec(Codec::Raw)),
        Err(Error::Malformed { .. })
    ));
    // A link of the wrong kind for the size, in both directions, and a wrong
    // link for an empty file.
    let one_block = file::store(&*cas, small(), b"0123456789abcdef").unwrap();
    let two_blocks = file::store(&*cas, small(), b"0123456789abcdefg").unwrap();
    recording.take();
    for wrong in [
        content(one_block.link.cid(), 17),
        content(two_blocks.link.cid(), 16),
        content(one_block.link.cid(), 0),
        content(one_block.link.cid(), 1 << 63),
    ] {
        let cas = &*cas;
        let results = [
            file::read(cas, small(), wrong, 0, 1).map(drop),
            file::verify(cas, small(), wrong),
            file::flat(cas, small(), wrong).map(drop),
            file::rechunk(cas, small(), wrong, PROFILE).map(drop),
            file::overwrite(cas, small(), wrong, 0, b"x").map(drop),
            file::edit(cas, small(), wrong, 5, &[]).map(drop),
            file::locate(cas, small(), wrong, 0, 1, &mut |_| Ok(())),
        ];
        for result in results {
            assert!(matches!(result, Err(Error::Entry { .. })));
        }
    }
    // A read of no bytes, and a read past the end.
    assert_eq!(file::read(&*cas, small(), two_blocks, 5, 0).unwrap(), "");
    assert_eq!(file::read(&*cas, small(), two_blocks, 17, 9).unwrap(), "");
    // Whether a tree or a change map is empty.
    assert!(empty.is_empty() && !basis.is_empty() && !delta.is_empty());
    assert_eq!(recording.take().len(), 0, "a block was read");
}

/// A store that counts the blocks put on it before the blocks they link to.
#[derive(Default)]
struct Ordered {
    cas: MemoryCas,
    early: Mutex<usize>,
}

impl Get for Ordered {
    fn get_unchecked(&self, key: &Cid32) -> Result<Option<Bytes>, CasError> {
        self.cas.get_unchecked(key)
    }
}

impl AsyncGet for Ordered {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid32) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Ordered {
    fn put(&self, bytes: Bytes) -> Result<Cid32, CasError> {
        // A record of this format: every block it links to is there already.
        if let Ok(value @ Value::Map(_)) = Value::decode(&bytes) {
            let lacking = value
                .links()
                .any(|link| !self.cas.has(&link.into()).unwrap());
            *self.early.lock().unwrap() += usize::from(lacking);
        }
        self.cas.put(bytes)
    }
}

impl AsyncPut for Ordered {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid32> {
        ready(self.put(bytes))
    }
}

impl Cas for Ordered {}

/// c2. After a copy the target holds the whole closure of the roots,
/// whatever part of it the target held before, and the copy stores a block
/// only after every block it links to (the documentation of
/// `closure::copy`). The same holds for what a delta adds.
#[test]
fn c2_copy_completes_the_closure_whatever_the_target_held() {
    let source = MemoryCas::default().into_dyn();
    let profile = small();
    let mut rng = Rng(8);
    for case in 0..300 {
        let mut model = random_dir(&mut rng, 3);
        // A file of several chunks and levels, so that indexes are copied too.
        let long: Vec<u8> = (0..rng.below(200)).map(|_| rng.below(7) as u8).collect();
        model.insert(b"long".to_vec(), Node::File(long, false));
        let tree = Tree::open(source.clone(), profile, store_dir(&source, profile, &model));
        let closure: Vec<_> = closure::walk(&*source, [tree.root()], |_| false)
            .map(Result::unwrap)
            .collect();

        // The target holds some of the blocks, with or without what they
        // link to.
        let ordered = Arc::new(Ordered::default());
        let target: Arc<dyn Cas> = ordered.clone();
        let mut held = 0;
        for (_, bytes) in &closure {
            if rng.chance(1, 3) {
                let _: Cid32 = ordered.cas.put(bytes.clone()).unwrap();
                held += 1;
            }
        }
        let before = ordered.cas.len();
        let copied = closure::copy(&*source, &*target, [tree.root()]).unwrap();
        assert_eq!(*ordered.early.lock().unwrap(), 0, "case {case}");
        assert_eq!(
            copied.blocks as usize,
            ordered.cas.len() - before,
            "case {case}"
        );
        let mounted = Tree::open(target.clone(), profile, tree.root());
        mounted
            .verify()
            .unwrap_or_else(|error| panic!("case {case} ({held} held): {error}"));
        let there: Vec<_> = closure::walk(&*target, [tree.root()], |_| false)
            .map(Result::unwrap)
            .collect();
        assert_eq!(there, closure, "case {case}");
        let again = closure::copy(&*source, &*target, [tree.root()]).unwrap();
        assert_eq!(again, closure::Copied::default(), "case {case}");

        // A delta from it: the replica gets what the delta adds, replays it,
        // and holds all of the result.
        let mut next = model.clone();
        for _ in 0..1 + rng.below(4) {
            let names = random_names(&mut rng, &next);
            if through_a_file(&next, &names) {
                continue;
            }
            let node = (!rng.chance(1, 3)).then(|| random_node(&mut rng, 2));
            put(&mut next, &names, node);
        }
        let result = Tree::open(source.clone(), profile, store_dir(&source, profile, &next));
        let (cid, delta) = diff(&tree, &result).unwrap();
        closure::delta_transfer(&*source, &*target, cid).unwrap();
        // Only the delta record came before a block it links to: the result,
        // which the replica is about to build.
        let early = *ordered.early.lock().unwrap();
        let had_result = closure.iter().any(|(block, _)| *block == result.root());
        assert!(early <= usize::from(!had_result), "case {case}");
        *ordered.early.lock().unwrap() = 0;
        let loaded = Delta::load(&*target, cid).unwrap();
        assert_eq!(loaded, delta);
        let replayed = apply(&mounted, &loaded).unwrap();
        assert_eq!(replayed.root(), result.root(), "case {case}");
        replayed
            .verify()
            .unwrap_or_else(|error| panic!("case {case}: {error}"));
    }
}

/// c3. `file::locate` says where the bytes of a range lie without reading a
/// chunk: the extents are the chunks of SPEC 4.1 that the range touches, in
/// order, and only index nodes are read.
#[test]
fn c3_locate_names_the_chunks_of_a_range_without_reading_them() {
    let mut rng = Rng(9);
    for (chunk_bits, fanout_bits) in [(0, 1), (2, 1), (4, 2), (3, 3)] {
        let profile = Profile::new(chunk_bits, fanout_bits).unwrap();
        let c = profile.chunk_size() as usize;
        for size in [0, 1, c, c + 1, 7 * c, 7 * c + 1, 40 * c + 3, 250] {
            let recording = Recording::default();
            let bytes: Vec<u8> = (0..size).map(|_| rng.below(251) as u8).collect();
            let stored = file::store(&recording, profile, &bytes).unwrap();
            for _ in 0..12 {
                let (offset, len) = (rng.below(size + 2), rng.below(size + 3));
                let end = (offset + len).min(size);
                let mut extents = Vec::new();
                recording.take();
                file::locate(
                    &recording,
                    profile,
                    stored,
                    offset as u64,
                    len as u64,
                    &mut |e| {
                        extents.push(e);
                        Ok(())
                    },
                )
                .unwrap();
                let reads = recording.take();
                let what = format!("{profile} {size} {offset} {len}");
                // The chunks that hold bytes `offset..end`, each whole.
                let chunks: Vec<usize> = match offset < end {
                    true => (offset / c..=(end - 1) / c).collect(),
                    false => Vec::new(),
                };
                assert_eq!(extents.len(), chunks.len(), "{what}");
                let mut covered = Vec::new();
                for (extent, chunk) in extents.iter().zip(chunks) {
                    let whole = &bytes[chunk * c..((chunk + 1) * c).min(size)];
                    assert_eq!(extent.chunk, Blake3::of(whole), "{what}");
                    assert_eq!(extent.chunk_len, whole.len() as u64, "{what}");
                    assert_eq!(extent.chunk_offset, (chunk * c) as u64, "{what}");
                    assert!(extent.range.start < extent.range.end, "{what}");
                    let range = extent.range.start as usize..extent.range.end as usize;
                    covered.extend_from_slice(&whole[range]);
                }
                assert_eq!(covered, &bytes[offset.min(end)..end], "{what}");
                // No chunk was read, and each index node on the way once.
                let raw: HashSet<Cid32> = bytes.chunks(c).map(|c| Blake3::of(c).into()).collect();
                assert!(reads.iter().all(|read| !raw.contains(read)), "{what}");
                assert_eq!(
                    reads.iter().collect::<HashSet<_>>().len(),
                    reads.len(),
                    "{what}"
                );
            }
            // An error from the callback stops the walk and is returned.
            let mut calls = 0;
            let stopped = file::locate(&recording, profile, stored, 0, u64::MAX, &mut |_| {
                calls += 1;
                Err(Error::TooLarge)
            });
            assert_eq!(stopped.is_err(), size > 0, "{profile} {size}");
            assert_eq!(calls, usize::from(size > 0), "{profile} {size}");
        }
    }
}

/// c4. One value, one entry: whatever `Entry::from_value` accepts encodes
/// back to the value it was read from, so no entry has two encodings
/// (SPEC 5.1). The same for a delta record (SPEC 8.1).
#[test]
fn c4_an_entry_and_a_delta_record_have_one_encoding() {
    let mut rng = Rng(10);
    let profile = small();
    let digests = [[0u8; 32], [1; 32], HashFn::Blake3.digest(b"")];
    let link = |rng: &mut Rng| {
        let codec = *rng.pick(&[Codec::Raw, Codec::Drisl]);
        let hash = *rng.pick(&[HashFn::Blake3, HashFn::Blake3, HashFn::Sha256]);
        Value::Link(Cid::<Bdasl>::from_digest(codec, hash, *rng.pick(&digests)))
    };
    let integers = [-1, 0, 1, 2, 3, 4, 15, 16, 17, 4095, 4096, i64::MAX];
    let scalar = |rng: &mut Rng| match rng.below(7) {
        0 | 1 => Value::Integer(*rng.pick(&integers)),
        2 | 3 => link(rng),
        4 => Value::Bytes(
            vec![b'a' - rng.below(2) as u8 * b'a'; *rng.pick(&[0, 1, 4095, 4096])].into(),
        ),
        5 => Value::Null,
        _ => Value::Bool(rng.chance(1, 2)),
    };
    let (mut accepted, mut rejected) = (0, 0);
    for _ in 0..20000 {
        // Lists of the right shape for each kind, and of any other.
        let kind = Value::Integer(*rng.pick(&[0, 0, 1, 1, 2, 3, 4, -1]));
        let mut items = match rng.below(6) {
            0 => (0..rng.below(5)).map(|_| scalar(&mut rng)).collect(),
            1 | 2 => vec![kind, link(&mut rng), Value::Integer(*rng.pick(&integers))],
            3 => vec![Value::Integer(2), scalar(&mut rng)],
            4 => vec![Value::Integer(3), link(&mut rng)],
            _ => vec![kind, scalar(&mut rng), scalar(&mut rng)],
        };
        if rng.chance(1, 20) {
            items.push(scalar(&mut rng));
        }
        let value = match rng.chance(1, 30) {
            true => scalar(&mut rng),
            false => Value::List(items),
        };
        match Entry::from_value(profile, &value) {
            Ok(entry) => {
                accepted += 1;
                assert_eq!(entry.to_value(), value);
                entry.check(profile).unwrap();
            }
            Err(error) => {
                rejected += 1;
                assert!(matches!(error, Error::Entry { .. }), "{value:?}: {error}");
            }
        }
    }
    assert!(accepted > 300 && rejected > 300, "{accepted} {rejected}");

    // A delta record: fields that are there or not, of several types.
    let ids = [
        "vc.cov.fs.x1.source.c4.f2",
        "vc.cov.fs.x1.source.c04.f2",
        "x",
    ];
    let (mut accepted, mut rejected) = (0, 0);
    for _ in 0..20000 {
        let mut record = BTreeMap::new();
        for field in [
            "$type",
            "profile",
            "basisTree",
            "resultTree",
            "changes",
            "more",
        ] {
            let value = match (field, rng.below(8)) {
                (_, 0) => continue,
                ("$type", 1..7) => Value::String("vc.cov.fs.x1.delta".into()),
                ("profile", 1..7) => Value::String((*rng.pick(&ids)).into()),
                ("more", 1..7) => continue,
                (_, 1..6) => Value::Link(Cid::<Bdasl>::from_digest(
                    Codec::Drisl,
                    HashFn::Blake3,
                    *rng.pick(&digests),
                )),
                _ => scalar(&mut rng),
            };
            record.insert(field.to_owned(), value);
        }
        let bytes = Value::Map(record).encode().unwrap();
        match Delta::decode(&bytes) {
            Ok(delta) => {
                accepted += 1;
                assert_eq!(delta.encode(), bytes);
                assert_eq!(
                    delta.cid(),
                    Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes)
                );
            }
            Err(error) => {
                rejected += 1;
                let expected = matches!(error, Error::Malformed { .. } | Error::Unsupported { .. });
                assert!(expected, "{error}");
            }
        }
    }
    assert!(accepted > 300 && rejected > 300, "{accepted} {rejected}");
}

/// c5. The work follows what is asked for: a comparison and a replay read
/// the directories on the way to what changed, a page of a listing the nodes
/// that hold it, and none of them the wide directory next to it.
#[test]
fn c5_reads_follow_the_changed_paths() {
    let recording = Arc::new(Recording::default());
    let cas: Arc<dyn Cas> = recording.clone();
    let profile = small();
    let mut entries: Vec<_> = (0..3000u32)
        .map(|i| {
            let content = file::store(&*cas, profile, &i.to_be_bytes()).unwrap();
            (path(&format!("wide/n{i:04}")), Entry::file(content))
        })
        .collect();
    let deep = path("deep/a/b/c/file");
    let content = file::store(&*cas, profile, b"before").unwrap();
    entries.push((deep.clone(), Entry::file(content)));
    let basis = Tree::build(cas.clone(), profile, entries).unwrap();
    let result = basis.write(&deep, b"after", false).unwrap();
    let wide = basis.subtree(&path("wide")).unwrap().root();
    let wide_nodes: HashSet<Cid32> =
        closure::walk(&*cas, [wide], |cid| cid.codec() == Codec::Raw.code())
            .map(|block| block.unwrap().0.into())
            .collect();
    assert!(wide_nodes.len() > 20, "the wide directory is one node");
    let fresh = |root| Tree::open(cas.clone(), profile, root);
    let none_of_wide = |reads: &[Cid32]| reads.iter().all(|read| !wide_nodes.contains(read));

    // Compare: five directories on each side.
    let (b, r) = (fresh(basis.root()), fresh(result.root()));
    recording.take();
    let edits: Vec<_> = changes(&b, &r).unwrap().map(Result::unwrap).collect();
    let reads = recording.take();
    assert_eq!(edits.len(), 1);
    assert!(
        reads.len() <= 10 && none_of_wide(&reads),
        "{} reads",
        reads.len()
    );
    let (cid, delta) = diff(&fresh(basis.root()), &fresh(result.root())).unwrap();
    assert_eq!(Delta::load(&*cas, cid).unwrap(), delta);

    // Replay: the change map, the five directories, and each new one once.
    recording.take();
    let replayed = apply(&fresh(basis.root()), &delta).unwrap();
    let reads = recording.take();
    assert_eq!(replayed.root(), result.root());
    assert!(
        reads.len() <= 12 && none_of_wide(&reads),
        "{} reads",
        reads.len()
    );

    // A page of the wide directory, and a lookup in it: the root, the top of
    // the directory's map and a leaf or two.
    let tree = fresh(basis.root());
    recording.take();
    let page = tree.list(&path("wide"), Some(b"n1499"), 10).unwrap();
    let reads = recording.take();
    assert_eq!(page.len(), 10);
    assert_eq!(page[0].0, "n1500");
    assert!(reads.len() <= 4, "{} reads for a page", reads.len());
    let tree = fresh(basis.root());
    recording.take();
    assert!(tree.lookup(&path("wide/n2999")).unwrap().is_some());
    assert!(tree.lookup(&path("wide/n3000")).unwrap().is_none());
    assert!(recording.take().len() <= 4);
    // The whole listing, in pages, is the walk of the directory.
    let mut listed = Vec::new();
    while listed.len() % 700 == 0 {
        let after = listed.last().map(|(name, _): &(Bytes, Entry)| name.clone());
        let page = tree.list(&path("wide"), after.as_deref(), 700).unwrap();
        if page.is_empty() {
            break;
        }
        listed.extend(page);
    }
    let walked: Vec<_> = fresh(wide).walk().unwrap().map(Result::unwrap).collect();
    assert_eq!(listed.len(), 3000);
    assert!(
        listed
            .iter()
            .zip(&walked)
            .all(|(a, b)| a.0 == b.0.key() && a.1 == b.1)
    );
}

/// c6. What a destination refuses: a path is measured as its names and one
/// byte between them, so 4095 bytes are held by a POSIX destination and 4096
/// are not; and names collide only within one directory, each with the first
/// name of its directory that folds the same.
#[test]
fn c6_projection_measures_paths_and_folds_names_within_a_directory() {
    let cas = MemoryCas::default().into_dyn();
    let empty = Tree::empty(cas.clone(), PROFILE).unwrap();
    let posix = project::Destination::POSIX;
    let mut names: Vec<Vec<u8>> = (0..15u8).map(|i| vec![b'a' + i; 255]).collect();
    names.extend([vec![b'y'; 253], vec![b'z']]);
    let fits = Path::from_names(&names).unwrap();
    names[15].push(b'y');
    let too_long = Path::from_names(&names).unwrap();
    assert_eq!((fits.key().len(), too_long.key().len()), (4095, 4096));
    let tree = empty.write(&fits, b"", false).unwrap();
    project::check(&tree, &posix).unwrap();
    assert_eq!(project::refusals(&tree, &posix).unwrap().count(), 0);
    let tree = tree.write(&too_long, b"", true).unwrap();
    let refused: Vec<_> = project::refusals(&tree, &posix)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let limit = project::Refusal::PathTooLong { limit: 4095 };
    assert_eq!(refused, [(too_long.clone(), limit.clone())]);
    let error = project::check(&tree, &posix).unwrap_err();
    assert!(matches!(
        error,
        Error::Unrepresentable { path, refusal } if path == too_long && refusal == limit
    ));

    // Folding: `a` meets `A` and `b` meets `B`, which is a directory with an
    // `a` of its own; `B/a` meets nothing.
    let tree = empty
        .write(&path("A"), b"", false)
        .unwrap()
        .write(&path("B/a"), b"", true)
        .unwrap()
        .insert(&path("B/link"), Entry::symlink("a"))
        .unwrap()
        .make_directory(&path("B/z/empty"))
        .unwrap()
        .write(&path("a"), b"", false)
        .unwrap()
        .write(&path("b"), b"", false)
        .unwrap()
        .write(&path("caf\u{e9}"), b"", false)
        .unwrap()
        .write(&Path::parse(b"c:\xff").unwrap(), b"", false)
        .unwrap();
    let strict = project::Destination {
        max_name: Some(4),
        max_path: Some(8),
        utf8_names: true,
        forbidden: b":*",
        empty_directories: false,
        symlinks: false,
        executable_bit: false,
        fold: Some(|name| name.to_ascii_lowercase()),
    };
    let refused: Vec<_> = project::refusals(&tree, &strict)
        .unwrap()
        .map(|refusal| refusal.unwrap())
        .map(|(path, refusal)| (path.to_string(), refusal))
        .collect();
    use project::Refusal::*;
    let with = |name: &'static str| Collision { with: name.into() };
    let expected = [
        ("B/a", Executable),
        ("B/link", Symlink),
        ("B/z/empty", NameTooLong { limit: 4 }),
        ("B/z/empty", PathTooLong { limit: 8 }),
        ("B/z/empty", EmptyDirectory),
        ("a", with("A")),
        ("b", with("B")),
        ("c:\\xff", NameNotUtf8),
        ("c:\\xff", ForbiddenByte { byte: b':' }),
        ("caf\\xc3\\xa9", NameTooLong { limit: 4 }),
    ];
    let expected: Vec<_> = expected
        .map(|(path, refusal)| (path.to_owned(), refusal))
        .into();
    assert_eq!(refused, expected);
}

/// c7. Keys that are not names or path keys, and values that are not
/// entries or edits, are refused where they are read, with the error of the
/// place: `MalformedEntry` in a directory, `MalformedChange` in a change
/// map (SPEC 3, 5.1, 8.2). A decoded boolean or negative integer is DRISL
/// and is refused here, not by the decoder (SPEC 1.2, step 2).
#[test]
fn c7_what_is_not_a_name_an_entry_or_an_edit_is_refused_where_it_is_read() {
    let cas = MemoryCas::default().into_dyn();
    let empty = Tree::empty(cas.clone(), PROFILE).unwrap();
    let stored = file::store(&*cas, PROFILE, b"x").unwrap();
    let file = Entry::file(stored).to_value();
    let raw = stored.link.cid();
    let node = raw.with_codec(Codec::Drisl);
    let sha256 = Cid::<Bdasl>::of(Codec::Raw, HashFn::Sha256, b"x");
    let list = |items: &[Value]| Value::List(items.to_vec());
    let int = Value::Integer;
    let bytes = |len: usize| Value::Bytes(vec![b't'; len].into());
    let not_entries = [
        Value::Bool(false),
        int(0),
        int(-1),
        bytes(1),
        Value::String("file".into()),
        Value::Map(BTreeMap::new()),
        Value::Link(raw),
        list(&[]),
        list(&[int(0)]),
        list(&[int(0), Value::Link(raw)]),
        list(&[int(0), Value::Link(raw), int(1), int(1)]),
        list(&[int(0), Value::Link(raw), int(-1)]),
        list(&[int(0), Value::Link(raw), int(0)]),
        list(&[
            int(0),
            Value::Link(raw),
            int(PROFILE.chunk_size() as i64 + 1),
        ]),
        list(&[int(0), Value::Link(node), int(1)]),
        list(&[int(0), Value::Link(sha256), int(1)]),
        list(&[int(1), Value::Link(raw), Value::Bool(true)]),
        list(&[int(2)]),
        list(&[int(2), bytes(0)]),
        list(&[int(2), bytes(4096)]),
        list(&[int(2), Value::Bytes(Bytes::from_static(b"a\0b"))]),
        list(&[int(2), Value::String("target".into())]),
        list(&[int(2), bytes(1), bytes(1)]),
        list(&[int(3)]),
        list(&[int(3), Value::Link(raw)]),
        list(&[int(3), Value::Link(sha256.with_codec(Codec::Drisl))]),
        list(&[int(3), Value::Link(node), int(0)]),
        list(&[int(4), Value::Link(node)]),
        list(&[int(-1), Value::Link(raw), int(1)]),
        list(&[Value::Bool(false), Value::Link(raw), int(1)]),
        list(&[list(&[int(0)]), Value::Link(raw), int(1)]),
    ];
    let is_entry = |error: &Error| matches!(error, Error::MalformedEntry { .. });
    let is_change = |error: &Error| matches!(error, Error::MalformedChange { .. });
    // A directory and a change map that hold `value` under `key`, next to a
    // good entry.
    let both = |key: &[u8], value: &Value| {
        let mut entries = vec![
            (Bytes::copy_from_slice(key), value.clone()),
            (Bytes::from_static(b"good"), file.clone()),
        ];
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let root = Map::build(cas.clone(), entries).unwrap().root();
        let delta = Delta {
            profile: PROFILE,
            basis: empty.root(),
            result: root,
            changes: root,
        };
        (Tree::open(cas.clone(), PROFILE, root), delta)
    };
    let refused_as_a_directory = |tree: &Tree, what: &str| {
        let walked: Result<Vec<_>, _> = tree.walk().unwrap().collect();
        assert!(is_entry(&walked.unwrap_err()), "{what}");
        assert!(is_entry(&tree.verify().unwrap_err()), "{what}");
        assert!(
            is_entry(&tree.list(&Path::root(), None, 9).unwrap_err()),
            "{what}"
        );
        assert!(
            changes(&empty, tree).is_err_and(|error| is_entry(&error)),
            "{what}"
        );
        assert!(is_entry(&diff(tree, &empty).unwrap_err()), "{what}");
        let projected: Result<Vec<_>, _> = project::refusals(tree, &project::Destination::POSIX)
            .unwrap()
            .collect();
        assert!(is_entry(&projected.unwrap_err()), "{what}");
    };
    let refused_as_a_change_map = |delta: &Delta, what: &str| {
        let edits: Result<Vec<_>, _> = delta.edits(cas.clone()).unwrap().collect();
        assert!(is_change(&edits.unwrap_err()), "{what}");
        assert!(is_change(&apply(&empty, delta).unwrap_err()), "{what}");
    };

    for value in &not_entries {
        let what = format!("{value:?}");
        let (tree, delta) = both(b"bad", value);
        refused_as_a_directory(&tree, &what);
        assert!(is_entry(&tree.lookup(&path("bad")).unwrap_err()), "{what}");
        refused_as_a_change_map(&delta, &what);
    }
    // `null` is an edit and not an entry.
    let (tree, delta) = both(b"bad", &Value::Null);
    refused_as_a_directory(&tree, "null");
    let removal = delta.edits(cas.clone()).unwrap().next().unwrap().unwrap();
    assert_eq!(removal, (path("bad"), Edit::Remove));

    // Keys. A path of two names is a key of a change map and not a name.
    let long = [b'x'; 256];
    let not_keys: [&[u8]; 9] = [
        b"", b".", b"..", b"a/b", b"a\0", b"\0a", b"a\0\0b", b"a\0..", &long,
    ];
    for key in not_keys {
        let what = format!("{key:?}");
        let (tree, delta) = both(key, &file);
        refused_as_a_directory(&tree, &what);
        refused_as_a_change_map(&delta, &what);
    }
    let (tree, delta) = both(b"a\0b", &file);
    refused_as_a_directory(&tree, "a path of two names");
    let edits: Vec<_> = delta
        .edits(cas.clone())
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(edits[0].0, path("a/b"));
    // Its parent is not in the empty basis: the delta is not canonical.
    assert!(matches!(
        apply(&empty, &delta),
        Err(Error::InvalidDelta {
            reason: Invalid::MissingParent,
            ..
        })
    ));
}

/// c8. `closure::shape` on every block of valid trees, files and deltas:
/// each block has a kind, its typed links are the links `closure::links`
/// gives, and each link names a block of the kind it says.
#[test]
fn c8_shape_types_every_link_of_valid_blocks() {
    let cas = MemoryCas::default().into_dyn();
    let profile = small();
    let mut rng = Rng(11);
    let mut kinds = BTreeMap::new();
    for case in 0..150 {
        let mut model = random_dir(&mut rng, 3);
        let long: Vec<u8> = (0..rng.below(300)).map(|_| rng.below(7) as u8).collect();
        model.insert(b"long".to_vec(), Node::File(long, true));
        let mut next = model.clone();
        for _ in 0..1 + rng.below(4) {
            let names = random_names(&mut rng, &next);
            if !through_a_file(&next, &names) {
                let node = (!rng.chance(1, 3)).then(|| random_node(&mut rng, 2));
                put(&mut next, &names, node);
            }
        }
        let basis = Tree::open(cas.clone(), profile, store_dir(&cas, profile, &model));
        let result = Tree::open(cas.clone(), profile, store_dir(&cas, profile, &next));
        let (delta, _) = diff(&basis, &result).unwrap();
        let blocks: BTreeMap<_, _> = closure::walk(&*cas, [delta], |_| false)
            .map(Result::unwrap)
            .collect();
        for (cid, bytes) in &blocks {
            let (kind, edges) = closure::shape(profile, *cid, bytes)
                .unwrap_or_else(|error| panic!("case {case}: {cid}: {error}"));
            *kinds.entry(kind).or_insert(0) += 1;
            let links: Vec<_> = edges.iter().map(|edge| edge.cid).collect();
            assert_eq!(links, closure::links(*cid, bytes).unwrap(), "case {case}");
            for edge in edges {
                let target = closure::shape(profile, edge.cid, &blocks[&edge.cid]).unwrap();
                assert_eq!(target.0, edge.kind, "case {case}: {cid} to {}", edge.cid);
            }
        }
        assert_eq!(
            closure::shape(profile, delta, &blocks[&delta]).unwrap().0,
            closure::Kind::Delta
        );
    }
    use closure::Kind::*;
    assert!(
        [Raw, Map, Index, Delta]
            .iter()
            .all(|kind| kinds[kind] >= 150),
        "{kinds:?}"
    );
}

/// f5. `file::edit` of an index that is not the canonical one: it fails, or
/// what it builds fails when it is read, or reads as the edited bytes. It
/// never gives other bytes, and what passes a full check is the edited bytes
/// stored whole.
#[test]
fn f5_edit_of_an_index_that_is_not_canonical_never_gives_other_bytes() {
    let mut rng = Rng(12);
    let (mut edited_whole, mut refused, mut found_later) = (0, 0, 0);
    for (chunk_bits, fanout_bits) in [(0, 1), (1, 1), (2, 1), (2, 2), (1, 2)] {
        let profile = Profile::new(chunk_bits, fanout_bits).unwrap();
        for case in 0..1200 {
            let cas = MemoryCas::default();
            let size = 1 + rng.below(40);
            let bytes: Vec<u8> = (0..size).map(|_| 1 + rng.below(3) as u8).collect();
            let height = height_of(profile, size as u64);
            let level = match rng.below(10) {
                0 => height + 1,
                1 => height.saturating_sub(1),
                _ => height,
            };
            let cid = shape(&mut rng, &cas, profile, &bytes, level);
            let old = content(cid, size as u64);
            let new_size = match rng.below(3) {
                0 => size,
                _ => rng.below(60),
            };
            let offset = rng.below(new_size + 1);
            let data: Vec<u8> = (0..rng.below(new_size - offset + 1)).map(|_| 9).collect();
            let mut expected = bytes.clone();
            expected.resize(new_size, 0);
            expected[offset..offset + data.len()].copy_from_slice(&data);
            let what = format!("{profile} case {case}: {size} to {new_size} at {offset}");

            let patches: &[(u64, &[u8])] = &[(offset as u64, &data)];
            let Ok(edited) = file::edit(&cas, profile, old, new_size as u64, patches) else {
                refused += 1;
                continue;
            };
            assert_eq!(edited.size, new_size as u64, "{what}");
            for start in 0..new_size {
                if let Ok(read) = file::read(&cas, profile, edited, start as u64, 3) {
                    let end = (start + 3).min(new_size);
                    assert_eq!(read, &expected[start..end], "{what}");
                }
            }
            match file::verify(&cas, profile, edited) {
                Ok(()) => {
                    edited_whole += 1;
                    let whole = file::store(&MemoryCas::default(), profile, &expected).unwrap();
                    assert_eq!(edited, whole, "{what}");
                }
                Err(_) => found_later += 1,
            }
        }
    }
    assert!(edited_whole > 500 && refused > 500 && found_later > 50);
}

// ---------------------------------------------------------------------------
// Additional regression cases. Each test states what SPEC.md
// or the documentation requires, and fails until the finding is fixed.
// ---------------------------------------------------------------------------

/// A directory that holds the directory below it under two names, `depth`
/// times, over one file of `bytes`: 2^depth paths in `depth + 2` blocks.
fn tower(cas: &Arc<dyn Cas>, depth: usize, bytes: &[u8]) -> Tree {
    let empty = Tree::empty(cas.clone(), PROFILE).unwrap();
    let mut tree = empty.write(&path("f"), bytes, false).unwrap();
    for _ in 0..depth {
        let below = Entry::directory(tree.root());
        let both = [(path("l"), below.clone()), (path("r"), below)];
        tree = Tree::build(cas.clone(), PROFILE, both).unwrap();
    }
    tree
}

/// R9. `Tree::verify` kept one set of checked blocks for each file, so the
/// blocks that different files share were read once for each file: twenty
/// versions of a file that differ in their last chunk cost twenty times the
/// shared index and chunks. One set now serves the whole tree, and the reads
/// of a full verification are bounded by the blocks the tree is stored in.
#[test]
fn r9_tree_verify_reads_a_block_that_files_share_once() {
    let recording = Arc::new(Recording::default());
    let cas: Arc<dyn Cas> = recording.clone();
    let profile = small();
    // 256 shared bytes are a full node of 16 chunks, then 16 bytes of its
    // own for each file.
    let shared: Vec<u8> = (0..=255).collect();
    let mut tree = Tree::empty(cas.clone(), profile).unwrap();
    for version in 0..20u8 {
        let bytes = [&shared[..], &[version; 16]].concat();
        let name = path(&format!("version-{version:02}"));
        tree = tree.write(&name, &bytes, false).unwrap();
    }
    let blocks = closure::walk(&*cas, [tree.root()], |_| false).count();
    // A new handle, so that no directory node is cached.
    let tree = Tree::open(cas.clone(), profile, tree.root());
    recording.take();
    tree.verify().unwrap();
    let reads = recording.take().len();
    assert!(
        reads <= blocks,
        "{reads} block reads to verify a tree of {blocks} blocks"
    );
}

/// R10. `closure::shape` documented `Error::Unsupported` for a delta record
/// of another profile, and returned `Error::ProfileMismatch`. The
/// documentation was wrong: a profile of this family that is not the one
/// asked for is a mismatch, and only a profile ID or a `$type` that this
/// crate does not read is unsupported.
#[test]
fn r10_shape_tells_another_profile_from_an_unknown_one() {
    let cas = MemoryCas::default().into_dyn();
    let empty = Tree::empty(cas.clone(), small()).unwrap();
    let (cid, delta) = diff(&empty, &empty).unwrap();
    assert_eq!(delta.profile, small());
    // Under its own profile it is a delta record that links to three maps.
    let (kind, edges) = closure::shape(small(), cid, &delta.encode()).unwrap();
    assert_eq!(kind, closure::Kind::Delta);
    assert!(edges.iter().all(|edge| edge.kind == closure::Kind::Map));
    let links: Vec<_> = edges.iter().map(|edge| edge.cid).collect();
    assert_eq!(links, closure::links(cid, &delta.encode()).unwrap());
    // Under another profile of the family.
    let error = closure::shape(PROFILE, cid, &delta.encode()).unwrap_err();
    assert!(
        matches!(error, Error::ProfileMismatch { expected, found }
            if expected == PROFILE && found == small()),
        "{error:?}"
    );
    // A profile ID, or a record type, that this crate does not read.
    let Value::Map(mut fields) = Value::decode(&delta.encode()).unwrap() else {
        panic!("a delta record is a map");
    };
    for (field, value) in [
        ("profile", "vc.cov.fs.x2.source.c20.f10"),
        ("$type", "vc.cov.fs.x2.delta"),
    ] {
        let old = fields.insert(field.to_owned(), Value::String(value.to_owned()));
        let bytes = Value::Map(fields.clone()).encode().unwrap();
        let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
        let error = closure::shape(small(), cid, &bytes).unwrap_err();
        assert!(
            matches!(error, Error::Unsupported { .. }),
            "{field}: {error:?}"
        );
        fields.insert(field.to_owned(), old.unwrap());
    }
}

/// R11. `closure::shape` checked that the keys of a map leaf are path keys,
/// and only the order of the keys of a map branch: a branch whose first key
/// was the empty key, which SPEC 8.2 reserves, or held a `/`, or was no path
/// key at all, passed. Both are checked now.
#[test]
fn r11_shape_checks_the_keys_of_leaves_and_branches() {
    let child = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"a child");
    let node = |kind: &str, field: &str, key: &[u8], rest: Vec<Value>| {
        let mut item = vec![Value::Bytes(Bytes::copy_from_slice(key))];
        item.extend(rest);
        record(kind, field, vec![Value::List(item)])
    };
    for key in [&b""[..], b"a/b", b"a\0\0b", b".", &[b'x'; 256]] {
        // In a leaf the key is refused.
        let leaf = node("vc.cov.prolly.leaf", "entries", key, vec![Value::Null]);
        let bytes = leaf.encode().unwrap();
        let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
        let refused = closure::shape(PROFILE, cid, &bytes);
        assert!(matches!(refused, Err(Error::Malformed { .. })), "{key:?}");
        // And so it is in a branch.
        let rest = vec![Value::Integer(1), Value::Link(child)];
        let branch = node("vc.cov.prolly.branch", "children", key, rest);
        let bytes = branch.encode().unwrap();
        let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
        let shape = closure::shape(PROFILE, cid, &bytes);
        assert!(
            matches!(shape, Err(Error::Malformed { .. })),
            "{key:?}: {shape:?}"
        );
    }
}

/// R12. SPEC 8.4 said that a reader "MUST reject the delta, changing
/// nothing", while `apply` stores each directory it has rebuilt as it goes.
/// The specification now says what holds: a rejected replay yields no tree
/// and leaves the basis as it was, and the directory nodes it stored before
/// it failed may stay. Nothing links to them.
#[test]
fn r12_a_rejected_delta_yields_no_tree_and_leaves_the_basis() {
    let recording = Arc::new(Recording::default());
    let cas: Arc<dyn Cas> = recording.clone();
    let empty = Tree::empty(cas.clone(), PROFILE).unwrap();
    let basis = empty
        .write(&path("a/x"), b"1", false)
        .unwrap()
        .write(&path("b/y"), b"2", false)
        .unwrap();
    let new = Entry::file(file::store(&*cas, PROFILE, b"3").unwrap());
    // A valid edit in `a`, then one in `b` that removes what is not there.
    let invalid = [
        (path("a/x").key().clone(), new.to_value()),
        (path("b/z").key().clone(), Value::Null),
    ];
    // The same valid edit alone, with a result that it does not build.
    let mismatched = [(path("a/x").key().clone(), new.to_value())];
    let reachable: BTreeSet<_> = closure::walk(&*cas, [basis.root()], |_| false)
        .map(|block| block.unwrap().0)
        .collect();
    for edits in [&invalid[..], &mismatched[..]] {
        let changes = Map::build(cas.clone(), edits.iter().cloned()).unwrap();
        let delta = Delta {
            profile: PROFILE,
            basis: basis.root(),
            result: empty.root(),
            changes: changes.root(),
        };
        recording.take_puts();
        let error = apply(&basis, &delta).unwrap_err();
        let rejected = matches!(
            error,
            Error::InvalidDelta { .. } | Error::ResultMismatch { .. }
        );
        assert!(rejected, "{error}");
        // The directories on the way to the valid edit may have been stored:
        // `a`, and for the second delta the root. Nothing else was.
        assert!(recording.take_puts() <= 2);
        // The basis is what it was.
        basis.verify().unwrap();
        let after: BTreeSet<_> = closure::walk(&*cas, [basis.root()], |_| false)
            .map(|block| block.unwrap().0)
            .collect();
        assert_eq!(after, reachable);
        assert_eq!(basis.read(&path("a/x")).unwrap(), "1");
    }
    // The same edit with the result it builds is replayed.
    let edited = basis.insert(&path("a/x"), new).unwrap();
    let (_, delta) = diff(&basis, &edited).unwrap();
    assert_eq!(apply(&basis, &delta).unwrap().root(), edited.root());
}

/// R13 (R8, what was needed). The change map between two trees has an edit
/// for each path that differs, and trees that share directories differ at
/// far more paths than they have blocks: two deltas of one edit each, over
/// trees of 28 blocks, compose to a change map of 4096 edits. That is the
/// canonical delta, so `compose` and `diff` build it. `compose_limited` and
/// `diff_limited` stop at a number of edits the caller gives, and `changes`
/// stores nothing and can be stopped.
#[test]
fn r13_diff_and_compose_can_be_limited() {
    let recording = Arc::new(Recording::default());
    let cas: Arc<dyn Cas> = recording.clone();
    let depth = 12;
    let (old, new) = (tower(&cas, depth, b"old"), tower(&cas, depth, b"new"));
    let empty = Tree::empty(cas.clone(), PROFILE).unwrap();
    // `a` is the old tower; it is removed, and then set to the new tower.
    let basis = empty
        .insert(&path("a"), Entry::directory(old.root()))
        .unwrap();
    let after = empty
        .insert(&path("a"), Entry::directory(new.root()))
        .unwrap();
    let (_, first) = diff(&basis, &empty).unwrap();
    let (_, second) = diff(&empty, &after).unwrap();
    let count = |delta: &Delta| delta.edits(cas.clone()).unwrap().count();
    assert_eq!((count(&first), count(&second)), (1, 1));
    let inputs = closure::walk(&*cas, [basis.root(), after.root()], |_| false).count();
    assert_eq!(inputs, 2 * (depth + 2) + 2);

    // With a limit, the work stops there.
    for limit in [0, 1, 100, 4095] {
        recording.take_puts();
        let composed = compose_limited(cas.clone(), &first, &second, limit);
        assert!(
            matches!(composed, Err(Error::TooManyEdits { limit: l }) if l == limit),
            "{composed:?}"
        );
        // The two replays store a directory or two each, and the change map
        // was cut off after `limit` edits.
        let stored = recording.take_puts();
        assert!(
            stored <= 8 + limit as usize / 16,
            "{stored} blocks for {limit}"
        );
        let compared = diff_limited(&basis, &after, limit);
        assert!(matches!(compared, Err(Error::TooManyEdits { .. })));
    }
    // The lazy comparison stores nothing, and stops where the caller does.
    recording.take_puts();
    assert_eq!(changes(&basis, &after).unwrap().take(10).count(), 10);
    assert_eq!(recording.take_puts(), 0);
    // A limit that the edits fit gives the delta that no limit gives.
    let (_, limited) = compose_limited(cas.clone(), &first, &second, 4096).unwrap();
    let (_, composed) = compose(cas.clone(), &first, &second).unwrap();
    assert_eq!(limited, composed);
    assert_eq!(count(&composed), 4096);
    assert_eq!(diff_limited(&basis, &after, 4096).unwrap().1, composed);
}

/// R14 (R8, what was needed). `project::refusals` visits every path, and a
/// tree whose directories are shared has far more paths than blocks; so does
/// writing the tree out. The iterator is lazy, which is how the work is
/// bounded: the first refusal of a tree of 4096 paths costs one walk down.
/// `project::check` cannot be stopped, and its documentation says so.
#[test]
fn r14_refusals_come_one_at_a_time() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static FOLDED: AtomicUsize = AtomicUsize::new(0);
    fn fold(name: &[u8]) -> Vec<u8> {
        FOLDED.fetch_add(1, Ordering::Relaxed);
        name.to_ascii_lowercase()
    }
    let cas = MemoryCas::default().into_dyn();
    let depth = 12;
    let tree = tower(&cas, depth, b"file");
    let blocks = closure::walk(&*cas, [tree.root()], |_| false).count();
    assert_eq!(blocks, depth + 2);
    // The file at the bottom of each of the 4096 paths is refused.
    let destination = project::Destination {
        fold: Some(fold),
        forbidden: b"f",
        ..project::Destination::POSIX
    };
    let mut refusals = project::refusals(&tree, &destination).unwrap();
    let (first, refusal) = refusals.next().unwrap().unwrap();
    assert_eq!(first, path(&format!("{}f", "l/".repeat(depth))));
    assert_eq!(refusal, project::Refusal::ForbiddenByte { byte: b'f' });
    let folded = FOLDED.load(Ordering::Relaxed);
    assert!(
        folded <= 4 * blocks,
        "{folded} names folded to find the first refusal in {blocks} blocks"
    );
    // `check` reports the same one.
    let error = project::check(&tree, &destination).unwrap_err();
    assert!(matches!(error, Error::Unrepresentable { path, .. } if path == first));
}

/// R15. `file::rechunk` passed the bytes it read to a writer, and when a
/// write failed it remembered the error and went on reading the rest of the
/// file, block by block, before it returned the error. It stops now.
#[test]
fn r15_rechunk_stops_reading_when_a_write_fails() {
    let recording = Recording::default();
    let (from, to) = (small(), Profile::new(3, 2).unwrap());
    let bytes: Vec<u8> = (0..1600u32).map(|i| (i % 251) as u8).collect();
    let stored = file::store(&recording, from, &bytes).unwrap();
    let blocks = recording.cas.len();
    assert!(blocks > 100);
    // The store takes no more blocks.
    *recording.room.lock().unwrap() = Some(0);
    recording.take();
    let failed = file::rechunk(&recording, from, stored, to);
    assert!(matches!(failed, Err(Error::Cas { .. })));
    let reads = recording.take().len();
    // The index nodes on the way to the first chunk, and that chunk.
    assert!(
        reads <= 8,
        "{reads} blocks read after the first write failed"
    );
}

/// R16. `file::edit` looked at every patch for every chunk it built, so
/// many small patches cost the product of the two: 16 000 one-byte patches
/// in as many chunks took about twenty times as long as the same bytes
/// written as one patch, and four times as long each time both doubled. The
/// patches are sorted once now. Measured by the clock, with room to spare:
/// the old code took over a hundred times as long as one patch here.
#[test]
fn r16_edit_with_many_patches_costs_little_more_than_one() {
    let profile = Profile::new(4, 4).unwrap();
    let chunks = 48_000;
    let cas = MemoryCas::default();
    let bytes = vec![7u8; 16 * chunks];
    let stored = file::store(&cas, profile, &bytes).unwrap();
    // One byte in each chunk, as a patch each, and as part of one patch.
    let offsets = (0..chunks as u64).map(|chunk| 16 * chunk + 3);
    let patches: Vec<(u64, &[u8])> = offsets.map(|offset| (offset, &b"x"[..])).collect();
    let mut whole = bytes.clone();
    for (offset, _) in &patches {
        whole[*offset as usize] = b'x';
    }
    let clock = std::time::Instant::now();
    let many = file::edit(&cas, profile, stored, stored.size, &patches).unwrap();
    let many_time = clock.elapsed();
    let clock = std::time::Instant::now();
    let one = file::edit(&cas, profile, stored, stored.size, &[(0, &whole)]).unwrap();
    let one_time = clock.elapsed();
    assert_eq!(many, one);
    assert!(
        many_time < 20 * one_time + std::time::Duration::from_secs(2),
        "{many_time:?} for {chunks} patches, {one_time:?} for the same bytes in one"
    );
}

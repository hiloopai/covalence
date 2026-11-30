//! File content, tested against `SPEC.md`: blocks, links and the DRISL subset
//! (section 1), profiles (2), files (4), the file rows of entries (5.1) and
//! reading (7).
//!
//! The expected values do not come from the crate. `canonical` lays a file
//! out by the rules of section 4.1 and `Shape::lay` writes its index nodes as
//! section 4.2 gives them; `spec_file` does both again byte by byte, from
//! sections 1.1 and 1.2. Files that no writer produces are built block by
//! block and put in the store directly.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::Mutex,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, GetExt, Op, Put, ready,
};
use covalence_cas_vfs::{Content, Entry, Error, FileLink, ManifestCid, Profile, closure, file};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Cid32, Codec, HashFn, Sha256};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use proptest::{prelude::*, sample::Index, test_runner::RngSeed};

/// The `$type` of an index node: SPEC §4.2.
const TYPE: &str = "vc.cov.fs.x1.file";

/// The parameters of a profile (SPEC §2), kept apart from [`Profile`] so
/// that expected values are computed here and not by the crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Params {
    chunk_bits: u8,
    fanout_bits: u8,
}

/// 16-byte chunks, fan-out 4.
const C4F2: Params = Params::new(4, 2);
/// 4-byte chunks, fan-out 2.
const C2F1: Params = Params::new(2, 1);
/// 1-byte chunks, fan-out 2.
const C0F1: Params = Params::new(0, 1);
/// 2-byte chunks, fan-out 2.
const C1F1: Params = Params::new(1, 1);
/// 4-byte chunks, fan-out 4.
const C2F2: Params = Params::new(2, 2);
/// 16-byte chunks, fan-out 2.
const C4F1: Params = Params::new(4, 1);
/// 16-byte chunks, fan-out 8.
const C4F3: Params = Params::new(4, 3);
/// 32-byte chunks, fan-out 8.
const C5F3: Params = Params::new(5, 3);
/// The candidate profile: 1 MiB chunks, fan-out 1024.
const C20F10: Params = Params::new(20, 10);

impl Params {
    const fn new(chunk_bits: u8, fanout_bits: u8) -> Self {
        Params {
            chunk_bits,
            fanout_bits,
        }
    }

    /// `C`, the chunk size in bytes.
    fn c(self) -> u64 {
        1 << self.chunk_bits
    }

    /// `F`, the fan-out of an index node.
    fn f(self) -> u64 {
        1 << self.fanout_bits
    }

    fn profile(self) -> Profile {
        Profile::new(self.chunk_bits, self.fanout_bits).unwrap()
    }

    /// The height of the index of a file of `size` bytes: 0 for one block,
    /// and otherwise the least `h >= 1` with `F^h >= n` for `n` chunks
    /// (SPEC §4.1).
    fn height(self, size: u64) -> u32 {
        if size <= self.c() {
            return 0;
        }
        let chunks = u128::from(size.div_ceil(self.c()));
        (1..)
            .find(|&height| u128::from(self.f()).pow(height) >= chunks)
            .unwrap()
    }
}

/// SPEC §4.1 and §4.4: whether profiles `a` and `b` give content of `size`
/// bytes the same content link. They do in exactly three cases:
///
/// 1. `a = b`.
/// 2. `size <= min(C_a, C_b)`: the content is one raw block under both
///    (§4.1, rule 1), and the link is its flat CID under both.
/// 3. `C_a = C_b = C` and `C < size <= C·min(F_a, F_b)`: both cut the same
///    chunks (rule 2), which are few enough that either profile puts them
///    all under one index node (rule 3). That node is the root under both:
///    one manifest.
///
/// In every other case the links differ, short of a BLAKE3 collision:
///
/// - `min(C_a, C_b) < size <= max(C_a, C_b)`: a flat CID under one profile
///   and a manifest under the other, which are a raw and a record CID.
/// - `size > max(C_a, C_b)` and `C_a != C_b`: two manifests. Following the
///   first child from each root leads to the node over the first chunk,
///   whose first length is `C_a` under one profile and `C_b` under the
///   other; or, if the indexes differ in height, to a raw link opposite a
///   record link. Either way the roots differ.
/// - `C_a = C_b` and `size > C·min(F_a, F_b)`: two manifests over the same
///   chunks. The first level-1 node holds `min(F_a, F_b)` chunks under one
///   profile and more under the other.
///
/// So "the same bytes have a different manifest under a profile with
/// another `C` or `F`" (§4.4) holds for another `C` always, and for another
/// `F` exactly when the file has more than `min(F_a, F_b)` chunks.
fn same_link(a: Params, b: Params, size: u64) -> bool {
    let (one_chunk, one_node) = (a.c().min(b.c()), a.c() * a.f().min(b.f()));
    a == b || size <= one_chunk || (a.c() == b.c() && size <= one_node)
}

fn raw_cid(bytes: &[u8]) -> Cid<Bdasl> {
    Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, bytes)
}

fn record_cid(bytes: &[u8]) -> Cid<Bdasl> {
    Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, bytes)
}

fn is_raw(link: Cid<Bdasl>) -> bool {
    link.codec() == Codec::Raw.code()
}

/// The content link that names block `cid`: SPEC §4.4. A raw link is a flat
/// CID and a record link is a manifest. It is made of the two types, not by
/// `FileLink::try_from`, which is checked against it.
fn link_of(cid: Cid<Bdasl>) -> FileLink {
    assert_eq!(cid.hash(), HashFn::Blake3.code(), "{cid} is not BLAKE3");
    if is_raw(cid) {
        FileLink::Flat(Blake3::try_from(cid).expect("a raw BLAKE3 link"))
    } else {
        FileLink::Manifest(ManifestCid::new(cid).expect("a record BLAKE3 link"))
    }
}

/// A file of `size` bytes whose content link names block `cid`.
fn file_of(cid: Cid<Bdasl>, size: u64) -> Content {
    Content {
        link: link_of(cid),
        size,
    }
}

/// A record with these fields.
fn record_of<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::Map(fields.map(|(key, value)| (key.to_owned(), value)).into())
}

/// The children of an index node as a DRISL list: `[[length, link], ...]`.
fn children_of(children: &[(i64, Cid<Bdasl>)]) -> Value {
    let items = children
        .iter()
        .map(|&(length, link)| Value::List(vec![Value::Integer(length), Value::Link(link)]));
    Value::List(items.collect())
}

/// An index node with these children, each a length and a link: SPEC §4.2.
/// Lengths are signed so that tests can write lengths no node may have.
fn index_node(children: &[(i64, Cid<Bdasl>)]) -> Value {
    record_of([
        ("$type", Value::String(TYPE.into())),
        ("children", children_of(children)),
    ])
}

/// A file as a tree of chunks and index nodes: the layout of SPEC §4.1, or
/// any other. A node records the true length of each child.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Shape {
    /// A raw block.
    Chunk(Vec<u8>),
    /// An index node over these children.
    Node(Vec<Shape>),
}

/// A block of a file and where it sits.
#[derive(Clone, Debug)]
struct Block {
    /// 0 for a chunk, and otherwise the level of the index node.
    level: u32,
    /// The offset in the file of the first byte under the block.
    start: u64,
    /// The number of bytes under the block.
    length: u64,
    cid: Cid<Bdasl>,
    bytes: Vec<u8>,
}

impl Block {
    /// The bytes of the file under the block.
    fn range(&self) -> Range<u64> {
        self.start..self.start + self.length
    }
}

/// A length to record for a child in place of the true one.
#[derive(Clone, Copy, Debug)]
enum Lie {
    /// The true length and this much.
    By(i64),
    /// This length.
    To(i64),
}

/// Shapes being laid out as blocks.
#[derive(Default)]
struct Laying {
    /// The blocks so far, each after the blocks under it.
    blocks: Vec<Block>,
    /// The lengths to lie about, by the number of the shape: shapes are
    /// numbered from 0 as they are met, each before the shapes under it.
    lies: BTreeMap<usize, Lie>,
    /// The number of shapes met.
    met: usize,
    /// Whether a recorded length is not the true one.
    lied: bool,
}

impl Shape {
    /// The content under the shape.
    fn bytes(&self) -> Vec<u8> {
        match self {
            Shape::Chunk(bytes) => bytes.clone(),
            Shape::Node(children) => children.iter().flat_map(Shape::bytes).collect(),
        }
    }

    /// The number of nodes in the shape.
    fn nodes(&self) -> usize {
        match self {
            Shape::Chunk(_) => 0,
            Shape::Node(children) => 1 + children.iter().map(Shape::nodes).sum::<usize>(),
        }
    }

    /// The number of shapes in the shape: its chunks and its nodes.
    fn count(&self) -> usize {
        match self {
            Shape::Chunk(_) => 1,
            Shape::Node(children) => 1 + children.iter().map(Shape::count).sum::<usize>(),
        }
    }

    /// Lay the shape out from byte `start` of a file: add its blocks to
    /// those of `laying`, and return the level and the link of its own
    /// block, the bytes under it, and the length its parent records.
    fn lay(&self, start: u64, laying: &mut Laying) -> (u32, Cid<Bdasl>, u64, i64) {
        let number = laying.met;
        laying.met += 1;
        let (level, length, cid, bytes) = match self {
            Shape::Chunk(bytes) => (0, bytes.len() as u64, raw_cid(bytes), bytes.clone()),
            Shape::Node(children) => {
                let (mut level, mut end, mut items) = (1, start, Vec::new());
                for child in children {
                    let (below, link, length, recorded) = child.lay(end, laying);
                    level = level.max(below + 1);
                    end += length;
                    items.push((recorded, link));
                }
                let bytes = index_node(&items).encode().unwrap();
                (level, end - start, record_cid(&bytes), bytes)
            }
        };
        laying.blocks.push(Block {
            level,
            start,
            length,
            cid,
            bytes,
        });
        let recorded = match laying.lies.get(&number) {
            Some(Lie::By(more)) => length as i64 + more,
            Some(Lie::To(recorded)) => *recorded,
            None => length as i64,
        };
        laying.lied |= recorded != length as i64;
        (level, cid, length, recorded)
    }
}

/// The layout of a file of profile `p` with content `bytes`, by the rules of
/// SPEC §4.1: one chunk if it fits, and otherwise chunks of `C` bytes
/// grouped `F` at a time, level by level, until one node is left.
fn canonical(p: Params, bytes: &[u8]) -> Shape {
    let (c, f) = (p.c() as usize, p.f() as usize);
    if bytes.len() <= c {
        return Shape::Chunk(bytes.to_vec());
    }
    let chunks = bytes.chunks(c).map(|chunk| Shape::Chunk(chunk.to_vec()));
    let mut items: Vec<Shape> = chunks.collect();
    while items.len() > 1 {
        let groups = items.chunks(f).map(|group| Shape::Node(group.to_vec()));
        items = groups.collect();
    }
    items.remove(0)
}

/// A file laid out block by block.
#[derive(Debug)]
struct Layout {
    /// The content link.
    link: Cid<Bdasl>,
    size: u64,
    /// The level of the root: 0 for a file of one block.
    height: u32,
    /// Every block by position, so one that occurs twice is listed twice.
    blocks: Vec<Block>,
}

fn layout_of(shape: &Shape) -> Layout {
    let mut laying = Laying::default();
    let (height, link, size, _) = shape.lay(0, &mut laying);
    Layout {
        link,
        size,
        height,
        blocks: laying.blocks,
    }
}

/// The reference layout of a file of profile `p` with content `bytes`.
fn layout(p: Params, bytes: &[u8]) -> Layout {
    layout_of(&canonical(p, bytes))
}

impl Layout {
    /// The file: a flat CID if it is one chunk, a manifest if it is an
    /// index.
    fn content(&self) -> Content {
        file_of(self.link, self.size)
    }

    /// The distinct blocks, by link.
    fn unique(&self) -> BTreeMap<Cid<Bdasl>, Bytes> {
        let blocks = self.blocks.iter();
        blocks
            .map(|block| (block.cid, Bytes::copy_from_slice(&block.bytes)))
            .collect()
    }

    /// The blocks that hold bytes of `range`, by position: the chunks it
    /// overlaps and the index nodes above them. None for an empty range.
    fn touching(&self, range: &Range<u64>) -> Vec<&Block> {
        let overlaps = |block: &&Block| {
            !range.is_empty() && block.start < range.end && range.start < block.range().end
        };
        self.blocks.iter().filter(overlaps).collect()
    }

    /// Store every block on `cas`.
    fn put(&self, cas: &MemoryCas) {
        for block in &self.blocks {
            put(cas, &block.bytes);
        }
    }
}

/// Store `bytes` as a block.
fn put(cas: &MemoryCas, bytes: &[u8]) {
    let _: Cid32 = cas.put(Bytes::copy_from_slice(bytes)).unwrap();
}

/// Store `bytes` as a raw block and return its link.
fn raw(cas: &MemoryCas, bytes: &[u8]) -> Cid<Bdasl> {
    put(cas, bytes);
    raw_cid(bytes)
}

/// Store `bytes` under a record link, DRISL or not, and return the link.
fn record_bytes(cas: &MemoryCas, bytes: &[u8]) -> Cid<Bdasl> {
    put(cas, bytes);
    record_cid(bytes)
}

/// Store `value` as a record and return its link.
fn record(cas: &MemoryCas, value: &Value) -> Cid<Bdasl> {
    record_bytes(cas, &value.encode().unwrap())
}

/// Store an index node with these children and return its link.
fn node(cas: &MemoryCas, children: &[(i64, Cid<Bdasl>)]) -> Cid<Bdasl> {
    record(cas, &index_node(children))
}

/// Store `data` cut into chunks of `size` bytes, and return the length and
/// the link of each.
fn chunks(cas: &MemoryCas, data: &[u8], size: usize) -> Vec<(i64, Cid<Bdasl>)> {
    let chunks = data.chunks(size);
    chunks
        .map(|chunk| (chunk.len() as i64, raw(cas, chunk)))
        .collect()
}

/// The stored bytes of block `cid`, checked to hash to it.
fn block(cas: &MemoryCas, cid: Cid<Bdasl>) -> Option<Bytes> {
    let fact = cas.get_fact(&Cid32::from(cid)).unwrap()?;
    Some(fact.bytes().clone())
}

/// The first `size` bytes of the 32-bit big-endian encodings of 0, 1, 2 and
/// so on: aligned chunks of four bytes or more are all different.
fn counter(size: usize) -> Vec<u8> {
    (0u32..).flat_map(u32::to_be_bytes).take(size).collect()
}

/// `size` bytes below `alphabet` that depend on `seed`. A small alphabet
/// makes chunks repeat.
fn noise(size: usize, seed: u64, alphabet: u16) -> Vec<u8> {
    let mut state = seed;
    let mut next = || {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % u64::from(alphabet)) as u8
    };
    (0..size).map(|_| next()).collect()
}

/// What `read` returns for `offset` and `len` of a file with content
/// `bytes`: fewer bytes at the end, and none at or past it.
fn slice(bytes: &[u8], offset: u64, len: u64) -> &[u8] {
    let size = bytes.len() as u64;
    let range = clip(size, offset, len);
    &bytes[range.start as usize..range.end as usize]
}

/// The bytes of a file of `size` bytes that a read of `len` bytes from
/// `offset` covers.
fn clip(size: u64, offset: u64, len: u64) -> Range<u64> {
    let start = offset.min(size);
    start..offset.saturating_add(len).min(size).max(start)
}

/// What a store answers for a block, in place of its bytes.
#[derive(Clone, Debug)]
enum Answer {
    /// Nothing: the store lacks the block.
    Lost,
    /// Other bytes.
    Bytes(Bytes),
    /// A failure of the store.
    Down,
}

/// A store that records the links it is asked for and the blocks it is
/// given, and that can lose a block, answer with other bytes or fail.
#[derive(Default)]
struct Recording {
    cas: MemoryCas,
    fetched: Mutex<Vec<Cid<Bdasl>>>,
    stored: Mutex<Vec<Cid<Bdasl>>>,
    answers: Mutex<BTreeMap<[u8; 32], Answer>>,
}

impl Recording {
    /// The links read since the last call, in order, as they were asked for.
    fn fetched(&self) -> Vec<Cid<Bdasl>> {
        std::mem::take(&mut self.fetched.lock().unwrap())
    }

    /// The raw links of the blocks stored since the last call, in order.
    fn stored(&self) -> Vec<Cid<Bdasl>> {
        std::mem::take(&mut self.stored.lock().unwrap())
    }

    /// Forget the links read and the blocks stored so far.
    fn forget(&self) {
        self.fetched();
        self.stored();
    }

    /// Answer reads of the block with the digest of `cid` with `answer`.
    fn answer(&self, cid: Cid<Bdasl>, answer: Answer) {
        self.answers.lock().unwrap().insert(*cid.digest(), answer);
    }

    /// Answer every read from the store again.
    fn repair(&self) {
        self.answers.lock().unwrap().clear();
    }
}

impl Get for Recording {
    fn get_unchecked(&self, key: &Cid32) -> Result<Option<Bytes>, CasError> {
        let cid = Cid::<Bdasl>::try_from(*key).expect("a link of this format");
        self.fetched.lock().unwrap().push(cid);
        match self.answers.lock().unwrap().get(cid.digest()) {
            Some(Answer::Lost) => Ok(None),
            Some(Answer::Bytes(bytes)) => Ok(Some(bytes.clone())),
            Some(Answer::Down) => Err(Op::Get.unsupported()),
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
        self.stored.lock().unwrap().push(raw_cid(&bytes));
        self.cas.put(bytes)
    }
}

impl AsyncPut for Recording {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid32> {
        ready(self.put(bytes))
    }
}

impl Cas for Recording {}

/// Keys blocks by SHA-256, so it cannot find a block by its link.
#[derive(Default)]
struct Rekeying(MemoryCas);

impl Get for Rekeying {
    fn get_unchecked(&self, key: &Cid32) -> Result<Option<Bytes>, CasError> {
        self.0.get_unchecked(key)
    }
}

impl AsyncGet for Rekeying {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid32) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Rekeying {
    fn put(&self, bytes: Bytes) -> Result<Cid32, CasError> {
        Ok(Sha256::of(&bytes).into())
    }
}

impl AsyncPut for Rekeying {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid32> {
        ready(self.put(bytes))
    }
}

impl Cas for Rekeying {}

/// How an operation failed, in the classes the specification tells apart.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Failure {
    /// [`Error::Entry`]: the content link is not of the kind its size
    /// requires, or the operation does not fit the file.
    Entry,
    /// [`Error::Malformed`], with the block it names.
    Malformed(Cid<Bdasl>),
    /// [`Error::Unsupported`], with the record type it names.
    Unsupported(String),
    /// [`Error::Missing`], with the block it names.
    Missing(Cid<Bdasl>),
    /// [`Error::Cas`], for a block that does not hash to its link.
    Mismatch,
    /// [`Error::Cas`], for any other failure of the store.
    Store,
    /// [`Error::FlatMismatch`], with the flat CID that was to be checked
    /// and the flat CID of the bytes.
    FlatMismatch { expected: Blake3, found: Blake3 },
    /// [`Error::TooLarge`]: a file of 2^63 bytes or more.
    TooLarge,
    /// Any other error.
    Other(String),
}

/// The class of the error of `result`, which must be one. Only a missing
/// block is reported by [`Error::missing_block`].
fn failure<T: std::fmt::Debug>(result: Result<T, Error>) -> Failure {
    let error = result.expect_err("an error");
    let failure = match &error {
        Error::Entry { .. } => Failure::Entry,
        Error::Malformed { cid, .. } => Failure::Malformed(*cid),
        Error::Unsupported {
            what: "record type",
            found,
        } => Failure::Unsupported(found.clone()),
        Error::Missing { cid } => Failure::Missing(*cid),
        Error::Cas {
            source: CasError::Check { .. },
        } => Failure::Mismatch,
        Error::Cas { .. } => Failure::Store,
        Error::FlatMismatch { expected, found } => Failure::FlatMismatch {
            expected: *expected,
            found: *found,
        },
        Error::TooLarge => Failure::TooLarge,
        other => Failure::Other(format!("{other:?}")),
    };
    let missing = match &failure {
        Failure::Missing(cid) => Some(*cid),
        _ => None,
    };
    assert_eq!(error.missing_block(), missing, "{error:?}");
    failure
}

/// Check a file that is wrong under its bytes `bad` and nowhere else, and
/// whose other bytes are those of `good`:
///
/// - `verify`, `read_all` and a read of everything fail with `expected`;
/// - so do `flat`, `verify_flat` and `rechunk`, which read every byte: such
///   a file has no flat CID, whatever CID it is checked against, and gives
///   no file of any profile (SPEC §4.4);
/// - a read fails with `expected` if it touches `bad`, and otherwise
///   returns its bytes;
/// - `overwrite` fails as a read of the bytes it writes does, and otherwise
///   writes them. It does not read a chunk that it writes all of, so where
///   a chunk of one byte is all that is wrong, it replaces the chunk.
fn assert_rejected(
    cas: &dyn Cas,
    p: Params,
    content: Content,
    expected: &Failure,
    bad: Range<u64>,
    good: &[u8],
) {
    let profile = p.profile();
    let read = |offset, len| file::read(cas, profile, content, offset, len);
    let what = format!("{content:?} of {p:?}");
    assert!(!bad.is_empty() && bad.end <= content.size, "{what}");
    assert_eq!(
        &failure(file::verify(cas, profile, content)),
        expected,
        "{what}"
    );
    assert_eq!(
        &failure(file::read_all(cas, profile, content)),
        expected,
        "{what}"
    );
    assert_eq!(&failure(read(0, u64::MAX)), expected, "{what}");
    assert_eq!(
        &failure(file::flat(cas, profile, content)),
        expected,
        "{what}"
    );
    for flat in [Blake3::of(good), Blake3::of(b"another flat CID")] {
        let got = file::verify_flat(cas, profile, content, flat);
        assert_eq!(&failure(got), expected, "{what}");
    }
    for to in [p, C20F10, C1F1] {
        let got = file::rechunk(cas, profile, content, to.profile());
        assert_eq!(&failure(got), expected, "{what} to {to:?}");
    }
    // Whether the block that is wrong is a chunk, if `expected` says. An
    // error that names a raw block is about a chunk; a file of one block
    // has no other block.
    let chunk = match expected {
        Failure::Malformed(cid) | Failure::Missing(cid) => Some(is_raw(*cid)),
        Failure::Mismatch | Failure::Store if content.size <= p.c() => Some(true),
        Failure::Mismatch | Failure::Store => None,
        _ => Some(false),
    };
    for offset in 0..content.size {
        let written = file::overwrite(cas, profile, content, offset, &[0xee]);
        if bad.contains(&offset) {
            assert_eq!(&failure(read(offset, 1)), expected, "{what} at {offset}");
        } else {
            let byte = &good[offset as usize..][..1];
            assert_eq!(read(offset, 1).unwrap(), byte, "{what} at {offset}");
        }
        // A write of one byte is all of a chunk of one byte: with 1-byte
        // chunks, or of the last byte where a chunk starts.
        let covers = offset % p.c() == 0 && (p.c() == 1 || offset + 1 == content.size);
        let spared = covers && chunk.expect("which block is wrong");
        if bad.contains(&offset) && !spared {
            assert_eq!(&failure(written), expected, "{what} at {offset}");
        } else {
            let written = written.unwrap();
            let got = file::read(cas, profile, written, offset, 1).unwrap();
            assert_eq!((got, written.size), ([0xee][..].into(), content.size));
        }
    }
    // The longest reads on either side of the bad part, and reads into it.
    if bad.start > 0 {
        let before = &good[..bad.start as usize];
        assert_eq!(read(0, bad.start).unwrap(), before, "{what}");
        assert_eq!(&failure(read(0, bad.start + 1)), expected, "{what}");
    }
    if bad.end < content.size {
        let after = &good[bad.end as usize..];
        assert_eq!(read(bad.end, u64::MAX).unwrap(), after, "{what}");
        assert_eq!(&failure(read(bad.end - 1, 2)), expected, "{what}");
    }
}

/// Check that a file is rejected with `expected` by `verify`, `read_all`,
/// `flat`, `verify_flat`, `rechunk` and every read of one byte or more.
fn assert_all_rejected(cas: &dyn Cas, p: Params, content: Content, expected: &Failure) {
    assert_rejected(cas, p, content, expected, 0..content.size, &[]);
}

/// What a walk of the stored blocks of a file finds.
#[derive(Debug, Default)]
struct Survey {
    /// The length of each chunk, in file order.
    chunks: Vec<u64>,
    /// The number of children of each index node, by level, in file order.
    nodes: BTreeMap<u32, Vec<u64>>,
    /// Every block met, by link.
    blocks: BTreeMap<Cid<Bdasl>, Bytes>,
}

impl Survey {
    /// Walk the blocks under `link` and return its level and the bytes
    /// under it. Every record must be exactly the index node of SPEC §4.2,
    /// over children of one level whose lengths are the bytes under them.
    fn walk(&mut self, cas: &MemoryCas, link: Cid<Bdasl>) -> (u32, u64) {
        let bytes = block(cas, link).expect("every linked block is stored");
        self.blocks.insert(link, bytes.clone());
        if is_raw(link) {
            self.chunks.push(bytes.len() as u64);
            return (0, bytes.len() as u64);
        }
        assert_eq!(link.codec(), Codec::Drisl.code());
        let Value::Map(record) = Value::decode(&bytes).unwrap() else {
            panic!("an index node is a map");
        };
        assert_eq!(record.keys().collect::<Vec<_>>(), ["$type", "children"]);
        assert_eq!(record["$type"], Value::String(TYPE.into()));
        let Value::List(children) = &record["children"] else {
            panic!("`children` is a list");
        };
        let (mut levels, mut total) = (BTreeSet::new(), 0);
        for child in children {
            let Value::List(fields) = child else {
                panic!("a child is a list");
            };
            let [Value::Integer(length), Value::Link(link)] = &fields[..] else {
                panic!("a child is a length and a link");
            };
            let (level, under) = self.walk(cas, *link);
            assert_eq!(under as i64, *length, "a length is the bytes under it");
            levels.insert(level);
            total += under;
        }
        assert_eq!(levels.len(), 1, "the children of a node are of one level");
        let level = levels.first().unwrap() + 1;
        let nodes = self.nodes.entry(level).or_default();
        nodes.push(children.len() as u64);
        (level, total)
    }

    /// Check the walk of a file of `size` bytes against the formulas of
    /// SPEC §4.1: the chunks, the height, and the nodes of each level.
    fn check(&self, p: Params, size: u64) {
        let (c, f) = (p.c(), p.f());
        if size <= c {
            // One raw block, the empty one included, and no index.
            assert_eq!(self.chunks, [size]);
            assert!(self.nodes.is_empty());
            return;
        }
        // Chunk `i` is bytes `[i·C, min((i+1)·C, S))`: all of `C` bytes
        // but the last, which has between 1 and `C`.
        let n = size.div_ceil(c);
        let (last, full) = self.chunks.split_last().unwrap();
        assert_eq!(self.chunks.len() as u64, n);
        assert!(full.iter().all(|&length| length == c));
        assert_eq!(*last, size - (n - 1) * c);
        assert!((1..=c).contains(last));
        // The height is the least `h >= 1` with `F^h >= n`.
        let height = (1..).find(|&h| f.pow(h) >= n).unwrap();
        let levels: Vec<u32> = self.nodes.keys().copied().collect();
        assert_eq!(levels, (1..=height).collect::<Vec<_>>());
        // Level `j` groups the items of the level below `F` at a time, so
        // it has `⌈n / F^j⌉` nodes: all of `F` children but the last.
        let mut items = n;
        for level in 1..=height {
            let nodes = &self.nodes[&level];
            let count = items.div_ceil(f);
            let (last, full) = nodes.split_last().unwrap();
            assert_eq!(nodes.len() as u64, count);
            assert_eq!(count, n.div_ceil(f.pow(level)));
            assert!(full.iter().all(|&children| children == f));
            assert_eq!(*last, items - (count - 1) * f);
            assert!((1..=f).contains(last));
            items = count;
        }
        assert_eq!(items, 1, "the root is the one node of its level");
    }
}

/// Store `bytes` under profile `p` and check the result against SPEC §4.1
/// and §4.2: the content link and every stored block are those of the
/// reference layout, nothing else is stored, and a walk of the stored
/// blocks finds the chunks, the height and the nodes the formulas give.
fn check_layout(p: Params, bytes: &[u8]) -> Content {
    let cas = MemoryCas::default();
    let (profile, expected, size) = (p.profile(), layout(p, bytes), bytes.len() as u64);
    let what = format!("{size} bytes of {p:?}");
    let content = file::store(&cas, profile, bytes).unwrap();
    assert_eq!(content, expected.content(), "{what}");
    // SPEC §4.4: the link of a file of one chunk is the flat CID of its
    // bytes, and the link of a larger file is its manifest: the record CID
    // of the root of its index.
    match content.link {
        FileLink::Flat(flat) => {
            assert!(size <= p.c(), "{what}");
            assert_eq!(flat, Blake3::of(bytes), "{what}");
        }
        FileLink::Manifest(manifest) => {
            assert!(size > p.c(), "{what}");
            assert_eq!(manifest.cid(), expected.link, "{what}");
        }
    }
    assert_eq!(is_raw(content.link.cid()), size <= p.c(), "{what}");
    assert_eq!(content.link.cid().hash(), HashFn::Blake3.code(), "{what}");

    let mut found = Survey::default();
    let (height, under) = found.walk(&cas, content.link.cid());
    assert_eq!((height, under), (p.height(size), size), "{what}");
    assert_eq!(height, expected.height, "{what}");
    found.check(p, size);
    assert_eq!(found.blocks, expected.unique(), "{what}");
    assert_eq!(cas.len(), found.blocks.len(), "{what}");

    // The walk of the crate finds the same blocks, each once.
    let walked: Vec<_> = closure::walk(&cas, [content.link.cid()], |_| false)
        .map(Result::unwrap)
        .collect();
    assert_eq!(walked.len(), found.blocks.len(), "{what}");
    assert_eq!(walked.into_iter().collect::<BTreeMap<_, _>>(), found.blocks);
    content
}

/// SPEC §4.1: the content link, the stored blocks and the shape of the
/// index at every cutoff: 0 and 1 byte, and one byte below, at and above
/// `C·F^k`, from one chunk (`k = 0`) to an index of several levels.
#[test]
fn layout_at_every_cutoff() {
    for (p, levels) in [(C4F2, 4), (C2F1, 8), (C0F1, 10)] {
        let mut sizes = vec![0, 1];
        for k in 0..=levels {
            let cutoff = (p.c() * p.f().pow(k)) as usize;
            sizes.extend([cutoff - 1, cutoff, cutoff + 1]);
        }
        for size in sizes {
            check_layout(p, &counter(size));
            check_layout(p, &noise(size, size as u64, 256));
        }
    }
}

/// SPEC §4.1: the same for every size up to a few levels.
#[test]
fn layout_of_every_small_size() {
    for (p, most) in [(C4F2, 280), (C2F1, 140), (C0F1, 70)] {
        for size in 0..=most {
            check_layout(p, &noise(size, 1 + size as u64, 256));
        }
    }
}

/// SPEC §2 and §4.1: under the candidate profile the cutoff is 1 MiB. One
/// byte below and exactly at it a file is one raw block; one byte above it
/// is two chunks under one index node.
#[test]
fn candidate_profile_cutoff() {
    assert_eq!(C20F10.profile(), Profile::CANDIDATE);
    assert_eq!((C20F10.c(), C20F10.f()), (1 << 20, 1024));
    let bytes = counter((1 << 20) + 1);
    for (size, link) in [
        (
            (1 << 20) - 1,
            "bafkr4idzpxnxgpqioei7rnypm5dhvg4gdplbeadlg6ajkwirox5fclgnaa",
        ),
        (
            1 << 20,
            "bafkr4ifme6vancgj5gxszltjspz7xahm3hzwauqpfds5av7x3mmlgl55ge",
        ),
        (
            (1 << 20) + 1,
            "bafyr4ih5ea64355xwe3shxwnd2ccefger4g5q5jh67wnbpdn775n5wfk74",
        ),
    ] {
        let content = check_layout(C20F10, &bytes[..size]);
        assert_eq!(content.link.to_string(), link);
    }
    let cas = MemoryCas::default();
    let content = file::store(&cas, Profile::CANDIDATE, &bytes).unwrap();
    let chunks = [
        (1 << 20, raw_cid(&bytes[..1 << 20])),
        (1, raw_cid(&bytes[1 << 20..])),
    ];
    let root = index_node(&chunks).encode().unwrap();
    assert_eq!(content.link.cid(), record_cid(&root));
    assert_eq!(cas.len(), 3);
    assert_eq!(
        file::read(&cas, Profile::CANDIDATE, content, (1 << 20) - 2, 9).unwrap(),
        bytes[(1 << 20) - 2..]
    );
}

/// SPEC §4.1: content links pinned so that a change of layout shows up.
/// They are the links of `tests/golden/layout.golden.json`, which an
/// implementation that shares no code with this crate reproduces.
#[test]
fn known_content_links() {
    for (p, size, link) in [
        (
            C4F2,
            0,
            "bafkr4ifpcne3t5pzugtkaqcn5i3nzskjtpfslsnnyejlpte2spfoihzsmi",
        ),
        (
            C4F2,
            16,
            "bafkr4ifs25hpagdei4rf2ceypq2hceiewjkzf457wkhgsdqz3ej7d3oaui",
        ),
        (
            C4F2,
            17,
            "bafyr4ieu2unqhig6bphk75ikd63yhs7wnd7uiuwqyko3fxtm2667zjdwhq",
        ),
        (
            C4F2,
            1025,
            "bafyr4idtiaovxqpfoaikbxdig42al2qqy3mxi3z6ebjmcn7otmlffd7dlq",
        ),
        (
            C2F1,
            33,
            "bafyr4iastdx4w3q5khlu4yuc5tsfmgwa3lpm7kz5vpe2lxganet7erfmxy",
        ),
    ] {
        let (cas, bytes) = (MemoryCas::default(), counter(size));
        let content = file::store(&cas, p.profile(), &bytes).unwrap();
        assert_eq!(content.link.to_string(), link);
        assert_eq!(layout(p, &bytes).link.to_string(), link);
    }
}

/// A DRISL head of major type `major` with argument `n`: SPEC §1.2.
fn head(major: u8, n: u64) -> Vec<u8> {
    let major = major << 5;
    match n {
        0..24 => vec![major | n as u8],
        24..0x100 => vec![major | 24, n as u8],
        0x100..0x1_0000 => [&[major | 25][..], &(n as u16).to_be_bytes()].concat(),
        0x1_0000..0x1_0000_0000 => [&[major | 26][..], &(n as u32).to_be_bytes()].concat(),
        _ => [&[major | 27][..], &n.to_be_bytes()].concat(),
    }
}

/// A DRISL text string: SPEC §1.2.
fn text(text: &str) -> Vec<u8> {
    [&head(3, text.len() as u64)[..], text.as_bytes()].concat()
}

/// The binary CID of block `bytes`, raw (`0x55`) or a record (`0x71`):
/// SPEC §1.1.
fn spec_cid(codec: u8, bytes: &[u8]) -> Vec<u8> {
    [
        &[0x01, codec, 0x1e, 0x20][..],
        &HashFn::Blake3.digest(bytes),
    ]
    .concat()
}

/// A DRISL link to the block with binary CID `cid`: SPEC §1.2.
fn spec_link(cid: &[u8]) -> Vec<u8> {
    [&[0xd8, 0x2a, 0x58, 0x25, 0x00][..], cid].concat()
}

/// The bytes of an index node over children given by their lengths and
/// binary CIDs: SPEC §1.2 and §4.2. `$type` sorts before `children`, being
/// shorter.
fn spec_node(children: &[(u64, Vec<u8>)]) -> Vec<u8> {
    let mut node = [head(5, 2), text("$type"), text(TYPE), text("children")].concat();
    node.extend(head(4, children.len() as u64));
    for (length, cid) in children {
        node.extend([head(4, 2), head(0, *length), spec_link(cid)].concat());
    }
    node
}

/// The binary content link of a file of profile `p` with content `bytes`,
/// and its blocks by binary CID, written byte by byte: SPEC §1 and §4.1.
fn spec_file(p: Params, bytes: &[u8]) -> (Vec<u8>, BTreeMap<Vec<u8>, Vec<u8>>) {
    let (c, f) = (p.c() as usize, p.f() as usize);
    let mut blocks = BTreeMap::new();
    if bytes.len() <= c {
        let link = spec_cid(0x55, bytes);
        blocks.insert(link.clone(), bytes.to_vec());
        return (link, blocks);
    }
    let mut items = Vec::new();
    for chunk in bytes.chunks(c) {
        items.push((chunk.len() as u64, spec_cid(0x55, chunk)));
        blocks.insert(spec_cid(0x55, chunk), chunk.to_vec());
    }
    while items.len() > 1 {
        let mut above = Vec::new();
        for group in items.chunks(f) {
            let (node, length) = (spec_node(group), group.iter().map(|item| item.0).sum());
            above.push((length, spec_cid(0x71, &node)));
            blocks.insert(spec_cid(0x71, &node), node);
        }
        items = above;
    }
    (items.remove(0).1, blocks)
}

/// Lowercase RFC 4648 base32 without padding: SPEC §1.1.
fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut text = String::new();
    for group in bytes.chunks(5) {
        let mut buffer = [0; 8];
        buffer[3..3 + group.len()].copy_from_slice(group);
        let bits = u64::from_be_bytes(buffer);
        for digit in 0..(group.len() * 8).div_ceil(5) {
            text.push(ALPHABET[(bits >> (35 - 5 * digit)) as usize & 31] as char);
        }
    }
    text
}

/// SPEC §1.1, §1.2 and §4.2: every stored block is, byte for byte, what the
/// specification writes down, under the binary CID it gives. The sizes
/// make lengths with heads of one, two, three and five bytes.
#[test]
fn blocks_are_encoded_as_specified() {
    let cases = [
        (C4F2, 0),
        (C4F2, 16),
        (C4F2, 17),
        (C4F2, 40),
        (C4F2, 1025),
        (C4F2, 70_000),
        (C2F1, 33),
        (C0F1, 300),
    ];
    for (p, size) in cases {
        let (cas, bytes) = (MemoryCas::default(), counter(size));
        let content = file::store(&cas, p.profile(), &bytes).unwrap();
        let (link, blocks) = spec_file(p, &bytes);
        assert_eq!(content.link.cid().to_bytes(), link, "{size} bytes of {p:?}");
        let stored: BTreeMap<_, _> = closure::walk(&cas, [content.link.cid()], |_| false)
            .map(|item| item.map(|(cid, bytes)| (cid.to_bytes(), bytes.to_vec())))
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(stored, blocks, "{size} bytes of {p:?}");
        assert_eq!(cas.len(), blocks.len());
    }
    // The node of 40 bytes under 16-byte chunks, written out.
    let bytes = counter(40);
    let chunk = |range: Range<usize>| spec_cid(0x55, &bytes[range]);
    let written = [
        &[0xa2][..],
        &[0x65],
        b"$type",
        &[0x71],
        b"vc.cov.fs.x1.file",
        &[0x68],
        b"children",
        &[0x83],
        &[0x82, 0x10, 0xd8, 0x2a, 0x58, 0x25, 0x00],
        &chunk(0..16),
        &[0x82, 0x10, 0xd8, 0x2a, 0x58, 0x25, 0x00],
        &chunk(16..32),
        &[0x82, 0x08, 0xd8, 0x2a, 0x58, 0x25, 0x00],
        &chunk(32..40),
    ]
    .concat();
    let cas = MemoryCas::default();
    let content = file::store(&cas, C4F2.profile(), &bytes).unwrap();
    assert_eq!(block(&cas, content.link.cid()).unwrap(), written);
    // Lengths that need a head of nine bytes, which no stored file here
    // has: the reference encoder and the bytes of the specification agree.
    let (a, b) = (raw_cid(b"a"), record_cid(b"b"));
    let lengths = [(1 << 32, a), ((1 << 62) + 1, b), (i64::MAX, b)];
    let children = lengths.map(|(length, cid)| (length as u64, cid.to_bytes()));
    assert_eq!(index_node(&lengths).encode().unwrap(), spec_node(&children));
}

/// SPEC §1.1: a link is `01 55 1e 20` (raw) or `01 71 1e 20` (record) and
/// the BLAKE3 digest of its block; its text is `b` and the lowercase,
/// unpadded base32 of that, so it starts `bafkr4i` or `bafyr4i`.
#[test]
fn links_have_the_specified_forms() {
    // BLAKE3 of the empty input, from the BLAKE3 test vectors.
    let digest = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";
    let digest: Vec<u8> = (0..32)
        .map(|i| u8::from_str_radix(&digest[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    let cas = MemoryCas::default();
    let empty = file::store(&cas, C4F2.profile(), b"").unwrap().link;
    assert_eq!(
        empty.cid().to_bytes(),
        [&[0x01, 0x55, 0x1e, 0x20][..], &digest].concat()
    );
    assert_eq!(
        empty.to_string(),
        "bafkr4ifpcne3t5pzugtkaqcn5i3nzskjtpfslsnnyejlpte2spfoihzsmi"
    );
    for size in [0, 1, 16, 17, 64, 65, 1025] {
        let bytes = noise(size, 7, 256);
        let link = file::store(&cas, C4F2.profile(), &bytes).unwrap().link;
        let binary = link.cid().to_bytes();
        let (kind, prefix) = match size <= 16 {
            true => (0x55, "bafkr4i"),
            false => (0x71, "bafyr4i"),
        };
        assert_eq!(binary.len(), 36);
        assert_eq!(binary[..4], [0x01, kind, 0x1e, 0x20]);
        let stored = block(&cas, link.cid()).unwrap();
        assert_eq!(binary[4..], HashFn::Blake3.digest(&stored));
        assert_eq!(link.to_string(), format!("b{}", base32(&binary)));
        assert!(link.to_string().starts_with(prefix), "{link}");
        assert_eq!(link.to_string().len(), 59);
    }
}

/// SPEC §4.1, rule 1: the empty file and a file of exactly `C` bytes are
/// one raw block each. The empty block is stored like any other.
#[test]
fn files_of_one_chunk_are_one_raw_block() {
    for p in [C4F2, C2F1, C0F1, C20F10] {
        let (cas, profile) = (MemoryCas::default(), p.profile());
        let empty = file::store(&cas, profile, b"").unwrap();
        assert_eq!(
            empty,
            Content {
                link: FileLink::Flat(Blake3::of(b"")),
                size: 0
            }
        );
        assert_eq!(empty.link.cid(), raw_cid(b""));
        assert_eq!(cas.len(), 1);
        assert_eq!(block(&cas, raw_cid(b"")).unwrap(), "");
        file::verify(&cas, profile, empty).unwrap();
        assert_eq!(file::read_all(&cas, profile, empty).unwrap(), "");

        let full = counter(p.c() as usize);
        let content = file::store(&cas, profile, &full).unwrap();
        let link = FileLink::Flat(Blake3::of(&full));
        assert_eq!(content, Content { link, size: p.c() });
        assert_eq!(link.cid(), raw_cid(&full));
        assert_eq!(cas.len(), 2);
        assert_eq!(block(&cas, raw_cid(&full)).unwrap(), full);
        assert_eq!(file::read_all(&cas, profile, content).unwrap(), full);
    }
}

/// SPEC §4.2: the root and the inner nodes have the same shape, so equal
/// aligned runs of chunks share their chunks and the index nodes over them,
/// within a file and between files.
#[test]
fn equal_chunk_runs_share_blocks() {
    let (cas, profile) = (MemoryCas::default(), C4F2.profile());
    // 64 different chunks under 16 + 4 + 1 nodes.
    let a = counter(1024);
    let content = file::store(&cas, profile, &a).unwrap();
    assert_eq!(cas.len(), 64 + 16 + 4 + 1);
    file::store(&cas, profile, &a).unwrap();
    assert_eq!(cas.len(), 85);

    // Another last byte: one chunk, and the three nodes above it.
    let mut edited = a.clone();
    edited[1023] ^= 0xff;
    file::store(&cas, profile, &edited).unwrap();
    assert_eq!(cas.len(), 85 + 4);

    // The file twice over: its root is both children of the new root.
    let twice = file::store(&cas, profile, &[&a[..], &a].concat()).unwrap();
    let root = index_node(&[(1024, content.link.cid()), (1024, content.link.cid())]);
    assert_eq!(twice.link.cid(), record_cid(&root.encode().unwrap()));
    assert_eq!(cas.len(), 89 + 1);

    // The file without its first four chunks: the same chunks and level-1
    // nodes, grouped anew above them into four nodes and a root.
    file::store(&cas, profile, &a[64..]).unwrap();
    assert_eq!(cas.len(), 90 + 5);

    // The file without its first byte shares nothing: every chunk differs.
    let before = cas.len();
    file::store(&cas, profile, &a[1..]).unwrap();
    assert_eq!(cas.len(), before + 64 + 16 + 4 + 1);

    // One chunk repeated: a block for the chunk and one node per level.
    for (p, size, blocks) in [(C4F2, 256, 3), (C4F2, 1024, 4), (C0F1, 1 << 16, 17)] {
        let cas = MemoryCas::default();
        file::store(&cas, p.profile(), &vec![0; size]).unwrap();
        assert_eq!(cas.len(), blocks);
    }
}

/// The 1025 bytes of the tests that count blocks: 65 different chunks of
/// profile `c4.f2` under 17, 5, 2 and 1 nodes, four levels in all.
fn tall() -> Vec<u8> {
    counter(1025)
}

/// The links of `blocks`, sorted.
fn links(blocks: &[&Block]) -> Vec<Cid<Bdasl>> {
    let mut links: Vec<_> = blocks.iter().map(|block| block.cid).collect();
    links.sort();
    links
}

fn sorted(mut links: Vec<Cid<Bdasl>>) -> Vec<Cid<Bdasl>> {
    links.sort();
    links
}

/// SPEC §4.1 and §7: a read touches the `h` index nodes on the way to its
/// range and the chunks the range overlaps, and nothing else. With four
/// levels: 4 nodes and a chunk for one byte, and one more block for each
/// further chunk and each further node on the way to it.
#[test]
fn range_reads_fetch_their_path() {
    let (cas, profile, bytes) = (Recording::default(), C4F2.profile(), tall());
    let expected = layout(C4F2, &bytes);
    let content = file::store(&cas, profile, &bytes).unwrap();
    assert_eq!(expected.height, 4);
    assert_eq!(expected.blocks.len(), 65 + 17 + 5 + 2 + 1);
    for (offset, len, blocks) in [
        // One byte: the first, one in the middle, the last.
        (0, 1, 4 + 1),
        (500, 1, 4 + 1),
        (1024, 1, 4 + 1),
        // One whole chunk, and no byte of its neighbours.
        (16, 16, 4 + 1),
        // Two chunks under one level-1 node.
        (15, 2, 4 + 2),
        // Two chunks under two level-1 nodes, under one level-2 node.
        (63, 2, 5 + 2),
        // Two chunks under two level-2 nodes, under one level-3 node.
        (255, 2, 6 + 2),
        // The last two chunks, which meet only at the root.
        (1023, 2, 7 + 2),
        (1023, u64::MAX, 7 + 2),
        // Four chunks: all of one level-1 node.
        (0, 64, 4 + 4),
        // Everything.
        (0, 1025, 90),
        (0, u64::MAX, 90),
    ] {
        cas.fetched();
        let got = file::read(&cas, profile, content, offset, len).unwrap();
        assert_eq!(got, slice(&bytes, offset, len));
        let fetched = cas.fetched();
        assert_eq!(fetched.len(), blocks, "{len} bytes from {offset}");
        let touched = expected.touching(&clip(1025, offset, len));
        assert_eq!(sorted(fetched), links(&touched));
    }
    // `read_all` and `verify` read every block once.
    cas.fetched();
    file::read_all(&cas, profile, content).unwrap();
    assert_eq!(cas.fetched().len(), 90);
    file::verify(&cas, profile, content).unwrap();
    assert_eq!(sorted(cas.fetched()), links(&expected.touching(&(0..1025))));
    // A file of one block is one read, whatever the range.
    let small = file::store(&cas, profile, &bytes[..16]).unwrap();
    cas.fetched();
    assert_eq!(file::read(&cas, profile, small, 5, 3).unwrap(), bytes[5..8]);
    assert_eq!(cas.fetched(), [small.link.cid()]);
}

/// SPEC §7: a read of no bytes touches no chunk, so it fetches nothing:
/// an empty range, a range at or past the end, any read of the empty file.
#[test]
fn empty_reads_fetch_nothing() {
    let (cas, profile, bytes) = (Recording::default(), C4F2.profile(), tall());
    let content = file::store(&cas, profile, &bytes).unwrap();
    let small = file::store(&cas, profile, &bytes[..16]).unwrap();
    let empty = file::store(&cas, profile, b"").unwrap();
    cas.fetched();
    for (content, offset, len) in [
        (content, 0, 0),
        (content, 500, 0),
        (content, 1025, 0),
        (content, 1025, 1),
        (content, 1025, u64::MAX),
        (content, 1026, 10),
        (content, u64::MAX, u64::MAX),
        (small, 3, 0),
        (small, 16, 4),
        (empty, 0, 0),
        (empty, 0, 1),
        (empty, 0, u64::MAX),
        (empty, 7, 7),
    ] {
        assert_eq!(file::read(&cas, profile, content, offset, len).unwrap(), "");
        assert_eq!(cas.fetched(), []);
    }
    assert_eq!(file::read_all(&cas, profile, empty).unwrap(), "");
    assert_eq!(cas.fetched(), []);
    // A full verification reads the one block of the empty file.
    file::verify(&cas, profile, empty).unwrap();
    assert_eq!(cas.fetched(), [empty.link.cid()]);
}

/// SPEC §4.3: content has one link however it is written. Pieces of one
/// byte, of a chunk, of a chunk and a byte, of several chunks, and empty
/// pieces all give the link of the whole.
#[test]
fn writer_takes_pieces_of_any_size() {
    let (profile, bytes) = (C4F2.profile(), tall());
    let expected = layout(C4F2, &bytes);
    for piece in [1, 2, 15, 16, 17, 31, 32, 33, 64, 100, 1024, 1025, 4000] {
        let cas = MemoryCas::default();
        let mut writer = file::Writer::new(&cas, profile);
        for piece in bytes.chunks(piece) {
            writer.write(&[]).unwrap();
            writer.write(piece).unwrap();
        }
        writer.write(&[]).unwrap();
        assert_eq!(writer.finish().unwrap(), expected.content());
        assert_eq!(cas.len(), expected.unique().len(), "pieces of {piece}");
    }
    // No piece, or only empty ones: the empty file.
    let cas = MemoryCas::default();
    let empty = Content {
        link: FileLink::Flat(Blake3::of(b"")),
        size: 0,
    };
    assert_eq!(file::Writer::new(&cas, profile).finish().unwrap(), empty);
    let mut writer = file::Writer::new(&cas, profile);
    writer.write(&[]).unwrap();
    writer.write(&[]).unwrap();
    assert_eq!(writer.finish().unwrap(), empty);
    assert_eq!(cas.len(), 1);
}

/// `overwrite` reads and stores only the chunks its data overlaps and the
/// index nodes above them. With four levels: 4 nodes and a chunk for one
/// byte, and so on as for reads.
#[test]
fn overwrite_touches_only_its_path() {
    let (cas, profile, bytes) = (Recording::default(), C4F2.profile(), tall());
    let old = layout(C4F2, &bytes);
    let content = file::store(&cas, profile, &bytes).unwrap();
    // The offset and length of the data, the blocks read and the blocks
    // stored. A chunk that is wholly replaced need not be read.
    for (offset, len, reads, writes) in [
        (0, 1, 5..=5, 5),
        (1000, 3, 5..=5, 5),
        (15, 2, 6..=6, 6),
        (63, 2, 7..=7, 7),
        (255, 2, 8..=8, 8),
        (1023, 2, 8..=9, 9),
        (16, 16, 4..=5, 5),
        (8, 32, 6..=7, 7),
        (0, 1025, 25..=90, 90),
    ] {
        let data = vec![0xff; len];
        let mut edited = bytes.clone();
        edited[offset..offset + len].copy_from_slice(&data);
        let new = layout(C4F2, &edited);
        let range = offset as u64..(offset + len) as u64;
        cas.fetched();
        cas.stored();
        let got = file::overwrite(&cas, profile, content, offset as u64, &data).unwrap();
        let (fetched, stored) = (cas.fetched(), cas.stored());
        assert_eq!(got, new.content(), "{len} bytes at {offset}");
        assert!(reads.contains(&fetched.len()), "{len} bytes at {offset}");
        assert_eq!(stored.len(), writes, "{len} bytes at {offset}");
        // The blocks read are old blocks over the range, and the blocks
        // stored are the new blocks over it.
        let touched = links(&old.touching(&range));
        assert!(fetched.iter().all(|link| touched.contains(link)));
        let written = new.touching(&range);
        let written = written.iter().map(|block| block.cid.with_codec(Codec::Raw));
        assert_eq!(sorted(stored), sorted(written.collect()));
        assert_eq!(file::read_all(&cas, profile, got).unwrap(), edited);
        assert_eq!(file::read_all(&cas, profile, content).unwrap(), bytes);
    }
    // No data: the same file, and nothing read or stored.
    cas.fetched();
    for offset in [0, 16, 500, 1025] {
        let got = file::overwrite(&cas, profile, content, offset, &[]).unwrap();
        assert_eq!(got, content);
        assert_eq!((cas.fetched(), cas.stored()), (vec![], vec![]));
    }
}

/// `overwrite` keeps the length of a file: data that would reach past the
/// end is refused with `Error::Entry`, and nothing is stored.
#[test]
fn overwrite_cannot_extend() {
    let (cas, profile, bytes) = (Recording::default(), C4F2.profile(), tall());
    let content = file::store(&cas, profile, &bytes).unwrap();
    let small = file::store(&cas, profile, &bytes[..16]).unwrap();
    let empty = file::store(&cas, profile, b"").unwrap();
    cas.stored();
    for (content, offset, len) in [
        (content, 1025, 1),
        (content, 1024, 2),
        (content, 0, 1026),
        (content, 1026, 0),
        (content, 2000, 1),
        (content, u64::MAX, 0),
        (content, u64::MAX, 1),
        (content, u64::MAX - 1, 2),
        (small, 16, 1),
        (small, 0, 17),
        (small, 17, 0),
        (empty, 0, 1),
        (empty, 1, 0),
    ] {
        let got = file::overwrite(&cas, profile, content, offset, &vec![1; len]);
        assert_eq!(failure(got), Failure::Entry, "{len} bytes at {offset}");
        assert_eq!(cas.stored(), []);
    }
    // Up to the last byte is within the file.
    let last = file::overwrite(&cas, profile, content, 1024, &[1]).unwrap();
    assert_eq!(
        file::read(&cas, profile, last, 1023, 9).unwrap(),
        [bytes[1023], 1][..]
    );
    assert_eq!(
        file::overwrite(&cas, profile, empty, 0, &[]).unwrap(),
        empty
    );
}

/// SPEC §4.3, first rule, and §4.4: a flat CID over more than a chunk and
/// a manifest over a chunk or less are rejected, whatever the blocks hold.
/// SPEC §1.1 and §4.5: a link under another hash function is no content
/// link, so no `Content` holds one: it is refused where a link is made, and
/// where an entry is decoded.
#[test]
fn rejects_content_links_of_the_wrong_kind() {
    let (cas, profile, data) = (MemoryCas::default(), C4F2.profile(), counter(40));
    let entry = Failure::Entry;
    // Seventeen and forty bytes in one raw block.
    for size in [17, 40] {
        let link = raw(&cas, &data[..size]);
        assert_all_rejected(&cas, C4F2, file_of(link, size as u64), &entry);
        // Attached by its link alone, the block is longer than a chunk.
        let got = file::resolve(&cas, profile, link_of(link));
        assert_eq!(failure(got), Failure::Malformed(link));
    }
    // One chunk of sixteen bytes, one of eight, and sixteen bytes as two
    // chunks of eight, under an index node.
    let whole = chunks(&cas, &data, 16);
    let halves = chunks(&cas, &data[..16], 8);
    for (children, size) in [(&whole[..1], 16), (&whole[2..], 8), (&halves[..], 16)] {
        let link = node(&cas, children);
        assert_all_rejected(&cas, C4F2, file_of(link, size), &entry);
        let got = file::resolve(&cas, profile, link_of(link));
        assert_eq!(failure(got), Failure::Malformed(link));
    }
    // The right blocks, linked with the other codec: the index node as a
    // flat CID, and a chunk as a manifest.
    let good = file_of(node(&cas, &whole), 40);
    assert_eq!(good, layout(C4F2, &data).content());
    file::verify(&cas, profile, good).unwrap();
    let link = good.link.cid().with_codec(Codec::Raw);
    assert_all_rejected(&cas, C4F2, file_of(link, 40), &entry);
    let link = whole[0].1.with_codec(Codec::Drisl);
    assert_all_rejected(&cas, C4F2, file_of(link, 16), &entry);
    // SHA-256 links to stored blocks, raw and record: neither is a flat CID
    // or a manifest, and an entry with one does not decode.
    let root = index_node(&whole).encode().unwrap();
    for (codec, bytes, size) in [(Codec::Raw, &data[..16], 16), (Codec::Drisl, &root[..], 40)] {
        let link = Cid::<Bdasl>::of(codec, HashFn::Sha256, bytes);
        assert_eq!(failure(FileLink::try_from(link)), entry);
        assert_eq!(failure(ManifestCid::new(link)), entry);
        assert!(Blake3::try_from(link).is_err());
        for kind in [0, 1] {
            let fields = [kind, size].map(Value::Integer);
            let [kind, size] = fields;
            let value = Value::List(vec![kind, Value::Link(link), size]);
            assert_eq!(failure(Entry::from_value(profile, &value)), entry);
        }
    }
    // An index over no bytes is not the empty file.
    let content = file_of(node(&cas, &[]), 0);
    assert_eq!(failure(file::verify(&cas, profile, content)), entry);
}

/// SPEC §4.3: chunks cut anywhere but at multiples of `C` are rejected,
/// though the lengths are honest and add up: two chunks of 8 bytes for one
/// of 16, a short chunk that is not the last, a last chunk that is too long.
#[test]
fn rejects_other_chunkings() {
    let (cas, profile, data) = (MemoryCas::default(), C4F2.profile(), counter(40));
    // An index node over chunks that end at `bounds`.
    let cut = |bounds: &[usize]| {
        let chunk = |ends: &[usize]| {
            let bytes = &data[ends[0]..ends[1]];
            (bytes.len() as i64, raw(&cas, bytes))
        };
        node(&cas, &bounds.windows(2).map(chunk).collect::<Vec<_>>())
    };
    let good = cut(&[0, 16, 32, 40]);
    assert_eq!(good, layout(C4F2, &data).link);
    file::verify(&cas, profile, file_of(good, 40)).unwrap();
    for bounds in [
        &[0, 8, 16, 32, 40][..],
        &[0, 16, 24, 32, 40],
        &[0, 16, 32, 36, 40],
        &[0, 8, 24, 40],
        &[0, 16, 24, 40],
        &[0, 15, 31, 40],
        &[0, 17, 33, 40],
        &[0, 16, 40],
        &[0, 24, 40],
        &[0, 20, 40],
        &[0, 40],
        &[0, 1, 17, 33, 40],
        &[0, 16, 32, 39, 40],
    ] {
        let link = cut(bounds);
        let failed = Failure::Malformed(link);
        assert_all_rejected(&cas, C4F2, file_of(link, 40), &failed);
        let got = file::resolve(&cas, profile, link_of(link));
        assert_eq!(failure(got), failed);
    }
}

/// An 80-byte file of profile `c4.f2`, block by block: five chunks, a full
/// level-1 node over the first four, a level-1 node over the last, and a
/// level-2 root. Tests replace one block and keep the others.
struct Eighty {
    cas: MemoryCas,
    data: Vec<u8>,
    /// The length and link of each chunk.
    chunks: Vec<(i64, Cid<Bdasl>)>,
    /// The level-1 nodes: over 64 and over 16 bytes.
    first: Cid<Bdasl>,
    second: Cid<Bdasl>,
    root: Cid<Bdasl>,
}

impl Eighty {
    fn new() -> Self {
        let (cas, data) = (MemoryCas::default(), counter(80));
        let chunks = chunks(&cas, &data, 16);
        let (first, second) = (node(&cas, &chunks[..4]), node(&cas, &chunks[4..]));
        let root = node(&cas, &[(64, first), (16, second)]);
        let whole = Eighty {
            cas,
            data,
            chunks,
            first,
            second,
            root,
        };
        // It is the file a writer makes.
        assert_eq!(whole.content(root), layout(C4F2, &whole.data).content());
        file::verify(&whole.cas, C4F2.profile(), whole.content(root)).unwrap();
        whole
    }

    /// A file of 80 bytes with root `link`.
    fn content(&self, link: Cid<Bdasl>) -> Content {
        file_of(link, 80)
    }

    /// A root over `first` and `second` in place of the level-1 nodes.
    fn over(&self, first: Cid<Bdasl>, second: Cid<Bdasl>) -> Content {
        self.content(node(&self.cas, &[(64, first), (16, second)]))
    }
}

/// SPEC §4.3: a node with more or fewer children than the bytes it is
/// recorded to hold is rejected, where it is read. Reads of the rest of the
/// file do not touch it and succeed; a full verification fails.
#[test]
fn rejects_wrong_child_counts() {
    let file = Eighty::new();
    let (cas, data, c) = (&file.cas, &file.data, &file.chunks);
    let halves = chunks(cas, &data[..16], 8);
    let double = (32, raw(cas, &data[16..48]));
    // In place of the node over the first 64 bytes: too few children, too
    // many, and the right bytes under five children and under three.
    for children in [
        &c[..3],
        &c[..5],
        &c[..2],
        &[halves[0], halves[1], c[1], c[2], c[3]],
        &[c[0], double, c[3]],
        &[],
    ] {
        let bad = node(cas, children);
        let content = file.over(bad, file.second);
        assert_rejected(cas, C4F2, content, &Failure::Malformed(bad), 0..64, data);
    }
    // In place of the node over the last 16 bytes.
    let last = chunks(cas, &data[64..], 8);
    for children in [&last[..], &[c[4], c[4]], &c[3..], &[]] {
        let bad = node(cas, children);
        let content = file.over(file.first, bad);
        assert_rejected(cas, C4F2, content, &Failure::Malformed(bad), 64..80, data);
    }
    // At the root, whose total is the size of the file.
    for children in [
        &[(64, file.first)][..],
        &[(64, file.first), (16, file.second), (16, file.second)],
        &[(16, file.second), (64, file.first)],
        &[(64, file.first), (8, file.second), (8, file.second)],
    ] {
        let content = file.content(node(cas, children));
        let failed = Failure::Malformed(content.link.cid());
        assert_all_rejected(cas, C4F2, content, &failed);
    }
}

/// SPEC §4.3: a raw block whose length is not the length its parent
/// records is rejected, where it is read: for a one-block file, the size.
#[test]
fn rejects_chunks_of_another_length() {
    let file = Eighty::new();
    let (cas, data, c) = (&file.cas, &file.data, &file.chunks);
    // A chunk recorded as 16 bytes that has 15, 17, none or 32.
    for bytes in [&data[16..31], &data[16..33], &[], &data[16..48]] {
        let bad = raw(cas, bytes);
        let first = node(cas, &[c[0], (16, bad), c[2], c[3]]);
        let content = file.over(first, file.second);
        assert_rejected(cas, C4F2, content, &Failure::Malformed(bad), 16..32, data);
    }
    // The same in the last chunk of a file of 40 bytes.
    for bytes in [&data[32..39], &data[32..41], &data[32..48], &[]] {
        let bad = raw(cas, bytes);
        let link = node(cas, &[c[0], c[1], (8, bad)]);
        let content = file_of(link, 40);
        assert_rejected(cas, C4F2, content, &Failure::Malformed(bad), 32..40, data);
    }
    // A file of one block: 8 bytes recorded as fewer or more.
    let link = raw(cas, &data[..8]);
    for size in [1, 7, 9, 16] {
        let failed = Failure::Malformed(link);
        assert_all_rejected(cas, C4F2, file_of(link, size), &failed);
    }
    // Recorded as none, they are not the empty file: that its link is not
    // the flat CID of no bytes is known without reading the block.
    let got = file::verify(cas, C4F2.profile(), file_of(link, 0));
    assert_eq!(failure(got), Failure::Entry);
    // The empty block recorded as five bytes.
    let link = raw(cas, b"");
    let failed = Failure::Malformed(link);
    assert_all_rejected(cas, C4F2, file_of(link, 5), &failed);
}

/// SPEC §4.3 and §1.1: a child link of the wrong kind for its level is
/// rejected: a record link at level 1, a raw link above it, and a SHA-256
/// link at any level.
#[test]
fn rejects_links_of_the_wrong_kind_for_their_level() {
    let file = Eighty::new();
    let (cas, data, c) = (&file.cas, &file.data, &file.chunks);
    let profile = C4F2.profile();
    let sha = |codec, bytes: &[u8]| Cid::<Bdasl>::of(codec, HashFn::Sha256, bytes);
    let first = index_node(&c[..4]).encode().unwrap();
    // At the root, of level 2.
    for (first, second) in [
        // The full node, and a block of its 64 bytes, under raw links.
        (file.first.with_codec(Codec::Raw), file.second),
        (raw(cas, &data[..64]), file.second),
        // The last chunk without the node over it.
        (file.first, c[4].1),
        (file.first, file.second.with_codec(Codec::Raw)),
        (sha(Codec::Drisl, &first), file.second),
        (sha(Codec::Raw, &first), file.second),
    ] {
        let content = file.over(first, second);
        let failed = Failure::Malformed(content.link.cid());
        assert_all_rejected(cas, C4F2, content, &failed);
        assert_eq!(failure(file::resolve(cas, profile, content.link)), failed);
    }
    // At level 1, under a root that is as it should be.
    let one = node(cas, &c[1..2]);
    for link in [
        // The chunk under a record link, and under a node of its own.
        c[1].1.with_codec(Codec::Drisl),
        one,
        sha(Codec::Raw, &data[16..32]),
        sha(Codec::Drisl, &data[16..32]),
    ] {
        let bad = node(cas, &[c[0], (16, link), c[2], c[3]]);
        let content = file.over(bad, file.second);
        assert_rejected(cas, C4F2, content, &Failure::Malformed(bad), 0..64, data);
        // Alone it would be the root of the first 64 bytes.
        let alone = file_of(bad, 64);
        assert_all_rejected(cas, C4F2, alone, &Failure::Malformed(bad));
        let got = file::resolve(cas, profile, alone.link);
        assert_eq!(failure(got), Failure::Malformed(bad));
    }
}

/// SPEC §4.3: a record that is not an index node, or has other fields, is
/// rejected: other or missing fields, children that are not `[length,
/// link]`, and lengths that are zero or negative.
#[test]
fn rejects_records_that_are_not_index_nodes() {
    let file = Eighty::new();
    let (cas, data, c) = (&file.cas, &file.data, &file.chunks);
    let profile = C4F2.profile();
    let (kind, four) = (Value::String(TYPE.into()), children_of(&c[..4]));
    let (int, link) = (Value::Integer, Value::Link);
    let list = |items: &[Value]| Value::List(items.to_vec());
    let item = |i: usize| list(&[int(16), link(c[i].1)]);
    // The first three children as they should be, then `last`.
    let with = |last: Value| list(&[item(0), item(1), item(2), last]);
    let children = |children: Value| record_of([("$type", kind.clone()), ("children", children)]);
    let records = [
        // Other fields, before and after the two.
        record_of([
            ("$type", kind.clone()),
            ("children", four.clone()),
            ("extra", Value::Null),
        ]),
        record_of([
            ("$type", kind.clone()),
            ("a", int(1)),
            ("children", four.clone()),
        ]),
        record_of([
            ("$type", kind.clone()),
            ("children", four.clone()),
            ("size", int(64)),
        ]),
        // No `children`, under that name.
        record_of([("$type", kind.clone())]),
        record_of([("$type", kind.clone()), ("entries", four.clone())]),
        record_of([("$type", kind.clone()), ("Children", four.clone())]),
        // No `$type`, or one that is not a string.
        record_of([("children", four.clone())]),
        record_of([("type", kind.clone()), ("children", four.clone())]),
        record_of([("$type", Value::Null), ("children", four.clone())]),
        record_of([("$type", int(1)), ("children", four.clone())]),
        record_of([
            ("$type", Value::Bytes(TYPE.into())),
            ("children", four.clone()),
        ]),
        record_of([]),
        // `children` that is not a list of pairs of a length and a link.
        children(Value::Null),
        children(int(4)),
        children(record_of([("0", item(0))])),
        children(Value::Bytes(Bytes::new())),
        children(with(int(16))),
        children(with(link(c[3].1))),
        children(with(Value::Null)),
        children(with(list(&[]))),
        children(with(list(&[int(16)]))),
        children(with(list(&[link(c[3].1), int(16)]))),
        children(with(list(&[int(16), link(c[3].1), int(0)]))),
        children(with(list(&[int(16), link(c[3].1), Value::Null]))),
        children(with(list(&[Value::String("16".into()), link(c[3].1)]))),
        children(with(list(&[Value::Bool(true), link(c[3].1)]))),
        children(with(list(&[int(16), Value::Null]))),
        children(with(list(&[int(16), Value::String(c[3].1.to_string())]))),
        children(with(list(&[
            int(16),
            Value::Bytes(c[3].1.to_bytes().into()),
        ]))),
        children(with(record_of([
            ("length", int(16)),
            ("link", link(c[3].1)),
        ]))),
        children(with(list(&[list(&[int(16), link(c[3].1)])]))),
        // Lengths that are zero or negative, with the total as it should be
        // or not.
        index_node(&[c[0], c[1], c[2], c[3], (0, raw(cas, b""))]),
        index_node(&[c[0], c[1], c[2], (0, raw(cas, b"")), c[3]]),
        index_node(&[c[0], c[1], c[2], (0, c[3].1)]),
        index_node(&[c[0], c[1], c[2], (-16, c[3].1)]),
        index_node(&[c[0], c[1], (48, c[2].1), (-16, c[3].1)]),
        index_node(&[c[0], c[1], c[2], (-1, c[3].1)]),
        index_node(&[c[0], c[1], c[2], (i64::MIN, c[3].1)]),
        index_node(&[(i64::MIN, c[0].1), c[1], c[2], c[3]]),
        // Other values than a record.
        four.clone(),
        Value::Null,
        int(64),
        Value::String(TYPE.into()),
        Value::Bytes(data[..64].to_vec().into()),
        link(file.first),
    ];
    for value in records {
        let bad = record(cas, &value);
        let failed = Failure::Malformed(bad);
        // Under the root, where the first 64 bytes should be.
        let content = file.over(bad, file.second);
        assert_rejected(cas, C4F2, content, &failed, 0..64, data);
        // As the root of a file of 64 bytes.
        let alone = file_of(bad, 64);
        assert_all_rejected(cas, C4F2, alone, &failed);
        assert_eq!(failure(file::resolve(cas, profile, alone.link)), failed);
    }
}

/// Check that the record `value`, found where an index node belongs, is
/// rejected with `failed`: under the root of the 80-byte file where the
/// node over its first 64 bytes should be, as the root of a file of 64
/// bytes, and attached by its link.
fn assert_record_rejected(file: &Eighty, value: &Value, failed: &dyn Fn(Cid<Bdasl>) -> Failure) {
    let (cas, bad) = (&file.cas, record(&file.cas, value));
    let failed = failed(bad);
    let content = file.over(bad, file.second);
    assert_rejected(cas, C4F2, content, &failed, 0..64, &file.data);
    let alone = file_of(bad, 64);
    assert_all_rejected(cas, C4F2, alone, &failed);
    let got = file::resolve(cas, C4F2.profile(), alone.link);
    assert_eq!(failure(got), failed);
}

/// SPEC §10: where an index node belongs, a record with a `$type` that this
/// format does not define is unsupported, which is not malformed: it may be
/// valid under another format. That holds whatever else the record has.
#[test]
fn reports_other_record_types_as_unsupported() {
    let file = Eighty::new();
    let four = children_of(&file.chunks[..4]);
    for kind in [
        // Other generations and near misses of the index node's type.
        "vc.cov.fs.x2.file",
        "vc.cov.fs.x1.files",
        "vc.cov.fs.x1.fil",
        "VC.COV.FS.X1.FILE",
        "vc.cov.fs.x1.file ",
        " vc.cov.fs.x1.file",
        "vc.cov.fs.x1.file\0",
        "file",
        "",
        // Near misses of the other types of this format.
        "vc.cov.prolly.leaf ",
        "vc.cov.prolly.leaves",
        "vc.cov.prolly.Branch",
        "vc.cov.prolly",
        "vc.cov.prolly.x1.leaf",
        "vc.cov.fs.x1.deltas",
        "vc.cov.fs.x2.delta",
        "vc.cov.fs.delta",
        // A profile ID is not a record type.
        "vc.cov.fs.x1.source.c4.f2",
    ] {
        let unsupported = |_| Failure::Unsupported(kind.into());
        let kind = Value::String(kind.into());
        // With the fields of an index node, with others, and with none.
        let node = record_of([("$type", kind.clone()), ("children", four.clone())]);
        assert_record_rejected(&file, &node, &unsupported);
        let other = record_of([("$type", kind.clone()), ("entries", four.clone())]);
        assert_record_rejected(&file, &other, &unsupported);
        assert_record_rejected(&file, &record_of([("$type", kind)]), &unsupported);
    }
}

/// SPEC §10: a record of this format of another kind, a map node or a
/// delta record, is malformed where an index node belongs: this format
/// defines it, and it is not an index node.
#[test]
fn reports_records_of_another_kind_as_malformed() {
    let file = Eighty::new();
    let c = &file.chunks;
    let four = children_of(&c[..4]);
    let text = |text: &str| Value::String(text.into());
    for kind in [
        "vc.cov.prolly.leaf",
        "vc.cov.prolly.branch",
        "vc.cov.fs.x1.delta",
    ] {
        // With the fields of an index node, and with none.
        let node = record_of([("$type", text(kind)), ("children", four.clone())]);
        assert_record_rejected(&file, &node, &Failure::Malformed);
        let bare = record_of([("$type", text(kind))]);
        assert_record_rejected(&file, &bare, &Failure::Malformed);
    }
    // Real records of those kinds (SPEC §5.2, §8.1): the empty map, a leaf
    // with an entry, a branch over it, and a delta record.
    let empty = record_of([
        ("$type", text("vc.cov.prolly.leaf")),
        ("entries", Value::List(Vec::new())),
    ]);
    let entry = Value::List(vec![
        Value::Integer(0),
        Value::Link(c[0].1),
        Value::Integer(16),
    ]);
    let name = || Value::Bytes(b"a".to_vec().into());
    let leaf = record_of([
        ("$type", text("vc.cov.prolly.leaf")),
        (
            "entries",
            Value::List(vec![Value::List(vec![name(), entry])]),
        ),
    ]);
    let root = record(&file.cas, &leaf);
    let child = Value::List(vec![name(), Value::Integer(1), Value::Link(root)]);
    let branch = record_of([
        ("$type", text("vc.cov.prolly.branch")),
        ("children", Value::List(vec![child])),
    ]);
    let delta = record_of([
        ("$type", text("vc.cov.fs.x1.delta")),
        ("changes", Value::Link(record(&file.cas, &empty))),
        ("profile", text("vc.cov.fs.x1.source.c4.f2")),
        ("basisTree", Value::Link(root)),
        ("resultTree", Value::Link(root)),
    ]);
    for value in [empty, leaf, branch, delta] {
        assert_record_rejected(&file, &value, &Failure::Malformed);
    }
}

/// SPEC §4.3: an index taller or shorter than the size implies is
/// rejected: a root with one child over the right index, a root over the
/// chunks where two levels are due, and a subtree one level short.
#[test]
fn rejects_indexes_of_another_height() {
    let file = Eighty::new();
    let (cas, data, c) = (&file.cas, &file.data, &file.chunks);
    let profile = C4F2.profile();
    let rejected = |link, size| {
        let failed = Failure::Malformed(link);
        assert_all_rejected(cas, C4F2, file_of(link, size), &failed);
        let got = file::resolve(cas, profile, link_of(link));
        assert_eq!(failure(got), failed);
    };
    // Taller by one and by two one-child roots, over 80, 64 and 32 bytes.
    let two = node(cas, &c[..2]);
    for (link, size) in [(file.root, 80), (file.first, 64), (two, 32)] {
        file::verify(cas, profile, file_of(link, size)).unwrap();
        let taller = node(cas, &[(size as i64, link)]);
        rejected(taller, size);
        rejected(node(cas, &[(size as i64, taller)]), size);
    }
    // Shorter: the five chunks under one node.
    rejected(node(cas, c), 80);
    // The last node of a level may have one child, but only where a level
    // is due. A file of 272 bytes has three levels: a full level-2 node,
    // and one more chunk under a node of each level.
    let data = [&data[..], &counter(272)[80..]].concat();
    let c = chunks(cas, &data, 16);
    let ones: Vec<_> = c.chunks(4).map(|group| node(cas, group)).collect();
    let full: Vec<_> = ones[..4].iter().map(|&link| (64, link)).collect();
    let twos = [node(cas, &full), node(cas, &[(16, ones[4])])];
    let root = node(cas, &[(256, twos[0]), (16, twos[1])]);
    let content = file_of(root, 272);
    assert_eq!(content, layout(C4F2, &data).content());
    file::verify(cas, profile, content).unwrap();
    // The last chunk one level short, and one level deep.
    let deep = node(cas, &[(16, twos[1])]);
    // Either way the block found where a node over chunks should be is one
    // that links to a node.
    for (last, bad) in [(ones[4], ones[4]), (deep, twos[1])] {
        let link = node(cas, &[(256, twos[0]), (16, last)]);
        let content = file_of(link, 272);
        let failed = Failure::Malformed(bad);
        assert_rejected(cas, C4F2, content, &failed, 256..272, &data);
        // The root itself is as a root should be.
        let resolved = file::resolve(cas, profile, content.link);
        assert_eq!(resolved.unwrap(), content);
    }
}

/// SPEC §1.2: bytes under a record link that are not the one DRISL encoding
/// of an index node are rejected: longer heads, indefinite lengths, keys
/// out of order or repeated, other tags, floats, trailing bytes, integers
/// of 2^63 and more, and links that are not `d8 2a 58 25 00` and a CID.
#[test]
fn rejects_bytes_that_are_not_drisl() {
    let (cas, profile, data) = (MemoryCas::default(), C4F2.profile(), counter(40));
    let c = chunks(&cas, &data, 16);
    let cid = |i: usize| c[i].1.to_bytes();
    let link = |i: usize| spec_link(&cid(i));
    let item = |length: &[u8], link: &[u8]| [&[0x82][..], length, link].concat();
    let items = [
        item(&[0x10], &link(0)),
        item(&[0x10], &link(1)),
        item(&[0x08], &link(2)),
    ];
    // A record with the two fields; `children` is a list of three items
    // unless `list` says otherwise.
    let record = |list: &[u8]| {
        let fields = [&text("$type")[..], &text(TYPE), &text("children")].concat();
        [&[0xa2][..], &fields, list].concat()
    };
    let node_of = |items: &[Vec<u8>]| record(&[&[0x83][..], &items.concat()].concat());
    // The last item, with its length or its link written another way.
    let with_length = |length: &[u8]| {
        let last = item(length, &link(2));
        node_of(&[items[0].clone(), items[1].clone(), last])
    };
    let with_link = |link: &[u8]| {
        let last = item(&[0x08], link);
        node_of(&[items[0].clone(), items[1].clone(), last])
    };
    let good = node_of(&items);
    assert_eq!(good, index_node(&c).encode().unwrap());
    let content = file_of(record_bytes(&cas, &good), 40);
    assert_eq!(content, layout(C4F2, &data).content());
    file::verify(&cas, profile, content).unwrap();

    let all = items.concat();
    let fields = [text("$type"), text(TYPE), text("children")];
    let list = [&[0x83][..], &all].concat();
    let blake3 = HashFn::Blake3.digest(&data[32..]);
    let other_cid = |header: &[u8]| [header, &blake3].concat();
    let bad: Vec<Vec<u8>> = vec![
        // Trailing bytes, and bytes that end early.
        [&good[..], &[0x00]].concat(),
        [&good[..], &[0xf6]].concat(),
        [&good[..], &good].concat(),
        good[..good.len() - 1].to_vec(),
        good[..1].to_vec(),
        Vec::new(),
        // Heads longer than they need be: of the length, of the list, of
        // the map and of a string.
        with_length(&[0x18, 0x08]),
        with_length(&[0x19, 0x00, 0x08]),
        with_length(&[0x1a, 0x00, 0x00, 0x00, 0x08]),
        with_length(&[0x1b, 0, 0, 0, 0, 0, 0, 0, 0x08]),
        record(&[&[0x98, 0x03][..], &all].concat()),
        [&[0xb8, 0x02][..], &fields.concat(), &list].concat(),
        [
            &[0xa2, 0x78, 0x05][..],
            b"$type",
            &fields[1],
            &fields[2],
            &list,
        ]
        .concat(),
        // Indefinite lengths: the list and the map.
        record(&[&[0x9f][..], &all, &[0xff]].concat()),
        [&[0xbf][..], &fields.concat(), &list, &[0xff]].concat(),
        // Keys out of order, and a key twice.
        [&[0xa2][..], &fields[2], &list, &fields[0], &fields[1]].concat(),
        [
            &[0xa3][..],
            &fields[0],
            &fields[1],
            &fields[0],
            &fields[1],
            &fields[2],
            &list,
        ]
        .concat(),
        // Floats for the length 8: half, single and double precision.
        with_length(&[0xf9, 0x48, 0x00]),
        with_length(&[0xfa, 0x41, 0x00, 0x00, 0x00]),
        with_length(&[0xfb, 0x40, 0x20, 0, 0, 0, 0, 0, 0]),
        // Other tags: on the length, and in place of tag 42.
        with_length(&[0xc2, 0x41, 0x08]),
        with_link(&[&[0xd8, 0x2b, 0x58, 0x25, 0x00][..], &cid(2)].concat()),
        with_link(&[&[0xc0, 0x58, 0x25, 0x00][..], &cid(2)].concat()),
        // Lengths of 2^63 and of 2^64 - 1, and a negative one.
        with_length(&[0x1b, 0x80, 0, 0, 0, 0, 0, 0, 0]),
        with_length(&[0x1b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
        with_length(&[0x27]),
        with_length(&[0x3b, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
        // Other values where the length should be.
        with_length(&[0xf6]),
        with_length(&[0xf5]),
        with_length(&[0xf7]),
        with_length(&[0x41, 0x08]),
        with_length(&[0x61, 0x38]),
        // Links that are not `d8 2a 58 25 00` and a 36-byte CID of this
        // format: no zero byte, another byte, a CID cut short or with a
        // byte more, a text string, and other codecs, hashes and versions.
        with_link(&[&[0xd8, 0x2a, 0x58, 0x24][..], &cid(2)].concat()),
        with_link(&[&[0xd8, 0x2a, 0x58, 0x25, 0x01][..], &cid(2)].concat()),
        with_link(&[&[0xd8, 0x2a, 0x58, 0x24, 0x00][..], &cid(2)[..35]].concat()),
        with_link(&[&[0xd8, 0x2a, 0x58, 0x26, 0x00][..], &cid(2), &[0x00]].concat()),
        with_link(&[&[0xd8, 0x2a, 0x78, 0x25, 0x00][..], &cid(2)].concat()),
        with_link(&spec_link(&other_cid(&[0x01, 0x70, 0x1e, 0x20]))),
        with_link(&spec_link(&other_cid(&[0x01, 0x55, 0x13, 0x20]))),
        with_link(&spec_link(&other_cid(&[0x00, 0x55, 0x1e, 0x20]))),
        with_link(&spec_link(&other_cid(&[0x02, 0x55, 0x1e, 0x20]))),
        with_link(&spec_link(&other_cid(&[0x01, 0x55, 0x1e, 0x1f]))),
        with_link(&spec_link(&[0xff; 36])),
        with_link(&[&[0xd8, 0x2a, 0x40][..]].concat()),
        with_link(&[0xd8, 0x2a, 0xf6]),
        // Lists and strings that claim more than there is.
        record(&[0x9b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
        record(&[0x9a, 0xff, 0xff, 0xff, 0xff]),
        record(&[0x5b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
        record(&[0x7b, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
        [0xbb, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff].to_vec(),
        // Lists nested past any limit, alone and as `children`.
        [vec![0x81; 100_000], vec![0x00]].concat(),
        record(&[vec![0x81; 100_000], vec![0x00]].concat()),
        // Keys that are not text strings.
        [&[0xa2, 0x01][..], &fields[1], &[0x02], &list].concat(),
        [&[0xa2, 0x45][..], b"$type", &fields[1], &fields[2], &list].concat(),
        // A text string that is not UTF-8.
        [
            &[0xa2][..],
            &fields[0],
            &[0x62, 0xff, 0xfe],
            &fields[2],
            &list,
        ]
        .concat(),
        // Reserved heads and a stray break.
        with_length(&[0x1c]),
        with_length(&[0x1f]),
        vec![0xff],
        // The right text, which is not DRISL.
        format!("{:?}", index_node(&c)).into_bytes(),
    ];
    for bytes in bad {
        let link = record_bytes(&cas, &bytes);
        let failed = Failure::Malformed(link);
        let content = file_of(link, 40);
        assert_all_rejected(&cas, C4F2, content, &failed);
        assert_eq!(failure(file::resolve(&cas, profile, content.link)), failed);
    }
}

/// SPEC §4.3: the root holds `S` bytes, where `S` is the size the entry
/// records. A size the root does not hold is rejected, whether it changes
/// the last length, the number of children, the height or the kind of
/// link.
#[test]
fn rejects_sizes_that_disagree_with_the_index() {
    let file = Eighty::new();
    let (cas, profile) = (&file.cas, C4F2.profile());
    // The root of the first 40 bytes: two chunks and half a chunk.
    let half = (8, raw(cas, &file.data[32..40]));
    let forty = node(cas, &[file.chunks[0], file.chunks[1], half]);
    let content = file_of(forty, 40);
    assert_eq!(content, layout(C4F2, &file.data[..40]).content());
    file::verify(cas, profile, content).unwrap();
    for (link, sizes) in [
        (
            forty,
            &[17, 24, 31, 32, 33, 39, 41, 47, 48, 49, 64, 65, 80, 1000][..],
        ),
        (
            file.root,
            &[17, 64, 65, 79, 81, 96, 128, 256, 257, 1024, 4096],
        ),
        (file.first, &[17, 48, 63, 65, 80, 256]),
    ] {
        for &size in sizes {
            let failed = Failure::Malformed(link);
            assert_all_rejected(cas, C4F2, file_of(link, size), &failed);
        }
        // A chunk or less under an index is the wrong kind of link.
        for size in [1, 15, 16] {
            assert_all_rejected(cas, C4F2, file_of(link, size), &Failure::Entry);
        }
        // Sizes too large to read whole: the first and the last byte.
        for size in [1 << 32, 1 << 40, (1 << 62) + 1, i64::MAX as u64] {
            let content = file_of(link, size);
            for offset in [0, 39, 40, size / 2, size - 1] {
                let got = file::read(cas, profile, content, offset, 1);
                assert_eq!(failure(got), Failure::Malformed(link), "{size} at {offset}");
            }
            let got = file::verify(cas, profile, content);
            assert_eq!(failure(got), Failure::Malformed(link));
        }
    }
    // The full node over the first 64 bytes is the file of those bytes.
    let content = file_of(file.first, 64);
    assert_eq!(content, layout(C4F2, &file.data[..64]).content());
    file::verify(cas, profile, content).unwrap();
}

/// SPEC §4.3: a full verification checks a node that occurs several times
/// once, but each block is still checked against what its parent records.
/// A chunk or node that is right in one place is rejected in another where
/// its parent records another length or links to it at another level.
#[test]
fn repeated_blocks_are_checked_in_each_place() {
    let (cas, profile, data) = (MemoryCas::default(), C4F2.profile(), counter(64));
    let c = chunks(&cas, &data, 16);
    let full = node(&cas, &c);
    // A chunk of 16 bytes twice, the second time recorded as 8.
    let content = file_of(node(&cas, &[c[0], (8, c[0].1)]), 24);
    let failed = Failure::Malformed(c[0].1);
    assert_rejected(&cas, C4F2, content, &failed, 16..24, &data);
    // A node over 64 bytes twice, the second time recorded as 48.
    let content = file_of(node(&cas, &[(64, full), (48, full)]), 112);
    let failed = Failure::Malformed(full);
    assert_rejected(&cas, C4F2, content, &failed, 64..112, &data);
    // The node at level 1 four times, then where a level-2 node is due.
    let two = node(&cas, &[(64, full); 4]);
    let last = node(&cas, &[(64, full)]);
    let good = file_of(node(&cas, &[(256, two), (64, last)]), 320);
    let bytes = data.repeat(5);
    assert_eq!(good, layout(C4F2, &bytes).content());
    file::verify(&cas, profile, good).unwrap();
    let content = file_of(node(&cas, &[(256, two), (64, full)]), 320);
    assert_rejected(&cas, C4F2, content, &failed, 256..320, &bytes);
    // A chunk twice in one node, then a third time as the last, short one.
    let content = file_of(node(&cas, &[c[0], c[0], (15, c[0].1)]), 47);
    let failed = Failure::Malformed(c[0].1);
    let bytes = data[..16].repeat(3);
    assert_rejected(&cas, C4F2, content, &failed, 32..47, &bytes);
}

/// SPEC §7: every block is checked against the link that named it, where
/// it is read. A block the store lacks is `Error::Missing` with exactly
/// its link, a block with other bytes is a hash mismatch from the store
/// (`Error::Cas`), and neither is a malformed block. Reads that do not
/// touch the block succeed.
#[test]
fn reports_missing_and_mismatched_blocks() {
    let file = Eighty::new();
    let recording = Recording::default();
    let whole = layout(C4F2, &file.data);
    whole.put(&recording.cas);
    let (cas, data) = (&recording, &file.data);
    let content = whole.content();
    assert_eq!(whole.blocks.len(), 5 + 2 + 1);
    for lost in &whole.blocks {
        let other = &whole.blocks[if lost.level == 0 { 7 } else { 0 }];
        let mut flipped = lost.bytes.clone();
        flipped[3] ^= 0x10;
        for (answer, failed) in [
            (Answer::Lost, Failure::Missing(lost.cid)),
            // Other bytes: one bit flipped, a byte less, a byte more, none,
            // and another block of the same file.
            (Answer::Bytes(flipped.into()), Failure::Mismatch),
            (
                Answer::Bytes(lost.bytes[1..].to_vec().into()),
                Failure::Mismatch,
            ),
            (
                Answer::Bytes([&lost.bytes[..], &[0]].concat().into()),
                Failure::Mismatch,
            ),
            (Answer::Bytes(Bytes::new()), Failure::Mismatch),
            (Answer::Bytes(other.bytes.clone().into()), Failure::Mismatch),
            (Answer::Down, Failure::Store),
        ] {
            cas.answer(lost.cid, answer);
            assert_rejected(cas, C4F2, content, &failed, lost.range(), data);
            cas.repair();
        }
    }
    file::verify(cas, C4F2.profile(), content).unwrap();
    // The same for files of one block.
    for size in [0, 1, 16] {
        let small = layout(C4F2, &data[..size]);
        small.put(&cas.cas);
        for (answer, failed) in [
            (Answer::Lost, Failure::Missing(small.link)),
            (
                Answer::Bytes(b"other bytes".to_vec().into()),
                Failure::Mismatch,
            ),
            (Answer::Down, Failure::Store),
        ] {
            cas.answer(small.link, answer);
            let got = file::verify(cas, C4F2.profile(), small.content());
            assert_eq!(failure(got), failed);
            if size > 0 {
                assert_all_rejected(cas, C4F2, small.content(), &failed);
            }
            cas.repair();
        }
    }
}

/// SPEC §2 and §4.3: a file is canonical under one profile. The blocks of
/// another profile are not a file of this one, unless the two profiles lay
/// the content out alike: as one chunk, or as the same chunks under one
/// index node (see `same_link`).
#[test]
fn rejects_files_of_another_profile() {
    let (cas, data) = (MemoryCas::default(), counter(80));
    for size in [0, 1, 4, 5, 16, 17, 32, 33, 40, 64, 65, 80] {
        for (writer, reader) in [
            (C2F1, C4F2),
            (C4F2, C2F1),
            (C0F1, C2F1),
            (C4F2, C20F10),
            // The same chunks, grouped under another fan-out.
            (C4F2, C4F1),
            (C4F1, C4F2),
            (C4F3, C4F2),
            (C4F1, C4F3),
        ] {
            let bytes = &data[..size];
            let content = file::store(&cas, writer.profile(), bytes).unwrap();
            let got = file::verify(&cas, reader.profile(), content);
            let size = size as u64;
            if same_link(writer, reader, size) {
                // One raw block under both profiles, or one index node
                // over the same chunks: it is the reader's file too.
                got.unwrap();
                assert_eq!(content, layout(reader, bytes).content());
                let read = file::read_all(&cas, reader.profile(), content);
                assert_eq!(read.unwrap(), bytes);
            } else if size <= writer.c().max(reader.c()) {
                // One block under one profile and an index under the other.
                assert_all_rejected(&cas, reader, content, &Failure::Entry);
            } else {
                // An index under both, over chunks of another size or
                // grouped another way: it is rejected at the first node
                // that is not the reader's.
                let blocks = layout(writer, bytes).blocks;
                let of_the_file = |failed: Failure| {
                    let mut blocks = blocks.iter();
                    blocks.any(|block| failed == Failure::Malformed(block.cid))
                };
                assert!(of_the_file(failure(got)));
                let whole = file::read_all(&cas, reader.profile(), content);
                assert!(of_the_file(failure(whole)));
                for offset in 0..size {
                    match file::read(&cas, reader.profile(), content, offset, 1) {
                        Ok(got) => assert_eq!(got, bytes[offset as usize..][..1]),
                        Err(error) => assert!(of_the_file(failure::<()>(Err(error)))),
                    }
                }
            }
        }
    }
}

/// SPEC §1.2 and §4: lengths are below 2^63, and so is a file. Lengths
/// whose sum overflows, or reaches 2^63, are rejected like any other wrong
/// length: no arithmetic on them wraps or panics.
#[test]
fn rejects_lengths_that_add_up_past_the_limit() {
    let (cas, data) = (MemoryCas::default(), counter(48));
    let c = chunks(&cas, &data, 16);
    let max = i64::MAX;
    for children in [
        &[(max, c[0].1), (max, c[1].1), (max, c[2].1)][..],
        &[(max, c[0].1), (1, c[1].1)],
        &[(max, c[0].1), (max, c[1].1), (2, c[2].1)],
        &[(1 << 62, c[0].1), (1 << 62, c[1].1)],
        &[(16, c[0].1), (16, c[1].1), (max - 31, c[2].1)],
        &[(max, c[0].1)],
        &[(16, c[0].1), (max, c[1].1)],
        &[(max - 15, c[0].1), (16, c[1].1)],
    ] {
        let link = node(&cas, children);
        let failed = Failure::Malformed(link);
        for p in [
            C4F2,
            C2F1,
            C0F1,
            C20F10,
            Params::new(30, 16),
            Params::new(0, 16),
        ] {
            let profile = p.profile();
            let got = file::resolve(&cas, profile, link_of(link));
            assert_eq!(failure(got), failed, "{p:?}");
            for size in [
                48,
                1 << 32,
                1 << 62,
                (1 << 62) + 16,
                max as u64 - 15,
                max as u64,
            ] {
                if size <= p.c() {
                    continue;
                }
                let content = file_of(link, size);
                for offset in [0, 16, 47, size / 2, size - 17, size - 1] {
                    let got = file::read(&cas, profile, content, offset, 1);
                    assert_eq!(failure(got), failed, "{p:?}, {size} at {offset}");
                    let got = file::overwrite(&cas, profile, content, offset, &[1]);
                    assert_eq!(failure(got), failed, "{p:?}, {size} at {offset}");
                }
                assert_eq!(failure(file::verify(&cas, profile, content)), failed);
            }
        }
    }
}

/// Verify `content` and return the links read, sorted. SPEC §4.3: a full
/// verification checks a block that occurs several times once, so it reads
/// no link twice, chunk or index node.
fn verified_blocks(cas: &Recording, profile: Profile, content: Content) -> Vec<Cid<Bdasl>> {
    cas.fetched();
    file::verify(cas, profile, content).unwrap();
    let fetched = cas.fetched();
    let distinct: BTreeSet<_> = fetched.iter().copied().collect();
    assert_eq!(fetched.len(), distinct.len(), "a block is checked once");
    sorted(fetched)
}

/// The blocks of files of zero bytes of profile `c0.f1`: with `C = 1` and
/// `F = 2`, `full[j]` is the node of level `j` over `2^j` bytes (the chunk
/// for `j = 0`) and `short[j]` the node of level `j` over one byte less.
struct Zeros {
    cas: Recording,
    full: Vec<Cid<Bdasl>>,
    short: Vec<Cid<Bdasl>>,
}

impl Zeros {
    fn new() -> Self {
        let cas = Recording::default();
        let mut full = vec![raw(&cas.cas, &[0])];
        for level in 1..=62 {
            let below = (1 << (level - 1), full[level - 1]);
            full.push(node(&cas.cas, &[below, below]));
        }
        // A node over one byte, then nodes over a full node and a short one.
        let mut short = vec![full[0], node(&cas.cas, &[(1, full[0])])];
        for level in 2..=63 {
            let half = 1 << (level - 1);
            let children = [(half, full[level - 1]), (half - 1, short[level - 1])];
            short.push(node(&cas.cas, &children));
        }
        // These are the files a writer makes, as far as one can write.
        for level in 2..=10 {
            let zeros = vec![0; 1 << level];
            assert_eq!(full[level], layout(C0F1, &zeros).link);
            assert_eq!(short[level], layout(C0F1, &zeros[1..]).link);
        }
        Zeros { cas, full, short }
    }
}

/// SPEC §4: a file has up to 2^63 - 1 bytes. Files of 2^62 and of 2^63 - 1
/// zero bytes are 63 and 126 blocks under 1-byte chunks and fan-out 2;
/// their index has 62 and 63 levels. Reads, `resolve` and `overwrite` work
/// at both ends and across the middle, and touch one block per level.
/// SPEC §4.3: a full verification checks a node that occurs several times
/// once, so it reads each of these files in as many steps as it has blocks.
#[test]
fn reads_the_largest_files() {
    let zeros = Zeros::new();
    let (cas, profile) = (&zeros.cas, C0F1.profile());
    for (link, size, height) in [
        (zeros.full[62], 1 << 62, 62),
        (zeros.short[63], i64::MAX as u64, 63),
    ] {
        let content = file_of(link, size);
        assert_eq!(C0F1.height(size), height);
        assert_eq!(file::resolve(cas, profile, content.link).unwrap(), content);
        assert!(Entry::file(content).check(profile).is_ok());
        cas.fetched();
        for (offset, len, bytes, blocks) in [
            (0, 1, 1, height + 1),
            (0, 2, 2, height + 2),
            (1, 2, 2, height + 1 + 2),
            // The bytes on either side of 2^61 meet at the node of level 62.
            ((1 << 61) - 1, 2, 2, height - 61 + 2 * 61 + 2),
            ((1 << 62) - 1, 1, 1, height + 1),
            (size - 1, 1, 1, height + 1),
            (size - 1, u64::MAX, 1, height + 1),
            (
                size - 2,
                9,
                2,
                height + 1 + if height == 62 { 1 } else { 2 },
            ),
            (size, 1, 0, 0),
            (size, u64::MAX, 0, 0),
            (u64::MAX, u64::MAX, 0, 0),
            (size / 3, 0, 0, 0),
        ] {
            let got = file::read(cas, profile, content, offset, len).unwrap();
            assert_eq!(got, vec![0; bytes], "{len} bytes from {offset}");
            let fetched = cas.fetched().len();
            assert_eq!(fetched, blocks as usize, "{len} bytes from {offset}");
        }
        // All of it is checked by reading every block once: the chunk,
        // and the one or two index nodes of each level.
        let blocks = match height {
            62 => zeros.full.clone(),
            _ => [&zeros.full[..], &zeros.short[1..]].concat(),
        };
        assert_eq!(blocks.len(), if height == 62 { 63 } else { 126 });
        assert_eq!(verified_blocks(cas, profile, content), sorted(blocks));
        // Another last byte: a new chunk and a new node at each level.
        let last = size - 1;
        cas.stored();
        let edited = file::overwrite(cas, profile, content, last, &[7]).unwrap();
        assert_eq!(cas.stored().len(), height as usize + 1);
        assert_eq!(edited.size, size);
        let read = |content, offset| file::read(cas, profile, content, offset, 9).unwrap();
        assert_eq!(read(edited, last - 3), [0, 0, 0, 7][..]);
        assert_eq!(read(content, last - 3), [0, 0, 0, 0][..]);
        assert_eq!(read(edited, 0), [0; 9][..]);
        assert_eq!(file::resolve(cas, profile, edited.link).unwrap(), edited);
        // And bytes across the middle, back to zeros again.
        let middle = (1 << 61) - 1;
        let patched = file::overwrite(cas, profile, edited, middle, &[8, 9]).unwrap();
        assert_eq!(read(patched, middle - 1), [0, 8, 9, 0, 0, 0, 0, 0, 0][..]);
        verified_blocks(cas, profile, patched);
        let back = file::overwrite(cas, profile, patched, middle, &[0, 0]).unwrap();
        assert_eq!(back, edited);
        let back = file::overwrite(cas, profile, back, last, &[0]).unwrap();
        assert_eq!(back, content);
    }
    // The new root of the file of 2^62 bytes with another last byte is the
    // one the specification gives: a new right child at every level.
    let content = file_of(zeros.full[62], 1 << 62);
    let edited = file::overwrite(cas, profile, content, (1 << 62) - 1, &[7]).unwrap();
    let mut link = raw_cid(&[7]);
    for level in 1..=62 {
        let half = 1 << (level - 1);
        let children = [
            (half, zeros.full[level - 1].to_bytes()),
            (half, link.to_bytes()),
        ];
        link = record_cid(&spec_node(&children));
    }
    assert_eq!(edited.link.cid(), link);

    // 2^63 bytes are too many: the node over them is no root, and no entry
    // records the size.
    let over = node(
        &cas.cas,
        &[(1 << 62, zeros.full[62]), (1 << 62, zeros.full[62])],
    );
    let got = file::resolve(cas, profile, link_of(over));
    assert_eq!(failure(got), Failure::Malformed(over));
    for (link, size) in [
        (over, 1 << 63),
        (zeros.short[63], 1 << 63),
        (over, u64::MAX),
    ] {
        let content = file_of(link, size);
        assert_eq!(
            failure(file::read(cas, profile, content, 0, 1)),
            Failure::Entry
        );
        assert_eq!(failure(file::verify(cas, profile, content)), Failure::Entry);
        let got = file::overwrite(cas, profile, content, 0, &[1]);
        assert_eq!(failure(got), Failure::Entry);
    }
    // One byte less than a node holds is not what it holds.
    let content = file_of(zeros.short[63], i64::MAX as u64 - 1);
    let got = file::read(cas, profile, content, 0, 1);
    assert_eq!(failure(got), Failure::Malformed(zeros.short[63]));
}

/// SPEC §2 and §4.1: the largest profile has chunks of 2^30 bytes and a
/// fan-out of 2^16, so a file of 2^63 - 1 bytes has three levels. A read
/// of its last byte goes through the last child of each to the last
/// chunk, which is not stored here.
#[test]
fn the_largest_profile_reaches_its_last_byte() {
    let p = Params::new(Profile::MAX_CHUNK_BITS, Profile::MAX_FANOUT_BITS);
    assert_eq!((p.chunk_bits, p.fanout_bits), (30, 16));
    let (cas, profile) = (Recording::default(), p.profile());
    let size = i64::MAX as u64;
    assert_eq!(p.height(size), 3);
    let (chunk, last) = (raw_cid(b"a chunk"), raw_cid(b"the last chunk"));
    // A node of level `j` over `2^16` full children, or with a last child
    // one byte short.
    let wide = |span: i64, child, short: Option<Cid<Bdasl>>| {
        let mut children = vec![(span, child); 1 << 16];
        if let Some(link) = short {
            children[(1 << 16) - 1] = (span - 1, link);
        }
        node(&cas.cas, &children)
    };
    let one = wide(1 << 30, chunk, None);
    let one_short = wide(1 << 30, chunk, Some(last));
    let two = wide(1 << 46, one, None);
    let two_short = wide(1 << 46, one, Some(one_short));
    let root = node(&cas.cas, &[(1 << 62, two), ((1 << 62) - 1, two_short)]);
    let content = file_of(root, size);
    assert_eq!(file::resolve(&cas, profile, content.link).unwrap(), content);
    assert!(Entry::file(content).check(profile).is_ok());
    for (offset, len, lost, nodes) in [
        (size - 1, 1, last, vec![root, two_short, one_short]),
        (size - 1, u64::MAX, last, vec![root, two_short, one_short]),
        (0, 1, chunk, vec![root, two, one]),
        ((1 << 62) - 1, 2, chunk, vec![root, two, one]),
        (1 << 62, 1, chunk, vec![root, two_short, one]),
        (size - (1 << 30), 2, chunk, vec![root, two_short, one_short]),
    ] {
        cas.fetched();
        let got = file::read(&cas, profile, content, offset, len);
        assert_eq!(failure(got), Failure::Missing(lost), "{len} from {offset}");
        assert_eq!(cas.fetched(), [&nodes[..], &[lost]].concat());
    }
    assert_eq!(file::read(&cas, profile, content, size, 1).unwrap(), "");
    // SPEC §4.3: reading or checking all of it stops at a chunk the store
    // lacks, after a few blocks, with no room made for 2^63 bytes.
    cas.fetched();
    let lacks = |got: Result<(), Error>| {
        let failed = failure(got);
        assert!([chunk, last].map(Failure::Missing).contains(&failed));
        assert!(cas.fetched().len() <= 7);
    };
    lacks(file::read_all(&cas, profile, content).map(drop));
    lacks(file::read(&cas, profile, content, 1, u64::MAX).map(drop));
    lacks(file::verify(&cas, profile, content));
}

/// SPEC §4.3: a few blocks can stand for a very long file, and a size is
/// only what an entry claims until the index is checked. A read of a file
/// whose claimed size no memory could hold fails at the first block that
/// is missing or is not what the size requires; it does not first make
/// room for the size.
#[test]
fn huge_claimed_sizes_are_errors() {
    let (cas, profile, data) = (MemoryCas::default(), C4F2.profile(), counter(40));
    let root = node(&cas, &chunks(&cas, &data, 16));
    let lost = record_cid(b"not stored");
    for size in [1 << 36, 1 << 48, 1 << 62, i64::MAX as u64] {
        // Nothing is stored under the link, or the root of 40 bytes is.
        for (link, failed) in [
            (lost, Failure::Missing(lost)),
            (root, Failure::Malformed(root)),
        ] {
            let content = file_of(link, size);
            let read = |offset, len| failure(file::read(&cas, profile, content, offset, len));
            assert_eq!(failure(file::read_all(&cas, profile, content)), failed);
            assert_eq!(read(0, u64::MAX), failed);
            assert_eq!(read(0, size), failed);
            assert_eq!(read(1, size - 1), failed);
            assert_eq!(read(size / 2, size), failed);
            assert_eq!(failure(file::verify(&cas, profile, content)), failed);
        }
    }
}

/// `resolve` gives the content that `store` gave, from the one block the
/// link names.
#[test]
fn resolve_reads_one_block() {
    let cases = [
        (C4F2, 0),
        (C4F2, 1),
        (C4F2, 16),
        (C4F2, 17),
        (C4F2, 64),
        (C4F2, 65),
        (C4F2, 1025),
        (C2F1, 33),
        (C0F1, 9),
    ];
    for (p, size) in cases {
        let (cas, profile) = (Recording::default(), p.profile());
        let content = file::store(&cas, profile, &counter(size)).unwrap();
        cas.fetched();
        assert_eq!(file::resolve(&cas, profile, content.link).unwrap(), content);
        assert_eq!(cas.fetched(), [content.link.cid()]);
    }
}

/// `resolve` accepts only the root of a file of the profile: not a raw
/// block longer than a chunk, an index over a chunk or less, a node that
/// is not the root of a canonical index, a SHA-256 link, or a block the
/// store lacks.
#[test]
fn resolve_rejects_what_is_not_a_file() {
    let (cas, profile, bytes) = (Recording::default(), C4F2.profile(), tall());
    let whole = layout(C4F2, &bytes);
    let content = file::store(&cas, profile, &bytes).unwrap();
    let resolve = |link| file::resolve(&cas, profile, link_of(link));
    let malformed = |link| assert_eq!(failure(resolve(link)), Failure::Malformed(link));
    // Raw blocks of a chunk and of a byte more.
    let chunk = raw(&cas.cas, &bytes[..16]);
    let flat = FileLink::Flat(Blake3::of(&bytes[..16]));
    assert_eq!(
        resolve(chunk).unwrap(),
        Content {
            link: flat,
            size: 16
        }
    );
    malformed(raw(&cas.cas, &bytes[..17]));
    malformed(raw(&cas.cas, &bytes));
    // Index nodes over a chunk or less.
    let c = chunks(&cas.cas, &bytes[..64], 16);
    let halves = chunks(&cas.cas, &bytes[..16], 8);
    for children in [&c[..1], &halves[..], &halves[..1], &[]] {
        malformed(node(&cas.cas, children));
    }
    // The nodes of the file: each full node is the root of a file of its
    // own bytes, and the short last node of each level is the root of none.
    for block in &whole.blocks {
        let got = resolve(block.cid);
        let short = block.start == 1024 && (1..4).contains(&block.level);
        if short {
            assert_eq!(block.length, 1);
            assert_eq!(failure(got), Failure::Malformed(block.cid));
        } else {
            let content = file_of(block.cid, block.length);
            assert_eq!(got.unwrap(), content);
            file::verify(&cas, profile, content).unwrap();
        }
    }
    // A node with a short chunk first, and a node over nodes of one child.
    malformed(node(&cas.cas, &[halves[0], c[1], c[2]]));
    let ones: Vec<_> = c
        .iter()
        .map(|&chunk| (16, node(&cas.cas, &[chunk])))
        .collect();
    malformed(node(&cas.cas, &ones));
    // SHA-256 links to stored blocks name no file: they are not content
    // links, so there is nothing to resolve, and nothing is read.
    cas.fetched();
    for codec in [Codec::Raw, Codec::Drisl] {
        let link = Cid::<Bdasl>::of(codec, HashFn::Sha256, &bytes[..16]);
        assert_eq!(failure(FileLink::try_from(link)), Failure::Entry);
    }
    assert_eq!(cas.fetched(), []);
    // Blocks the store lacks, answers with other bytes, or fails to read.
    for link in [raw_cid(b"not stored"), record_cid(b"not stored")] {
        assert_eq!(failure(resolve(link)), Failure::Missing(link));
    }
    let root = content.link.cid();
    cas.answer(root, Answer::Bytes(whole.blocks[70].bytes.clone().into()));
    assert_eq!(failure(resolve(root)), Failure::Mismatch);
    cas.answer(root, Answer::Down);
    assert_eq!(failure(resolve(root)), Failure::Store);
    cas.repair();
    assert_eq!(resolve(root).unwrap(), content);
}

/// SPEC §4.4: a content link is one of two things, and each has its own
/// type. A raw BLAKE3 CID is a flat CID and a record BLAKE3 CID is a
/// manifest, whatever the digest; a CID under another hash function is
/// neither (§4.5). A link is written as its CID is.
#[test]
fn content_links_are_flat_cids_or_manifests() {
    let bytes = b"some bytes";
    let (raw_link, record_link) = (raw_cid(bytes), record_cid(bytes));
    // The flat CID is `01 55 1e 20 ‖ BLAKE3(content)`.
    let flat = Blake3::of(bytes);
    assert_eq!(flat.to_bytes(), spec_cid(0x55, bytes));
    assert_eq!(Cid::<Bdasl>::from(flat), raw_link);
    // A manifest is a record CID: `01 71 1e 20` and a digest.
    let manifest = ManifestCid::new(record_link).unwrap();
    assert_eq!(manifest.cid(), record_link);
    assert_eq!(manifest.cid().to_bytes(), spec_cid(0x71, bytes));
    assert_eq!(failure(ManifestCid::new(raw_link)), Failure::Entry);

    let (a, b) = (FileLink::Flat(flat), FileLink::Manifest(manifest));
    assert_eq!(FileLink::try_from(raw_link).unwrap(), a);
    assert_eq!(FileLink::try_from(record_link).unwrap(), b);
    assert_eq!((FileLink::from(flat), FileLink::from(manifest)), (a, b));
    assert_eq!((link_of(raw_link), link_of(record_link)), (a, b));
    assert_eq!((a.as_flat(), a.as_manifest()), (Some(flat), None));
    assert_eq!((b.as_flat(), b.as_manifest()), (None, Some(manifest)));
    assert_eq!((a.cid(), b.cid()), (raw_link, record_link));
    // SPEC §4.5: equal digests under the two codecs are the same bytes read
    // two ways. They are two links, and neither stands for the other.
    assert_eq!(a.cid().digest(), b.cid().digest());
    assert_ne!(a, b);
    let links: std::collections::HashSet<FileLink> = [a, b, a, b].into_iter().collect();
    assert_eq!(links.len(), 2);
    // The text of a link is the text of its CID.
    assert_eq!(a.to_string(), raw_link.to_string());
    assert_eq!(b.to_string(), record_link.to_string());
    assert_eq!(manifest.to_string(), record_link.to_string());
    assert!(a.to_string().starts_with("bafkr4i"), "{a}");
    assert!(b.to_string().starts_with("bafyr4i"), "{b}");
    // SPEC §4.5: no link under another hash function is admitted.
    for codec in [Codec::Raw, Codec::Drisl] {
        let sha256 = Cid::<Bdasl>::of(codec, HashFn::Sha256, bytes);
        assert_eq!(failure(FileLink::try_from(sha256)), Failure::Entry);
        assert_eq!(failure(ManifestCid::new(sha256)), Failure::Entry);
        assert!(Blake3::try_from(sha256).is_err());
    }
}

/// Check the two names of `bytes` under profile `p` (SPEC §4.4), and
/// return the reference layout:
///
/// - the content link is the flat CID of the bytes if they fit in one
///   chunk, and otherwise the manifest of the reference layout, which is
///   the CID of an index node and not of the bytes;
/// - `flat` finds the flat CID, which is `BLAKE3` of the bytes whatever the
///   profile, by reading each block of the file once where it occurs, and
///   stores nothing;
/// - `verify_flat` accepts that flat CID and no other;
/// - `import_flat` of the bytes, held as one raw block, gives the same
///   content and stores the file.
fn check_names(p: Params, bytes: &[u8]) -> Layout {
    let (cas, profile) = (Recording::default(), p.profile());
    let (expected, flat) = (layout(p, bytes), Blake3::of(bytes));
    let (size, what) = (
        bytes.len() as u64,
        format!("{} bytes of {p:?}", bytes.len()),
    );
    let positions: Vec<&Block> = expected.blocks.iter().collect();
    let content = file::store(&cas, profile, bytes).unwrap();
    assert_eq!(content, expected.content(), "{what}");
    match content.link {
        FileLink::Flat(link) => {
            assert!(size <= p.c(), "{what}");
            assert_eq!(link, flat, "{what}");
        }
        FileLink::Manifest(manifest) => {
            assert!(size > p.c(), "{what}");
            assert_eq!(manifest.cid(), expected.link, "{what}");
            assert_ne!(manifest.cid().digest(), flat.digest(), "{what}");
        }
    }
    cas.forget();
    assert_eq!(file::flat(&cas, profile, content).unwrap(), flat, "{what}");
    check_fetched(&cas.fetched(), &positions);
    file::verify_flat(&cas, profile, content, flat).unwrap();
    check_fetched(&cas.fetched(), &positions);
    // Another flat CID is refused, and the error carries both: that of
    // other bytes, and the digest of the content link read as a flat CID.
    let root = expected.link.with_codec(Codec::Raw);
    let others = [
        Blake3::of(&[bytes, &b"!"[..]].concat()),
        root.try_into().unwrap(),
    ];
    for other in others.into_iter().filter(|other| *other != flat) {
        let got = file::verify_flat(&cas, profile, content, other);
        let failed = Failure::FlatMismatch {
            expected: other,
            found: flat,
        };
        assert_eq!(failure(got), failed, "{what}");
    }
    assert_eq!(cas.stored(), [], "{what}");

    // The bytes as one raw block, on a store that holds nothing else.
    let cas = Recording::default();
    let blob = raw(&cas.cas, bytes);
    let imported = file::import_flat(&cas, profile, flat).unwrap();
    assert_eq!(imported, expected.content(), "{what}");
    assert_eq!(cas.fetched(), [blob], "{what}");
    let read = file::read_all(&cas, profile, imported).unwrap();
    assert_eq!(read, bytes, "{what}");
    file::verify(&cas, profile, imported).unwrap();
    assert_eq!(file::flat(&cas, profile, imported).unwrap(), flat, "{what}");
    expected
}

/// The digests of the blocks of `layouts`: what a store holds of them.
fn digests(layouts: &[&Layout]) -> BTreeSet<[u8; 32]> {
    let blocks = layouts.iter().flat_map(|layout| &layout.blocks);
    blocks.map(|block| *block.cid.digest()).collect()
}

/// Check that the blocks `stored`, which a store names by raw links, are
/// blocks of `layout`: each of them, no other, and none more often than it
/// occurs.
fn check_stored(stored: &[Cid<Bdasl>], layout: &Layout) {
    let raw = |block: &Block| block.cid.with_codec(Codec::Raw);
    let expected = tally(layout.blocks.iter().map(raw));
    let found = tally(stored.iter().copied());
    let links = |tally: &BTreeMap<_, _>| tally.keys().copied().collect::<Vec<Cid<Bdasl>>>();
    assert_eq!(links(&found), links(&expected));
    for (link, times) in found {
        assert!(times <= expected[&link], "{link} stored {times} times");
    }
}

/// Move `bytes` from profile `a` to profile `b` and back (SPEC §4.4), on a
/// store that holds only the file of `a`:
///
/// - `rechunk` gives the content that the reference layout of `b` gives
///   the bytes, which is what `store` gives them;
/// - it reads each block of the source once where it occurs, and stores
///   the blocks of the result and no other;
/// - the result is a whole file of `b` that reads back as the bytes;
/// - moving it back gives the first content again.
fn check_move(a: Params, b: Params, bytes: &[u8]) {
    let cas = Recording::default();
    let (from, to) = (layout(a, bytes), layout(b, bytes));
    let what = format!("{} bytes from {a:?} to {b:?}", bytes.len());
    let source = file::store(&cas, a.profile(), bytes).unwrap();
    assert_eq!(source, from.content(), "{what}");
    cas.forget();
    let moved = file::rechunk(&cas, a.profile(), source, b.profile()).unwrap();
    assert_eq!(moved, to.content(), "{what}");
    check_fetched(&cas.fetched(), &from.blocks.iter().collect::<Vec<_>>());
    check_stored(&cas.stored(), &to);
    assert_eq!(cas.cas.len(), digests(&[&from, &to]).len(), "{what}");
    let read = file::read_all(&cas, b.profile(), moved).unwrap();
    assert_eq!(read, bytes, "{what}");
    file::verify(&cas, b.profile(), moved).unwrap();
    cas.fetched();
    let back = file::rechunk(&cas, b.profile(), moved, a.profile()).unwrap();
    assert_eq!(back, source, "{what}");
    check_fetched(&cas.fetched(), &to.blocks.iter().collect::<Vec<_>>());
    check_stored(&cas.stored(), &from);
    assert_eq!(cas.cas.len(), digests(&[&from, &to]).len(), "{what}");
}

/// The most chunks of a file that is laid out under every pair of
/// profiles.
const MOST_MOVED: u64 = 1100;

/// Check the names of `bytes` under each of `profiles` that cuts them into
/// few enough chunks, that two profiles give them the same content link
/// exactly when `same_link` says so, and their moves between `base` and
/// each profile, both ways.
fn check_names_and_moves(base: Params, profiles: &[Params], bytes: &[u8]) {
    let size = bytes.len() as u64;
    let few = |p: &&Params| size.div_ceil(p.c()) <= MOST_MOVED;
    let profiles: Vec<Params> = profiles.iter().filter(few).copied().collect();
    assert!(profiles.contains(&base));
    let layouts: Vec<Layout> = profiles.iter().map(|&p| check_names(p, bytes)).collect();
    for (a, first) in profiles.iter().zip(&layouts) {
        for (b, second) in profiles.iter().zip(&layouts) {
            let same = same_link(*a, *b, size);
            let what = format!("{size} bytes of {a:?} and {b:?}");
            assert_eq!(first.link == second.link, same, "{what}");
            assert_eq!(first.content() == second.content(), same, "{what}");
            // The same link is the same blocks: one encoded layout.
            assert_eq!(first.unique() == second.unique(), same, "{what}");
        }
    }
    for &other in &profiles {
        check_move(base, other, bytes);
        if other != base {
            check_move(other, base, bytes);
        }
    }
}

/// SPEC §4.4, on both sides of every size cutoff of profile `base`: 0 and
/// 1 byte, and one byte below, at and above `C`, `C·F`, `C·F²` and `C·F³`.
/// The same bytes are stored under `base` and under profiles that share
/// `C` or `F` with it or neither, and moved between them:
///
/// - the flat CID is the same under every profile;
/// - the content link is that flat CID under every profile whose chunk
///   holds the bytes, and a manifest under the others;
/// - two profiles give the same manifest exactly when they cut the same
///   chunks and put them under one node (see `same_link`), and otherwise
///   different ones;
/// - `rechunk` from one profile to another gives what `store` gives under
///   the other, there and back, and the bytes read back from every result;
/// - `import_flat` of the bytes as one block gives the same again.
fn check_names_and_moves_at_cutoffs(base: Params) {
    let profiles = [C4F2, C2F1, C5F3, C4F1, C4F3, C2F2, C0F1, C20F10];
    let cutoffs = (0..=3).map(|k| base.c() * base.f().pow(k));
    let near = cutoffs.flat_map(|cutoff| [cutoff - 1, cutoff, cutoff + 1]);
    for size in [0, 1].into_iter().chain(near) {
        // Chunks that all differ, and chunks that repeat.
        check_names_and_moves(base, &profiles, &counter(size as usize));
        if size <= 4096 {
            let repeating = noise(size as usize, size, 2);
            check_names_and_moves(base, &profiles, &repeating);
        }
    }
}

/// The cutoffs of 16-byte chunks under fan-out 4: 16, 64, 256 and 1024
/// bytes.
#[test]
fn names_and_moves_at_every_cutoff_of_c4_f2() {
    check_names_and_moves_at_cutoffs(C4F2);
}

/// The cutoffs of 4-byte chunks under fan-out 2: 4, 8, 16 and 32 bytes.
#[test]
fn names_and_moves_at_every_cutoff_of_c2_f1() {
    check_names_and_moves_at_cutoffs(C2F1);
}

/// The cutoffs of 32-byte chunks under fan-out 8: 32, 256, 2048 and 16384
/// bytes.
#[test]
fn names_and_moves_at_every_cutoff_of_c5_f3() {
    check_names_and_moves_at_cutoffs(C5F3);
}

/// SPEC §2 and §4.4: the same at the cutoff of the candidate profile, one
/// byte below, at and above 1 MiB, against profiles with the same chunks
/// and another fan-out, with chunks of half and twice the size, and with
/// small chunks under indexes of three levels.
#[test]
fn names_and_moves_at_the_candidate_cutoff() {
    let profiles = [
        C20F10,
        Params::new(20, 1),
        Params::new(19, 10),
        Params::new(21, 10),
        Params::new(18, 1),
        Params::new(12, 4),
    ];
    let bytes = noise((1 << 20) + 1, 20, 256);
    for size in [(1 << 20) - 1, 1 << 20, (1 << 20) + 1] {
        check_names_and_moves(C20F10, &profiles, &bytes[..size]);
    }
    // At 1 MiB and a byte the candidate's file is two chunks under one
    // node: the manifest that fan-out 2 gives, and no other profile here.
    let manifest = |p: Params| layout(p, &bytes).link;
    assert_eq!(manifest(C20F10), manifest(Params::new(20, 1)));
    for p in &profiles[2..] {
        assert_ne!(manifest(C20F10), manifest(*p), "{p:?}");
    }
}

#[test]
#[ignore = "streams GiB-sized fixtures; run explicitly for the file format gate"]
fn rechunk_at_the_candidate_first_index_height_cutoff() {
    let candidate = Profile::CANDIDATE;
    let other = Profile::new(candidate.chunk_bits() - 1, candidate.fanout_bits()).unwrap();
    let cutoff = candidate.chunk_size() * candidate.fanout() as u64;
    let chunk = noise(candidate.chunk_size() as usize, 20, 256);
    for size in [cutoff - 1, cutoff, cutoff + 1] {
        let cas = MemoryCas::default();
        let mut candidate_writer = file::Writer::new(&cas, candidate);
        let mut other_writer = file::Writer::new(&cas, other);
        let mut hasher = blake3::Hasher::new();
        for offset in (0..size).step_by(chunk.len()) {
            let take = (size - offset).min(chunk.len() as u64) as usize;
            let bytes = &chunk[..take];
            hasher.update(bytes);
            candidate_writer.write(bytes).unwrap();
            other_writer.write(bytes).unwrap();
        }
        let flat = Blake3::new(
            covalence_lib_cid::Format::BLAKE3,
            hasher.finalize().as_bytes(),
        )
        .unwrap();
        let original = candidate_writer.finish().unwrap();
        let expected = other_writer.finish().unwrap();
        assert_ne!(original.link, expected.link);
        let root = original.link.cid();
        let root_bytes = block(&cas, root).unwrap();
        let (kind, edges) = closure::shape(candidate, root, &root_bytes).unwrap();
        let expected_edge = if size <= cutoff {
            closure::Kind::Raw
        } else {
            closure::Kind::Index
        };
        assert_eq!(kind, closure::Kind::Index);
        assert!(edges.iter().all(|edge| edge.kind == expected_edge));

        let moved = file::rechunk(&cas, candidate, original, other).unwrap();
        assert_eq!(moved, expected);
        file::verify_flat(&cas, other, moved, flat).unwrap();
        let restored = file::rechunk(&cas, other, moved, candidate).unwrap();
        assert_eq!(restored, original);
        file::verify_flat(&cas, candidate, restored, flat).unwrap();
    }
}

/// SPEC §4.4: `same_link` both ways, where it is least obvious. With the
/// same chunks, two fan-outs give one manifest up to `min(F)` chunks and
/// two from one chunk more; with the same fan-out, two chunk sizes never
/// give one manifest.
#[test]
fn profiles_share_a_manifest_only_under_one_node() {
    let cas = MemoryCas::default();
    let bytes = counter(200);
    let link =
        |p: Params, size: usize| file::store(&cas, p.profile(), &bytes[..size]).unwrap().link;
    // 16-byte chunks under fan-outs 2, 4 and 8.
    for (a, b, most) in [(C4F1, C4F2, 32), (C4F2, C4F3, 64), (C4F1, C4F3, 32)] {
        for size in 17..=most {
            let manifest = link(a, size);
            assert!(manifest.as_manifest().is_some());
            assert_eq!(manifest, link(b, size), "{size} bytes of {a:?} and {b:?}");
        }
        for size in most + 1..=200 {
            let (first, second) = (link(a, size), link(b, size));
            assert!(first.as_manifest().is_some() && second.as_manifest().is_some());
            assert_ne!(first, second, "{size} bytes of {a:?} and {b:?}");
        }
    }
    // Fan-out 4 over chunks of 4 and of 16 bytes; fan-out 2 over 1, 2, 4
    // and 16.
    let pairs = [
        (C2F2, C4F2),
        (C0F1, C1F1),
        (C1F1, C2F1),
        (C2F1, C4F1),
        (C0F1, C4F1),
    ];
    for (a, b) in pairs {
        for size in 0..=200 {
            let (first, second) = (link(a, size), link(b, size));
            let flat = FileLink::Flat(Blake3::of(&bytes[..size]));
            match size as u64 <= a.c() {
                // One chunk under both: the flat CID under both.
                true => assert_eq!((first, second), (flat, flat)),
                false => assert_ne!(first, second, "{size} bytes of {a:?} and {b:?}"),
            }
            // One chunk under the coarser profile only: its link is the
            // flat CID, and the finer profile's is a manifest.
            let coarse = size as u64 <= b.c();
            assert_eq!(second == flat, coarse);
            assert_eq!(first.as_manifest().is_some(), size as u64 > a.c());
        }
    }
}

/// SPEC §4.4: the flat CID is found by reading every byte under the
/// content link, and a move to another profile reads them too. Where all
/// blocks of a file differ, each is read once: 90 reads for the 90 blocks
/// of a file with four levels of index, the chunks in file order. `flat`
/// stores nothing, and `rechunk` stores each block of the result once.
#[test]
fn flat_and_rechunk_read_each_block_once() {
    let (cas, profile, bytes) = (Recording::default(), C4F2.profile(), tall());
    let whole = layout(C4F2, &bytes);
    let content = file::store(&cas, profile, &bytes).unwrap();
    let flat = Blake3::of(&bytes);
    let every = sorted(whole.blocks.iter().map(|block| block.cid).collect());
    assert_eq!(every.len(), 90);
    cas.forget();
    assert_eq!(file::flat(&cas, profile, content).unwrap(), flat);
    let fetched = cas.fetched();
    let leaves = |blocks: &[Block]| -> Vec<Cid<Bdasl>> {
        let chunks = blocks.iter().filter(|block| block.level == 0);
        chunks.map(|block| block.cid).collect()
    };
    let read: Vec<_> = fetched
        .iter()
        .copied()
        .filter(|link| is_raw(*link))
        .collect();
    assert_eq!(read, leaves(&whole.blocks));
    assert_eq!(fetched[0], content.link.cid());
    assert_eq!(sorted(fetched), every);
    // Checking a flat CID costs the same, whether it is the right one.
    file::verify_flat(&cas, profile, content, flat).unwrap();
    assert_eq!(sorted(cas.fetched()), every);
    let other = Blake3::of(&bytes[1..]);
    let got = file::verify_flat(&cas, profile, content, other);
    let failed = Failure::FlatMismatch {
        expected: other,
        found: flat,
    };
    assert_eq!(failure(got), failed);
    assert_eq!(sorted(cas.fetched()), every);
    assert_eq!(cas.stored(), []);
    for to in [C4F2, C2F1, C5F3, C20F10] {
        let target = layout(to, &bytes);
        let moved = file::rechunk(&cas, profile, content, to.profile()).unwrap();
        assert_eq!(moved, target.content(), "{to:?}");
        assert_eq!(sorted(cas.fetched()), every, "{to:?}");
        let raw = |block: &Block| block.cid.with_codec(Codec::Raw);
        let stored = sorted(target.blocks.iter().map(raw).collect());
        assert_eq!(sorted(cas.stored()), stored, "{to:?}");
    }
    // A file of one block is one read.
    let small = file::store(&cas, profile, &bytes[..16]).unwrap();
    cas.forget();
    let flat = Blake3::of(&bytes[..16]);
    assert_eq!(file::flat(&cas, profile, small).unwrap(), flat);
    assert_eq!(cas.fetched(), [small.link.cid()]);
    let moved = file::rechunk(&cas, profile, small, C2F1.profile()).unwrap();
    assert_eq!(moved, layout(C2F1, &bytes[..16]).content());
    assert_eq!(cas.fetched(), [small.link.cid()]);
}

/// SPEC §4.4: nothing in a manifest states the flat CID of its bytes. A
/// manifest over the same chunks in another order, or with one chunk in
/// place of another of its length, is a canonical file: every block hashes
/// to its link and is what its parent records. Only reading and hashing
/// the stream shows that it is not the file it might be taken for.
#[test]
fn manifests_over_other_chunks_have_other_flat_cids() {
    let (cas, profile, bytes) = (Recording::default(), C4F2.profile(), counter(88));
    let original = file::store(&cas, profile, &bytes).unwrap();
    let flat = Blake3::of(&bytes);
    // The six chunks of the file, the last of 8 bytes, and a chunk of
    // another file.
    let mut c = chunks(&cas.cas, &bytes, 16);
    c.push((16, raw(&cas.cas, &[0xa5; 16])));
    let mut pieces: Vec<&[u8]> = bytes.chunks(16).collect();
    pieces.push(&[0xa5; 16]);
    let known: BTreeSet<_> = c.iter().map(|chunk| chunk.1).collect();
    // The file of six of these chunks, four under one node and two under
    // the next, and its bytes.
    let build = |order: [usize; 6]| {
        let items = order.map(|i| c[i]);
        let first = node(&cas.cas, &items[..4]);
        let second = node(&cas.cas, &items[4..]);
        let root = node(&cas.cas, &[(64, first), (24, second)]);
        (file_of(root, 88), order.map(|i| pieces[i]).concat())
    };
    assert_eq!(build([0, 1, 2, 3, 4, 5]), (original, bytes.clone()));
    for order in [
        // Two chunks under one node change places, and two under two.
        [1, 0, 2, 3, 4, 5],
        [4, 1, 2, 3, 0, 5],
        // All the full chunks in reverse.
        [4, 3, 2, 1, 0, 5],
        // A chunk of the file in place of another.
        [0, 0, 2, 3, 4, 5],
        [0, 1, 2, 3, 3, 5],
        // A chunk of another file in place of one.
        [0, 1, 6, 3, 4, 5],
        [6, 1, 2, 3, 4, 5],
    ] {
        let (content, other) = build(order);
        let what = format!("chunks {order:?}");
        // It is a canonical file, the one of its own bytes, and every
        // block under it is stored and hashes to its link. No chunk was
        // stored for it.
        assert_ne!(content, original, "{what}");
        assert_eq!(content, layout(C4F2, &other).content(), "{what}");
        file::verify(&cas, profile, content).unwrap();
        let read = file::read_all(&cas, profile, content).unwrap();
        assert_eq!(read, other, "{what}");
        let mut found = Survey::default();
        assert_eq!(found.walk(&cas.cas, content.link.cid()), (2, 88));
        let mut leaves = found.blocks.keys().filter(|link| is_raw(**link));
        assert!(leaves.all(|link| known.contains(link)), "{what}");
        // Its bytes have another flat CID, as only reading them shows.
        let found = Blake3::of(&other);
        assert_ne!(found, flat, "{what}");
        assert_eq!(file::flat(&cas, profile, content).unwrap(), found);
        file::verify_flat(&cas, profile, content, found).unwrap();
        let got = file::verify_flat(&cas, profile, content, flat);
        let failed = Failure::FlatMismatch {
            expected: flat,
            found,
        };
        assert_eq!(failure(got), failed, "{what}");
        let got = file::verify_flat(&cas, profile, original, found);
        let failed = Failure::FlatMismatch {
            expected: found,
            found: flat,
        };
        assert_eq!(failure(got), failed, "{what}");
        // Moved to another profile it is the file of its own bytes there.
        for to in [C2F1, C5F3, C20F10] {
            let moved = file::rechunk(&cas, profile, content, to.profile()).unwrap();
            assert_eq!(moved, layout(to, &other).content(), "{what}");
            assert_ne!(moved, layout(to, &bytes).content(), "{what}");
            let named = file::flat(&cas, to.profile(), moved).unwrap();
            assert_eq!(named, found, "{what}");
        }
    }
    // The same a level up: the two halves of a file of two full nodes.
    let bytes = counter(128);
    let original = file::store(&cas, profile, &bytes).unwrap();
    let half = |range: Range<usize>| {
        let content = file::store(&cas, profile, &bytes[range]).unwrap();
        (64, content.link.cid())
    };
    let (first, second) = (half(0..64), half(64..128));
    assert_eq!(file_of(node(&cas.cas, &[first, second]), 128), original);
    let swapped = file_of(node(&cas.cas, &[second, first]), 128);
    let other = [&bytes[64..], &bytes[..64]].concat();
    file::verify(&cas, profile, swapped).unwrap();
    assert_eq!(swapped, layout(C4F2, &other).content());
    let (flat, found) = (Blake3::of(&bytes), Blake3::of(&other));
    assert_eq!(file::flat(&cas, profile, swapped).unwrap(), found);
    let got = file::verify_flat(&cas, profile, swapped, flat);
    let failed = Failure::FlatMismatch {
        expected: flat,
        found,
    };
    assert_eq!(failure(got), failed);
}

/// SPEC §4.4 and §7: a file whose bytes cannot all be read has no flat CID
/// and moves to no profile. With a block missing from the store, `flat`,
/// `verify_flat` and `rechunk` fail as `read_all` does, and say through
/// `missing_block` which block it is: a chunk, an index node or the root.
/// `import_flat` says the same of a flat block the store lacks.
#[test]
fn incomplete_files_report_the_missing_block() {
    let (cas, profile, bytes) = (Recording::default(), C4F2.profile(), counter(200));
    let whole = layout(C4F2, &bytes);
    let content = file::store(&cas, profile, &bytes).unwrap();
    let flat = Blake3::of(&bytes);
    assert_eq!((whole.height, whole.blocks.len()), (2, 13 + 4 + 1));
    let targets = [C4F2, C2F1, C5F3, C20F10];
    for lost in &whole.blocks {
        cas.answer(lost.cid, Answer::Lost);
        let missing = |error: Error| {
            let named = matches!(error, Error::Missing { cid } if cid == lost.cid);
            assert!(named, "{error:?}");
            assert_eq!(error.missing_block(), Some(lost.cid));
        };
        missing(file::read_all(&cas, profile, content).unwrap_err());
        missing(file::flat(&cas, profile, content).unwrap_err());
        // Not even the flat CID of the bytes is accepted while they are
        // not all there.
        missing(file::verify_flat(&cas, profile, content, flat).unwrap_err());
        for to in targets {
            missing(file::rechunk(&cas, profile, content, to.profile()).unwrap_err());
        }
        cas.repair();
    }
    assert_eq!(file::flat(&cas, profile, content).unwrap(), flat);
    // Files of one block, the empty one among them.
    for size in [0, 1, 16] {
        let small = file::store(&cas, profile, &bytes[..size]).unwrap();
        let (link, flat) = (small.link.cid(), Blake3::of(&bytes[..size]));
        cas.answer(link, Answer::Lost);
        let lost = Failure::Missing(link);
        assert_eq!(failure(file::verify(&cas, profile, small)), lost);
        assert_eq!(failure(file::flat(&cas, profile, small)), lost);
        let got = file::verify_flat(&cas, profile, small, flat);
        assert_eq!(failure(got), lost);
        for to in targets {
            let got = file::rechunk(&cas, profile, small, to.profile());
            assert_eq!(failure(got), lost, "{size} bytes to {to:?}");
        }
        assert_eq!(failure(file::import_flat(&cas, profile, flat)), lost);
        cas.repair();
        assert_eq!(file::import_flat(&cas, profile, flat).unwrap(), small);
    }
    // The store has the 200 bytes in chunks, and not as one block: their
    // flat CID names nothing there to import.
    let got = file::import_flat(&cas, profile, flat);
    assert_eq!(failure(got), Failure::Missing(raw_cid(&bytes)));
    // A block that does not hash to the flat CID is not imported either.
    let blob = raw(&cas.cas, &bytes);
    assert_eq!(file::import_flat(&cas, profile, flat).unwrap(), content);
    cas.answer(blob, Answer::Bytes(bytes[1..].to_vec().into()));
    let got = file::import_flat(&cas, profile, flat);
    assert_eq!(failure(got), Failure::Mismatch);
}

/// SPEC §4.3, first rule, and §4.4: the two kinds of link are not taken
/// for one another. A flat CID with a size above one chunk and a manifest
/// with a size of one chunk or less are rejected by everything that takes
/// a file, before a block is read, though the blocks they name are stored
/// and sound.
#[test]
fn links_of_the_wrong_kind_for_the_size_are_rejected_unread() {
    let (cas, profile, bytes) = (Recording::default(), C4F2.profile(), counter(40));
    let flat = Blake3::of(&bytes);
    let blob = raw(&cas.cas, &bytes);
    let large = file::store(&cas, profile, &bytes).unwrap();
    let small = file::store(&cas, profile, &bytes[..16]).unwrap();
    let one = node(&cas.cas, &[(16, small.link.cid())]);
    let whole = Content {
        link: FileLink::Flat(flat),
        size: 40,
    };
    let wrong = [
        // All 40 bytes under their flat CID, and one chunk taken for more.
        whole,
        Content { size: 17, ..small },
        Content {
            size: i64::MAX as u64,
            ..small
        },
        // The manifest of the 40 bytes taken for a chunk or less, and an
        // index node over one chunk.
        Content { size: 16, ..large },
        Content { size: 1, ..large },
        file_of(one, 16),
    ];
    cas.forget();
    for content in wrong {
        let what = format!("{content:?}");
        for entry in [Entry::file(content), Entry::executable(content)] {
            assert_eq!(failure(entry.check(profile)), Failure::Entry, "{what}");
            let decoded = Entry::from_value(profile, &entry.to_value());
            assert_eq!(failure(decoded), Failure::Entry, "{what}");
        }
        for (offset, len) in [(0, 0), (0, 1), (0, u64::MAX), (15, 2), (content.size, 1)] {
            let got = file::read(&cas, profile, content, offset, len);
            assert_eq!(failure(got), Failure::Entry, "{what}");
        }
        let got = file::read_all(&cas, profile, content);
        assert_eq!(failure(got), Failure::Entry, "{what}");
        let got = file::verify(&cas, profile, content);
        assert_eq!(failure(got), Failure::Entry, "{what}");
        let got = file::flat(&cas, profile, content);
        assert_eq!(failure(got), Failure::Entry, "{what}");
        let got = file::verify_flat(&cas, profile, content, flat);
        assert_eq!(failure(got), Failure::Entry, "{what}");
        // Not even into a profile whose chunk holds the bytes.
        for to in [C4F2, C2F1, C20F10] {
            let got = file::rechunk(&cas, profile, content, to.profile());
            assert_eq!(failure(got), Failure::Entry, "{what} to {to:?}");
        }
        let got = file::overwrite(&cas, profile, content, 0, &[1]);
        assert_eq!(failure(got), Failure::Entry, "{what}");
        let got = file::edit(&cas, profile, content, 8, &[]);
        assert_eq!(failure(got), Failure::Entry, "{what}");
        assert_eq!((cas.fetched(), cas.stored()), (vec![], vec![]), "{what}");
    }
    // Under a profile whose chunk holds the 40 bytes, their flat CID is
    // the file, and the manifest of another profile is none.
    let candidate = Profile::CANDIDATE;
    file::verify(&cas, candidate, whole).unwrap();
    assert_eq!(file::flat(&cas, candidate, whole).unwrap(), flat);
    assert_eq!(file::resolve(&cas, candidate, whole.link).unwrap(), whole);
    let got = file::resolve(&cas, candidate, large.link);
    assert_eq!(failure(got), Failure::Malformed(large.link.cid()));
    // SPEC §4.4: a flat block longer than one chunk is not a file of the
    // profile until it is cut the same way. Attached by its link alone it
    // is malformed; `import_flat` cuts it, and so does `rechunk` from a
    // profile that holds it whole.
    let got = file::resolve(&cas, profile, whole.link);
    assert_eq!(failure(got), Failure::Malformed(blob));
    assert_eq!(file::import_flat(&cas, profile, flat).unwrap(), large);
    let moved = file::rechunk(&cas, candidate, whole, profile).unwrap();
    assert_eq!(moved, large);
    assert_eq!(file::resolve(&cas, profile, large.link).unwrap(), large);
    assert_eq!(file::resolve(&cas, profile, small.link).unwrap(), small);
}

/// SPEC §4.1, §4.3 and §5.1: the empty file has exactly one link, the flat
/// CID of no bytes, under every profile. A size of 0 with any other link
/// is rejected by everything that takes a file and, since the one link is
/// known beforehand, without reading a block.
#[test]
fn the_empty_file_has_one_link() {
    let none = Blake3::of(b"");
    assert_eq!(none.to_bytes(), spec_cid(0x55, b""));
    let empty = Content {
        link: FileLink::Flat(none),
        size: 0,
    };
    for p in [C4F2, C2F1, C0F1, C20F10] {
        let (cas, profile) = (Recording::default(), p.profile());
        assert_eq!(file::store(&cas, profile, b"").unwrap(), empty);
        // Other links: to blocks that are stored and to blocks that are
        // not, flat CIDs and manifests, and the digest of no bytes under a
        // record link.
        let byte = raw(&cas.cas, &[0]);
        let others = [
            byte,
            raw(&cas.cas, &vec![0; p.c() as usize]),
            raw_cid(b"not stored"),
            node(&cas.cas, &[]),
            node(&cas.cas, &[(1, byte)]),
            record_cid(b"not stored"),
            record_cid(b""),
        ];
        cas.forget();
        for link in others {
            let content = file_of(link, 0);
            let what = format!("{link} of {p:?}");
            let rejected = |failed: Failure| assert_eq!(failed, Failure::Entry, "{what}");
            for entry in [Entry::file(content), Entry::executable(content)] {
                rejected(failure(entry.check(profile)));
                rejected(failure(Entry::from_value(profile, &entry.to_value())));
            }
            for (offset, len) in [(0, 0), (0, 1), (0, u64::MAX), (7, 7)] {
                rejected(failure(file::read(&cas, profile, content, offset, len)));
            }
            rejected(failure(file::read_all(&cas, profile, content)));
            rejected(failure(file::verify(&cas, profile, content)));
            rejected(failure(file::flat(&cas, profile, content)));
            rejected(failure(file::verify_flat(&cas, profile, content, none)));
            for to in [p, C20F10, C1F1] {
                rejected(failure(file::rechunk(&cas, profile, content, to.profile())));
            }
            rejected(failure(file::overwrite(&cas, profile, content, 0, &[])));
            rejected(failure(file::edit(&cas, profile, content, 0, &[])));
            rejected(failure(file::edit(&cas, profile, content, 1, &[(0, &[1])])));
            assert_eq!((cas.fetched(), cas.stored()), (vec![], vec![]), "{what}");
        }
        // The one link. A read of it reads no block; a verification, the
        // flat CID and a move read its one block.
        let entry = Entry::file(empty);
        entry.check(profile).unwrap();
        let decoded = Entry::from_value(profile, &entry.to_value());
        assert_eq!(decoded.unwrap(), entry);
        assert_eq!(file::read_all(&cas, profile, empty).unwrap(), "");
        assert_eq!(cas.fetched(), []);
        file::verify(&cas, profile, empty).unwrap();
        assert_eq!(cas.fetched(), [raw_cid(b"")]);
        assert_eq!(file::flat(&cas, profile, empty).unwrap(), none);
        assert_eq!(cas.fetched(), [raw_cid(b"")]);
        file::verify_flat(&cas, profile, empty, none).unwrap();
        let other = Blake3::of(&[0]);
        let got = file::verify_flat(&cas, profile, empty, other);
        let failed = Failure::FlatMismatch {
            expected: other,
            found: none,
        };
        assert_eq!(failure(got), failed);
        cas.forget();
        for to in [C4F2, C2F1, C0F1, C20F10] {
            let moved = file::rechunk(&cas, profile, empty, to.profile()).unwrap();
            assert_eq!(moved, empty, "{p:?} to {to:?}");
            assert_eq!(cas.fetched(), [raw_cid(b"")]);
            assert_eq!(cas.stored(), [raw_cid(b"")]);
        }
        assert_eq!(file::import_flat(&cas, profile, none).unwrap(), empty);
        assert_eq!(file::resolve(&cas, profile, empty.link).unwrap(), empty);
        // SPEC §4.1: the zero-length block is stored like any other. A
        // store without it lacks the file, though a read needs no block.
        cas.answer(raw_cid(b""), Answer::Lost);
        let lost = Failure::Missing(raw_cid(b""));
        assert_eq!(file::read_all(&cas, profile, empty).unwrap(), "");
        assert_eq!(failure(file::verify(&cas, profile, empty)), lost);
        assert_eq!(failure(file::flat(&cas, profile, empty)), lost);
        let got = file::verify_flat(&cas, profile, empty, none);
        assert_eq!(failure(got), lost);
        let got = file::rechunk(&cas, profile, empty, profile);
        assert_eq!(failure(got), lost);
        assert_eq!(failure(file::import_flat(&cas, profile, none)), lost);
        assert_eq!(failure(file::resolve(&cas, profile, empty.link)), lost);
    }
}

/// SPEC §4.3: equal runs of chunks share blocks, so a few blocks can stand
/// for a long file, and a full verification checks a block that occurs
/// several times once. It reads each link of the file once, however often
/// the link occurs, where a read of everything reads every occurrence.
#[test]
fn verify_reads_a_repeated_block_once() {
    // One chunk repeated: a block for the chunk and one for each level,
    // and with one chunk more, one more node at each level and a root.
    for (p, size, blocks) in [
        (C4F2, 256, 3),
        (C4F2, 1024, 4),
        (C4F2, 1040, 8),
        (C2F1, 4096, 11),
        (C0F1, 1 << 12, 13),
    ] {
        let (cas, profile) = (Recording::default(), p.profile());
        let zeros = vec![0; size];
        let content = file::store(&cas, profile, &zeros).unwrap();
        let whole = layout(p, &zeros);
        assert_eq!((cas.cas.len(), whole.unique().len()), (blocks, blocks));
        let verified = verified_blocks(&cas, profile, content);
        assert_eq!(verified.len(), blocks, "{size} bytes of {p:?}");
        file::read_all(&cas, profile, content).unwrap();
        let read = cas.fetched().len();
        assert_eq!(read, whole.blocks.len(), "{size} bytes of {p:?}");
        assert!(read > 5 * blocks, "{size} bytes of {p:?}");
    }
    // Two chunks that repeat with one another between them, under three
    // nodes: seven blocks at fourteen places.
    let (cas, profile) = (Recording::default(), C4F2.profile());
    let (a, b) = ([0xaa; 16], [0xbb; 16]);
    let bytes = [&a[..], &b, &a, &b, &b, &a, &a, &a, &b, &b[..9]].concat();
    let content = file::store(&cas, profile, &bytes).unwrap();
    let whole = layout(C4F2, &bytes);
    assert_eq!((cas.cas.len(), whole.blocks.len()), (7, 14));
    assert_eq!(verified_blocks(&cas, profile, content).len(), 7);

    // SPEC §4.5: the same bytes under a raw link and under a record link
    // are a chunk and an index node, the same bytes read two ways. Here the
    // third chunk of a file is the index node over its first two, so six
    // links name five stored blocks. Each link is checked once, as the
    // kind of block its place requires.
    let p = Params::new(7, 1);
    let head = counter(256);
    let halves = [raw_cid(&head[..128]), raw_cid(&head[128..])];
    let first = index_node(&halves.map(|link| (128, link)));
    let first = first.encode().unwrap();
    assert_eq!(first.len(), 123);
    let bytes = [&head[..], &first].concat();
    let (cas, profile) = (Recording::default(), p.profile());
    let content = file::store(&cas, profile, &bytes).unwrap();
    let whole = layout(p, &bytes);
    assert_eq!(content, whole.content());
    assert_eq!((cas.cas.len(), whole.unique().len()), (5, 6));
    let verified = verified_blocks(&cas, profile, content);
    assert!((5..=6).contains(&verified.len()), "{verified:?}");
    let links: Vec<_> = whole.unique().into_keys().collect();
    assert!(verified.iter().all(|link| links.contains(link)));
    assert_eq!(file::read_all(&cas, profile, content).unwrap(), bytes);
    assert_eq!(
        file::flat(&cas, profile, content).unwrap(),
        Blake3::of(&bytes)
    );
}

/// SPEC §5.1, the file rows: an entry is `[0, link, size]`, or `[1, link,
/// size]` if executable; the link is raw if `size <= C` and a record
/// otherwise, and for `size = 0` the raw CID of the empty byte string and
/// no other; sizes of 2^63 and more, and negative ones, are rejected.
#[test]
fn file_entries_link_by_size() {
    let empty = FileLink::Flat(Blake3::of(b""));
    let (raw_link, record_link) = (raw_cid(b"a block"), record_cid(b"a node"));
    let (flat, manifest) = (link_of(raw_link), link_of(record_link));
    // The digest of no bytes under a record link is not the flat CID of no
    // bytes.
    let hollow = link_of(record_cid(b""));
    let value = |kind, link, size| {
        Value::List(vec![
            Value::Integer(kind),
            Value::Link(link),
            Value::Integer(size),
        ])
    };
    for p in [C4F2, C2F1, C0F1, C20F10] {
        let (profile, c) = (p.profile(), p.c());
        for (link, size, fits) in [
            // The empty file has one link.
            (empty, 0, true),
            (flat, 0, false),
            (manifest, 0, false),
            (hollow, 0, false),
            // A file of one chunk has a flat CID: any, as far as an entry
            // shows, since what the link names is not read.
            (flat, 1, true),
            (empty, 1, true),
            (flat, c, true),
            (empty, c, true),
            (flat, c + 1, false),
            (empty, c + 1, false),
            (flat, 2 * c, false),
            (flat, i64::MAX as u64, false),
            // A larger file has a manifest.
            (manifest, 1, false),
            (hollow, 1, false),
            (manifest, c, false),
            (manifest, c + 1, true),
            (hollow, c + 1, true),
            (manifest, 1 << 40, true),
            (manifest, i64::MAX as u64, true),
            // One byte below the cutoff, which for `C = 1` is the empty
            // file again.
            (flat, c - 1, c > 1),
            (manifest, c - 1, false),
        ] {
            let content = Content { link, size };
            let entries = [(0, Entry::file(content)), (1, Entry::executable(content))];
            for (kind, entry) in entries {
                let encoded = value(kind, link.cid(), size as i64);
                assert_eq!(entry.to_value(), encoded);
                assert_eq!(entry.as_file(), Some(content));
                let (checked, decoded) =
                    (entry.check(profile), Entry::from_value(profile, &encoded));
                if fits {
                    checked.unwrap();
                    assert_eq!(decoded.unwrap(), entry);
                } else {
                    assert_eq!(failure(checked), Failure::Entry, "{content:?} of {p:?}");
                    assert_eq!(failure(decoded), Failure::Entry, "{content:?} of {p:?}");
                }
            }
        }
        // Sizes of 2^63 and more are no entry, with either kind of link.
        for link in [empty, flat, manifest] {
            for size in [1 << 63, (1 << 63) + 1, u64::MAX] {
                let entry = Entry::file(Content { link, size });
                assert_eq!(failure(entry.check(profile)), Failure::Entry);
                // What is written for it is not read back.
                let decoded = Entry::from_value(profile, &entry.to_value());
                assert_eq!(failure(decoded), Failure::Entry);
            }
            for size in [-1, -16, i64::MIN] {
                let decoded = Entry::from_value(profile, &value(0, link.cid(), size));
                assert_eq!(failure(decoded), Failure::Entry);
            }
        }
        // SPEC §1.2 and §4.5: a SHA-256 link is DRISL, and is no content
        // link. No `Content` holds one, and an entry with one does not
        // decode, whatever its size: not even that of the empty file with
        // the SHA-256 digest of no bytes.
        for codec in [Codec::Raw, Codec::Drisl] {
            for bytes in [&b"a block"[..], b""] {
                let link = Cid::<Bdasl>::of(codec, HashFn::Sha256, bytes);
                assert_eq!(failure(FileLink::try_from(link)), Failure::Entry);
                for (kind, size) in [(0, 0), (1, 0), (0, 1), (0, c), (1, c + 1), (0, 1 << 40)] {
                    let decoded = Entry::from_value(profile, &value(kind, link, size as i64));
                    assert_eq!(failure(decoded), Failure::Entry, "{link} of {size}");
                }
            }
        }
        // Missing, extra and other items.
        let (int, link) = (Value::Integer, Value::Link(raw_link));
        for items in [
            vec![int(0), link.clone()],
            vec![int(0), link.clone(), int(1), int(0)],
            vec![int(0), int(1), link.clone()],
            vec![link.clone(), int(0), int(1)],
            vec![int(4), link.clone(), int(1)],
            vec![int(-1), link.clone(), int(1)],
            vec![int(0), link.clone(), Value::Null],
            vec![int(0), link.clone(), Value::String("1".into())],
            vec![int(0), Value::Bytes(raw_link.to_bytes().into()), int(1)],
            vec![Value::Bool(false), link.clone(), int(1)],
        ] {
            let decoded = Entry::from_value(profile, &Value::List(items));
            assert_eq!(failure(decoded), Failure::Entry);
        }
    }
    // SPEC §1.2: as DRISL, a size of 2^63 is not an integer of the subset,
    // so the entry does not decode at all. One less does.
    let entry = |size: &[u8]| {
        let link = spec_link(&record_link.to_bytes());
        [&[0x83, 0x00][..], &link, size].concat()
    };
    let most = entry(&[0x1b, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
    let decoded = Entry::from_value(C4F2.profile(), &Value::decode(&most).unwrap());
    let content = Content {
        link: manifest,
        size: i64::MAX as u64,
    };
    assert_eq!(decoded.unwrap(), Entry::file(content));
    assert!(Value::decode(&entry(&[0x1b, 0x80, 0, 0, 0, 0, 0, 0, 0])).is_err());
    // SPEC §4.1 and §5.1: the entry of the empty file, byte by byte. It is
    // the same under every profile.
    let written = [&[0x83, 0x00][..], &spec_link(&spec_cid(0x55, b"")), &[0x00]].concat();
    for p in [C4F2, C2F1, C0F1, C20F10] {
        let content = file::store(&MemoryCas::default(), p.profile(), b"").unwrap();
        let entry = Entry::file(content);
        assert_eq!(entry.to_value().encode().unwrap(), written);
        let decoded = Entry::from_value(p.profile(), &Value::decode(&written).unwrap());
        assert_eq!(decoded.unwrap(), entry);
    }
}

/// SPEC §2: `0 <= chunkBits <= 30` and `1 <= fanoutBits <= 16`, with
/// `C = 2^chunkBits` and `F = 2^fanoutBits`. Anything else is no profile.
#[test]
fn profile_parameters_are_bounded() {
    assert_eq!(
        (Profile::MAX_CHUNK_BITS, Profile::MAX_FANOUT_BITS),
        (30, 16)
    );
    for chunk_bits in 0..=u8::MAX {
        for fanout_bits in 0..=u8::MAX {
            let got = Profile::new(chunk_bits, fanout_bits);
            if chunk_bits <= 30 && (1..=16).contains(&fanout_bits) {
                let profile = got.unwrap();
                assert_eq!(profile.chunk_bits(), chunk_bits);
                assert_eq!(profile.fanout_bits(), fanout_bits);
                assert_eq!(profile.chunk_size(), 2u64.pow(chunk_bits.into()));
                assert_eq!(profile.fanout(), 2usize.pow(fanout_bits.into()));
            } else {
                let (c, f) = (chunk_bits, fanout_bits);
                assert!(matches!(
                    got,
                    Err(Error::Parameters { chunk_bits, fanout_bits }) if (chunk_bits, fanout_bits) == (c, f)
                ));
            }
        }
    }
    let candidate = Profile::CANDIDATE;
    assert_eq!(candidate, Profile::new(20, 10).unwrap());
    assert_eq!(
        (candidate.chunk_size(), candidate.fanout()),
        (1 << 20, 1024)
    );
}

/// SPEC §2: the profile ID is `vc.cov.fs.x1.source.c<chunkBits>.f<fanoutBits>`
/// with decimal numbers without leading zeros, and it reads back as the
/// same profile.
#[test]
fn profile_ids_round_trip() {
    for chunk_bits in 0..=30 {
        for fanout_bits in 1..=16 {
            let profile = Profile::new(chunk_bits, fanout_bits).unwrap();
            let id = format!("vc.cov.fs.x1.source.c{chunk_bits}.f{fanout_bits}");
            assert_eq!(profile.to_string(), id);
            assert_eq!(id.parse::<Profile>().unwrap(), profile);
        }
    }
    assert_eq!(
        Profile::CANDIDATE.to_string(),
        "vc.cov.fs.x1.source.c20.f10"
    );
    assert_eq!(C4F2.profile().to_string(), "vc.cov.fs.x1.source.c4.f2");
    assert_eq!(C0F1.profile().to_string(), "vc.cov.fs.x1.source.c0.f1");
}

/// SPEC §2 and §10: any other text is not a profile ID of this family, and
/// is unsupported: leading zeros, signs, missing or extra parts, numbers
/// out of range, other families and generations.
#[test]
fn rejects_other_profile_ids() {
    for id in [
        // Leading zeros.
        "vc.cov.fs.x1.source.c04.f2",
        "vc.cov.fs.x1.source.c4.f02",
        "vc.cov.fs.x1.source.c00.f1",
        "vc.cov.fs.x1.source.c020.f10",
        "vc.cov.fs.x1.source.c20.f010",
        // Signs, spaces and other digits.
        "vc.cov.fs.x1.source.c+4.f2",
        "vc.cov.fs.x1.source.c4.f+2",
        "vc.cov.fs.x1.source.c-4.f2",
        "vc.cov.fs.x1.source.c-0.f2",
        "vc.cov.fs.x1.source.c 4.f2",
        "vc.cov.fs.x1.source.c4 .f2",
        "vc.cov.fs.x1.source.c4.f2 ",
        " vc.cov.fs.x1.source.c4.f2",
        "vc.cov.fs.x1.source.c4.f2\n",
        "vc.cov.fs.x1.source.c4.f2\0",
        "vc.cov.fs.x1.source.c0x4.f2",
        "vc.cov.fs.x1.source.c4.f2e0",
        "vc.cov.fs.x1.source.c\u{664}.f2",
        "vc.cov.fs.x1.source.c\u{ff14}.f2",
        "vc.cov.fs.x1.source.c4.0.f2",
        // Missing parts.
        "",
        "vc.cov.fs.x1.source",
        "vc.cov.fs.x1.source.",
        "vc.cov.fs.x1.source.c4",
        "vc.cov.fs.x1.source.c4.",
        "vc.cov.fs.x1.source.c4.f",
        "vc.cov.fs.x1.source.c.f2",
        "vc.cov.fs.x1.source.f2",
        "vc.cov.fs.x1.source.c.f",
        "vc.cov.fs.x1.source.4.2",
        "vc.cov.fs.x1.source.c4f2",
        "vc.cov.fs.x1.source.c4,f2",
        "vc.cov.fs.x1.sourcec4.f2",
        "c4.f2",
        // Extra parts, and parts in another order or case.
        "vc.cov.fs.x1.source.c4.f2.",
        "vc.cov.fs.x1.source.c4.f2.x",
        "vc.cov.fs.x1.source.c4.f2.f2",
        "vc.cov.fs.x1.source.c4.c4.f2",
        "vc.cov.fs.x1.source..c4.f2",
        "vc.cov.fs.x1.source.c4..f2",
        "vc.cov.fs.x1.source.f2.c4",
        "vc.cov.fs.x1.source.C4.F2",
        "VC.COV.FS.X1.SOURCE.C4.F2",
        "vc.cov.fs.x1.Source.c4.f2",
        // Numbers out of range.
        "vc.cov.fs.x1.source.c31.f2",
        "vc.cov.fs.x1.source.c4.f0",
        "vc.cov.fs.x1.source.c4.f17",
        "vc.cov.fs.x1.source.c255.f2",
        "vc.cov.fs.x1.source.c256.f2",
        "vc.cov.fs.x1.source.c4.f256",
        "vc.cov.fs.x1.source.c4.f258",
        "vc.cov.fs.x1.source.c260.f2",
        "vc.cov.fs.x1.source.c4294967300.f2",
        "vc.cov.fs.x1.source.c4.f18446744073709551618",
        // Other families and generations.
        "vc.cov.fs.x2.source.c4.f2",
        "vc.cov.fs.x1.posix.c4.f2",
        "vc.cov.fs.x1.c4.f2",
        "vc.cov.fs.source.c4.f2",
        "vc.cov.fs.source.v1",
        "vc.cov.fs.x1.file",
        "vc.cov.prolly.leaf",
        "xvc.cov.fs.x1.source.c4.f2",
    ] {
        let got = id.parse::<Profile>();
        assert!(
            matches!(&got, Err(Error::Unsupported { what: "profile", found }) if found == id),
            "{id:?}: {got:?}"
        );
    }
}

/// A store that does not keep blocks under their BLAKE3 links cannot hold
/// a file, and `store` says so with the first block it could not keep.
#[test]
fn stores_must_keep_blocks_by_link() {
    let (cas, bytes) = (Rekeying::default(), counter(40));
    for (size, first) in [(0, 0), (16, 16), (40, 16)] {
        let got = file::store(&cas, C4F2.profile(), &bytes[..size]);
        let first = raw_cid(&bytes[..first]);
        assert!(matches!(got, Err(Error::Rekeyed { cid }) if cid == first));
    }
}

/// Patches to write over a file: an offset and the bytes to put there.
type Patches = Vec<(u64, Vec<u8>)>;

/// A patch of `data` at `offset`.
fn at(offset: u64, data: &[u8]) -> (u64, Vec<u8>) {
    (offset, data.to_vec())
}

/// `file::edit` of a file of profile `p`.
fn edit(
    cas: &dyn Cas,
    p: Params,
    content: Content,
    size: u64,
    patches: &[(u64, Vec<u8>)],
) -> Result<Content, Error> {
    let patches: Vec<(u64, &[u8])> = patches
        .iter()
        .map(|(offset, data)| (*offset, &data[..]))
        .collect();
    file::edit(cas, p.profile(), content, size, &patches)
}

/// What `edit` makes of `bytes`, by its doc comment: the bytes resized to
/// `size`, cut short or extended with zero bytes, and then each patch
/// written over them in turn, so that a later patch wins.
fn edited(bytes: &[u8], size: usize, patches: &[(u64, Vec<u8>)]) -> Vec<u8> {
    let mut model = bytes.to_vec();
    model.resize(size, 0);
    for (offset, data) in patches {
        model[*offset as usize..][..data.len()].copy_from_slice(data);
    }
    model
}

/// The ranges that `patches` write, sorted, and merged where they overlap
/// or meet: what an edit changes besides the size.
fn merged(patches: &[(u64, Vec<u8>)]) -> Vec<Range<u64>> {
    let written = patches.iter().filter(|(_, data)| !data.is_empty());
    let mut ranges: Vec<Range<u64>> = written
        .map(|(offset, data)| *offset..offset.saturating_add(data.len() as u64))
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

/// Check what an edit read and stored against the doc comment of `edit`:
/// "only what changes is read and stored". `old` and `new` are the layouts
/// of the file before and after, `dirty` the merged ranges of the patches,
/// `fetched` the links read and `stored` the raw links of the blocks
/// stored.
///
/// - Read: only blocks of the old file that a patch touches, that the new
///   size cuts through, or that it extends, being short and at the old
///   end; and of those no chunk whose place in the new file the patches
///   cover whole. A block that is dropped whole, or kept whole and not
///   patched, is not read.
/// - Stored: only blocks of the new file that are not, untouched, a block
///   of the old file at the same place; and of the blocks of new zero
///   bytes that no patch touches, one for each level and length.
///
/// No block is read or stored more often than it occurs so.
///
/// A resize to no bytes is not checked for what it reads; see
/// `edit_to_no_bytes_reads_nothing`.
fn check_edit_cost(
    p: Params,
    old: &Layout,
    new: &Layout,
    dirty: &[Range<u64>],
    fetched: &[Cid<Bdasl>],
    stored: &[Cid<Bdasl>],
) {
    let (was, size) = (old.size, new.size);
    let what = format!("{was} bytes of {p:?} to {size} with {dirty:?}");
    let touched = |range: &Range<u64>| {
        let mut dirty = dirty.iter();
        dirty.any(|dirty| dirty.start < range.end && range.start < dirty.end)
    };
    let covered = |range: &Range<u64>| {
        let mut dirty = dirty.iter();
        dirty.any(|dirty| dirty.start <= range.start && range.end <= dirty.end)
    };
    let span = |level: u32| p.c() * p.f().pow(level);
    let may_read = |block: &&Block| {
        let range = block.range();
        let cut = size < was && range.start < size && size < range.end;
        let extended = size > was && range.end == was && block.length < span(block.level);
        let patched = range.start < size && touched(&(range.start..range.end.min(size)));
        // The chunk of the new file at this place.
        let chunk = range.start..(range.start + p.c()).min(size);
        (cut || extended || patched) && !(block.level == 0 && covered(&chunk))
    };
    let allowed = tally(old.blocks.iter().filter(may_read).map(|block| block.cid));
    for (link, times) in tally(fetched.iter().copied()) {
        let most = allowed.get(&link).copied().unwrap_or(0);
        assert!(
            times <= most || size == 0,
            "{what}: {link} read {times} times, not {most}"
        );
    }
    let place = |block: &Block| (block.level, block.start, block.length);
    let before: BTreeSet<_> = old.blocks.iter().map(place).collect();
    let changed = |block: &Block| !before.contains(&place(block)) || touched(&block.range());
    let zeros = |block: &Block| block.start >= was && !touched(&block.range());
    let raw = |block: &Block| block.cid.with_codec(Codec::Raw);
    let written = new.blocks.iter().filter(|block| changed(block));
    let (runs, others): (Vec<&Block>, Vec<&Block>) = written.partition(|block| zeros(block));
    let mut allowed = tally(others.into_iter().map(raw));
    let shapes: BTreeMap<(u32, u64), Cid<Bdasl>> = runs
        .into_iter()
        .map(|block| ((block.level, block.length), raw(block)))
        .collect();
    for link in shapes.into_values() {
        *allowed.entry(link).or_default() += 1;
    }
    for (link, times) in tally(stored.iter().copied()) {
        let most = allowed.get(&link).copied().unwrap_or(0);
        assert!(
            times <= most,
            "{what}: {link} stored {times} times, not {most}"
        );
    }
}

/// Edit the file of `bytes` on a store that holds it and nothing else, and
/// check the result against the doc comment of `edit`:
///
/// - it is the content that the reference layout gives the edited bytes,
///   which is what `store` gives them;
/// - all of it is stored: it verifies and reads back as the edited bytes;
/// - the old file is as it was;
/// - only what changes was read and stored (see `check_edit_cost`).
///
/// Returns the links read and the raw links of the blocks stored.
fn check_edit(
    p: Params,
    bytes: &[u8],
    size: usize,
    patches: &[(u64, Vec<u8>)],
) -> (Vec<Cid<Bdasl>>, Vec<Cid<Bdasl>>) {
    let (cas, profile) = (Recording::default(), p.profile());
    let (old, model) = (layout(p, bytes), edited(bytes, size, patches));
    let (new, dirty) = (layout(p, &model), merged(patches));
    let what = format!("{} bytes of {p:?} to {size} with {dirty:?}", bytes.len());
    let before = file::store(&cas, profile, bytes).unwrap();
    assert_eq!(before, old.content(), "{what}");
    cas.forget();
    let after = edit(&cas, p, before, size as u64, patches).unwrap();
    let (fetched, stored) = (cas.fetched(), cas.stored());
    assert_eq!(after, new.content(), "{what}");
    check_edit_cost(p, &old, &new, &dirty, &fetched, &stored);
    let read = file::read_all(&cas, profile, after).unwrap();
    assert_eq!(read, model, "{what}");
    file::verify(&cas, profile, after).unwrap();
    let read = file::read_all(&cas, profile, before).unwrap();
    assert_eq!(read, bytes, "{what}");
    (fetched, stored)
}

/// `edit` to every size from every size, with no patch: every way a file
/// of a few levels can be cut short or extended with zeros, across each
/// change of height in both directions, to and from the empty file, and to
/// and from sizes exactly at chunk and node boundaries.
#[test]
fn edit_resizes_between_all_small_sizes() {
    for (p, most) in [(C2F1, 37), (C0F1, 18), (C1F1, 18), (C2F2, 34)] {
        let bytes = noise(most, 3, 256);
        for old in 0..=most {
            for new in 0..=most {
                check_edit(p, &bytes[..old], new, &[]);
            }
        }
    }
    // Under 16-byte chunks and fan-out 4, around each boundary.
    let sizes = [
        0, 1, 15, 16, 17, 31, 32, 33, 63, 64, 65, 79, 80, 81, 255, 256, 257, 272, 273,
    ];
    let bytes = noise(273, 4, 256);
    for old in sizes {
        for new in sizes {
            check_edit(C4F2, &bytes[..old], new, &[]);
        }
    }
}

/// `edit` with one patch of every length up to a few chunks at every
/// offset, at the same size and with a resize that cuts or extends the
/// file around it.
#[test]
fn edit_patches_at_every_offset() {
    let bytes = noise(33, 5, 256);
    for p in [C2F1, C0F1] {
        for old in [0, 1, 4, 5, 9, 16, 17, 33] {
            for new in [1, 4, 5, 8, 9, 16, 17, 32, 33] {
                for offset in 0..=new {
                    for len in 0..=(new - offset).min(9) {
                        let patch = at(offset as u64, &noise(len, 6, 256));
                        check_edit(p, &bytes[..old], new, &[patch]);
                    }
                }
            }
        }
    }
}

/// The doc comment of `edit` on cost, in numbers, on a file of 1025 bytes
/// with four levels of index (65 chunks under 17, 5, 2 and 1 nodes):
///
/// - an append reads the last chunk and the four nodes above it, and
///   stores the new last chunk and four nodes;
/// - a cut reads the chunk it cuts through and the nodes above it, and
///   stores the shorter chunk and a node for each level that is left; at a
///   chunk boundary it reads no chunk, and at the boundary of the root's
///   first child it reads the root alone and stores nothing;
/// - a patch in the middle reads and stores one chunk and four nodes;
/// - a chunk that the patches cover whole is not read;
/// - an edit that changes nothing reads and stores nothing.
#[test]
fn edit_reads_and_stores_only_what_changes() {
    let bytes = tall();
    let old = layout(C4F2, &bytes);
    assert_eq!((old.height, old.blocks.len()), (4, 90));
    // Blocks by level and first byte. In the old file chunk `i` is at
    // `(0, 16·i)`, and the nodes are at `(1, 64·j)`, `(2, 256·k)`, `(3, 0)`
    // and `(3, 1024)`, under the root at `(4, 0)`.
    type Places = &'static [(u32, u64)];
    let edge: Places = &[(4, 0), (3, 1024), (2, 1024), (1, 1024), (0, 1024)];
    let middle: Places = &[(4, 0), (3, 0), (2, 256), (1, 448), (0, 496)];
    let ff = [0xff; 20];
    // The new size and the patches, the blocks of the old file that are
    // read, and the blocks of the new file that are stored.
    let cases: [(usize, Patches, Places, Places); 16] = [
        // Append three bytes with a patch, or as zeros: the right edge,
        // five blocks read and five stored.
        (1028, vec![at(1025, b"new")], edge, edge),
        (1028, vec![], edge, edge),
        // Append twenty: the last chunk is filled and another begun.
        (
            1045,
            vec![at(1025, &ff)],
            edge,
            &[
                (4, 0),
                (3, 1024),
                (2, 1024),
                (1, 1024),
                (0, 1024),
                (0, 1040),
            ],
        ),
        // Cut three bytes off, through the chunk before the last: it and
        // the four nodes above it are read. With the three nodes that are
        // left above it, it is the new right edge.
        (
            1022,
            vec![],
            &[(4, 0), (3, 0), (2, 768), (1, 960), (0, 1008)],
            &[(3, 0), (2, 768), (1, 960), (0, 1008)],
        ),
        // Cut the last chunk off: the root is read, and its first child is
        // the new root.
        (1024, vec![], &[(4, 0)], &[]),
        // Cut at a chunk boundary: four nodes are read, three are stored,
        // and no chunk is read.
        (
            1008,
            vec![],
            &[(4, 0), (3, 0), (2, 768), (1, 960)],
            &[(3, 0), (2, 768), (1, 960)],
        ),
        // Cut to one chunk, which is kept as it is, and to less.
        (16, vec![], &[(4, 0), (3, 0), (2, 0), (1, 0)], &[]),
        (
            10,
            vec![],
            &[(4, 0), (3, 0), (2, 0), (1, 0), (0, 0)],
            &[(0, 0)],
        ),
        // A patch in the middle: one chunk and its four ancestors.
        (1025, vec![at(500, b"xy")], middle, middle),
        // A patch over all of a chunk, and two that meet or overlap over
        // all of it: the chunk is stored and not read.
        (1025, vec![at(496, &ff[..16])], &middle[..4], middle),
        (
            1025,
            vec![at(496, &ff[..8]), at(504, &ff[..8])],
            &middle[..4],
            middle,
        ),
        (
            1025,
            vec![at(500, &ff[..12]), at(496, &ff[..9])],
            &middle[..4],
            middle,
        ),
        // Two chunks covered whole and a third in part, under two nodes of
        // each of two levels: six nodes and the third chunk are read, and
        // six nodes and three chunks stored.
        (
            1025,
            vec![at(480, &ff), at(495, &ff)],
            &[
                (4, 0),
                (3, 0),
                (2, 256),
                (2, 512),
                (1, 448),
                (1, 512),
                (0, 512),
            ],
            &[
                (4, 0),
                (3, 0),
                (2, 256),
                (2, 512),
                (1, 448),
                (1, 512),
                (0, 480),
                (0, 496),
                (0, 512),
            ],
        ),
        // The last byte, which is all of the last chunk.
        (1025, vec![at(1024, b"!")], &edge[..4], edge),
        // Nothing: no patch, or only empty ones.
        (1025, vec![], &[], &[]),
        (
            1025,
            vec![at(0, b""), at(500, b""), at(1025, b"")],
            &[],
            &[],
        ),
    ];
    let find = |layout: &Layout, places: Places| -> Vec<Cid<Bdasl>> {
        let block = |place: &(u32, u64)| {
            let mut blocks = layout.blocks.iter();
            blocks.find(|block| (block.level, block.start) == *place)
        };
        let links = places.iter().map(|place| block(place).unwrap().cid);
        sorted(links.collect())
    };
    for (size, patches, read, written) in cases {
        let what = format!("to {size} with {:?}", merged(&patches));
        let (fetched, stored) = check_edit(C4F2, &bytes, size, &patches);
        assert_eq!(sorted(fetched), find(&old, read), "{what}");
        let new = layout(C4F2, &edited(&bytes, size, &patches));
        let raw = |link: Cid<Bdasl>| link.with_codec(Codec::Raw);
        let written = find(&new, written).into_iter().map(raw);
        assert_eq!(sorted(stored), sorted(written.collect()), "{what}");
    }
    // The file that the last chunk is cut off is the root's first child,
    // and an edit that changes nothing gives the same content.
    let cas = MemoryCas::default();
    let content = file::store(&cas, C4F2.profile(), &bytes).unwrap();
    let first = old.blocks.iter().find(|block| block.level == 3).unwrap();
    assert_eq!(
        edit(&cas, C4F2, content, 1024, &[]).unwrap(),
        file_of(first.cid, 1024)
    );
    assert_eq!(edit(&cas, C4F2, content, 1025, &[]).unwrap(), content);
    // The example of the doc comment: 1000 bytes with three levels, and
    // three bytes appended. Four blocks are read and four stored.
    let log = [b'a'; 1000];
    let (fetched, stored) = check_edit(C4F2, &log, 1003, &[at(1000, b"new")]);
    assert_eq!((fetched.len(), stored.len()), (4, 4));
    // Appended to a file that ends at a chunk boundary, they are a chunk
    // of their own: no chunk is read.
    let (fetched, stored) = check_edit(C4F2, &bytes[..1008], 1011, &[at(1008, b"new")]);
    assert_eq!((fetched.len(), stored.len()), (3, 4));
    // Appended to a file whose index is full, they are under a new root
    // over the old one: nothing is read.
    let (fetched, stored) = check_edit(C4F2, &bytes[..1024], 1027, &[at(1024, b"new")]);
    assert_eq!((fetched.len(), stored.len()), (0, 5));
    let (fetched, stored) = check_edit(C4F2, &bytes[..1024], 1027, &[]);
    assert_eq!((fetched.len(), stored.len()), (0, 5));
}

/// `overwrite` is `edit` with one patch and the same size: the same
/// content, the same blocks read and the same blocks stored.
#[test]
fn overwrite_is_an_edit_of_one_patch() {
    let (cas, profile, bytes) = (Recording::default(), C4F2.profile(), tall());
    let content = file::store(&cas, profile, &bytes).unwrap();
    cas.forget();
    let cases = [
        (0, 1),
        (1000, 3),
        (15, 2),
        (63, 2),
        (255, 2),
        (1023, 2),
        (16, 16),
        (8, 32),
        (1024, 1),
        (500, 0),
        (1025, 0),
        (0, 1025),
    ];
    for (offset, len) in cases {
        let data = noise(len, 8, 256);
        let written = file::overwrite(&cas, profile, content, offset, &data).unwrap();
        let (fetched, stored) = (cas.fetched(), cas.stored());
        let edited = file::edit(&cas, profile, content, 1025, &[(offset, &data[..])]).unwrap();
        assert_eq!(written, edited, "{len} bytes at {offset}");
        assert_eq!(fetched, cas.fetched(), "{len} bytes at {offset}");
        assert_eq!(stored, cas.stored(), "{len} bytes at {offset}");
    }
}

/// The doc comment of `edit`: a run of new zero bytes costs one chunk and
/// one index node of each shape, however long. A file of 40 bytes extended
/// to 2^40 is stored in 37 new blocks, after reading two, and has the root
/// that SPEC §4.1 gives 2^40 bytes. Under other profiles and to other
/// sizes the blocks stored are at most three for each level: one that
/// holds the end of the old file, a full one of zeros, and one of zeros at
/// the end of the new file.
#[test]
fn edit_extends_with_one_block_of_each_shape() {
    let (cas, profile, bytes) = (Recording::default(), C4F2.profile(), counter(40));
    let content = file::store(&cas, profile, &bytes).unwrap();
    let size = 1 << 40;
    assert_eq!(C4F2.height(size), 18);
    cas.forget();
    let long = edit(&cas, C4F2, content, size, &[]).unwrap();
    // Read: the root and the last chunk, which had 8 bytes.
    let read = vec![content.link.cid(), raw_cid(&bytes[32..])];
    assert_eq!(sorted(cas.fetched()), sorted(read));
    // Stored: that chunk filled up with zeros, a chunk of zeros, the node
    // of each of the 18 levels that holds the old bytes, and a full node
    // of zeros of each of the 17 levels under the root.
    assert_eq!(cas.stored().len(), 1 + 1 + 18 + 17);
    assert_eq!(long.size, size);
    // The root, from SPEC §4.1: at each level the node over the first
    // bytes and three full nodes of zeros.
    let cid = |link: Cid<Bdasl>| link.to_bytes();
    let filled = [&bytes[32..], &[0; 8][..]].concat();
    let mut zeros = raw_cid(&[0; 16]);
    let chunks = [&bytes[..16], &bytes[16..32], &filled[..]].map(raw_cid);
    let mut children = chunks.map(|link| (16, cid(link))).to_vec();
    children.push((16, cid(zeros)));
    let mut first = record_cid(&spec_node(&children));
    for level in 1..18 {
        let span = 16 * 4u64.pow(level);
        zeros = record_cid(&spec_node(&vec![(span / 4, cid(zeros)); 4]));
        let mut children = vec![(span, cid(zeros)); 4];
        children[0] = (span, cid(first));
        first = record_cid(&spec_node(&children));
    }
    assert_eq!(long.link.cid(), first);
    assert_eq!(file::resolve(&cas, profile, long.link).unwrap(), long);
    // The bytes near the old end and at the far end.
    let read = |offset, len| file::read(&cas, profile, long, offset, len).unwrap();
    assert_eq!(read(30, 20), [&bytes[30..], &[0; 10][..]].concat());
    assert_eq!(read(0, 40), bytes);
    assert_eq!(read(size - 5, 10), [0; 5][..]);
    assert_eq!(read(size / 2 - 3, 6), [0; 6][..]);
    assert_eq!(read(size, 1), "");
    // All of it is checked in 39 reads: these blocks and the two chunks
    // that were kept.
    assert_eq!(verified_blocks(&cas, profile, long).len(), 37 + 2);
    // A patch at the far end reads and stores a chunk and 18 nodes.
    cas.forget();
    let ended = edit(&cas, C4F2, long, size, &[at(size - 3, b"end")]).unwrap();
    assert_eq!((cas.fetched().len(), cas.stored().len()), (19, 19));
    assert_eq!(
        file::read(&cas, profile, ended, size - 5, 9).unwrap(),
        b"\0\0end"[..]
    );
    file::verify(&cas, profile, ended).unwrap();
    // Cut back to 40 bytes it is the first file again: 18 nodes and the
    // chunk that is cut are read, and the chunk and a node stored.
    cas.forget();
    assert_eq!(edit(&cas, C4F2, long, 40, &[]).unwrap(), content);
    assert_eq!((cas.fetched().len(), cas.stored().len()), (19, 2));

    for (p, old, size) in [
        (C4F2, 40, (1 << 40) + 5),
        (C4F2, 0, 1 << 40),
        (C4F2, 1025, (1 << 40) + 17),
        (C0F1, 3, 1 << 40),
        (C2F1, 0, (1 << 40) - 1),
        (C5F3, 33, 1 << 40),
        (C20F10, 100, 1 << 40),
        (C20F10, (1 << 20) + 1, (1 << 40) + (1 << 20) + 1),
        (Params::new(0, 16), 2, 1 << 33),
        (C4F2, 17, i64::MAX as u64),
    ] {
        let (cas, profile) = (Recording::default(), p.profile());
        // Bytes that are not zero, so that zeros are told from them.
        let bytes: Vec<u8> = noise(old, 9, 255).iter().map(|byte| byte + 1).collect();
        let kept = layout(p, &bytes).unique().len();
        let content = file::store(&cas, profile, &bytes).unwrap();
        cas.forget();
        let long = edit(&cas, p, content, size, &[]).unwrap();
        let (fetched, stored) = (cas.fetched(), cas.stored());
        let what = format!("{old} bytes of {p:?} to {size}");
        assert_eq!(long.size, size, "{what}");
        let height = p.height(size) as usize;
        assert!(stored.len() <= 3 * (height + 1), "{what}: {}", stored.len());
        assert!(fetched.len() <= p.height(old as u64) as usize + 1, "{what}");
        assert_eq!(file::resolve(&cas, profile, long.link).unwrap(), long);
        let read = |offset, len| file::read(&cas, profile, long, offset, len).unwrap();
        let tail = &bytes[old.saturating_sub(3)..];
        let near = read((old - tail.len()) as u64, tail.len() as u64 + 2);
        assert_eq!(near, [tail, &[0; 2][..]].concat(), "{what}");
        assert_eq!(read(size - 3, 9), [0; 3][..], "{what}");
        // The whole file is checked by reading what was stored and what
        // was kept of the old file, each block once.
        let verified = verified_blocks(&cas, profile, long).len();
        assert!(verified <= stored.len() + kept, "{what}: {verified}");
        // And cut back, it is the old file.
        assert_eq!(edit(&cas, p, long, old as u64, &[]).unwrap(), content);
    }
}

/// SPEC §4: a file has up to 2^63 - 1 bytes. `edit` extends one zero byte,
/// and the empty file, to 2^62 and to 2^63 - 1 zero bytes under 1-byte
/// chunks and fan-out 2: the files of 62 and 63 levels that are built node
/// by node from SPEC §4.1 for `reads_the_largest_files`. A byte more is
/// too large.
#[test]
fn edit_reaches_the_largest_sizes() {
    let zeros = Zeros::new();
    let (cas, profile) = (&zeros.cas, C0F1.profile());
    let one = file_of(zeros.full[0], 1);
    let empty = file::store(cas, profile, b"").unwrap();
    for (size, link, height) in [
        (1 << 62, zeros.full[62], 62),
        (i64::MAX as u64, zeros.short[63], 63),
    ] {
        let long = file_of(link, size);
        for small in [one, empty] {
            cas.forget();
            assert_eq!(edit(cas, C0F1, small, size, &[]).unwrap(), long);
            // Nothing is read of a chunk that is full, or empty.
            assert_eq!(cas.fetched(), []);
            assert!(cas.stored().len() <= 3 * (height + 1));
            // Back again: one node of each level is read.
            assert_eq!(edit(cas, C0F1, long, small.size, &[]).unwrap(), small);
            assert!(cas.fetched().len() <= height + 1);
        }
        // The last byte, and bytes on both sides of the middle.
        let last = size - 1;
        let patched = edit(cas, C0F1, long, size, &[at(last, &[7])]).unwrap();
        let direct = file::overwrite(cas, profile, long, last, &[7]).unwrap();
        assert_eq!(patched, direct);
        let read = file::read(cas, profile, patched, last - 2, 9).unwrap();
        assert_eq!(read, [0, 0, 7][..]);
        let middle = (1 << 61) - 1;
        let both = edit(cas, C0F1, one, size, &[at(last, &[7]), at(middle, &[8, 9])]).unwrap();
        let read = file::read(cas, profile, both, middle - 1, 4).unwrap();
        assert_eq!(read, [0, 8, 9, 0][..]);
        assert_eq!(
            edit(cas, C0F1, both, size, &[at(middle, &[0, 0])]).unwrap(),
            patched
        );
        verified_blocks(cas, profile, both);
    }
    for size in [1 << 63, (1 << 63) + 1, u64::MAX] {
        for content in [one, empty, file_of(zeros.short[63], i64::MAX as u64)] {
            let got = edit(cas, C0F1, content, size, &[]);
            assert_eq!(failure(got), Failure::TooLarge, "{size}");
        }
    }
}

/// The doc comment of `edit`: every patch must lie within the new size, or
/// the edit fails with `Error::Entry`; and a size of 2^63 or more fails
/// with `Error::TooLarge`. Nothing is read or stored either way, and no
/// offset or length overflows.
#[test]
fn edit_refuses_patches_outside_the_file() {
    let (cas, bytes) = (Recording::default(), tall());
    let content = file::store(&cas, C4F2.profile(), &bytes).unwrap();
    let small = file::store(&cas, C4F2.profile(), &bytes[..16]).unwrap();
    let empty = file::store(&cas, C4F2.profile(), b"").unwrap();
    cas.forget();
    let (max, most) = (u64::MAX, i64::MAX as u64);
    let cases: Vec<(Content, u64, Patches)> = vec![
        // Past the end of a file that keeps its size, with or without
        // bytes, alone or beside a patch that fits.
        (content, 1025, vec![at(1025, b"x")]),
        (content, 1025, vec![at(1024, b"xy")]),
        (content, 1025, vec![at(1026, b"")]),
        (content, 1025, vec![at(1, &bytes)]),
        (content, 1025, vec![at(0, b"fits"), at(1025, b"x")]),
        (content, 1025, vec![at(1025, b"x"), at(0, b"fits")]),
        (content, 1025, vec![at(0, &bytes), at(2000, b"")]),
        // Within the old size and past the new one.
        (content, 10, vec![at(10, b"x")]),
        (content, 10, vec![at(500, b"x")]),
        (content, 10, vec![at(11, b"")]),
        (content, 10, vec![at(0, &bytes[..11])]),
        (content, 0, vec![at(0, b"x")]),
        (content, 0, vec![at(1, b"")]),
        // Past a new size that is larger than the old.
        (content, 2000, vec![at(2000, b"x")]),
        (content, 2000, vec![at(1999, b"xy")]),
        (content, 2000, vec![at(2001, b"")]),
        // Offsets and ends beyond any file, and beyond 64 bits.
        (content, 1025, vec![at(max, b"")]),
        (content, 1025, vec![at(max, b"x")]),
        (content, 1025, vec![at(max - 1, b"xyz")]),
        (content, 1025, vec![at(max - 1024, &bytes)]),
        (content, most, vec![at(max, b"x")]),
        (content, most, vec![at(most, b"x")]),
        (content, most, vec![at(most - 1, b"xy")]),
        (content, most, vec![at(1 << 63, b"")]),
        (small, 16, vec![at(16, b"x")]),
        (small, 16, vec![at(0, &bytes[..17])]),
        (small, 17, vec![at(17, b"x")]),
        (small, 8, vec![at(8, b"x")]),
        (empty, 0, vec![at(0, b"x")]),
        (empty, 0, vec![at(1, b"")]),
        (empty, 5, vec![at(5, b"x")]),
    ];
    for (content, size, patches) in cases {
        let got = edit(&cas, C4F2, content, size, &patches);
        let what = format!("{} to {size} with {:?}", content.size, merged(&patches));
        assert_eq!(failure(got), Failure::Entry, "{what}");
        assert_eq!((cas.fetched(), cas.stored()), (vec![], vec![]), "{what}");
    }
    // A patch may end at the very end, and an empty one may sit there.
    for (size, patches) in [
        (1025, vec![at(1024, b"x"), at(1025, b"")]),
        (10, vec![at(9, b"x"), at(10, b"")]),
        (2000, vec![at(1998, b"xy"), at(2000, b"")]),
    ] {
        check_edit(C4F2, &bytes, size, &patches);
    }
    for size in [1 << 63, (1 << 63) + 1, max] {
        for content in [content, small, empty] {
            for patches in [vec![], vec![at(0, b"x")], vec![at(size - 1, b"x")]] {
                let got = edit(&cas, C4F2, content, size, &patches);
                assert_eq!(failure(got), Failure::TooLarge, "{size}");
                assert_eq!((cas.fetched(), cas.stored()), (vec![], vec![]));
            }
        }
    }
}

/// The doc comment of `edit`: it fails as `read` does for what it reads of
/// the old file. With a block of the old file missing from the store, or
/// not what its parent records:
///
/// - an edit that reads the block fails with the error a read of the bytes
///   under it gives, which for a missing block names it;
/// - an edit that does not read it succeeds, and gives the content that
///   `store` would give the edited bytes. Where the result still holds the
///   block, a full verification of the result fails as before; where the
///   edit dropped or replaced it, the result is sound.
///
/// A patch over all of a chunk does not read the chunk, a cut at the end
/// of a block does not read the block, and growing a file does not read a
/// full root.
#[test]
fn edit_of_a_damaged_file() {
    let file = Eighty::new();
    let whole = layout(C4F2, &file.data);
    let (recording, data) = (Recording::default(), &file.data);
    whole.put(&recording.cas);
    let (cas, profile, content) = (&recording, C4F2.profile(), whole.content());
    // An edit that reads the bad block: it fails as a read does.
    let fails = |content: Content, size: u64, patches: Patches, failed: &Failure| {
        let got = edit(cas, C4F2, content, size, &patches);
        let what = format!("to {size} with {:?}", merged(&patches));
        assert_eq!(&failure(got), failed, "{what}");
    };
    // An edit that does not: it gives the content that `store` gives the
    // edited bytes. Returns it with those bytes.
    let passes = |content: Content, size: u64, patches: Patches| {
        let what = format!("to {size} with {:?}", merged(&patches));
        let after = edit(cas, C4F2, content, size, &patches).unwrap();
        let model = edited(&data[..content.size as usize], size as usize, &patches);
        assert_eq!(after, layout(C4F2, &model).content(), "{what}");
        (after, model)
    };
    // Its result: sound, or still without the block.
    let sound = |(after, model): (Content, Vec<u8>)| {
        file::verify(cas, profile, after).unwrap();
        assert_eq!(file::read_all(cas, profile, after).unwrap(), model);
    };
    let lacking = |(after, _): (Content, Vec<u8>), failed: &Failure| {
        let got = file::verify(cas, profile, after);
        assert_eq!(&failure(got), failed, "{after:?}");
    };
    let ones = [1; 80];

    // The second chunk, bytes 16 to 32, is missing.
    let chunk = file.chunks[1].1;
    let lost = Failure::Missing(chunk);
    cas.answer(chunk, Answer::Lost);
    assert_eq!(failure(file::read(cas, profile, content, 20, 1)), lost);
    // Read: by a patch in it, or over all but one byte of it, and by a cut
    // through it.
    for (size, patches) in [
        (80, vec![at(20, b"x")]),
        (80, vec![at(16, &ones[..15])]),
        (80, vec![at(17, &ones[..15])]),
        (80, vec![at(0, &ones[..17])]),
        (80, vec![at(31, &ones[..40])]),
        (80, vec![at(16, &ones[..8]), at(25, &ones[..7])]),
        (100, vec![at(16, b"x")]),
        (31, vec![]),
        (17, vec![]),
        (20, vec![at(0, &ones[..16])]),
    ] {
        fails(content, size, patches, &lost);
    }
    // Not read, and still under the result: by a patch elsewhere, by
    // patches over everything else, by growth, and by a cut after it.
    for (size, patches) in [
        (80, vec![at(40, b"x")]),
        (80, vec![at(0, &ones[..16]), at(32, &ones[..48])]),
        (100, vec![]),
        (1000, vec![at(999, b"x")]),
        (32, vec![]),
        (64, vec![]),
        (40, vec![at(0, b"x")]),
    ] {
        lacking(passes(content, size, patches), &lost);
    }
    // Not read, and gone from the result: by a patch over all of it, by
    // patches that cover it together, and by a cut before it.
    for (size, patches) in [
        (80, vec![at(16, &ones[..16])]),
        (80, vec![at(10, &ones[..30])]),
        (80, vec![at(24, &ones[..8]), at(16, &ones[..8])]),
        (80, vec![at(0, &ones)]),
        (28, vec![at(16, &ones[..12])]),
        (16, vec![]),
        (10, vec![]),
    ] {
        sound(passes(content, size, patches));
    }
    cas.repair();

    // The node over the first 64 bytes is missing.
    let lost = Failure::Missing(file.first);
    cas.answer(file.first, Answer::Lost);
    assert_eq!(failure(file::read(cas, profile, content, 20, 1)), lost);
    for (size, patches) in [
        (80, vec![at(0, b"x")]),
        (80, vec![at(63, b"xy")]),
        // A patch over all of its bytes still reads the node.
        (80, vec![at(0, &ones[..64])]),
        (80, vec![at(0, &ones)]),
        (63, vec![]),
        (16, vec![]),
        (1, vec![]),
    ] {
        fails(content, size, patches, &lost);
    }
    for (size, patches) in [
        (80, vec![at(64, b"x")]),
        (80, vec![at(64, &ones[..16])]),
        (72, vec![]),
        (200, vec![]),
        // Cut at its end, it is the root of the result.
        (64, vec![]),
    ] {
        lacking(passes(content, size, patches), &lost);
    }
    // As a file of its own it is full, so a file grown from it holds it
    // unread.
    let alone = file_of(file.first, 64);
    lacking(passes(alone, 80, vec![]), &lost);
    lacking(passes(alone, 80, vec![at(64, b"x")]), &lost);
    lacking(passes(alone, 1 << 20, vec![]), &lost);
    fails(alone, 80, vec![at(63, b"x")], &lost);
    fails(alone, 63, vec![], &lost);
    cas.repair();

    // The root is missing: every edit that changes the file reads it.
    let lost = Failure::Missing(file.root);
    cas.answer(file.root, Answer::Lost);
    for (size, patches) in [
        (80, vec![at(0, b"x")]),
        (80, vec![at(79, b"x")]),
        (80, vec![at(0, &ones)]),
        (81, vec![]),
        (1 << 30, vec![]),
        (79, vec![]),
        (64, vec![]),
        (1, vec![]),
    ] {
        fails(content, size, patches, &lost);
    }
    // An edit that changes nothing reads nothing.
    assert_eq!(passes(content, 80, vec![at(7, b"")]).0, content);
    cas.repair();
    sound(passes(content, 80, vec![]));

    // A block that is not what its parent records: in place of the node
    // over the first 64 bytes, a node over the first 48.
    let short = node(&recording.cas, &file.chunks[..3]);
    let root = node(&recording.cas, &[(64, short), (16, file.second)]);
    let (bad, malformed) = (file_of(root, 80), Failure::Malformed(short));
    assert_eq!(failure(file::read(cas, profile, bad, 0, 1)), malformed);
    for (size, patches) in [
        (80, vec![at(0, b"x")]),
        (80, vec![at(0, &ones[..64])]),
        (48, vec![]),
        (10, vec![]),
    ] {
        fails(bad, size, patches, &malformed);
    }
    // An edit that does not read it keeps it: the result is as wrong.
    for (size, patches) in [(80, vec![at(70, b"x")]), (300, vec![]), (64, vec![])] {
        let after = edit(cas, C4F2, bad, size, &patches).unwrap();
        let got = file::verify(cas, profile, after);
        assert_eq!(failure(got), malformed, "to {size}");
    }
    // A size that the root does not hold: 48 bytes taken for 64, which a
    // full node would hold, are held unread by a file grown from them.
    let lying = file_of(short, 64);
    assert_eq!(failure(file::verify(cas, profile, lying)), malformed);
    let grown = edit(cas, C4F2, lying, 100, &[]).unwrap();
    assert_eq!(failure(file::verify(cas, profile, grown)), malformed);
    let read = |offset, len| file::read(cas, profile, grown, offset, len);
    assert_eq!(read(64, 99).unwrap(), [0; 36][..]);
    assert_eq!(failure(read(63, 1)), malformed);
    fails(lying, 100, vec![at(0, b"x")], &malformed);
    fails(lying, 60, vec![], &malformed);
}

/// A resize to no bytes cuts through no chunk: every chunk is dropped
/// whole, and the result is the empty file, whatever the old bytes were. So
/// `edit` reads nothing of the old file, and needs none of it. It used to
/// read the first chunk and the index nodes above it.
#[test]
fn edit_to_no_bytes_reads_nothing() {
    let (cas, profile, bytes) = (Recording::default(), C4F2.profile(), tall());
    let content = file::store(&cas, profile, &bytes).unwrap();
    let empty = file::store(&cas, profile, b"").unwrap();
    cas.forget();
    assert_eq!(file::edit(&cas, profile, content, 0, &[]).unwrap(), empty);
    assert_eq!(cas.fetched(), [], "blocks read to cut a file to no bytes");
    // The edit needs none of the old file: not the root, say.
    cas.answer(content.link.cid(), Answer::Lost);
    assert_eq!(file::edit(&cas, profile, content, 0, &[]).unwrap(), empty);
}

/// The most chunks of a sampled file.
const MOST_CHUNKS: usize = 600;

/// A small profile: one of the three the tests name, or any with chunks of
/// up to 16 bytes and a fan-out of up to 8.
fn params() -> impl Strategy<Value = Params> {
    prop_oneof![
        3 => prop::sample::select(vec![C4F2, C2F1, C0F1]),
        1 => (0..=4u8, 1..=3u8).prop_map(|(chunk_bits, fanout_bits)| Params::new(chunk_bits, fanout_bits)),
    ]
}

/// A size for a file of profile `p`: any size up to a few levels of index,
/// often right at a cutoff.
fn size(p: Params) -> impl Strategy<Value = usize> {
    let (c, f) = (p.c() as usize, p.f() as usize);
    let most = (f.pow(3) + f + 2).clamp(70, MOST_CHUNKS) * c;
    let cutoffs = (0..=6)
        .map(|k| c * f.pow(k))
        .filter(|&cutoff| cutoff < most);
    let cutoffs: Vec<usize> = cutoffs
        .flat_map(|cutoff| [cutoff - 1, cutoff, cutoff + 1])
        .collect();
    prop_oneof![
        4 => 0..=most,
        2 => prop::sample::select(cutoffs),
        1 => 0..=2 * c + 1,
    ]
}

/// A file to store: its profile and its content.
#[derive(Clone, Debug)]
struct Sample {
    p: Params,
    bytes: Vec<u8>,
}

/// A file of a small profile, with content in which chunks repeat or not.
fn sample() -> impl Strategy<Value = Sample> {
    let alphabet = prop::sample::select(vec![1u16, 2, 256, 256]);
    let parts = params().prop_flat_map(move |p| (Just(p), size(p), any::<u64>(), alphabet.clone()));
    parts.prop_map(|(p, size, seed, alphabet)| Sample {
        p,
        bytes: noise(size, seed, alphabet),
    })
}

/// A range to read, placed in a file once its size is known.
#[derive(Clone, Copy, Debug)]
struct Pick {
    offset: Index,
    len: Index,
    kind: u8,
}

impl Pick {
    /// The offset and length to read from a file of `size` bytes: within
    /// the file, empty, to the end and beyond, or at and past the end.
    fn place(&self, size: u64) -> (u64, u64) {
        let within =
            |index: Index, most: u64| index.index((most as usize).saturating_add(1)) as u64;
        let offset = within(self.offset, size);
        let room = size - offset;
        match self.kind % 8 {
            0 => (offset, 0),
            1 => (offset, u64::MAX),
            2 => (offset, room.saturating_add(1 + within(self.len, 7))),
            3 => (size, 1 + within(self.len, 7)),
            4 => (size.saturating_add(1 + within(self.len, 999)), u64::MAX),
            _ => (offset, within(self.len, room)),
        }
    }
}

fn picks() -> impl Strategy<Value = Vec<Pick>> {
    let pick = (any::<Index>(), any::<Index>(), any::<u8>());
    let pick = pick.prop_map(|(offset, len, kind)| Pick { offset, len, kind });
    prop::collection::vec(pick, 1..6)
}

/// Data to overwrite a file with, placed once its size is known.
#[derive(Clone, Copy, Debug)]
struct Patch {
    offset: Index,
    len: Index,
    kind: u8,
    seed: u64,
}

impl Patch {
    /// The bytes to overwrite in a file of `size` bytes with chunks of `c`:
    /// none, all, whole chunks, from or up to a chunk boundary, the last
    /// chunk, or any range within the file.
    fn place(&self, size: u64, c: u64) -> Range<u64> {
        let offset = self.offset.index(size as usize + 1) as u64;
        let end = offset + self.len.index((size - offset) as usize + 1) as u64;
        let down = |at: u64| at / c * c;
        match self.kind % 10 {
            0 => offset..offset,
            1 => 0..size,
            2 => down(offset)..down(end),
            3 => down(offset)..end,
            4 => offset..down(end).max(offset),
            5 => down(size.saturating_sub(1))..size,
            _ => offset..end,
        }
    }
}

fn patch() -> impl Strategy<Value = Patch> {
    let parts = (any::<Index>(), any::<Index>(), any::<u8>(), any::<u64>());
    parts.prop_map(|(offset, len, kind, seed)| Patch {
        offset,
        len,
        kind,
        seed,
    })
}

/// A change to a shape that keeps it honest: every node still records the
/// true length of each child.
#[derive(Clone, Copy, Debug)]
enum Mutation {
    /// Cut a chunk, or the children of a node, in two.
    Split,
    /// Join a chunk or a node to the sibling after it.
    Join,
    /// Move the end of a chunk or node to the start of the sibling after.
    Shift,
    /// Put a child under a node of its own.
    Wrap,
    /// Put the children of a node in its place.
    Splice,
    /// Drop a child.
    Remove,
    /// Repeat a child.
    Repeat,
    /// Add a chunk after a child.
    Grow,
}

fn mutation() -> impl Strategy<Value = Mutation> {
    prop::sample::select(vec![
        Mutation::Split,
        Mutation::Join,
        Mutation::Shift,
        Mutation::Wrap,
        Mutation::Splice,
        Mutation::Remove,
        Mutation::Repeat,
        Mutation::Grow,
    ])
}

/// The children of the `index`-th node of `shape`, counting from 0 with a
/// node before the nodes under it.
fn nth_node<'a>(shape: &'a mut Shape, index: &mut usize) -> Option<&'a mut Vec<Shape>> {
    let Shape::Node(children) = shape else {
        return None;
    };
    if *index == 0 {
        return Some(children);
    }
    *index -= 1;
    children.iter_mut().find_map(|child| nth_node(child, index))
}

/// Change child `i` of a node with these `children`. `amount` says where
/// to cut and how much to move or add.
fn change(children: &mut Vec<Shape>, i: usize, mutation: Mutation, amount: Index) {
    let next = i + 1 < children.len();
    match mutation {
        Mutation::Split => {
            let second = match &mut children[i] {
                Shape::Chunk(bytes) if bytes.len() >= 2 => {
                    Shape::Chunk(bytes.split_off(1 + amount.index(bytes.len() - 1)))
                }
                Shape::Node(below) if below.len() >= 2 => {
                    Shape::Node(below.split_off(1 + amount.index(below.len() - 1)))
                }
                _ => return,
            };
            children.insert(i + 1, second);
        }
        Mutation::Join if next => match (children.remove(i + 1), &mut children[i]) {
            (Shape::Chunk(more), Shape::Chunk(bytes)) => bytes.extend(more),
            (Shape::Node(more), Shape::Node(below)) => below.extend(more),
            (other, _) => children.insert(i + 1, other),
        },
        Mutation::Shift if next => {
            let [first, second] = &mut children[i..i + 2] else {
                unreachable!("two children");
            };
            match (first, second) {
                (Shape::Chunk(bytes), Shape::Chunk(after)) if !bytes.is_empty() => {
                    let moved = bytes.split_off(amount.index(bytes.len()));
                    after.splice(0..0, moved);
                }
                (Shape::Node(below), Shape::Node(after)) if !below.is_empty() => {
                    let moved = below.split_off(amount.index(below.len()));
                    after.splice(0..0, moved);
                }
                _ => {}
            }
        }
        Mutation::Join | Mutation::Shift => {}
        Mutation::Wrap => {
            let child = std::mem::replace(&mut children[i], Shape::Node(Vec::new()));
            children[i] = Shape::Node(vec![child]);
        }
        Mutation::Splice => {
            if let Shape::Node(below) = &mut children[i] {
                let below = std::mem::take(below);
                children.splice(i..=i, below);
            }
        }
        Mutation::Remove => drop(children.remove(i)),
        Mutation::Repeat => children.insert(i, children[i].clone()),
        Mutation::Grow => children.insert(i + 1, Shape::Chunk(vec![0xa5; amount.index(40)])),
    }
}

/// Apply `mutation` to a child of a node of `shape`; the root counts as
/// the one child of a node above it.
fn mutate(shape: &mut Shape, mutation: Mutation, node: Index, child: Index, amount: Index) {
    let root = std::mem::replace(shape, Shape::Node(Vec::new()));
    let mut above = Shape::Node(vec![root]);
    let mut index = node.index(above.nodes());
    let children = nth_node(&mut above, &mut index).expect("a node of the shape");
    if !children.is_empty() {
        change(children, child.index(children.len()), mutation, amount);
    }
    let Shape::Node(mut top) = above else {
        unreachable!("a node");
    };
    *shape = match top.len() {
        1 => top.remove(0),
        _ => Shape::Node(top),
    };
}

/// Any shape of a few levels, with chunks and nodes about as large as
/// those of profile `p`.
fn any_shape(p: Params) -> impl Strategy<Value = Shape> {
    let (c, f) = (p.c() as usize, p.f() as usize);
    let size = prop_oneof![3 => Just(c), 2 => 0..=c + 1];
    let chunk = (size, any::<u64>()).prop_map(|(size, seed)| Shape::Chunk(noise(size, seed, 256)));
    chunk.prop_recursive(3, 48, f as u32 + 1, move |inner| {
        prop::collection::vec(inner, 0..=f + 1).prop_map(Shape::Node)
    })
}

/// A shape that is the layout of a file, close to one, or far from one.
fn shape() -> impl Strategy<Value = (Params, Shape)> {
    let change = (mutation(), any::<Index>(), any::<Index>(), any::<Index>());
    let changed = (sample(), prop::collection::vec(change, 0..=2)).prop_map(|(sample, changes)| {
        let mut shape = canonical(sample.p, &sample.bytes);
        for (mutation, node, child, amount) in changes {
            mutate(&mut shape, mutation, node, child, amount);
        }
        (sample.p, shape)
    });
    let any = params().prop_flat_map(|p| (Just(p), any_shape(p)));
    prop_oneof![3 => changed, 1 => any]
}

fn lie() -> impl Strategy<Value = Lie> {
    let limits = vec![
        0,
        1,
        -1,
        16,
        1 << 32,
        1 << 62,
        (1 << 62) + 1,
        i64::MAX - 1,
        i64::MAX,
        i64::MIN,
    ];
    prop_oneof![
        3 => (1..=17i64, any::<bool>()).prop_map(|(by, less)| Lie::By(if less { -by } else { by })),
        1 => prop::sample::select(limits).prop_map(Lie::To),
        1 => any::<i64>().prop_map(Lie::To),
    ]
}

/// How a block of a stored file is damaged.
#[derive(Clone, Copy, Debug)]
enum Damage {
    /// The store lacks it.
    Lost,
    /// The store answers with one bit flipped.
    Flipped,
    /// The store answers with a byte less.
    Cut,
    /// The store answers with another block of the file.
    Swapped,
    /// The store fails.
    Down,
}

fn damage() -> impl Strategy<Value = Damage> {
    prop::sample::select(vec![
        Damage::Lost,
        Damage::Flipped,
        Damage::Cut,
        Damage::Swapped,
        Damage::Down,
    ])
}

/// How often each link occurs in `links`.
fn tally(links: impl IntoIterator<Item = Cid<Bdasl>>) -> BTreeMap<Cid<Bdasl>, usize> {
    let mut tally = BTreeMap::new();
    for link in links {
        *tally.entry(link).or_default() += 1;
    }
    tally
}

/// Check that the blocks `fetched` are the blocks at the positions
/// `touched`: each of them, no other, and none more often than it occurs.
fn check_fetched(fetched: &[Cid<Bdasl>], touched: &[&Block]) {
    let expected = tally(touched.iter().map(|block| block.cid));
    let found = tally(fetched.iter().copied());
    let links = |tally: &BTreeMap<_, _>| tally.keys().copied().collect::<Vec<Cid<Bdasl>>>();
    assert_eq!(links(&found), links(&expected));
    for (link, times) in found {
        assert!(times <= expected[&link], "{link} read {times} times");
    }
}

/// The configuration of the properties: a fixed seed and no file of past
/// failures, so that every run tests the same cases and writes nothing. To
/// look further, set `PROPTEST_RNG_SEED` to another seed or
/// `PROPTEST_CASES` to a number of cases for each property.
fn config(cases: u32) -> ProptestConfig {
    let env = ProptestConfig::default();
    ProptestConfig {
        cases: match std::env::var_os("PROPTEST_CASES") {
            Some(_) => env.cases,
            None => cases,
        },
        rng_seed: match env.rng_seed {
            RngSeed::Random => RngSeed::Fixed(0x0f11_e5ee_d000_c0de),
            seed => seed,
        },
        failure_persistence: None,
        ..env
    }
}

proptest! {
    #![proptest_config(config(64))]

    /// SPEC §4.1, §4.2: for any content, `store` returns the content link
    /// of the reference layout, stores exactly its blocks, and builds the
    /// index the formulas give. SPEC §5.1: the content makes a file entry.
    #[test]
    fn store_writes_the_canonical_layout(sample in sample()) {
        let content = check_layout(sample.p, &sample.bytes);
        prop_assert!(Entry::file(content).check(sample.p.profile()).is_ok());
    }

    /// SPEC §7: what is stored reads back: all of it, and any range, also
    /// one that is empty, ends past the end or starts at or past it.
    #[test]
    fn reads_return_the_bytes_stored(sample in sample(), picks in picks()) {
        let (cas, profile) = (MemoryCas::default(), sample.p.profile());
        let content = file::store(&cas, profile, &sample.bytes).unwrap();
        prop_assert_eq!(content.size, sample.bytes.len() as u64);
        prop_assert_eq!(file::read_all(&cas, profile, content).unwrap(), &sample.bytes);
        file::verify(&cas, profile, content).unwrap();
        for pick in picks {
            let (offset, len) = pick.place(content.size);
            let got = file::read(&cas, profile, content, offset, len).unwrap();
            prop_assert_eq!(got, slice(&sample.bytes, offset, len), "{} from {}", len, offset);
        }
    }

    /// SPEC §4.1, §7: a read fetches the index nodes on the way to its
    /// range and the chunks the range overlaps, and nothing else; `verify`
    /// fetches every block.
    #[test]
    fn reads_fetch_only_what_they_cover(sample in sample(), picks in picks()) {
        let (cas, profile) = (Recording::default(), sample.p.profile());
        let expected = layout(sample.p, &sample.bytes);
        let content = file::store(&cas, profile, &sample.bytes).unwrap();
        for pick in picks {
            let (offset, len) = pick.place(content.size);
            cas.fetched();
            file::read(&cas, profile, content, offset, len).unwrap();
            check_fetched(&cas.fetched(), &expected.touching(&clip(content.size, offset, len)));
        }
        file::read_all(&cas, profile, content).unwrap();
        check_fetched(&cas.fetched(), &expected.touching(&(0..content.size)));
        // SPEC §4.3: and it checks a block that occurs several times
        // once, so it reads each link of the file exactly once.
        let links: Vec<_> = expected.unique().into_keys().collect();
        prop_assert_eq!(verified_blocks(&cas, profile, content), links);
    }

    /// SPEC §4.3: content has one link however it is written: pieces cut
    /// anywhere, empty ones among them, give the link of the whole, and
    /// only the blocks of the file are stored.
    #[test]
    fn writer_matches_store(
        sample in sample(),
        cuts in prop::collection::vec(any::<Index>(), 0..12),
        repeats in prop::collection::vec(any::<Index>(), 0..4),
    ) {
        let (cas, profile) = (MemoryCas::default(), sample.p.profile());
        let size = sample.bytes.len();
        let mut cuts: Vec<usize> = cuts.iter().map(|cut| cut.index(size + 1)).collect();
        cuts.extend([0, size]);
        // A cut made twice is an empty piece.
        let repeats: Vec<usize> = repeats.iter().map(|cut| cuts[cut.index(cuts.len())]).collect();
        cuts.extend(repeats);
        cuts.sort_unstable();
        let mut writer = file::Writer::new(&cas, profile);
        for piece in cuts.windows(2) {
            writer.write(&sample.bytes[piece[0]..piece[1]]).unwrap();
        }
        let content = writer.finish().unwrap();
        let expected = layout(sample.p, &sample.bytes);
        prop_assert_eq!(content, expected.content());
        prop_assert_eq!(cas.len(), expected.unique().len());
        prop_assert_eq!(file::store(&cas, profile, &sample.bytes).unwrap(), content);
        prop_assert_eq!(cas.len(), expected.unique().len());
    }

    /// SPEC §4.3: an overwritten file is the file of the new bytes, with
    /// the one link they have. `overwrite` reads only blocks of the old
    /// file over the range it writes, and stores only blocks of the new
    /// file over it. The old file stays as it was.
    #[test]
    fn overwrite_matches_store(sample in sample(), patch in patch()) {
        let (cas, p, profile) = (Recording::default(), sample.p, sample.p.profile());
        let old = layout(p, &sample.bytes);
        let content = file::store(&cas, profile, &sample.bytes).unwrap();
        let range = patch.place(content.size, p.c());
        let data = noise((range.end - range.start) as usize, patch.seed, 256);
        let mut edited = sample.bytes.clone();
        edited[range.start as usize..range.end as usize].copy_from_slice(&data);
        let new = layout(p, &edited);
        cas.fetched();
        cas.stored();
        let got = file::overwrite(&cas, profile, content, range.start, &data).unwrap();
        let (fetched, stored) = (cas.fetched(), cas.stored());
        prop_assert_eq!(got, new.content());

        // Read: every index node over the range and every chunk the data
        // covers in part; no block elsewhere.
        let touched = old.touching(&range);
        prop_assert!(fetched.len() <= touched.len());
        prop_assert!(fetched.iter().all(|link| touched.iter().any(|block| block.cid == *link)));
        for block in &touched {
            let covered = range.start <= block.start && block.range().end <= range.end;
            prop_assert!(block.level == 0 && covered || fetched.contains(&block.cid));
        }
        // Stored: blocks of the new file over the range.
        let written = new.touching(&range);
        let written: BTreeSet<_> = written.iter().map(|block| block.cid.with_codec(Codec::Raw)).collect();
        prop_assert!(stored.len() <= new.touching(&range).len());
        prop_assert!(stored.iter().all(|link| written.contains(link)));

        prop_assert_eq!(file::read_all(&cas, profile, got).unwrap(), edited);
        file::verify(&cas, profile, got).unwrap();
        prop_assert_eq!(file::read_all(&cas, profile, content).unwrap(), &sample.bytes);
    }

    /// `overwrite` never changes the length of a file: data that would end
    /// past the end is refused with `Error::Entry`, and nothing is stored.
    #[test]
    fn overwrite_never_extends(sample in sample(), offset in any::<Index>(), over in 1..40usize, far in any::<bool>()) {
        let (cas, profile) = (Recording::default(), sample.p.profile());
        let content = file::store(&cas, profile, &sample.bytes).unwrap();
        cas.stored();
        let size = sample.bytes.len();
        let offset = if far { size + 1 + offset.index(1000) } else { offset.index(size + 1) };
        let len = size.saturating_sub(offset) + if far { over - 1 } else { over };
        let got = file::overwrite(&cas, profile, content, offset as u64, &vec![0xee; len]);
        prop_assert_eq!(failure(got), Failure::Entry);
        prop_assert_eq!(cas.stored(), []);
    }

    /// SPEC §4.3: content has one content link per profile. Of all the
    /// trees of chunks and nodes with honest lengths over some bytes, a
    /// reader accepts exactly the layout of §4.1. It rejects every other
    /// one, and a read that it does serve returns the bytes at its range.
    #[test]
    fn only_the_canonical_layout_is_accepted((p, shape) in shape(), picks in picks()) {
        let (cas, profile) = (MemoryCas::default(), p.profile());
        let (built, bytes) = (layout_of(&shape), shape.bytes());
        built.put(&cas);
        let content = built.content();
        let of_this_file = |failed: &Failure| {
            let mut blocks = built.blocks.iter();
            blocks.any(|block| *failed == Failure::Malformed(block.cid))
        };
        let wrong_kind = matches!(shape, Shape::Chunk(_)) != (content.size <= p.c());
        let canonical = built.link == layout(p, &bytes).link;
        let verified = file::verify(&cas, profile, content);
        if wrong_kind {
            // A raw link over more than a chunk, or an index over less.
            prop_assert!(!canonical);
            prop_assert_eq!(failure(verified), Failure::Entry);
        } else if canonical {
            verified.unwrap();
            prop_assert_eq!(file::read_all(&cas, profile, content).unwrap(), &bytes);
            prop_assert_eq!(file::resolve(&cas, profile, content.link).unwrap(), content);
        } else {
            let failed = failure(verified);
            prop_assert!(of_this_file(&failed), "{:?}", failed);
            let failed = failure(file::read_all(&cas, profile, content));
            prop_assert!(of_this_file(&failed), "{:?}", failed);
        }
        for pick in picks {
            let (offset, len) = pick.place(content.size);
            match file::read(&cas, profile, content, offset, len) {
                Ok(got) => prop_assert_eq!(got, slice(&bytes, offset, len)),
                Err(error) => {
                    let failed = failure::<()>(Err(error));
                    prop_assert!(!canonical);
                    prop_assert!(failed == Failure::Entry && wrong_kind || of_this_file(&failed));
                }
            }
        }
        // By its link alone, the root is a file only if it is canonical as
        // far as one block shows, and then of the bytes it records.
        match file::resolve(&cas, profile, content.link) {
            Ok(resolved) => prop_assert_eq!(resolved, content),
            Err(error) => {
                prop_assert!(!canonical);
                prop_assert_eq!(failure::<()>(Err(error)), Failure::Malformed(content.link.cid()));
            }
        }
    }

    /// SPEC §4.3: every node and chunk is checked against what its parent
    /// records, and the root against the size. A tree in which a recorded
    /// length is not the number of bytes under the child never passes a
    /// full verification, whatever the length: off by a few bytes, zero,
    /// negative, or next to 2^63. No arithmetic on it overflows, and a
    /// read that is served returns as many bytes as were asked for.
    #[test]
    fn lengths_that_lie_are_rejected(
        (p, shape) in shape(),
        lies in prop::collection::vec((any::<Index>(), lie()), 1..=2),
        picks in picks(),
    ) {
        let (cas, profile) = (MemoryCas::default(), p.profile());
        let lies = lies.into_iter().map(|(which, lie)| (which.index(shape.count()), lie));
        let mut laying = Laying { lies: lies.collect(), ..Laying::default() };
        let (_, link, _, size) = shape.lay(0, &mut laying);
        for block in &laying.blocks {
            put(&cas, &block.bytes);
        }
        // The same blocks with the true size: shape 0 is the root.
        let mut below = Laying { lies: laying.lies.clone(), ..Laying::default() };
        below.lies.remove(&0);
        shape.lay(0, &mut below);
        // A size below zero is one of 2^63 or more.
        let content = file_of(link, size as u64);
        let of_this_file = |failed: Failure| {
            let mut blocks = laying.blocks.iter();
            failed == Failure::Entry || blocks.any(|block| failed == Failure::Malformed(block.cid))
        };
        if laying.lied {
            let failed = failure(file::verify(&cas, profile, content));
            prop_assert!(of_this_file(failed.clone()), "{:?}", failed);
        }
        if below.lied {
            // Attached by its link, the file has the size its root records.
            let attached = file::resolve(&cas, profile, content.link);
            let failed = failure(attached.and_then(|content| file::verify(&cas, profile, content)));
            prop_assert!(of_this_file(failed.clone()), "{:?}", failed);
        }
        for pick in picks {
            let (offset, len) = pick.place(content.size);
            match file::read(&cas, profile, content, offset, len) {
                Ok(got) => {
                    let asked = clip(content.size, offset, len);
                    prop_assert_eq!(got.len() as u64, asked.end - asked.start);
                }
                Err(error) => {
                    let failed = failure::<()>(Err(error));
                    prop_assert!(of_this_file(failed.clone()), "{:?}", failed);
                }
            }
            let got = file::overwrite(&cas, profile, content, offset, &[0xee]);
            if let Err(error) = got {
                let failed = failure::<()>(Err(error));
                prop_assert!(of_this_file(failed.clone()), "{:?}", failed);
            }
        }
    }

    /// SPEC §7: a block is used only if it hashes to the link that named
    /// it. When the store lacks one block of a file, answers for it with
    /// other bytes or fails, every read that touches the block reports it,
    /// and every other read succeeds.
    #[test]
    fn damage_is_reported_where_it_is_read(
        sample in sample(),
        which in any::<Index>(),
        other in any::<Index>(),
        damage in damage(),
        picks in picks(),
    ) {
        let (cas, profile) = (Recording::default(), sample.p.profile());
        let expected = layout(sample.p, &sample.bytes);
        let content = file::store(&cas, profile, &sample.bytes).unwrap();
        let block = &expected.blocks[which.index(expected.blocks.len())];
        let mut bytes = block.bytes.clone();
        let (answer, failed) = match damage {
            Damage::Lost => (Answer::Lost, Failure::Missing(block.cid)),
            Damage::Down => (Answer::Down, Failure::Store),
            Damage::Flipped | Damage::Cut | Damage::Swapped => {
                let swap = &expected.blocks[other.index(expected.blocks.len())];
                match damage {
                    Damage::Flipped if !bytes.is_empty() => {
                        let i = other.index(bytes.len());
                        bytes[i] ^= 1 << (i % 8);
                    }
                    Damage::Cut if !bytes.is_empty() => drop(bytes.pop()),
                    Damage::Swapped if swap.bytes != bytes => bytes = swap.bytes.clone(),
                    _ => bytes.push(0x5a),
                }
                (Answer::Bytes(bytes.into()), Failure::Mismatch)
            }
        };
        cas.answer(block.cid, answer);
        let hit = |range: &Range<u64>| {
            let touched = expected.touching(range);
            touched.iter().any(|touched| touched.cid == block.cid)
        };
        prop_assert_eq!(failure(file::verify(&cas, profile, content)), failed.clone());
        let whole = file::read_all(&cas, profile, content);
        if hit(&(0..content.size)) {
            prop_assert_eq!(failure(whole), failed.clone());
        } else {
            prop_assert_eq!(whole.unwrap(), &sample.bytes);
        }
        for pick in picks {
            let (offset, len) = pick.place(content.size);
            let got = file::read(&cas, profile, content, offset, len);
            if hit(&clip(content.size, offset, len)) {
                prop_assert_eq!(failure(got), failed.clone(), "{} from {}", len, offset);
            } else {
                prop_assert_eq!(got.unwrap(), slice(&sample.bytes, offset, len));
            }
        }
        let resolved = file::resolve(&cas, profile, content.link);
        if block.cid == content.link.cid() {
            prop_assert_eq!(failure(resolved), failed);
        } else {
            prop_assert_eq!(resolved.unwrap(), content);
        }
    }

    /// SPEC §4.2: the root and the inner nodes have the same shape. So a
    /// block of a file is itself a file exactly when it is the content
    /// link of the bytes under it: every chunk is, and every node but the
    /// short last node of a level.
    #[test]
    fn blocks_resolve_as_the_files_they_root(sample in sample()) {
        let (cas, p, profile) = (MemoryCas::default(), sample.p, sample.p.profile());
        file::store(&cas, profile, &sample.bytes).unwrap();
        for block in &layout(p, &sample.bytes).blocks {
            let under = &sample.bytes[block.start as usize..block.range().end as usize];
            let got = file::resolve(&cas, profile, link_of(block.cid));
            if layout(p, under).link == block.cid {
                let content = file_of(block.cid, block.length);
                prop_assert_eq!(got.unwrap(), content);
                prop_assert_eq!(file::read_all(&cas, profile, content).unwrap(), under);
            } else {
                prop_assert_eq!(failure(got), Failure::Malformed(block.cid));
            }
        }
    }
}

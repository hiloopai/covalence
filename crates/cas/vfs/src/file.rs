//! File content: one raw block, or an index over fixed-size chunks.
//!
//! A file of at most one chunk (`2^chunk_bits` bytes, see [`Profile`]) is a
//! single raw block, and its content link is that block's raw CID: the *flat
//! CID* of the file's bytes. A longer file is cut into chunks, each a raw
//! block and all but the last full; the chunks are grouped `2^fanout_bits` at
//! a time under index nodes, those under further index nodes, until one node
//! is left. Its CID is the content link: the file's *manifest*. Content has
//! exactly one link per profile.
//!
//! The two kinds of link name different things, and are different types; see
//! [`FileLink`]. A flat CID names the byte stream. A manifest names one
//! profile's encoding of it. [`flat`](fn@flat) and [`verify_flat`] tie a
//! manifest to a flat CID by reading and hashing the bytes, [`rechunk`] moves
//! a file to another profile, and [`import_flat`] brings in a flat blob.
//!
//! An index node is the DRISL record
//! `{"$type": "vc.cov.fs.x1.file", "children": [[length, link], ...]}`:
//! each child's length in bytes and its link.
//!
//! [`locate`] finds which chunks hold a range of bytes without reading them,
//! for a reader that can prove part of a block.
//!
//! Reads are checked. Every block is hashed against the link that named it,
//! and every index node and chunk is checked against what its parent
//! records, so a range read is served only from chunks whose positions are
//! verified under the content link. What a read does not touch is not
//! checked; [`verify`] reads everything.
//!
//! ```
//! use covalence_cas_vfs::{Profile, file};
//! use covalence_cas_memory::MemoryCas;
//!
//! // 16-byte chunks, 4 children per index node.
//! let (cas, profile) = (MemoryCas::default(), Profile::new(4, 2)?);
//! let bytes: Vec<u8> = (0..100).collect();
//! let content = file::store(&cas, profile, &bytes)?;
//! assert_eq!(content.size, 100);
//! assert_eq!(file::read(&cas, profile, content, 30, 5)?, &bytes[30..35]);
//! // Overwriting in place rewrites only the chunks it touches.
//! let edited = file::overwrite(&cas, profile, content, 98, b"!!")?;
//! assert_eq!(file::read(&cas, profile, edited, 96, 10)?, &[96, 97, b'!', b'!'][..]);
//! // An existing content link is enough to learn the length.
//! assert_eq!(file::resolve(&cas, profile, content.link)?, content);
//! # Ok::<(), covalence_cas_vfs::Error>(())
//! ```

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
};

use covalence_cas_trait::{Cas, GetExt};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Codec, Fact, Format};
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::{OptionExt, ensure};

use crate::{
    Content, Entry, EntrySnafu, Error, FileLink, FlatMismatchSnafu, MalformedSnafu, MissingSnafu,
    Profile, RekeyedSnafu, TooLargeSnafu, UnsupportedSnafu,
};

/// The `$type` of an index node.
const TYPE: &str = "vc.cov.fs.x1.file";

/// Whether `kind` is the `$type` of a record this format defines or uses. A
/// record of such a type where another belongs is malformed; a record of any
/// other type is unsupported: it may be valid under a format this crate does
/// not read.
pub(crate) fn is_known_type(kind: &str) -> bool {
    [
        TYPE,
        crate::delta::TYPE,
        "vc.cov.prolly.leaf",
        "vc.cov.prolly.branch",
    ]
    .contains(&kind)
}

/// A child of an index node: its length in bytes and its link.
type Item = (u64, Cid<Bdasl>);

/// Store `bytes` as a block of `codec`, checking that the store finds it by
/// its CID.
pub(crate) fn put(cas: &dyn Cas, codec: Codec, bytes: Bytes) -> Result<Cid<Bdasl>, Error> {
    if codec == Codec::Drisl {
        Value::decode_with_profile(&bytes, DecodeProfile::Bdasl)?;
    }
    let fact = Fact::<Blake3>::of(bytes);
    let cid = Cid::<Bdasl>::from(*fact.claim()).with_codec(codec);
    let key = cas.put_fact(fact.widen())?;
    ensure!(key.same_multihash(&cid.into()), RekeyedSnafu { cid });
    Ok(cid)
}

/// The bytes of block `cid`, checked to hash to it.
pub(crate) fn block(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Bytes, Error> {
    let fact = cas.get_fact(&cid.into())?.context(MissingSnafu { cid })?;
    Ok(fact.bytes().clone())
}

/// An index node.
struct Node {
    children: Vec<Item>,
}

impl Node {
    fn store(&self, cas: &dyn Cas) -> Result<Item, Error> {
        let children = self.children.iter().map(|&(length, link)| {
            let length = i64::try_from(length).ok().context(TooLargeSnafu)?;
            Ok(Value::List(vec![Value::Integer(length), Value::Link(link)]))
        });
        let record = BTreeMap::from([
            ("$type".to_owned(), Value::String(TYPE.to_owned())),
            (
                "children".to_owned(),
                Value::List(children.collect::<Result<_, Error>>()?),
            ),
        ]);
        let cid = put(cas, Codec::Drisl, Value::Map(record).encode()?.into())?;
        let length = self.children.iter().map(|&(length, _)| length).sum();
        Ok((length, cid))
    }

    /// Decode the node in block `cid`. Lengths are positive; whether they
    /// are the right ones is for [`Node::check`].
    fn decode(cid: Cid<Bdasl>, bytes: &[u8]) -> Result<Self, Error> {
        let malformed = |reason| MalformedSnafu { cid, reason };
        let record = match Value::decode(bytes) {
            Ok(Value::Map(record)) => record,
            Ok(_) => return malformed("a DRISL value that is not a record").fail(),
            Err(_) => return malformed("not DRISL").fail(),
        };
        Self::from_record(cid, record)
    }

    fn from_record(cid: Cid<Bdasl>, mut record: BTreeMap<String, Value>) -> Result<Self, Error> {
        let malformed = |reason| MalformedSnafu { cid, reason };
        match record.remove("$type") {
            Some(Value::String(kind)) if kind == TYPE => {}
            Some(Value::String(kind)) if is_known_type(&kind) => {
                return malformed("a record of another kind where an index node belongs").fail();
            }
            Some(Value::String(found)) => {
                return UnsupportedSnafu {
                    what: "record type",
                    found,
                }
                .fail();
            }
            _ => return malformed("a record without a `$type`").fail(),
        }
        let Some(Value::List(items)) = record.remove("children") else {
            return malformed("an index node without `children`").fail();
        };
        ensure!(
            record.is_empty(),
            malformed("an index node with other fields")
        );
        let children = items.iter().map(|item| match item {
            Value::List(fields) => match &fields[..] {
                [Value::Integer(length @ 1..), Value::Link(link)] => {
                    Some((length.unsigned_abs(), *link))
                }
                _ => None,
            },
            _ => None,
        });
        let children = children
            .collect::<Option<_>>()
            .context(malformed("an index child is not [length, link]"))?;
        Ok(Node { children })
    }

    /// Check that this node, in block `cid`, is the node of `level` that
    /// holds `total` bytes: all its children full but the last, which has
    /// the rest, and linked as their level requires.
    fn check(
        &self,
        profile: Profile,
        cid: Cid<Bdasl>,
        level: u32,
        total: u64,
    ) -> Result<(), Error> {
        let malformed = MalformedSnafu {
            cid,
            reason: "an index node does not hold its bytes in full chunks",
        };
        let span = level.checked_sub(1).and_then(|below| profile.span(below));
        let span = span.context(malformed)?;
        let count = total.div_ceil(span);
        let format = if level == 1 {
            Format::BLAKE3
        } else {
            Format::DRISL_BLAKE3
        };
        let mut expected = (0..count).map(|i| match i + 1 < count {
            true => span,
            false => total - i * span,
        });
        let fits = self.children.len() as u64 == count
            && self
                .children
                .iter()
                .all(|&(length, link)| Some(length) == expected.next() && link.format() == format);
        ensure!(fits, malformed);
        Ok(())
    }
}

/// Check that the index can occur at some level in a file of this profile.
///
/// A singleton is a tail after at least one full group at its level, not a
/// root. If the tail cannot fit at its lowest possible level, it cannot fit
/// at a higher one either.
pub(crate) fn index_children(
    profile: Profile,
    cid: Cid<Bdasl>,
    record: BTreeMap<String, Value>,
) -> Result<Vec<Item>, Error> {
    let node = Node::from_record(cid, record)?;
    let malformed = |reason| MalformedSnafu { cid, reason };
    let &(first_length, first_link) = node
        .children
        .first()
        .context(malformed("an index node without children"))?;
    ensure!(
        node.children.len() <= profile.fanout(),
        malformed("an index node exceeds the profile fan-out")
    );
    let total = node
        .children
        .iter()
        .try_fold(0i64, |sum, &(length, _)| {
            sum.checked_add(i64::try_from(length).ok()?)
        })
        .context(malformed("an index node exceeds the file size limit"))?
        .unsigned_abs();
    let child_level = match first_link.format() {
        Format::BLAKE3 => 0,
        Format::DRISL_BLAKE3 => profile.height(first_length).max(1),
        _ => return malformed("an index child is not a BLAKE3 CID").fail(),
    };
    let level = child_level + 1;
    node.check(profile, cid, level, total)?;
    ensure!(
        node.children.len() > 1
            || profile
                .span(level)
                .is_some_and(|prefix| prefix <= i64::MAX as u64 - total),
        malformed("a singleton index node cannot fit in a file of this profile")
    );
    Ok(node.children)
}

/// Load the node of `level` in block `cid` that holds `total` bytes.
fn load(
    cas: &dyn Cas,
    profile: Profile,
    cid: Cid<Bdasl>,
    level: u32,
    total: u64,
) -> Result<Node, Error> {
    let node = Node::decode(cid, &block(cas, cid)?)?;
    node.check(profile, cid, level, total)?;
    Ok(node)
}

/// The chunk in block `cid`, which its parent records as `length` bytes.
fn chunk(cas: &dyn Cas, cid: Cid<Bdasl>, length: u64) -> Result<Bytes, Error> {
    let bytes = block(cas, cid)?;
    ensure!(
        bytes.len() as u64 == length,
        MalformedSnafu {
            cid,
            reason: "a chunk does not have the length its parent records",
        }
    );
    Ok(bytes)
}

/// Writes a file from bytes given in pieces, holding one chunk and the
/// unfinished index nodes in memory.
///
/// ```
/// use covalence_cas_vfs::{Profile, file};
/// use covalence_cas_memory::MemoryCas;
///
/// let (cas, profile) = (MemoryCas::default(), Profile::new(4, 2)?);
/// let mut writer = file::Writer::new(&cas, profile);
/// writer.write(b"written in ")?;
/// writer.write(b"two pieces, or in one")?;
/// let whole = file::store(&cas, profile, b"written in two pieces, or in one")?;
/// assert_eq!(writer.finish()?, whole);
/// # Ok::<(), covalence_cas_vfs::Error>(())
/// ```
pub struct Writer<'a> {
    cas: &'a dyn Cas,
    profile: Profile,
    /// The chunk being filled: fewer bytes than a chunk.
    buffer: Vec<u8>,
    /// `levels[l]` holds the items of level `l` not yet under a node.
    levels: Vec<Vec<Item>>,
    size: u64,
}

impl<'a> Writer<'a> {
    /// A writer of a file of `profile` into `cas`.
    pub fn new(cas: &'a dyn Cas, profile: Profile) -> Self {
        Writer {
            cas,
            profile,
            buffer: Vec::new(),
            levels: vec![Vec::new()],
            size: 0,
        }
    }

    /// Append `bytes` to the file, storing each chunk they complete.
    ///
    /// Fails with [`Error::TooLarge`] if the file would reach 2^63 bytes.
    pub fn write(&mut self, mut bytes: &[u8]) -> Result<(), Error> {
        let size = self.size.checked_add(bytes.len() as u64);
        self.size = size
            .filter(|&size| i64::try_from(size).is_ok())
            .context(TooLargeSnafu)?;
        let chunk_size = self.profile.chunk_size() as usize;
        while !bytes.is_empty() {
            let take = bytes.len().min(chunk_size - self.buffer.len());
            let (head, rest) = bytes.split_at(take);
            bytes = rest;
            if self.buffer.is_empty() && take == chunk_size {
                self.chunk(Bytes::copy_from_slice(head))?;
                continue;
            }
            self.buffer.extend_from_slice(head);
            if self.buffer.len() == chunk_size {
                let full = std::mem::take(&mut self.buffer);
                self.chunk(full.into())?;
            }
        }
        Ok(())
    }

    /// Store the rest of the file and return its content.
    pub fn finish(mut self) -> Result<Content, Error> {
        if !self.buffer.is_empty() || self.size == 0 {
            // The last chunk, or the one empty block of the empty file.
            let last = std::mem::take(&mut self.buffer);
            self.chunk(last.into())?;
        }
        let mut level = 0;
        loop {
            let top = self.levels[level + 1..].iter().all(Vec::is_empty);
            match self.levels[level][..] {
                [] => {}
                [(_, link)] if top => {
                    let link = FileLink::try_from(link)?;
                    let size = self.size;
                    return Ok(Content { link, size });
                }
                _ => {
                    let item = self.close(level)?;
                    self.items(level + 1).push(item);
                }
            }
            level += 1;
        }
    }

    /// Store `bytes` as the next chunk.
    fn chunk(&mut self, bytes: Bytes) -> Result<(), Error> {
        let length = bytes.len() as u64;
        let link = put(self.cas, Codec::Raw, bytes)?;
        self.push(0, (length, link))
    }

    /// Add `item` to `level`, closing each node it fills.
    fn push(&mut self, level: usize, item: Item) -> Result<(), Error> {
        let fanout = self.profile.fanout();
        let items = self.items(level);
        items.push(item);
        if items.len() == fanout {
            let node = self.close(level)?;
            self.push(level + 1, node)?;
        }
        Ok(())
    }

    fn items(&mut self, level: usize) -> &mut Vec<Item> {
        if self.levels.len() <= level {
            self.levels.resize_with(level + 1, Vec::new);
        }
        &mut self.levels[level]
    }

    /// Store the pending items of `level` as one node.
    fn close(&mut self, level: usize) -> Result<Item, Error> {
        let children = std::mem::take(&mut self.levels[level]);
        Node { children }.store(self.cas)
    }
}

/// Store a file with content `bytes` and return its content.
pub fn store(cas: &dyn Cas, profile: Profile, bytes: &[u8]) -> Result<Content, Error> {
    let mut writer = Writer::new(cas, profile);
    writer.write(bytes)?;
    writer.finish()
}

/// Fail with [`Error::Entry`] unless `content`'s link is of the kind its
/// size requires.
fn check_link(profile: Profile, content: Content) -> Result<(), Error> {
    Entry::file(content).check(profile)
}

/// A run of a file's bytes that lies in one chunk; see [`locate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extent {
    /// The chunk, a raw block, by the flat CID of its bytes.
    pub chunk: Blake3,
    /// The length of the whole chunk in bytes.
    pub chunk_len: u64,
    /// The offset in the file of the chunk's first byte.
    pub chunk_offset: u64,
    /// The bytes of the run, as offsets within the chunk.
    pub range: Range<u64>,
}

/// Find where the bytes of `content` from `offset` lie: `each` is called
/// with one [`Extent`] for each chunk that holds some of up to `len` bytes,
/// in file order. Fewer bytes are covered at the end of the file, and none at
/// or past it.
///
/// The index nodes on the way are read and checked as [`read`] checks them.
/// The chunks are not read: an extent says which block holds the bytes, how
/// long the block is, and where in it they are, all three on the word of the
/// checked index, or of `content` for a file of one block. A caller that then
/// reads a chunk, or part of one with a proof against its flat CID and
/// length, has bytes that are verified under the content link. So a reader
/// that can prove a range of a block need not fetch the whole chunk, and
/// need not know how a manifest is laid out.
///
/// An error from `each` stops the walk and is returned.
///
/// ```
/// use covalence_cas_vfs::{Profile, file};
/// use covalence_cas_memory::MemoryCas;
/// use covalence_lib_cid::Blake3;
///
/// // 16-byte chunks: bytes 30..50 lie in the second, third and fourth.
/// let (cas, profile) = (MemoryCas::default(), Profile::new(4, 2)?);
/// let bytes: Vec<u8> = (0..100).collect();
/// let content = file::store(&cas, profile, &bytes)?;
/// let mut extents = Vec::new();
/// file::locate(&cas, profile, content, 30, 20, &mut |extent| {
///     extents.push(extent);
///     Ok(())
/// })?;
/// let ranges: Vec<_> = extents.iter().map(|e| (e.chunk_offset, e.range.clone())).collect();
/// assert_eq!(ranges, [(16, 14..16), (32, 0..16), (48, 0..2)]);
/// assert_eq!(extents[1].chunk, Blake3::of(&bytes[32..48]));
/// assert_eq!(extents[1].chunk_len, 16);
/// # Ok::<(), covalence_cas_vfs::Error>(())
/// ```
pub fn locate(
    cas: &dyn Cas,
    profile: Profile,
    content: Content,
    offset: u64,
    len: u64,
    each: &mut dyn FnMut(Extent) -> Result<(), Error>,
) -> Result<(), Error> {
    check_link(profile, content)?;
    let end = offset.saturating_add(len).min(content.size);
    if offset >= end {
        return Ok(());
    }
    extents(cas, profile, content, offset..end, each)
}

/// Call `each` with the extent of each chunk that holds bytes of `range`, in
/// order, after checking the index nodes above it. `range` is within the
/// file and not empty.
fn extents(
    cas: &dyn Cas,
    profile: Profile,
    content: Content,
    range: Range<u64>,
    each: &mut dyn FnMut(Extent) -> Result<(), Error>,
) -> Result<(), Error> {
    let height = profile.height(content.size);
    if height == 0 {
        let chunk = content.link.as_flat().expect("a checked link of one block");
        return each(Extent {
            chunk,
            chunk_len: content.size,
            chunk_offset: 0,
            range,
        });
    }
    let place = Place {
        level: height,
        start: 0,
        total: content.size,
    };
    descend(cas, profile, content.link.cid(), place, &range, each)
}

/// Call `visit` with each run of the bytes of `content` in `range`, in
/// order, after checking the index nodes above them and the chunks that hold
/// them. `range` is within the file and not empty.
fn visit(
    cas: &dyn Cas,
    profile: Profile,
    content: Content,
    range: Range<u64>,
    visit: &mut dyn FnMut(&[u8]),
) -> Result<(), Error> {
    extents(cas, profile, content, range, &mut |extent| {
        let bytes = chunk(cas, extent.chunk.into(), extent.chunk_len)?;
        visit(&bytes[extent.range.start as usize..extent.range.end as usize]);
        Ok(())
    })
}

/// Where a node sits in a file: its level, the offset of its first byte and
/// the bytes it holds.
#[derive(Clone, Copy)]
struct Place {
    level: u32,
    start: u64,
    total: u64,
}

impl Place {
    /// The indices of the children that overlap `range`, which overlaps the
    /// node, and the bytes under each full child.
    fn children(self, profile: Profile, range: &Range<u64>) -> (Range<usize>, u64) {
        let span = profile.span(self.level - 1).expect("a checked node");
        let first = (range.start.max(self.start) - self.start) / span;
        let last = (range.end.min(self.start + self.total) - 1 - self.start) / span;
        (first as usize..last as usize + 1, span)
    }
}

fn descend(
    cas: &dyn Cas,
    profile: Profile,
    link: Cid<Bdasl>,
    place: Place,
    range: &Range<u64>,
    each: &mut dyn FnMut(Extent) -> Result<(), Error>,
) -> Result<(), Error> {
    let node = load(cas, profile, link, place.level, place.total)?;
    let (indices, span) = place.children(profile, range);
    for i in indices {
        let (total, child) = node.children[i];
        let start = place.start + i as u64 * span;
        if place.level == 1 {
            each(Extent {
                chunk: child.raw_blake3().expect("a checked level-1 link"),
                chunk_len: total,
                chunk_offset: start,
                range: range.start.max(start) - start..range.end.min(start + total) - start,
            })?;
        } else {
            let level = place.level - 1;
            let below = Place {
                level,
                start,
                total,
            };
            descend(cas, profile, child, below, range, each)?;
        }
    }
    Ok(())
}

/// Up to `len` bytes of `content` from `offset`: fewer at the end of the
/// file, and none at or past it.
///
/// The bytes are returned only after checking, under the content link, every
/// index node on the way and every chunk the range touches. A read of no
/// bytes reads no block.
///
/// - [`Error::Entry`] if the link is not of the kind the size requires.
/// - [`Error::Missing`] if the store lacks a block.
/// - [`Error::Malformed`] if a node or chunk is not what its parent records.
/// - [`Error::Cas`] if a block does not hash to its link.
pub fn read(
    cas: &dyn Cas,
    profile: Profile,
    content: Content,
    offset: u64,
    len: u64,
) -> Result<Bytes, Error> {
    check_link(profile, content)?;
    let end = offset.saturating_add(len).min(content.size);
    if offset >= end {
        return Ok(Bytes::new());
    }
    // The size is only what an entry claims until the index is checked, so
    // it does not size the buffer: a false one fails before much is read.
    let mut out = Vec::new();
    visit(cas, profile, content, offset..end, &mut |bytes| {
        out.extend_from_slice(bytes)
    })?;
    Ok(out.into())
}

/// The whole of `content`, checked as [`read`] checks it.
///
/// The bytes are held in memory, and a few blocks can stand for a very long
/// file when its chunks repeat. Bound the length with [`read`] where the
/// size is not trusted.
pub fn read_all(cas: &dyn Cas, profile: Profile, content: Content) -> Result<Bytes, Error> {
    read(cas, profile, content, 0, content.size)
}

/// Check all of `content`: that every index node and chunk is present,
/// hashes to its link and is in canonical form, and that the file has the
/// length `content` records. Fails as [`read`] does.
///
/// A block that the file links to several times is read once, so the work is
/// bounded by the number of distinct links in the file's index, not by the
/// file's length. The set of links checked is held in memory.
pub fn verify(cas: &dyn Cas, profile: Profile, content: Content) -> Result<(), Error> {
    verify_with(cas, profile, content, &mut Checked::new())
}

/// The blocks of files checked so far: each link, with the level and the
/// length it was checked at.
pub(crate) type Checked = HashSet<(Cid<Bdasl>, u32, u64)>;

/// Check all of `content` as [`verify`] does, but for what `checked` has
/// already, and add to `checked` what is checked. One set serves the files
/// of a whole tree, so blocks that files share are read once.
pub(crate) fn verify_with(
    cas: &dyn Cas,
    profile: Profile,
    content: Content,
    checked: &mut Checked,
) -> Result<(), Error> {
    check_link(profile, content)?;
    let height = profile.height(content.size);
    verify_node(
        cas,
        profile,
        content.link.cid(),
        height,
        content.size,
        checked,
    )
}

/// Check the node of `level` at `link`, which holds `total` bytes, and what
/// is under it, unless `checked` has it at that level and length. A chunk is
/// a node of level 0.
fn verify_node(
    cas: &dyn Cas,
    profile: Profile,
    link: Cid<Bdasl>,
    level: u32,
    total: u64,
    checked: &mut Checked,
) -> Result<(), Error> {
    if !checked.insert((link, level, total)) {
        return Ok(());
    }
    if level == 0 {
        return chunk(cas, link, total).map(drop);
    }
    let node = load(cas, profile, link, level, total)?;
    for &(length, child) in &node.children {
        verify_node(cas, profile, child, level - 1, length, checked)?;
    }
    Ok(())
}

/// The content that `link` names, reading only its first block: the whole
/// file for a flat CID, and the root of the index for a manifest.
///
/// This is how a file is attached by an existing CID, without reading or
/// copying its bytes. A manifest's root is checked; what is under it is not.
///
/// - [`Error::Malformed`] if a flat CID names more than one chunk of bytes,
///   or a manifest names an index over a file that fits in one chunk or a
///   node that is not the root of a canonical index. Such bytes are not a
///   file of this profile: [`import_flat`] and [`rechunk`] make one.
/// - [`Error::Missing`] if the store lacks the block.
pub fn resolve(cas: &dyn Cas, profile: Profile, link: FileLink) -> Result<Content, Error> {
    let cid = link.cid();
    let malformed = |reason| MalformedSnafu { cid, reason };
    let FileLink::Manifest(_) = link else {
        let size = block(cas, cid)?.len() as u64;
        ensure!(
            size <= profile.chunk_size(),
            malformed("a raw block longer than a chunk is not a file of this profile")
        );
        return Ok(Content { link, size });
    };
    let node = Node::decode(cid, &block(cas, cid)?)?;
    let size = node
        .children
        .iter()
        .try_fold(0u64, |sum, &(length, _)| sum.checked_add(length))
        .filter(|&size| i64::try_from(size).is_ok())
        .context(malformed("an index node holds 2^63 bytes or more"))?;
    ensure!(
        size > profile.chunk_size(),
        malformed("an index node holds a file that fits in one chunk")
    );
    node.check(profile, cid, profile.height(size), size)?;
    Ok(Content { link, size })
}

/// The flat CID of the bytes of `content`: the raw BLAKE3 CID of the whole
/// byte stream, found by reading every byte under the content link, checked
/// as [`read`] checks them, and hashing the stream.
///
/// This is the only way a manifest and a flat CID are tied together: nothing
/// in a manifest states the flat CID, and a statement would not be evidence.
/// For a file of one block the content link is the flat CID already, and the
/// block is read to check it. The bytes are hashed as they are read, one
/// chunk in memory at a time.
///
/// ```
/// use covalence_cas_vfs::{FileLink, Profile, file};
/// use covalence_cas_memory::MemoryCas;
/// use covalence_lib_cid::Blake3;
///
/// let cas = MemoryCas::default();
/// let bytes: Vec<u8> = (0..200).collect();
/// // Two profiles cut the bytes differently: two manifests, one flat CID.
/// let (coarse, fine) = (Profile::new(6, 2)?, Profile::new(4, 2)?);
/// let (a, b) = (file::store(&cas, coarse, &bytes)?, file::store(&cas, fine, &bytes)?);
/// assert_ne!(a.link, b.link);
/// assert_eq!(file::flat(&cas, coarse, a)?, Blake3::of(&bytes));
/// assert_eq!(file::flat(&cas, fine, b)?, Blake3::of(&bytes));
/// // Under a profile whose chunk holds them all, the link is the flat CID.
/// let whole = file::store(&cas, Profile::CANDIDATE, &bytes)?;
/// assert_eq!(whole.link, FileLink::Flat(Blake3::of(&bytes)));
/// # Ok::<(), covalence_cas_vfs::Error>(())
/// ```
pub fn flat(cas: &dyn Cas, profile: Profile, content: Content) -> Result<Blake3, Error> {
    check_link(profile, content)?;
    let mut hasher = blake3::Hasher::new();
    if content.size == 0 {
        chunk(cas, content.link.cid(), 0)?;
    } else {
        visit(cas, profile, content, 0..content.size, &mut |bytes| {
            hasher.update(bytes);
        })?;
    }
    let digest = hasher.finalize();
    Ok(Blake3::new(Format::BLAKE3, digest.as_bytes()).expect("a 32-byte BLAKE3 digest"))
}

/// Check that `flat` is the flat CID of the bytes of `content`, by reading
/// and hashing them as [`flat`](fn@flat) does.
///
/// Fails with [`Error::FlatMismatch`] if the bytes have another flat CID,
/// and as [`read`] does.
pub fn verify_flat(
    cas: &dyn Cas,
    profile: Profile,
    content: Content,
    flat: Blake3,
) -> Result<(), Error> {
    let found = self::flat(cas, profile, content)?;
    ensure!(
        found == flat,
        FlatMismatchSnafu {
            expected: flat,
            found
        }
    );
    Ok(())
}

/// The bytes of `content`, a file of profile `from`, stored again as a file
/// of profile `to`.
///
/// The bytes are read checked, one chunk at a time, and cut again: the result
/// is the content [`store`] gives the same bytes under `to`, and has the same
/// flat CID. Chunks and index nodes are shared only where the two layouts
/// happen to agree. A failed read or write stops it at once.
pub fn rechunk(
    cas: &dyn Cas,
    from: Profile,
    content: Content,
    to: Profile,
) -> Result<Content, Error> {
    check_link(from, content)?;
    let mut writer = Writer::new(cas, to);
    if content.size > 0 {
        extents(cas, from, content, 0..content.size, &mut |extent| {
            let bytes = chunk(cas, extent.chunk.into(), extent.chunk_len)?;
            writer.write(&bytes[extent.range.start as usize..extent.range.end as usize])
        })?;
    } else {
        chunk(cas, content.link.cid(), 0)?;
    }
    writer.finish()
}

/// The bytes that the flat CID `flat` names, stored as a file of `profile`.
///
/// The bytes are read as one raw block, checked to hash to `flat`, and cut
/// as the profile cuts them. A flat CID of at most one chunk of bytes is
/// already the file's content link; a longer one gets a manifest, which is
/// tied to `flat` by having been built from the checked bytes.
///
/// Fails with [`Error::Missing`] if the store lacks the block.
pub fn import_flat(cas: &dyn Cas, profile: Profile, flat: Blake3) -> Result<Content, Error> {
    store(cas, profile, &block(cas, flat.into())?)
}

/// `content` with the bytes from `offset` replaced by `data`, which must lie
/// within the file: the length does not change.
///
/// Only the chunks that `data` touches are read and stored again, with the
/// index nodes above them. Everything else is shared with `content`. This is
/// [`edit`] with one patch and the same size.
///
/// Fails with [`Error::Entry`] if `data` would reach past the end of the
/// file, and as [`read`] does for the blocks it reads. A chunk that `data`
/// covers whole is not read, so it is not checked either: what was there
/// does not matter to the result.
pub fn overwrite(
    cas: &dyn Cas,
    profile: Profile,
    content: Content,
    offset: u64,
    data: &[u8],
) -> Result<Content, Error> {
    edit(cas, profile, content, content.size, &[(offset, data)])
}

/// `content` resized to `size` bytes, cut short or extended with zero bytes,
/// and then with each patch written over it in turn: `(offset, bytes)`
/// replaces the bytes from `offset`. Every patch must lie within `size`.
/// Where patches overlap, the later one wins.
///
/// The result is the content [`store`] gives the edited bytes, so it does not
/// depend on how the edit was made. Only what changes is read and stored:
///
/// - the chunks that a patch touches, or that the resize cuts or extends,
///   and the index nodes above them; a chunk that the patches cover whole
///   is not read;
/// - nothing under an index node whose bytes stay as they are, which is
///   shared with `content`;
/// - one chunk and one index node of each shape for a run of new zero bytes,
///   however long.
///
/// So appending to a file, or truncating one, costs the last chunk and one
/// index node for each level of the index, not the file. Cutting a file to no
/// bytes reads nothing. The patches are sorted once, so many small patches
/// cost little more than the chunks they touch.
///
/// ```
/// use covalence_cas_vfs::{Profile, file};
/// use covalence_cas_memory::MemoryCas;
///
/// // 16-byte chunks, 4 children per index node.
/// let (cas, profile) = (MemoryCas::default(), Profile::new(4, 2)?);
/// let log = file::store(&cas, profile, &[b'a'; 1000])?;
/// let blocks = cas.len();
/// // Append three bytes: 1003 bytes, with a patch at the old end.
/// let longer = file::edit(&cas, profile, log, 1003, &[(1000, b"new")])?;
/// let mut expected = vec![b'a'; 1000];
/// expected.extend_from_slice(b"new");
/// assert_eq!(longer, file::store(&MemoryCas::default(), profile, &expected)?);
/// // Four blocks were stored: the last chunk and the three index nodes above
/// // it. None of the other 62 chunks was read.
/// assert_eq!(cas.len() - blocks, 4);
/// // Truncating back gives the first file again.
/// assert_eq!(file::edit(&cas, profile, longer, 1000, &[])?, log);
/// # Ok::<(), covalence_cas_vfs::Error>(())
/// ```
///
/// Errors:
///
/// - [`Error::TooLarge`] if `size` is 2^63 or more.
/// - [`Error::Entry`] if a patch reaches past `size`.
/// - As [`read`] does for what it reads of `content`. What it does not read
///   it does not check: a chunk that the patches cover whole, and everything
///   under a node that it shares unread.
pub fn edit(
    cas: &dyn Cas,
    profile: Profile,
    content: Content,
    size: u64,
    patches: &[(u64, &[u8])],
) -> Result<Content, Error> {
    check_link(profile, content)?;
    ensure!(i64::try_from(size).is_ok(), TooLargeSnafu);
    // What the patches write, as disjoint runs: where patches overlap, the
    // later one has the bytes.
    let mut runs: BTreeMap<u64, (u64, &[u8])> = BTreeMap::new();
    for &(offset, data) in patches {
        let end = offset.checked_add(data.len() as u64);
        let end = end.filter(|&end| end <= size).context(EntrySnafu {
            reason: "a patch reaches past the end of the file",
        })?;
        if offset == end {
            continue;
        }
        // Cut this patch's range out of the runs before it.
        while let Some((&start, &(run_end, run))) = runs.range(..end).next_back()
            && run_end > offset
        {
            runs.remove(&start);
            if start < offset {
                runs.insert(start, (offset, &run[..(offset - start) as usize]));
            }
            if run_end > end {
                runs.insert(end, (run_end, &run[(end - start) as usize..]));
            }
        }
        runs.insert(offset, (end, data));
    }
    if size == content.size && runs.is_empty() {
        return Ok(content);
    }
    if size == 0 {
        // No byte of the old file is kept, so none of it is read.
        return store(cas, profile, b"");
    }
    let runs: Vec<Run> = runs
        .into_iter()
        .map(|(start, (end, data))| (start..end, data))
        .collect();
    // The ranges the runs cover, with runs that touch joined.
    let mut dirty: Vec<Range<u64>> = Vec::new();
    for (range, _) in &runs {
        match dirty.last_mut() {
            Some(last) if last.end == range.start => last.end = range.end,
            _ => dirty.push(range.clone()),
        }
    }
    let mut edit = Edit {
        cas,
        profile,
        old_height: profile.height(content.size),
        old: (content.link.cid(), content.size),
        runs,
        dirty,
        zeros: HashMap::new(),
    };
    let height = profile.height(size);
    // The old file's node where the new root is. If the index gets shorter,
    // that is the first node of the new root's level under the old root. If
    // it gets taller there is none, and the old root is met on the way down.
    let mut old = (edit.old_height >= height).then_some(edit.old);
    for level in (height + 1..=edit.old_height).rev() {
        let (link, total) = old.expect("an old node at each level above the new root");
        let node = load(cas, profile, link, level, total)?;
        let &(length, first) = node.children.first().expect("a checked node has a child");
        old = Some((first, length));
    }
    let link = FileLink::try_from(edit.node(height, 0, size, old)?)?;
    Ok(Content { link, size })
}

/// Bytes that an edit writes: a range of the new file, and the bytes.
type Run<'a> = (Range<u64>, &'a [u8]);

/// A file being edited: the old file, and what is written over the new one.
struct Edit<'a> {
    cas: &'a dyn Cas,
    profile: Profile,
    /// The height of the old file's index, and its root with its length.
    old_height: u32,
    old: Old,
    /// What the patches write, in offset order and disjoint.
    runs: Vec<Run<'a>>,
    /// The ranges the runs cover, sorted, disjoint and not touching.
    dirty: Vec<Range<u64>>,
    /// The nodes of new zero bytes built so far, by level and length.
    zeros: HashMap<(u32, u64), Cid<Bdasl>>,
}

/// A node of the old file: its link and the bytes it holds.
type Old = (Cid<Bdasl>, u64);

impl Edit<'_> {
    /// The merged range of patches that overlaps `range`, if any.
    fn touching(&self, range: &Range<u64>) -> Option<&Range<u64>> {
        let after = self.dirty.partition_point(|dirty| dirty.end <= range.start);
        self.dirty
            .get(after)
            .filter(|dirty| dirty.start < range.end)
    }

    /// Build the node of `level` that starts at byte `start` and holds `len`
    /// bytes of the new file, a chunk if `level` is 0. `old` is the old
    /// file's node at the same place, if it has one.
    fn node(
        &mut self,
        level: u32,
        start: u64,
        len: u64,
        old: Option<Old>,
    ) -> Result<Cid<Bdasl>, Error> {
        let range = start..start + len;
        let touched = self.touching(&range).is_some();
        // The same bytes as before: share the old node, unread.
        if let Some((link, old_len)) = old
            && old_len == len
            && !touched
        {
            return Ok(link);
        }
        // Past the end of the old file and unpatched: zeros, built once for
        // each shape.
        let zeros = start >= self.old.1 && !touched;
        if zeros && let Some(&link) = self.zeros.get(&(level, len)) {
            return Ok(link);
        }
        let link = if level == 0 {
            self.chunk(range, old)?
        } else {
            let span = self.profile.span(level - 1).expect("a level of the file");
            let children = match old {
                Some((link, total)) => load(self.cas, self.profile, link, level, total)?.children,
                None => Vec::new(),
            };
            let mut node = Node {
                children: Vec::new(),
            };
            for i in 0..len.div_ceil(span) {
                let below = match children.get(i as usize) {
                    Some(&(length, link)) => Some((link, length)),
                    // A file that got taller: its old root is the first node
                    // of its level.
                    None if start == 0 && i == 0 && level - 1 == self.old_height => Some(self.old),
                    None => None,
                };
                let length = span.min(len - i * span);
                let link = self.node(level - 1, start + i * span, length, below)?;
                node.children.push((length, link));
            }
            node.store(self.cas)?.1
        };
        if zeros {
            self.zeros.insert((level, len), link);
        }
        Ok(link)
    }

    /// Store the chunk that holds the bytes of `range` in the new file.
    fn chunk(&self, range: Range<u64>, old: Option<Old>) -> Result<Cid<Bdasl>, Error> {
        let len = (range.end - range.start) as usize;
        // The old bytes are needed unless the patches cover the chunk.
        let covered = self
            .touching(&range)
            .is_some_and(|dirty| dirty.start <= range.start && range.end <= dirty.end);
        let mut bytes = match old {
            Some((link, old_len)) if !covered && old_len > 0 => {
                chunk(self.cas, link, old_len)?.to_vec()
            }
            _ => Vec::new(),
        };
        bytes.resize(len, 0);
        // The runs that overlap the chunk follow one another from the first
        // that ends after the chunk's start.
        let first = self.runs.partition_point(|(run, _)| run.end <= range.start);
        for (run, data) in &self.runs[first..] {
            if run.start >= range.end {
                break;
            }
            let (from, to) = (run.start.max(range.start), run.end.min(range.end));
            let data = &data[(from - run.start) as usize..(to - run.start) as usize];
            bytes[(from - range.start) as usize..(to - range.start) as usize].copy_from_slice(data);
        }
        put(self.cas, Codec::Raw, bytes.into())
    }
}

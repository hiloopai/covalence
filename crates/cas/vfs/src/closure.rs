//! Links and closures: which blocks a tree or a delta needs.
//!
//! The outgoing links of a record are the links in its DRISL value, in the
//! order they are encoded; a raw block has none. Nothing here knows the tree
//! format, so the same walk serves trees, file indexes, change maps and
//! delta records.
//!
//! [`decode`] checks the block's CID and reads the typed record. [`shape`]
//! reports only its kind and typed strong links.
//!
//! - The closure of a tree's root is its directory nodes and, for each file,
//!   its index nodes and chunks.
//! - A delta record links to its change map, its basis and its result, so
//!   its closure holds both trees. What a replica that already has the basis
//!   needs is less: the record, and the closure of its change map, which is
//!   the map's nodes and what its entries link to. [`delta_transfer`] copies
//!   exactly that.
//!
//! ```
//! use covalence_cas_vfs::{Path, Profile, Tree, closure, diff};
//! use covalence_cas_memory::MemoryCas;
//! use covalence_cas_trait::Cas;
//!
//! let (a, b) = (MemoryCas::default().into_dyn(), MemoryCas::default().into_dyn());
//! let origin = Tree::empty(a.clone(), Profile::CANDIDATE)?.write(&Path::parse("x")?, b"1", false)?;
//! let edited = origin.write(&Path::parse("y")?, b"2", false)?;
//! let (cid, delta) = diff(&origin, &edited)?;
//!
//! // Host B has the origin, and gets only what the delta adds.
//! closure::copy(&*a, &*b, [origin.root()])?;
//! closure::delta_transfer(&*a, &*b, cid)?;
//! let replayed = Tree::open(b, Profile::CANDIDATE, origin.root()).apply(&delta)?;
//! assert_eq!(replayed.root(), edited.root());
//! # Ok::<(), covalence_cas_vfs::Error>(())
//! ```

use std::{
    collections::{BTreeMap, HashSet},
    vec,
};

use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid, Codec, Format, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::{OptionExt, ensure};

use crate::{
    Delta, Edit, Entry, Error, FileLink, HashMismatchSnafu, MalformedSnafu, Path, Profile,
    ProfileMismatchSnafu, UnsupportedSnafu, file, times::Stored,
};

const MAP_NODE_LIMIT: usize = 1024;

/// The outgoing links of block `cid` with content `bytes`, in encoding
/// order, with repeats: none for a raw block, and the links of the value for
/// a DRISL one.
///
/// This does not check the hash or the record kind. Use [`decode`] or
/// [`shape`] before treating links from untrusted bytes as strong edges.
///
/// Fails with [`Error::Malformed`] if a DRISL block does not decode, or if
/// `cid` or a link is not a BLAKE3 CID, which this format never writes.
pub fn links(cid: Cid<Bdasl>, bytes: &[u8]) -> Result<Vec<Cid<Bdasl>>, Error> {
    let malformed = |reason| MalformedSnafu { cid, reason };
    if cid.format() == Format::BLAKE3 {
        return Ok(Vec::new());
    }
    ensure!(
        cid.format() == Format::DRISL_BLAKE3,
        malformed("not a BLAKE3 CID")
    );
    let Ok(value) = Value::decode(bytes) else {
        return malformed("not DRISL").fail();
    };
    let links: Vec<_> = value.links().collect();
    let native =
        |link: &Cid<Bdasl>| [Format::BLAKE3, Format::DRISL_BLAKE3].contains(&link.format());
    ensure!(
        links.iter().all(native),
        malformed("a link is not a BLAKE3 CID")
    );
    Ok(links)
}

/// The kind of a block of this format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// A raw block: a chunk of a file, or a whole file of one block.
    Raw,
    /// A node of a map: of a directory, or of a change map.
    Map,
    /// A node of a file's index.
    Index,
    /// A delta record.
    Delta,
}

/// A link of a block, with the kind of block that it must name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Edge {
    /// The link.
    pub cid: Cid<Bdasl>,
    /// The kind of block the link must name, which the place of the link in
    /// its record fixes.
    pub kind: Kind,
}

/// A child of a directory or change-map branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MapChild {
    /// The least path key under the child.
    pub first_key: Path,
    /// The number of entries declared for the child.
    pub count: u64,
    /// The child's map node CID.
    pub cid: Cid<Bdasl>,
}

/// A child of a file index node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexChild {
    /// The number of file bytes declared for the child.
    pub length: u64,
    /// The link to the raw chunk or nested index node.
    pub link: FileLink,
}

/// The data held by a block of this format.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Record<'a> {
    /// A raw file chunk or a one-block file.
    Raw(&'a [u8]),
    /// Map entries in key order. `None` marks a deletion in a change map.
    MapLeaf(Vec<(Path, Option<Entry>)>),
    /// A timestamp profile leaf. Directory-time keys are returned as directory paths.
    TimedMapLeaf(Vec<(Path, Edit)>),
    /// Map children in first-key order.
    MapBranch(Vec<MapChild>),
    /// File index children in file order.
    Index(Vec<IndexChild>),
    /// A delta record.
    Delta(Delta),
}

/// A block checked against its CID and decoded under a filesystem profile.
#[derive(Debug)]
pub struct DecodedBlock<'a>(Record<'a>);

impl<'a> DecodedBlock<'a> {
    /// The typed contents of the block.
    pub fn record(&self) -> &Record<'a> {
        &self.0
    }

    /// The block kind to match against incoming links.
    pub fn kind(&self) -> Kind {
        match self.0 {
            Record::Raw(_) => Kind::Raw,
            Record::MapLeaf(_) | Record::TimedMapLeaf(_) | Record::MapBranch(_) => Kind::Map,
            Record::Index(_) => Kind::Index,
            Record::Delta(_) => Kind::Delta,
        }
    }

    /// The strong links in encoding order, with repeats and expected kinds.
    pub fn strong_links(&self) -> Vec<Edge> {
        let map = |cid| Edge {
            cid,
            kind: Kind::Map,
        };
        let file = |link: FileLink| Edge {
            cid: link.cid(),
            kind: match link {
                FileLink::Flat(_) => Kind::Raw,
                FileLink::Manifest(_) => Kind::Index,
            },
        };
        let entry_link = |entry: &Entry| match entry {
            Entry::File { content, .. } => Some(file(content.link)),
            Entry::Directory { root } => Some(map(*root)),
            Entry::Symlink { .. } => None,
        };
        match &self.0 {
            Record::Raw(_) => Vec::new(),
            Record::MapLeaf(entries) => entries
                .iter()
                .filter_map(|(_, entry)| entry.as_ref().and_then(entry_link))
                .collect(),
            Record::TimedMapLeaf(entries) => entries
                .iter()
                .filter_map(|(_, edit)| match edit {
                    Edit::Set(entry) | Edit::SetTimed(entry, _) | Edit::SetWorker(entry, ..) => {
                        entry_link(entry)
                    }
                    _ => None,
                })
                .collect(),
            Record::MapBranch(children) => children.iter().map(|child| map(child.cid)).collect(),
            Record::Index(children) => children.iter().map(|child| file(child.link)).collect(),
            Record::Delta(delta) => [delta.changes, delta.basis, delta.result].map(map).into(),
        }
    }
}

/// Check `bytes` against `cid` and decode one block under `profile`.
///
/// Pass `None` to infer the kind or `Some(kind)` to also check the kind
/// declared by the caller or an incoming link.
///
/// This checks the block's hash, record framing, and local constraints,
/// including whether an index could occur in a file within the size limit.
/// It does not read link targets, check canonical map cuts, distinguish a
/// directory from a change map, check file lengths against entries, or
/// establish replay. Use [`crate::Tree::verify`] and [`crate::apply`] to
/// check the corresponding trees and deltas in context.
///
/// - [`Error::HashMismatch`] if bytes do not hash to a supported CID, before
///   parsing the record.
/// - [`Error::Unsupported`] for an unknown `$type` when inferring the kind
///   or expecting an index or delta, or an admitted delta kind with an
///   unknown profile ID.
/// - [`Error::ProfileMismatch`] for a delta record of another profile of
///   this family than `profile`.
/// - [`Error::Malformed`] for an invalid record, the wrong expected kind, or
///   a CID or link that is not raw or DRISL BLAKE3 as required.
///
/// ```
/// use covalence_cas_vfs::{Path, Profile, Tree, closure::{self, Edge, Kind}};
/// use covalence_cas_memory::MemoryCas;
/// use covalence_cas_trait::{Cas, Get};
///
/// let (cas, profile) = (MemoryCas::default().into_dyn(), Profile::CANDIDATE);
/// let tree = Tree::empty(cas.clone(), profile)?
///     .write(&Path::parse("file")?, b"bytes", false)?
///     .make_directory(&Path::parse("dir")?)?;
/// let root = cas.get(&tree.root().into())?.unwrap();
/// let decoded = closure::decode(profile, Some(Kind::Map), tree.root(), &root)?;
/// let dir = tree.subtree(&Path::parse("dir")?)?.root();
/// let file = tree.content(&Path::parse("file")?)?.link.cid();
/// assert_eq!(decoded.strong_links(), [
///     Edge { cid: dir, kind: Kind::Map }, Edge { cid: file, kind: Kind::Raw },
/// ]);
/// # Ok::<(), covalence_cas_vfs::Error>(())
/// ```
pub fn decode(
    profile: Profile,
    expected_kind: Option<Kind>,
    cid: Cid<Bdasl>,
    bytes: &[u8],
) -> Result<DecodedBlock<'_>, Error> {
    let malformed = |reason| MalformedSnafu { cid, reason };
    let codec = match cid.format() {
        Format::BLAKE3 => Codec::Raw,
        Format::DRISL_BLAKE3 => Codec::Drisl,
        _ => return malformed("not a BLAKE3 CID").fail(),
    };
    ensure!(
        Cid::<Bdasl>::of(codec, HashFn::Blake3, bytes) == cid,
        HashMismatchSnafu { cid }
    );
    let record = match codec {
        Codec::Raw => {
            check_kind(cid, expected_kind, Kind::Raw)?;
            ensure!(
                bytes.len() as u64 <= profile.chunk_size(),
                malformed("a raw block exceeds the profile chunk size")
            );
            Record::Raw(bytes)
        }
        Codec::Drisl if expected_kind == Some(Kind::Raw) => {
            return malformed("a block of the wrong kind").fail();
        }
        Codec::Drisl => structured(profile, expected_kind, cid, bytes)?,
    };
    Ok(DecodedBlock(record))
}

fn check_kind(cid: Cid<Bdasl>, expected: Option<Kind>, found: Kind) -> Result<(), Error> {
    ensure!(
        expected.is_none_or(|kind| kind == found),
        MalformedSnafu {
            cid,
            reason: "a block of the wrong kind",
        }
    );
    Ok(())
}

/// Check one block and report its kind and strong links, as in [`decode`].
pub fn shape(profile: Profile, cid: Cid<Bdasl>, bytes: &[u8]) -> Result<(Kind, Vec<Edge>), Error> {
    let decoded = decode(profile, None, cid, bytes)?;
    Ok((decoded.kind(), decoded.strong_links()))
}

fn structured(
    profile: Profile,
    expected_kind: Option<Kind>,
    cid: Cid<Bdasl>,
    bytes: &[u8],
) -> Result<Record<'_>, Error> {
    let malformed = |reason| MalformedSnafu { cid, reason };
    let record = match Value::decode(bytes) {
        Ok(Value::Map(record)) => record,
        Ok(_) => return malformed("a DRISL value that is not a record").fail(),
        Err(_) => return malformed("not DRISL").fail(),
    };
    match record.get("$type") {
        Some(Value::String(kind)) if kind == "vc.cov.fs.x1.file" => {
            check_kind(cid, expected_kind, Kind::Index)?;
            let children = file::index_children(profile, cid, record)?
                .into_iter()
                .map(|(length, link)| {
                    Ok(IndexChild {
                        length,
                        link: FileLink::try_from(link)?,
                    })
                })
                .collect::<Result<_, Error>>()?;
            Ok(Record::Index(children))
        }
        Some(Value::String(kind))
            if matches!(
                kind.as_str(),
                crate::delta::TYPE | crate::delta::TIMESTAMP_TYPE | crate::delta::WORKER_TYPE
            ) =>
        {
            check_kind(cid, expected_kind, Kind::Delta)?;
            let delta = Delta::from_record(cid, record)?;
            ensure!(
                delta.profile == profile,
                ProfileMismatchSnafu {
                    expected: profile,
                    found: delta.profile,
                }
            );
            Ok(Record::Delta(delta))
        }
        Some(Value::String(kind)) if kind == "vc.cov.prolly.branch" => {
            check_kind(cid, expected_kind, Kind::Map)?;
            let items = items(record, "children").context(malformed("not a map branch"))?;
            let mut keys = Vec::with_capacity(items.len());
            let children = items
                .iter()
                .map(|item| match item {
                    Value::List(fields) => match &fields[..] {
                        [
                            Value::Bytes(key),
                            Value::Integer(count @ 1..),
                            Value::Link(link),
                        ] if link.format() == Format::DRISL_BLAKE3 => {
                            keys.push(key);
                            Some(MapChild {
                                first_key: path_key(profile, key)?.0,
                                count: count.unsigned_abs(),
                                cid: *link,
                            })
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
                .context(malformed(
                    "a map branch child is not [path key, count, link]",
                ))?;
            ensure!(
                !children.is_empty(),
                malformed("a map branch without children")
            );
            ensure!(
                keys.is_sorted_by(|left, right| left < right),
                malformed("a map node's keys are not in order")
            );
            children
                .iter()
                .try_fold(0u64, |sum, child| sum.checked_add(child.count))
                .context(malformed("a map branch's total entry count overflows"))?;
            Ok(Record::MapBranch(children))
        }
        Some(Value::String(kind)) if kind == "vc.cov.prolly.leaf" => {
            check_kind(cid, expected_kind, Kind::Map)?;
            let items = items(record, "entries").context(malformed("not a map leaf"))?;
            let mut entries = Vec::with_capacity(items.len());
            let mut previous: Option<&Bytes> = None;
            for item in &items {
                let Value::List(fields) = item else {
                    return malformed("a map leaf entry is not a list").fail();
                };
                let [Value::Bytes(key), value] = &fields[..] else {
                    return malformed("a map leaf entry is not [key, value]").fail();
                };
                ensure!(
                    previous.is_none_or(|prior| prior < key),
                    malformed("a map node's keys are not in order")
                );
                previous = Some(key);
                let (path, metadata) = path_key(profile, key)
                    .context(malformed("a map leaf key is not a path key"))?;
                let entry = match value {
                    Value::Null if !metadata => Edit::Remove,
                    value => {
                        Edit::from_stored(Stored::from_value(profile, metadata, value).map_err(
                            |_| malformed("a map leaf value is neither null nor an entry").build(),
                        )?)
                    }
                };
                entries.push((path, entry));
            }
            if profile.has_timestamps() {
                Ok(Record::TimedMapLeaf(entries))
            } else {
                Ok(Record::MapLeaf(
                    entries
                        .into_iter()
                        .map(|(path, edit)| (path, edit.into_entry()))
                        .collect(),
                ))
            }
        }
        Some(Value::String(_)) if expected_kind == Some(Kind::Map) => {
            malformed("a block of the wrong kind").fail()
        }
        Some(Value::String(found)) => UnsupportedSnafu {
            what: "record type",
            found,
        }
        .fail(),
        _ => malformed("a record without a `$type`").fail(),
    }
}

/// Whether `key` is the key of a path below the root: what a key of a
/// directory or of a change map is.
fn path_key(profile: Profile, key: &Bytes) -> Option<(Path, bool)> {
    Path::from_change_key(key.clone(), profile).ok()
}

/// The list under `field` of a map node's record, if the record has that
/// field and no other but `$type`.
fn items(mut record: BTreeMap<String, Value>, field: &str) -> Option<Vec<Value>> {
    match record.remove(field) {
        Some(Value::List(items)) if record.len() == 1 && items.len() <= MAP_NODE_LIMIT => {
            Some(items)
        }
        _ => None,
    }
}

/// The blocks reachable from some roots, each once, with their bytes; see
/// [`walk`].
///
/// It yields an error, then stops, if a block is missing or malformed.
pub struct Walk<'a, F> {
    cas: &'a dyn Cas,
    skip: F,
    seen: HashSet<Cid<Bdasl>>,
    pending: Vec<Cid<Bdasl>>,
}

/// Walk the blocks reachable from `roots` on `cas`: each block once, where
/// it is first reached, going depth first through the links of each block in
/// encoding order.
///
/// A block comes after a block that links to it, or is a root. It can come
/// before another block that links to it, when it was first reached some
/// other way.
///
/// A block for which `skip` returns `true` is neither yielded nor read, and
/// nothing is reached through it. Pass `|_| false` for the whole closure.
/// Each block is checked to hash to its CID. The walk holds the set of CIDs
/// it has seen and one block at a time.
pub fn walk<'a, F: FnMut(&Cid<Bdasl>) -> bool>(
    cas: &'a dyn Cas,
    roots: impl IntoIterator<Item = Cid<Bdasl>>,
    skip: F,
) -> Walk<'a, F> {
    let mut pending: Vec<_> = roots.into_iter().collect();
    pending.reverse();
    Walk {
        cas,
        skip,
        seen: HashSet::new(),
        pending,
    }
}

impl<F: FnMut(&Cid<Bdasl>) -> bool> Walk<'_, F> {
    fn advance(&mut self) -> Result<Option<(Cid<Bdasl>, Bytes)>, Error> {
        while let Some(cid) = self.pending.pop() {
            if !self.seen.insert(cid) || (self.skip)(&cid) {
                continue;
            }
            let bytes = file::block(self.cas, cid)?;
            let links = links(cid, &bytes)?;
            self.pending.extend(links.into_iter().rev());
            return Ok(Some((cid, bytes)));
        }
        Ok(None)
    }
}

impl<F: FnMut(&Cid<Bdasl>) -> bool> Iterator for Walk<'_, F> {
    type Item = Result<(Cid<Bdasl>, Bytes), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.advance()
            .inspect_err(|_| self.pending.clear())
            .transpose()
    }
}

/// What a [`copy`] moved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Copied {
    /// The number of blocks stored on the target.
    pub blocks: u64,
    /// Their total length in bytes.
    pub bytes: u64,
}

/// Copy the blocks reachable from `roots` from `from` to `to`, storing each
/// block `to` lacks.
///
/// - A raw block that `to` has is skipped: it links to nothing.
/// - A record that `to` has is not taken on trust. It is read from `to`,
///   and what it links to is visited all the same. A store finds bytes by
///   their hash, whatever codec they were stored under, so having a record's
///   bytes does not show that what the record links to was ever stored: the
///   same bytes may have arrived as the content of a file.
/// - A block is stored only after every block it links to, so a copy that
///   fails or is cut short leaves no block on `to` that the copy stored
///   without what is under it, and can be run again.
///
/// So after a copy `to` holds the whole closure of `roots`, whatever it held
/// before. The cost is one read for every record under `roots`, from `to`
/// where it has them, and one presence check for every raw block. The
/// records on the way from a root to the block being visited are held in
/// memory, with the set of CIDs seen.
///
/// Fails with [`Error::Missing`] if a block that `to` lacks is missing from
/// `from` too.
pub fn copy(
    from: &dyn Cas,
    to: &dyn Cas,
    roots: impl IntoIterator<Item = Cid<Bdasl>>,
) -> Result<Copied, Error> {
    /// A record being visited: its bytes if they are still to be stored, and
    /// its links left to visit.
    struct Open {
        cid: Cid<Bdasl>,
        store: Option<Bytes>,
        links: vec::IntoIter<Cid<Bdasl>>,
    }
    let mut copied = Copied::default();
    let mut put = |codec, bytes: Bytes| {
        copied.blocks += 1;
        copied.bytes += bytes.len() as u64;
        file::put(to, codec, bytes).map(drop)
    };
    let mut seen = HashSet::new();
    let mut open: Vec<Open> = Vec::new();
    for root in roots {
        let mut next = Some(root);
        loop {
            if let Some(cid) = next.take()
                && seen.insert(cid)
            {
                let present = to.has(&cid.into())?;
                if cid.format() == Format::BLAKE3 {
                    if !present {
                        put(Codec::Raw, file::block(from, cid)?)?;
                    }
                } else {
                    let bytes = file::block(if present { to } else { from }, cid)?;
                    let links = links(cid, &bytes)?.into_iter();
                    let store = (!present).then_some(bytes);
                    open.push(Open { cid, store, links });
                }
            }
            let Some(record) = open.last_mut() else {
                break;
            };
            next = record.links.next();
            if next.is_none() {
                let record = open.pop().expect("a record is open");
                if let Some(bytes) = record.store {
                    let codec = Codec::from_code(record.cid.codec());
                    put(codec.expect("a BDASL CID is raw or DRISL"), bytes)?;
                }
            }
        }
    }
    Ok(copied)
}

/// Copy what a replica that has a delta's basis needs to replay it: the
/// change map of the delta record `delta`, what the entries in the map link
/// to, and then the record. The basis and the result are not walked.
///
/// Blocks `to` already has are not stored again, as in [`copy`], so files and
/// directories that the result shares with the basis are not sent again.
///
/// Until the replica replays the delta it holds the record without the
/// result the record links to. To send a whole result later, copy its root,
/// not the record.
pub fn delta_transfer(from: &dyn Cas, to: &dyn Cas, delta: Cid<Bdasl>) -> Result<Copied, Error> {
    let record = Delta::load(from, delta)?;
    let mut copied = copy(from, to, [record.changes])?;
    if !to.has(&delta.into())? {
        let bytes = file::block(from, delta)?;
        copied.blocks += 1;
        copied.bytes += bytes.len() as u64;
        file::put(to, Codec::Drisl, bytes)?;
    }
    Ok(copied)
}

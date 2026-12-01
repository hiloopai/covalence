#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

use std::{num::NonZeroU64, ops::Bound, sync::Arc};

use covalence_cas_prolly::{Edit, Map, NodeEncoder};
use covalence_cas_trait::{Cas, GetExt, map};
use covalence_lib_cid::{Bdasl, Cid, Codec, Format, HashFn, O256};
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;

pub mod assembly;
pub mod citation;
#[cfg(feature = "retention")]
mod domain;
mod history;
mod merge;
pub mod plan;
mod policy;
#[cfg(feature = "retention")]
mod retention;
mod shared;
#[cfg(feature = "retention")]
pub use domain::{ClaimKind, DomainServer, Published};
pub use history::{Admission, Commit, Limits};
pub use merge::{AliasRemap, Conflict, MergeKey, MergeLimits, MergeResult, Pending};
pub use policy::{MergeRule, PolicyMap};
#[cfg(feature = "retention")]
pub use retention::RetainError;
pub use shared::{Attached, GroupStore, SharedHead};

const PROFILE: &str = "vc.cov.object-index.v1";
const RELATION_PROFILE: &str = "vc.cov.object-index.v2";

/// A stable 256-bit identity assigned to a mutable object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ObjectId(pub O256);

/// A stable 256-bit identity assigned to a numbering domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DomainId(pub O256);

/// Errors reading or editing one object-index snapshot.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// A checked CAS read or a write failed.
    #[snafu(context(false), display("{source}"))]
    Store {
        /// The store failure.
        source: covalence_cas_trait::Error,
    },
    /// An index node was unavailable or invalid, or an edit failed.
    #[snafu(context(false), display("{source}"))]
    Map {
        /// The Prolly map failure.
        source: covalence_cas_prolly::Error,
    },
    /// DASL encoding or decoding failed.
    #[snafu(context(false), display("{source}"))]
    Codec {
        /// The DASL failure.
        source: covalence_lib_dasl::Error,
    },
    /// A named descriptor or content block was unavailable.
    #[snafu(display("missing object-index block {cid}"))]
    MissingBlock {
        /// The missing CID.
        cid: Cid<Bdasl>,
    },
    /// A descriptor or row read from the store violates the index profile.
    #[snafu(display("invalid object-index record"))]
    InvalidRecord,
    /// The CAS wrote bytes under a different multihash.
    #[snafu(display("store returned a different multihash"))]
    Rekeyed,
    /// The requested object does not have an entry in this version.
    #[snafu(display("object {id:?} is absent from this snapshot"))]
    UnknownObject {
        /// The object being attached.
        id: ObjectId,
    },
    /// This domain has allocated the largest representable number.
    #[snafu(display("domain has exhausted its local numbers"))]
    Exhausted,
    /// The domain's stored counter is below a number that it already binds.
    ///
    /// Only a damaged or foreign index has such rows, and
    /// [`ObjectIndex::admit_history`] rejects it. Numbering from that counter
    /// would reuse a bound number, so nothing is numbered in the domain.
    #[snafu(display("domain counter {counter} is below its bound number {bound}"))]
    InconsistentCounter {
        /// The domain whose rows disagree.
        domain: DomainId,
        /// The stored counter: the highest number allocated, or zero.
        counter: u64,
        /// The lowest bound number above the counter.
        bound: NonZeroU64,
    },
    /// An ordered commit header does not conform to its profile.
    #[snafu(display("invalid generalized commit record"))]
    InvalidCommit,
    /// Admission ran out of its checked-block, byte or index-row budget.
    #[snafu(display("object history exceeds its admission budget"))]
    AdmissionBudget,
    /// The policy descriptor or a rule used by the merge is invalid.
    #[snafu(display("invalid object merge policy"))]
    InvalidPolicy,
    /// The requested base is not an ancestor of both input commits.
    #[snafu(display("merge base is not a common ancestor"))]
    NotCommonBase,
    /// A base or parent is a draft merge with unresolved rows.
    #[snafu(display("resolve the input merge draft before merging it"))]
    UnresolvedMerge,
    /// The merge exceeded its history or changed-row limit.
    #[snafu(display("object merge exceeds its work budget"))]
    MergeBudget,
    /// A group commit failed before this attachment was acknowledged.
    ///
    /// Nothing in the group was published. Retrying may assign another number.
    #[snafu(display("group commit failed before acknowledgment"))]
    Aborted,
}

fn store(cas: &dyn Cas, value: &Value) -> Result<Cid<Bdasl>, Error> {
    store_with(cas, value, &Value::encode)
}

fn store_with(
    cas: &dyn Cas,
    value: &Value,
    encoder: &NodeEncoder<'_>,
) -> Result<Cid<Bdasl>, Error> {
    let bytes = encoder(value)?;
    Value::decode_with_profile(&bytes, DecodeProfile::Bdasl)?;
    let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
    if !cas.put(bytes.into())?.same_multihash(&cid.into()) {
        return Err(Error::Rekeyed);
    }
    Ok(cid)
}

#[cfg(test)]
mod tests {
    use covalence_cas_memory::MemoryCas;

    use super::*;

    #[test]
    fn custom_encoder_cannot_store_malformed_drisl() {
        let cas = MemoryCas::default();
        let bytes = [0x18, 0x00]; // Nonminimal encoding of zero.
        assert!(matches!(
            store_with(&cas, &Value::Null, &|_| Ok(bytes.to_vec())),
            Err(Error::Codec {
                source: covalence_lib_dasl::Error::Malformed { .. }
            })
        ));
        let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
        assert!(!cas.has(&cid.into()).unwrap());
    }
}

fn load(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Value, Error> {
    if cid.format() != Format::DRISL_BLAKE3 {
        return Err(Error::InvalidRecord);
    }
    load_content(cas, cid)
}

fn load_content(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Value, Error> {
    let fact = cas
        .get_fact(&cid.into())?
        .ok_or(Error::MissingBlock { cid })?;
    Ok(Value::from_fact(&fact)?)
}

fn link(value: Value) -> Result<Cid<Bdasl>, Error> {
    match value {
        Value::Link(cid) if cid.format() == Format::DRISL_BLAKE3 => Ok(cid),
        _ => Err(Error::InvalidRecord),
    }
}

fn is_content_format(format: Format) -> bool {
    matches!(
        format,
        Format::BLAKE3 | Format::DRISL_BLAKE3 | Format::SHA2_256 | Format::DRISL_SHA256
    )
}

fn content_link(value: Value) -> Result<Cid<Bdasl>, Error> {
    match value {
        Value::Link(cid) if is_content_format(cid.format()) => Ok(cid),
        _ => Err(Error::InvalidRecord),
    }
}

fn key(domain: DomainId, tag: u8, suffix: &[u8]) -> Bytes {
    let mut bytes = Vec::with_capacity(33 + suffix.len());
    bytes.extend_from_slice(domain.0.as_bytes());
    bytes.push(tag);
    bytes.extend_from_slice(suffix);
    bytes.into()
}

fn number(value: Value) -> Result<NonZeroU64, Error> {
    let Value::Bytes(bytes) = value else {
        return Err(Error::InvalidRecord);
    };
    let array = bytes
        .as_ref()
        .try_into()
        .map_err(|_| Error::InvalidRecord)?;
    NonZeroU64::new(u64::from_be_bytes(array)).ok_or(Error::InvalidRecord)
}

fn encode_number(slot: NonZeroU64) -> Value {
    Value::Bytes(slot.get().to_be_bytes().to_vec().into())
}

fn relation_key(from: ObjectId, to: ObjectId) -> Bytes {
    let mut key = Vec::with_capacity(64);
    key.extend_from_slice(from.0.as_bytes());
    key.extend_from_slice(to.0.as_bytes());
    key.into()
}

/// An immutable snapshot of mutable object bindings and scoped local numbers.
#[derive(Clone)]
pub struct ObjectIndex {
    cas: Arc<dyn Cas>,
    objects: Map,
    names: Map,
    relations: Option<Map>,
    root: Cid<Bdasl>,
}

impl ObjectIndex {
    /// Store an empty snapshot.
    pub fn empty(cas: Arc<dyn Cas>) -> Result<Self, Error> {
        Self::empty_with(cas, &Value::encode)
    }

    fn empty_with(cas: Arc<dyn Cas>, encoder: &NodeEncoder<'_>) -> Result<Self, Error> {
        let root = Map::build_with_encoder(cas.clone(), [], encoder)?.root();
        let empty = Map::open_read_through(cas.clone(), root);
        Self::snapshot_with(cas, empty.clone(), empty, None, encoder)
    }

    /// Check the version descriptor and open its maps for checked, lazy reads.
    pub fn open(cas: Arc<dyn Cas>, root: Cid<Bdasl>) -> Result<Self, Error> {
        let Value::Map(mut record) = load(cas.as_ref(), root)? else {
            return Err(Error::InvalidRecord);
        };
        let relations = match (record.remove("$type"), record.len()) {
            (Some(Value::String(profile)), 2) if profile == PROFILE => None,
            (Some(Value::String(profile)), 3) if profile == RELATION_PROFILE => {
                let root = link(record.remove("relations").ok_or(Error::InvalidRecord)?)?;
                let relations = Map::open_read_through(cas.clone(), root);
                if relations.is_empty() {
                    return Err(Error::InvalidRecord);
                }
                Some(relations)
            }
            _ => return Err(Error::InvalidRecord),
        };
        let objects = link(record.remove("objects").ok_or(Error::InvalidRecord)?)?;
        let names = link(record.remove("names").ok_or(Error::InvalidRecord)?)?;
        Ok(Self {
            objects: Map::open_read_through(cas.clone(), objects),
            names: Map::open_read_through(cas.clone(), names),
            relations,
            cas,
            root,
        })
    }

    fn snapshot(
        cas: Arc<dyn Cas>,
        objects: Map,
        names: Map,
        relations: Option<Map>,
    ) -> Result<Self, Error> {
        Self::snapshot_with(cas, objects, names, relations, &Value::encode)
    }

    fn snapshot_with(
        cas: Arc<dyn Cas>,
        objects: Map,
        names: Map,
        relations: Option<Map>,
        encoder: &NodeEncoder<'_>,
    ) -> Result<Self, Error> {
        let relations = relations.filter(|map| !map.is_empty());
        let profile = if relations.is_some() {
            RELATION_PROFILE
        } else {
            PROFILE
        };
        let Value::Map(mut record) = map([
            ("$type", Value::String(profile.into())),
            ("objects", Value::Link(objects.root())),
            ("names", Value::Link(names.root())),
        ]) else {
            unreachable!()
        };
        if let Some(relations) = &relations {
            record.insert("relations".into(), Value::Link(relations.root()));
        }
        let root = store_with(cas.as_ref(), &Value::Map(record), encoder)?;
        // A locally built map may cache nodes without consulting backing.
        let relations = relations.map(|map| Map::open_read_through(cas.clone(), map.root()));
        Ok(Self {
            cas,
            objects,
            names,
            relations,
            root,
        })
    }

    /// The version descriptor binding the object and local-number maps together.
    pub fn root(&self) -> Cid<Bdasl> {
        self.root
    }

    /// The primary Prolly map root from 32-byte object IDs to content links.
    pub fn objects_root(&self) -> Cid<Bdasl> {
        self.objects.root()
    }

    /// Store a value and return the successor in which the object names that value.
    pub fn put(&self, id: ObjectId, value: &Value) -> Result<Self, Error> {
        let cid = store(self.cas.as_ref(), value)?;
        self.bind_content(id, cid)
    }

    fn bind_content(&self, id: ObjectId, cid: Cid<Bdasl>) -> Result<Self, Error> {
        self.bind_content_with(id, cid, &Value::encode)
    }

    fn bind_content_with(
        &self,
        id: ObjectId,
        cid: Cid<Bdasl>,
        encoder: &NodeEncoder<'_>,
    ) -> Result<Self, Error> {
        let objects = self.objects.apply_with_encoder(
            [Edit::Insert(
                Bytes::copy_from_slice(id.0.as_bytes()),
                Value::Link(cid),
            )],
            encoder,
        )?;
        Self::snapshot_with(
            self.cas.clone(),
            objects,
            self.names.clone(),
            self.relations.clone(),
            encoder,
        )
    }

    /// Set the value of a directed relation keyed by two object IDs.
    ///
    /// Endpoints are identities, not local aliases; they need not be bound in this index.
    pub fn put_relation(&self, from: ObjectId, to: ObjectId, value: &Value) -> Result<Self, Error> {
        let cid = store(self.cas.as_ref(), value)?;
        let relations = match &self.relations {
            Some(relations) => relations.insert(relation_key(from, to), Value::Link(cid))?,
            None => Map::build(
                self.cas.clone(),
                [(relation_key(from, to), Value::Link(cid))],
            )?,
        };
        Self::snapshot(
            self.cas.clone(),
            self.objects.clone(),
            self.names.clone(),
            Some(relations),
        )
    }

    /// Return the checked value for an ordered pair, or absence for an unbound pair.
    pub fn relation(&self, from: ObjectId, to: ObjectId) -> Result<Option<Value>, Error> {
        let Some(relations) = &self.relations else {
            return Ok(None);
        };
        relations
            .get(&relation_key(from, to))?
            .map(|value| load(self.cas.as_ref(), link(value)?))
            .transpose()
    }

    /// Remove a directed relation, leaving either endpoint and its aliases untouched.
    pub fn remove_relation(&self, from: ObjectId, to: ObjectId) -> Result<Self, Error> {
        let Some(relations) = &self.relations else {
            return Ok(self.clone());
        };
        let relations = relations.remove(relation_key(from, to))?;
        Self::snapshot(
            self.cas.clone(),
            self.objects.clone(),
            self.names.clone(),
            Some(relations),
        )
    }

    /// Return the immutable content CID bound to an object in this version.
    pub fn content_cid(&self, id: ObjectId) -> Result<Option<Cid<Bdasl>>, Error> {
        self.objects
            .get(id.0.as_bytes())?
            .map(content_link)
            .transpose()
    }

    /// Read the checked value at this version, returning absence for an unbound ID.
    ///
    /// A raw binding is returned as a byte-string value.
    pub fn get(&self, id: ObjectId) -> Result<Option<Value>, Error> {
        self.content_cid(id)?
            .map(|cid| load_content(self.cas.as_ref(), cid))
            .transpose()
    }

    fn reverse(&self, domain: DomainId, id: ObjectId) -> Result<Option<NonZeroU64>, Error> {
        self.names
            .get(&key(domain, 2, id.0.as_bytes()))?
            .map(number)
            .transpose()
    }

    fn forward(&self, domain: DomainId, slot: NonZeroU64) -> Result<Option<ObjectId>, Error> {
        let Some(value) = self.names.get(&key(domain, 1, &slot.get().to_be_bytes()))? else {
            return Ok(None);
        };
        let Value::Bytes(bytes) = value else {
            return Err(Error::InvalidRecord);
        };
        let raw = bytes
            .as_ref()
            .try_into()
            .map_err(|_| Error::InvalidRecord)?;
        Ok(Some(ObjectId(O256::from_array(raw))))
    }

    /// Look up a local number and check its reciprocal binding in this snapshot.
    pub fn identify(&self, domain: DomainId, slot: NonZeroU64) -> Result<Option<ObjectId>, Error> {
        let Some(id) = self.forward(domain, slot)? else {
            return Ok(None);
        };
        if self.reverse(domain, id)? != Some(slot) {
            return Err(Error::InvalidRecord);
        }
        Ok(Some(id))
    }

    /// Find an object's current number in a domain and check the reciprocal binding.
    pub fn slot_for(&self, domain: DomainId, id: ObjectId) -> Result<Option<NonZeroU64>, Error> {
        let Some(slot) = self.reverse(domain, id)? else {
            return Ok(None);
        };
        if self.forward(domain, slot)? != Some(id) {
            return Err(Error::InvalidRecord);
        }
        Ok(Some(slot))
    }

    /// Assign an existing object its first number in this domain, or return its existing one.
    ///
    /// Errors:
    ///
    /// - [`Error::UnknownObject`] if this snapshot does not bind the object.
    /// - [`Error::InvalidRecord`] if the object's number rows disagree.
    /// - [`Error::InconsistentCounter`] if the domain binds a number above its
    ///   counter. Nothing is numbered in such a domain.
    /// - [`Error::Exhausted`] if the domain has no numbers left.
    pub fn attach(&self, domain: DomainId, id: ObjectId) -> Result<(Self, NonZeroU64), Error> {
        self.attach_with(domain, id, &Value::encode, || Ok(()))
    }

    fn attach_with<E: From<Error>>(
        &self,
        domain: DomainId,
        id: ObjectId,
        encoder: &NodeEncoder<'_>,
        before_insert: impl FnOnce() -> Result<(), E>,
    ) -> Result<(Self, NonZeroU64), E> {
        self.content_cid(id)?.ok_or(Error::UnknownObject { id })?;
        if let Some(slot) = self.slot_for(domain, id)? {
            return Ok((self.clone(), slot));
        }
        let slot = self
            .counter(domain)?
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(Error::Exhausted)?;
        before_insert()?;
        let cursor_key = key(domain, 0, &[]);
        let slot_key = key(domain, 1, &slot.get().to_be_bytes());
        let names = self
            .names
            .apply_with_encoder(
                [
                    Edit::Insert(cursor_key, encode_number(slot)),
                    Edit::Insert(
                        slot_key,
                        Value::Bytes(Bytes::copy_from_slice(id.0.as_bytes())),
                    ),
                    Edit::Insert(key(domain, 2, id.0.as_bytes()), encode_number(slot)),
                ],
                encoder,
            )
            .map_err(Error::from)?;
        Ok((
            Self::snapshot_with(
                self.cas.clone(),
                self.objects.clone(),
                names,
                self.relations.clone(),
                encoder,
            )?,
            slot,
        ))
    }

    /// Resolve a scoped number to its object and checked value at this version.
    pub fn resolve(
        &self,
        domain: DomainId,
        slot: NonZeroU64,
    ) -> Result<Option<(ObjectId, Value)>, Error> {
        let Some(id) = self.identify(domain, slot)? else {
            return Ok(None);
        };
        let value = self.get(id)?.ok_or(Error::InvalidRecord)?;
        Ok(Some((id, value)))
    }
    /// The highest number allocated in a domain, or zero.
    fn cursor(&self, domain: DomainId) -> Result<u64, Error> {
        Ok(self
            .names
            .get(&key(domain, 0, &[]))?
            .map(number)
            .transpose()?
            .map_or(0, NonZeroU64::get))
    }

    /// The domain's counter, after checking that it binds no higher number.
    ///
    /// Reads the counter row and one bounded range of number rows. Fails with
    /// [`Error::InconsistentCounter`] if a number above the counter is bound.
    fn counter(&self, domain: DomainId) -> Result<u64, Error> {
        let counter = self.cursor(domain)?;
        if let Some(from) = counter.checked_add(1).and_then(NonZeroU64::new)
            && let Some(bound) = self.lowest_bound(domain, from, NonZeroU64::MAX)?
        {
            return Err(Error::InconsistentCounter {
                domain,
                counter,
                bound,
            });
        }
        Ok(counter)
    }

    /// The lowest number from `from` through `to` that the domain binds.
    fn lowest_bound(
        &self,
        domain: DomainId,
        from: NonZeroU64,
        to: NonZeroU64,
    ) -> Result<Option<NonZeroU64>, Error> {
        let start = key(domain, 1, &from.get().to_be_bytes());
        let end = key(domain, 1, &to.get().to_be_bytes());
        let bounds = (Bound::Included(&start[..]), Bound::Included(&end[..]));
        let Some(entry) = self.names.range(bounds)?.next() else {
            return Ok(None);
        };
        let (row, _) = entry?;
        let slot = history::array::<8>(row.get(33..).ok_or(Error::InvalidRecord)?)?;
        Ok(Some(
            NonZeroU64::new(u64::from_be_bytes(slot)).ok_or(Error::InvalidRecord)?,
        ))
    }

    /// The same snapshot, read through another store, without I/O.
    fn rebase(&self, cas: Arc<dyn Cas>) -> Self {
        let open = |map: &Map| Map::open_read_through(cas.clone(), map.root());
        Self {
            objects: open(&self.objects),
            names: open(&self.names),
            relations: self.relations.as_ref().map(open),
            root: self.root,
            cas,
        }
    }

    /// Bind new numbers in one rewrite, writing the successor's blocks to `cas`.
    ///
    /// Each domain's numbers must be distinct, extend its counter without a
    /// gap and be unbound in this snapshot; otherwise nothing is written.
    /// Callers check that the objects exist and are not yet numbered.
    fn bind_all(
        &self,
        cas: Arc<dyn Cas>,
        rows: &[(DomainId, ObjectId, NonZeroU64)],
    ) -> Result<Self, Error> {
        let base = self.rebase(cas.clone());
        let mut ranges = std::collections::BTreeMap::new();
        let mut edits = Vec::with_capacity(rows.len() * 2 + 1);
        for &(domain, id, slot) in rows {
            let (first, last, count) = ranges.entry(domain).or_insert((slot, slot, 0u64));
            *first = (*first).min(slot);
            *last = (*last).max(slot);
            *count += 1;
            edits.push(Edit::Insert(
                key(domain, 1, &slot.get().to_be_bytes()),
                Value::Bytes(Bytes::copy_from_slice(id.0.as_bytes())),
            ));
            edits.push(Edit::Insert(
                key(domain, 2, id.0.as_bytes()),
                encode_number(slot),
            ));
        }
        for (domain, (first, last, count)) in ranges {
            let counter = base.cursor(domain)?;
            let contiguous = last.get() - first.get() + 1 == count;
            if !contiguous || counter.checked_add(1) != Some(first.get()) {
                return Err(Error::InvalidRecord);
            }
            // Every destination, not just the first: a damaged counter can
            // sit below numbers that are already bound and acknowledged.
            if let Some(bound) = base.lowest_bound(domain, first, last)? {
                return Err(Error::InconsistentCounter {
                    domain,
                    counter,
                    bound,
                });
            }
            edits.push(Edit::Insert(key(domain, 0, &[]), encode_number(last)));
        }
        edits.sort_by(|a, b| a.key().cmp(b.key()));
        let names = base.names.apply(edits)?;
        Self::snapshot(cas, base.objects, names, base.relations)
    }
}

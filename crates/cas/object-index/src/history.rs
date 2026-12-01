use std::collections::{BTreeMap, HashSet};

use super::*;

const COMMIT_PROFILE: &str = "vc.cov.commit.v1";

/// An immutable DASL history record, separate from its state and any head ref.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    /// The state descriptor for the application interpreting this commit.
    pub state: Cid<Bdasl>,
    /// Direct parent commit CIDs, in caller-supplied order, first parent first.
    pub parents: Vec<Cid<Bdasl>>,
    /// Application metadata, with native DASL links treated as strong links.
    pub metadata: Value,
}

impl Commit {
    /// Write the header without publishing a ref or certifying its closure.
    ///
    /// A root has an empty parent list. The state and all direct parents must
    /// be DRISL/BLAKE3 links. Parent order is preserved and affects the CID.
    pub fn store(&self, cas: &dyn Cas) -> Result<Cid<Bdasl>, Error> {
        store(cas, &self.clone().into_record()?)
    }

    pub(super) fn into_record(self) -> Result<Value, Error> {
        if self.state.format() != Format::DRISL_BLAKE3
            || self
                .parents
                .iter()
                .any(|p| p.format() != Format::DRISL_BLAKE3)
        {
            return Err(Error::InvalidCommit);
        }
        Ok(map([
            ("$type", Value::String(COMMIT_PROFILE.into())),
            ("state", Value::Link(self.state)),
            (
                "parents",
                Value::List(self.parents.into_iter().map(Value::Link).collect()),
            ),
            ("metadata", self.metadata),
        ]))
    }

    /// Read and check one header without following its links.
    pub fn open(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Self, Error> {
        if cid.format() != Format::DRISL_BLAKE3 {
            return Err(Error::InvalidCommit);
        }
        Self::decode(load(cas, cid)?)
    }

    fn decode(value: Value) -> Result<Self, Error> {
        let Value::Map(mut record) = value else {
            return Err(Error::InvalidCommit);
        };
        if record.len() != 4 || record.remove("$type") != Some(Value::String(COMMIT_PROFILE.into()))
        {
            return Err(Error::InvalidCommit);
        }
        let as_link = |value: Value| link(value).map_err(|_| Error::InvalidCommit);
        let state = as_link(record.remove("state").ok_or(Error::InvalidCommit)?)?;
        let Some(Value::List(parents)) = record.remove("parents") else {
            return Err(Error::InvalidCommit);
        };
        Ok(Self {
            state,
            parents: parents.into_iter().map(as_link).collect::<Result<_, _>>()?,
            metadata: record.remove("metadata").ok_or(Error::InvalidCommit)?,
        })
    }
}

/// Work limits for admitting an object-index commit and its history.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum distinct typed CIDs, including raw blocks.
    pub blocks: u64,
    /// Maximum payload bytes of those blocks, counting by typed CID.
    pub bytes: u64,
    /// Maximum object, relation and alias rows visited across distinct states.
    pub rows: u64,
}

/// Measurements from a successful admission walk, not a retention receipt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Admission {
    /// Distinct typed CIDs checked.
    pub blocks: u64,
    /// Payload bytes checked by the closure walk.
    pub bytes: u64,
    /// Rows checked across distinct state descriptors.
    pub rows: u64,
}

fn charge(total: &mut u64, amount: u64, limit: u64) -> Result<(), Error> {
    *total = total
        .checked_add(amount)
        .filter(|n| *n <= limit)
        .ok_or(Error::AdmissionBudget)?;
    Ok(())
}

impl ObjectIndex {
    /// Admit a foreign object-index history on already authorized, immutable backing.
    ///
    /// Checks all reachable raw and DRISL blocks with BLAKE3 or SHA-256, then all direct
    /// parent headers and index states. The index check includes Prolly shape,
    /// object and relation links, reciprocal aliases and gap-free counters. Application
    /// payload schemas, authorization, retention and head publication are
    /// the caller's responsibility. The store must provide stable sizes and
    /// bytes throughout the walk; this does not make a remote store durable.
    pub fn admit_history(
        cas: Arc<dyn Cas>,
        head: Cid<Bdasl>,
        limits: Limits,
    ) -> Result<Admission, Error> {
        Self::admit_history_with(cas, head, limits, || Ok(()))
    }

    pub(super) fn admit_history_with(
        cas: Arc<dyn Cas>,
        head: Cid<Bdasl>,
        limits: Limits,
        mut index_work: impl FnMut() -> Result<(), Error>,
    ) -> Result<Admission, Error> {
        let mut result = Admission::default();
        let mut pending = vec![head];
        let mut seen = HashSet::from([head]);
        charge(&mut result.blocks, 1, limits.blocks)?;
        while let Some(cid) = pending.pop() {
            if !is_content_format(cid.format()) {
                return Err(Error::InvalidRecord);
            }
            let key = cid.into();
            let size = cas.size(&key)?.ok_or(Error::MissingBlock { cid })?;
            charge(&mut result.bytes, size, limits.bytes)?;
            let fact = cas.get_fact(&key)?.ok_or(Error::MissingBlock { cid })?;
            if fact.bytes().len() as u64 != size {
                return Err(Error::InvalidRecord);
            }
            if cid.codec() == Codec::Drisl.code() {
                for edge in Value::from_fact(&fact)?.links() {
                    if seen.insert(edge) {
                        charge(&mut result.blocks, 1, limits.blocks)?;
                        pending.push(edge);
                    }
                }
            }
        }

        pending.push(head);
        let mut commits = HashSet::new();
        let mut states = HashSet::new();
        while let Some(cid) = pending.pop() {
            if commits.insert(cid) {
                let commit = Commit::open(&*cas, cid)?;
                if states.insert(commit.state) {
                    index_work()?;
                    Self::open(cas.clone(), commit.state)?.verify_rows(
                        &mut result,
                        limits.rows,
                        &mut index_work,
                    )?;
                }
                pending.extend(commit.parents);
            }
        }
        Ok(result)
    }

    fn verify_rows(
        &self,
        admission: &mut Admission,
        limit: u64,
        mut index_work: impl FnMut() -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.objects.verify()?;
        self.names.verify()?;
        let mut objects = HashSet::new();
        for entry in self.objects.range(..)? {
            charge(&mut admission.rows, 1, limit)?;
            index_work()?;
            let (key, value) = entry?;
            objects.insert(array::<32>(&key)?);
            content_link(value)?;
        }
        if let Some(relations) = &self.relations {
            relations.verify()?;
            for entry in relations.range(..)? {
                charge(&mut admission.rows, 1, limit)?;
                index_work()?;
                let (key, value) = entry?;
                array::<64>(&key)?;
                link(value)?;
            }
        }
        let mut counters = BTreeMap::new();
        let mut forwards = BTreeMap::new();
        let mut reverses = BTreeMap::new();
        for entry in self.names.range(..)? {
            charge(&mut admission.rows, 1, limit)?;
            index_work()?;
            let (key, value) = entry?;
            let Some((domain, rest)) = key.split_at_checked(32) else {
                return Err(Error::InvalidRecord);
            };
            let domain = array::<32>(domain)?;
            match rest {
                [0] => {
                    counters.insert(domain, number(value)?.get());
                }
                [1, suffix @ ..] => {
                    let n = u64::from_be_bytes(array::<8>(suffix)?);
                    let Value::Bytes(bytes) = value else {
                        return Err(Error::InvalidRecord);
                    };
                    let id = array::<32>(&bytes)?;
                    if !objects.contains(&id) || forwards.insert((domain, id), n).is_some() {
                        return Err(Error::InvalidRecord);
                    }
                    // The counter row sorts before any forward row in its domain.
                    let count = counters.get(&domain).ok_or(Error::InvalidRecord)?;
                    if n == 0 || n > *count {
                        return Err(Error::InvalidRecord);
                    }
                }
                [2, suffix @ ..] => {
                    reverses.insert((domain, array::<32>(suffix)?), number(value)?.get());
                }
                _ => return Err(Error::InvalidRecord),
            }
        }
        // Distinct forward keys in [1, high] with exactly high rows imply no holes.
        let mut counts = BTreeMap::<_, u64>::new();
        for (domain, _) in forwards.keys() {
            *counts.entry(*domain).or_default() += 1;
        }
        if forwards != reverses || counts != counters {
            return Err(Error::InvalidRecord);
        }
        Ok(())
    }
}

pub(super) fn array<const N: usize>(bytes: &[u8]) -> Result<[u8; N], Error> {
    bytes.try_into().map_err(|_| Error::InvalidRecord)
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_cas_memory::MemoryCas;
    use covalence_cas_trait::{AsyncGet, AsyncPut, CasFuture, Get, Op, Put, ready};

    const LIMITS: Limits = Limits {
        blocks: 100,
        bytes: 100_000,
        rows: 100,
    };

    fn commit(cas: &dyn Cas, state: Cid<Bdasl>, parents: Vec<Cid<Bdasl>>) -> Cid<Bdasl> {
        Commit {
            state,
            parents,
            metadata: Value::Null,
        }
        .store(cas)
        .unwrap()
    }

    #[test]
    fn admission_checks_ordered_history_and_every_budget() {
        let cas = MemoryCas::default().into_dyn();
        let s = ObjectIndex::empty(cas.clone()).unwrap();
        let a = commit(&*cas, s.root(), vec![]);
        let s = s
            .put(ObjectId(O256::from_array([1; 32])), &Value::Null)
            .unwrap();
        let b = commit(&*cas, s.root(), vec![a]);
        let merge = commit(&*cas, s.root(), vec![b, a]);
        assert_ne!(merge, commit(&*cas, s.root(), vec![a, b]));
        assert_eq!(Commit::open(&*cas, merge).unwrap().parents, [b, a]);
        assert!(Commit::open(&*cas, a).unwrap().parents.is_empty());
        let exact = ObjectIndex::admit_history(cas.clone(), merge, LIMITS).unwrap();
        assert_eq!(exact.rows, 1);
        let tight = Limits {
            blocks: exact.blocks,
            bytes: exact.bytes,
            rows: exact.rows,
        };
        assert_eq!(
            ObjectIndex::admit_history(cas.clone(), merge, tight).unwrap(),
            exact
        );
        for limit in [
            Limits {
                blocks: exact.blocks - 1,
                ..tight
            },
            Limits {
                bytes: exact.bytes - 1,
                ..tight
            },
            Limits { rows: 0, ..tight },
        ] {
            assert!(matches!(
                ObjectIndex::admit_history(cas.clone(), merge, limit),
                Err(Error::AdmissionBudget)
            ));
        }
    }

    #[test]
    fn admission_rejects_unavailable_or_wrong_kind_parent() {
        let cas = MemoryCas::default().into_dyn();
        let s = ObjectIndex::empty(cas.clone()).unwrap();
        let missing = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"unavailable");
        let root = commit(&*cas, s.root(), vec![missing]);
        assert!(
            matches!(ObjectIndex::admit_history(cas.clone(), root, LIMITS), Err(Error::MissingBlock { cid }) if cid == missing)
        );
        let root = commit(&*cas, s.root(), vec![s.root()]);
        assert!(matches!(
            ObjectIndex::admit_history(cas, root, LIMITS),
            Err(Error::InvalidCommit)
        ));
    }

    #[test]
    fn admission_rejects_foreign_alias_rows_even_when_hashes_are_correct() {
        let cas = MemoryCas::default().into_dyn();
        let domain = DomainId(O256::from_array([8; 32]));
        let id = ObjectId(O256::from_array([1; 32]));
        let s = ObjectIndex::empty(cas.clone())
            .unwrap()
            .put(id, &Value::Null)
            .unwrap();
        let (s, n) = s.attach(domain, id).unwrap();
        let two = encode_number(n.checked_add(1).unwrap());
        let one_key = key(domain, 1, &n.get().to_be_bytes());
        let reverse_key = key(domain, 2, id.0.as_bytes());
        let candidates = [
            s.names.remove(reverse_key.clone()).unwrap(),
            s.names.insert(reverse_key, two.clone()).unwrap(),
            s.names.insert(key(domain, 0, &[]), two).unwrap(),
            s.names
                .insert(
                    key(domain, 1, &0u64.to_be_bytes()),
                    s.names.get(&one_key).unwrap().unwrap(),
                )
                .unwrap(),
        ];
        for malformed in candidates {
            let bad =
                ObjectIndex::snapshot(cas.clone(), s.objects.clone(), malformed, None).unwrap();
            let root = commit(&*cas, bad.root(), vec![]);
            assert!(matches!(
                ObjectIndex::admit_history(cas.clone(), root, LIMITS),
                Err(Error::InvalidRecord)
            ));
        }
    }

    #[test]
    fn admission_rejects_truncated_drisl_even_under_its_own_hash() {
        let cas = MemoryCas::default().into_dyn();
        let truncated = [0x81]; // CBOR array with the only item absent.
        cas.put(Bytes::copy_from_slice(&truncated)).unwrap();
        let root = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &truncated);
        assert!(matches!(
            ObjectIndex::admit_history(cas, root, LIMITS),
            Err(Error::Codec { .. })
        ));
    }

    #[test]
    fn admission_checks_relation_key_width_and_link_type() {
        let cas = MemoryCas::default().into_dyn();
        let base = ObjectIndex::empty(cas.clone()).unwrap();
        let cid = store(&*cas, &Value::Null).unwrap();
        for (key, value) in [(vec![0; 63], Value::Link(cid)), (vec![0; 64], Value::Null)] {
            let relations = Map::build(cas.clone(), [(key.into(), value)]).unwrap();
            let candidate = ObjectIndex::snapshot(
                cas.clone(),
                base.objects.clone(),
                base.names.clone(),
                Some(relations),
            )
            .unwrap();
            let root = commit(&*cas, candidate.root(), vec![]);
            assert!(matches!(
                ObjectIndex::admit_history(cas.clone(), root, LIMITS),
                Err(Error::InvalidRecord)
            ));
        }
    }

    struct FaultyCas {
        stored: Arc<dyn Cas>,
        corrupt: Option<Cid>,
    }

    impl Get for FaultyCas {
        fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
            if self.corrupt == Some(*key) {
                return Ok(Some("corrupt".into()));
            }
            self.stored.get_unchecked(key)
        }
    }

    impl AsyncGet for FaultyCas {
        fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
            ready(self.get_unchecked(key))
        }
    }

    impl Put for FaultyCas {
        fn put(&self, _: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
            Err(Op::Put.unsupported())
        }
    }

    impl AsyncPut for FaultyCas {
        fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
            ready(self.put(bytes))
        }
    }

    impl Cas for FaultyCas {}

    #[test]
    fn checked_admission_rejects_corruption_and_failed_commit_write_has_no_root() {
        let cas = MemoryCas::default().into_dyn();
        let index = ObjectIndex::empty(cas.clone()).unwrap();
        let commit = Commit {
            state: index.root(),
            parents: vec![],
            metadata: Value::Null,
        };
        let broken = FaultyCas {
            stored: cas.clone(),
            corrupt: None,
        };
        assert!(matches!(commit.store(&broken), Err(Error::Store { .. })));
        let root = commit.store(&*cas).unwrap();
        let broken = FaultyCas {
            stored: cas,
            corrupt: Some(index.root().into()),
        };
        assert!(matches!(
            ObjectIndex::admit_history(broken.into_dyn(), root, LIMITS),
            Err(Error::Store {
                source: covalence_cas_trait::Error::Check { .. }
            })
        ));
    }
}

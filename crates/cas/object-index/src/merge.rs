use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use super::*;
use covalence_cas_prolly::Change;

#[cfg(test)]
mod tests;

const PROFILE: &str = "vc.cov.object-merge.v1";

/// The work bounds for a merge on a separately scoped store.
#[derive(Clone, Copy, Debug)]
pub struct MergeLimits {
    /// Maximum distinct commit headers loaded to prove ancestry.
    pub commits: usize,
    /// Maximum changed map rows visited across the value and alias diffs.
    pub changes: usize,
}

/// An object binding or a directed relation binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeKey {
    /// A binding keyed by one stable identity.
    Object(ObjectId),
    /// A binding keyed by ordered source and target identities.
    Relation(ObjectId, ObjectId),
}

/// An unresolved change; the draft retains the first parent's binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    /// The binding in dispute.
    pub key: MergeKey,
    /// Bindings at the base, first parent and second parent, in that order.
    /// `None` denotes absence, not a present DASL null.
    pub inputs: [Option<Cid<Bdasl>>; 3],
}

/// A binding the rule could not compute because required input blocks were absent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    /// The binding that needs another attempt.
    pub key: MergeKey,
    /// Missing payload CIDs, unique and sorted.
    pub missing: Vec<Cid<Bdasl>>,
}

/// A changed assignment from the second parent, expressed by stable identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AliasRemap {
    /// The domain containing both numbers.
    pub domain: DomainId,
    /// The object identified by both assignments in their respective snapshots.
    pub object: ObjectId,
    /// The number in the second parent.
    pub from: NonZeroU64,
    /// The number in the merged draft.
    pub to: NonZeroU64,
}

/// A detached merge result, not a head update or completeness receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeResult {
    /// The generalized commit carrying the state and merge evidence.
    pub commit: Cid<Bdasl>,
    /// Unresolved choices ordered by object key, then by relation key.
    pub conflicts: Vec<Conflict>,
    /// Missing payloads encountered when evaluating a rule, in the same key order.
    pub pending: Vec<Pending>,
    /// Changed second-parent numbers, ordered by domain and original number.
    pub remaps: Vec<AliasRemap>,
}

impl Commit {
    /// Merge two ordered parents using a pinned common base and a versioned policy.
    ///
    /// The caller supplies authorized backing and locally built or already
    /// validated index shapes. This checks ancestry and touched records, not
    /// the entire closure. Scope the store separately for read/byte limits.
    /// Missing structure aborts with [`Error::MissingBlock`]; missing payloads
    /// needed by a rule are recorded in a detached draft. Resolve draft rows
    /// explicitly before publishing or using a draft as another merge input.
    pub fn merge(
        cas: Arc<dyn Cas>,
        base: Cid<Bdasl>,
        parents: [Cid<Bdasl>; 2],
        policy: Cid<Bdasl>,
        limits: MergeLimits,
    ) -> Result<MergeResult, Error> {
        merge(cas, base, parents, policy, limits)
            .map(|(result, _)| result)
            .map_err(|err| match err {
                Error::Map {
                    source: covalence_cas_prolly::Error::Missing { cid },
                } => Error::MissingBlock { cid },
                other => other,
            })
    }
}

fn header<'a>(
    cas: &dyn Cas,
    headers: &'a mut HashMap<Cid<Bdasl>, Option<Commit>>,
    cid: Cid<Bdasl>,
    limit: usize,
) -> Result<Option<&'a Commit>, Error> {
    let used = headers.len();
    use std::collections::hash_map::Entry;
    Ok(match headers.entry(cid) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => {
            if used >= limit {
                return Err(Error::MergeBudget);
            }
            entry.insert(match Commit::open(cas, cid) {
                Ok(commit) => Some(commit),
                Err(Error::MissingBlock { .. }) => None,
                Err(err) => return Err(err),
            })
        }
    }
    .as_ref())
}

fn prove_ancestor(
    cas: &dyn Cas,
    headers: &mut HashMap<Cid<Bdasl>, Option<Commit>>,
    base: Cid<Bdasl>,
    tip: Cid<Bdasl>,
    limit: usize,
) -> Result<(), Error> {
    let mut queue = VecDeque::from([tip]);
    let mut seen = HashSet::from([tip]);
    let mut missing = None;
    while let Some(cid) = queue.pop_front() {
        if cid == base {
            return Ok(());
        }
        if let Some(commit) = header(cas, headers, cid, limit)? {
            for &parent in &commit.parents {
                if parent == base {
                    return Ok(());
                }
                if seen.insert(parent) {
                    queue.push_back(parent)
                }
            }
        } else {
            missing.get_or_insert(cid);
        }
    }
    Err(missing.map_or(Error::NotCommonBase, |cid| Error::MissingBlock { cid }))
}

fn merge(
    cas: Arc<dyn Cas>,
    base: Cid<Bdasl>,
    parents: [Cid<Bdasl>; 2],
    policy_cid: Cid<Bdasl>,
    limits: MergeLimits,
) -> Result<(MergeResult, ObjectIndex), Error> {
    let mut headers = HashMap::new();
    let [mut changes, max_commits] = [limits.changes, limits.commits];
    for tip in parents {
        prove_ancestor(&*cas, &mut headers, base, tip, max_commits)?;
    }
    let mut open = |cid| {
        let commit =
            header(&*cas, &mut headers, cid, max_commits)?.ok_or(Error::MissingBlock { cid })?;
        if let Value::Map(record) = &commit.metadata
            && matches!(record.get("$type"), Some(Value::String(tag)) if tag == PROFILE)
            && ["conflicts", "pending"]
                .iter()
                .any(|key| !matches!(record.get(*key), Some(Value::List(rows)) if rows.is_empty()))
        {
            return Err(Error::UnresolvedMerge);
        }
        ObjectIndex::open(cas.clone(), commit.state)
    };
    let (base_state, left, right) = (open(base)?, open(parents[0])?, open(parents[1])?);
    let policy = PolicyMap::open(cas.clone(), policy_cid)?;
    let mut rows = Rows {
        policy,
        conflicts: vec![],
        pending: vec![],
        remaining: &mut changes,
    };
    let objects = rows.merge(
        &*cas,
        [&base_state.objects, &left.objects, &right.objects],
        false,
    )?;
    let relations = if [&base_state, &left, &right]
        .iter()
        .any(|index| index.relations.is_some())
    {
        let empty = Map::empty(cas.clone())?;
        Some(rows.merge(
            &*cas,
            [&base_state, &left, &right].map(|index| index.relations.as_ref().unwrap_or(&empty)),
            true,
        )?)
    } else {
        None
    };
    let Rows {
        conflicts,
        pending,
        remaining,
        ..
    } = rows;
    let (names, remaps) = merge_aliases(&left, &right, remaining)?;
    let snapshot = ObjectIndex::snapshot(cas.clone(), objects, names, relations)?;
    let metadata = evidence(base, policy_cid, &conflicts, &pending, &remaps);
    let commit = Commit {
        state: snapshot.root(),
        parents: parents.to_vec(),
        metadata,
    }
    .store(&*cas)?;
    Ok((
        MergeResult {
            commit,
            conflicts,
            pending,
            remaps,
        },
        snapshot,
    ))
}

fn tick(remaining: &mut usize) -> Result<(), Error> {
    *remaining = remaining.checked_sub(1).ok_or(Error::MergeBudget)?;
    Ok(())
}

struct Rows<'a> {
    policy: PolicyMap,
    conflicts: Vec<Conflict>,
    pending: Vec<Pending>,
    remaining: &'a mut usize,
}

impl Rows<'_> {
    fn merge(
        &mut self,
        cas: &dyn Cas,
        [base, left, right]: [&Map; 3],
        relation: bool,
    ) -> Result<Map, Error> {
        let binding = if relation { link } else { content_link };
        let mut left = base.diff_iter(left)?;
        let mut right = base.diff_iter(right)?;
        let mut a = left.next().transpose()?;
        let mut b = right.next().transpose()?;
        let mut edits = Vec::new();
        while let Some(first) = a.iter().chain(&b).min_by_key(|change| &change.key) {
            let key = first.key.clone();
            let original = first.old.clone().map(binding).transpose()?;
            let mut inputs = [original; 3];
            for (i, (cursor, iter)) in [(&mut a, &mut left), (&mut b, &mut right)]
                .into_iter()
                .enumerate()
            {
                if let Some(change) = cursor.as_ref().filter(|c| c.key == key) {
                    tick(self.remaining)?;
                    if change.old.clone().map(binding).transpose()? != original {
                        return Err(Error::InvalidRecord);
                    }
                    inputs[i + 1] = change.new.clone().map(binding).transpose()?;
                    *cursor = iter.next().transpose()?;
                }
            }
            let id =
                |bytes| history::array::<32>(bytes).map(|bytes| ObjectId(O256::from_array(bytes)));
            let merge_key = if relation {
                let (from, to) = key.split_at_checked(32).ok_or(Error::InvalidRecord)?;
                MergeKey::Relation(id(from)?, id(to)?)
            } else {
                // ObjectIndex v1/v2 has no object removal or alias retirement.
                if original.is_some() && (inputs[1].is_none() || inputs[2].is_none()) {
                    return Err(Error::InvalidRecord);
                }
                MergeKey::Object(id(&key)?)
            };
            let value = self.choose(cas, merge_key, inputs)?;
            if value != original {
                edits.push(value.map_or_else(
                    || Edit::Remove(key.clone()),
                    |cid| Edit::Insert(key.clone(), Value::Link(cid)),
                ));
            }
        }
        Ok(base.apply(edits)?)
    }

    fn choose(
        &mut self,
        cas: &dyn Cas,
        key: MergeKey,
        inputs: [Option<Cid<Bdasl>>; 3],
    ) -> Result<Option<Cid<Bdasl>>, Error> {
        if let Some(value) = common(inputs) {
            return Ok(value);
        }
        // After the CID comparisons, a deleted side cannot become a map.
        if inputs[1].is_some() && inputs[2].is_some() && self.policy.rule(key)? == MergeRule::Fields
        {
            let mut missing = BTreeSet::new();
            let mut maps = std::array::from_fn(|_| BTreeMap::new());
            for (map, cid) in maps.iter_mut().zip(inputs) {
                if let Some(cid) = cid {
                    if cid.codec() == Codec::Raw.code() {
                        return Ok(self.conflict(key, inputs));
                    }
                    match load_content(cas, cid) {
                        Ok(Value::Map(found)) => *map = found,
                        Ok(_) => return Ok(self.conflict(key, inputs)),
                        Err(Error::MissingBlock { cid }) => {
                            missing.insert(cid);
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            if !missing.is_empty() {
                self.pending.push(Pending {
                    key,
                    missing: missing.into_iter().collect(),
                });
                return Ok(inputs[1]);
            }
            if let Some(value) = fields(maps) {
                return Ok(Some(store(cas, &value)?));
            }
        }
        Ok(self.conflict(key, inputs))
    }

    fn conflict(&mut self, key: MergeKey, inputs: [Option<Cid<Bdasl>>; 3]) -> Option<Cid<Bdasl>> {
        self.conflicts.push(Conflict { key, inputs });
        inputs[1]
    }
}

// Outer None means incompatible concurrent changes, not a deleted row.
fn common<T: Eq + Copy>([base, left, right]: [T; 3]) -> Option<T> {
    if left == right || right == base {
        Some(left)
    } else if left == base {
        Some(right)
    } else {
        None
    }
}

fn fields([base, left, right]: [BTreeMap<String, Value>; 3]) -> Option<Value> {
    let fields: BTreeSet<_> = base.keys().chain(left.keys()).chain(right.keys()).collect();
    let mut result = BTreeMap::new();
    for key in fields {
        if let Some(value) = common([base.get(key), left.get(key), right.get(key)])? {
            result.insert(key.clone(), value.clone());
        }
    }
    Some(Value::Map(result))
}

fn merge_aliases(
    left: &ObjectIndex,
    right: &ObjectIndex,
    remaining: &mut usize,
) -> Result<(Map, Vec<AliasRemap>), Error> {
    let mut edits = BTreeMap::<Bytes, Value>::new();
    let mut remaps = Vec::new();
    // Membership is append-only; union by (domain, object) regardless of
    // numbers at the base. Equal forward rows need neither replay nor report.
    for change in left.names.diff_iter(&right.names)? {
        let Change {
            key: changed, new, ..
        } = change?;
        tick(remaining)?;
        let Some((domain, [1, slot @ ..])) = changed.split_at_checked(32) else {
            continue;
        };
        let Some(new) = new else { continue };
        let Value::Bytes(id) = new else {
            return Err(Error::InvalidRecord);
        };
        let domain = DomainId(O256::from_array(history::array(domain)?));
        let from = NonZeroU64::new(u64::from_be_bytes(history::array(slot)?))
            .ok_or(Error::InvalidRecord)?;
        let object = ObjectId(O256::from_array(history::array(&id)?));
        let to = match left.slot_for(domain, object)? {
            Some(slot) => slot,
            None => {
                let cursor = key(domain, 0, &[]);
                let last = match edits.get(&cursor) {
                    Some(value) => Some(number(value.clone())?),
                    None => left.names.get(&cursor)?.map(number).transpose()?,
                };
                let slot = match last {
                    Some(last) => last.checked_add(1).ok_or(Error::Exhausted)?,
                    None => NonZeroU64::MIN,
                };
                edits.insert(cursor, encode_number(slot));
                edits.insert(
                    key(domain, 1, &slot.get().to_be_bytes()),
                    Value::Bytes(Bytes::copy_from_slice(object.0.as_bytes())),
                );
                edits.insert(key(domain, 2, object.0.as_bytes()), encode_number(slot));
                slot
            }
        };
        if from != to {
            remaps.push(AliasRemap {
                domain,
                object,
                from,
                to,
            });
        }
    }
    Ok((
        left.names.apply(
            edits
                .into_iter()
                .map(|(key, value)| Edit::Insert(key, value)),
        )?,
        remaps,
    ))
}

fn evidence(
    base: Cid<Bdasl>,
    policy: Cid<Bdasl>,
    conflicts: &[Conflict],
    pending: &[Pending],
    remaps: &[AliasRemap],
) -> Value {
    let id = |id: O256| Value::Bytes(Bytes::copy_from_slice(id.as_bytes()));
    let key = |key| match key {
        MergeKey::Object(object) => Value::List(vec![id(object.0)]),
        MergeKey::Relation(from, to) => Value::List(vec![id(from.0), id(to.0)]),
    };
    map([
        ("$type", Value::String(PROFILE.into())),
        ("base", Value::Link(base)),
        ("policy", Value::Link(policy)),
        ("policy_version", Value::Integer(1)),
        (
            "conflicts",
            Value::List(
                conflicts
                    .iter()
                    .map(|item| {
                        map([
                            ("key", key(item.key)),
                            (
                                "inputs",
                                Value::List(
                                    item.inputs
                                        .iter()
                                        .map(|cid| cid.map_or(Value::Null, Value::Link))
                                        .collect(),
                                ),
                            ),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "pending",
            Value::List(
                pending
                    .iter()
                    .map(|item| {
                        map([
                            ("key", key(item.key)),
                            (
                                "missing",
                                Value::List(
                                    item.missing.iter().copied().map(Value::Link).collect(),
                                ),
                            ),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "remaps",
            Value::List(
                remaps
                    .iter()
                    .map(|item| {
                        map([
                            // The v1 wire key is "arena".
                            ("arena", id(item.domain.0)),
                            ("object", id(item.object.0)),
                            ("from", encode_number(item.from)),
                            ("to", encode_number(item.to)),
                        ])
                    })
                    .collect(),
            ),
        ),
    ])
}

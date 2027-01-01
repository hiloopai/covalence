//! Project an ordered batch of events onto named rows in memory.
//!
//! Each position identifies one event in the caller's log. Declare all rows
//! that event may read or replace. Fetch the union once, marking known
//! absences explicitly. The reducer sees only its declared rows, including
//! changes made by earlier events in the batch.
//!
//! ```
//! use covalence_cas_history::appview::{Batch, Rows};
//! let batch = Batch::new([(2, ["total"]), (5, ["total"])])?;
//! let initial = Rows::from([("total".into(), None)]);
//! let changes = batch.fold(initial, |position, rows| {
//!     let n = rows["total"].as_ref().map_or(0, |bytes| bytes[0]);
//!     Ok(Rows::from([("total".into(), Some(vec![n + position as u8].into()))]))
//! })?;
//! assert_eq!(changes.len(), 1);
//! assert_eq!(changes[0].after.as_deref(), Some(&[7][..]));
//! # Ok::<(), covalence_cas_history::appview::Error>(())
//! ```

use std::collections::{BTreeMap, BTreeSet};

use covalence_lib_data::Bytes;
use covalence_lib_error::{BoxError, snafu::Snafu};

mod view;
pub use view::{Document, ViewDefinition, ViewIndex};

/// A component of a secondary key, in encoded type order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Part<'a> {
    /// A missing or explicitly null value.
    Null,
    /// A signed 64-bit integer, including zero and one for booleans.
    Integer(i64),
    /// Exact UTF-8 text, without normalization.
    Text(&'a str),
}

impl From<bool> for Part<'_> {
    fn from(value: bool) -> Self {
        Self::Integer(i64::from(value))
    }
}

impl Part<'_> {
    /// Append one encoded component to a key in progress.
    pub fn append_to(self, out: &mut Vec<u8>) {
        match self {
            Part::Null => out.push(0),
            Part::Integer(i) => {
                out.push(2);
                out.extend((i ^ i64::MIN).to_be_bytes());
            }
            Part::Text(text) => {
                out.push(3);
                for byte in text.bytes() {
                    out.push(byte);
                    if byte == 0 {
                        out.push(0xff);
                    }
                }
                out.extend([0, 0]);
            }
        }
    }
}

/// Encode a tuple so byte order agrees with lexicographic component order.
///
/// The empty tuple encodes to empty bytes. Each tuple prefix encodes to
/// a byte prefix. Components use tags 0 (null), 2 (integer) and 3 (text).
/// Tag 1 is unused. Integers flip the sign bit and use big-endian order.
/// Text escapes zero as `00 ff` and ends in `00 00`.
pub fn encode_key<'a>(parts: impl IntoIterator<Item = Part<'a>>) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        part.append_to(&mut out);
    }
    out
}

/// A failed projection, with no changes returned.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// A view, key or extraction result violates its contract.
    #[snafu(display("{message}"))]
    Invalid {
        /// Reason for rejection.
        message: &'static str,
    },
    /// The checkpoint definition could not be encoded.
    #[snafu(context(false), display("{source}"))]
    Encoding {
        /// Error from the value codec.
        source: covalence_lib_dasl::Error,
    },
    /// Positions must increase strictly in input order.
    #[snafu(display("out-of-order event at position {position}"))]
    Order {
        /// Repeated or decreasing position.
        position: u64,
    },
    /// The supplied snapshot must account for exactly the declared keys.
    #[snafu(display("initial rows do not match batch dependencies"))]
    Dependencies,
    /// An event tried to replace a row outside its declared dependencies.
    #[snafu(display("undeclared row {key:?} at position {position}"))]
    Undeclared {
        /// Position of the event.
        position: u64,
        /// Unexpected row name.
        key: String,
    },
    /// The application could not reduce an event.
    #[snafu(display("{source}"))]
    Reducer {
        /// Original application error.
        source: BoxError,
    },
}

/// One event's position, subject checkpoint and replacement group.
#[derive(Debug)]
pub struct Revision<K> {
    /// Position in the source log.
    pub position: u64,
    /// Last applied position for this subject, or zero.
    pub through: u64,
    /// The tuple of subject, topic and supersede key (position if absent).
    pub group: K,
}

/// Extract the newest applicable projection per group, in log order.
///
/// The callback receives input offsets for one candidate per unresolved
/// group in first-seen order. Return one optional (origin, projection) per
/// offset. Missing projections and origins already applied to the subject
/// retry with the next older candidate. Origins must be positive and cannot
/// exceed the event position.
pub fn fold_revisions<K: Ord, T>(
    rows: &[Revision<K>],
    mut extract: impl FnMut(&[usize]) -> Result<Vec<Option<(u64, T)>>, BoxError>,
) -> Result<Vec<T>, Error> {
    let mut groups = BTreeMap::new();
    let mut pending: Vec<Vec<usize>> = Vec::new();
    for (offset, row) in rows.iter().enumerate() {
        if row.position > row.through {
            let index = *groups.entry(&row.group).or_insert_with(|| {
                pending.push(Vec::new());
                pending.len() - 1
            });
            pending[index].push(offset);
        }
    }
    for group in &mut pending {
        group.sort_by_key(|&i| rows[i].position);
    }
    let mut selected = Vec::new();
    while !pending.is_empty() {
        let batch: Vec<_> = pending
            .iter_mut()
            .map(|group| group.pop().unwrap())
            .collect();
        let results = extract(&batch).map_err(|source| Error::Reducer { source })?;
        if results.len() != batch.len() {
            return Err(Error::Invalid {
                message: "expected one result per candidate",
            });
        }
        let mut retry = Vec::new();
        for ((older, offset), result) in pending.into_iter().zip(batch).zip(results) {
            let row = &rows[offset];
            if let Some((origin, projection)) = result {
                if origin == 0 || origin > row.position {
                    return Err(Error::Invalid {
                        message: "origin outside event history",
                    });
                }
                if origin > row.through {
                    selected.push((row.position, projection));
                    continue;
                }
            }
            if !older.is_empty() {
                retry.push(older);
            }
        }
        pending = retry;
    }
    selected.sort_by_key(|(position, _)| *position);
    Ok(selected
        .into_iter()
        .map(|(_, projection)| projection)
        .collect())
}

/// Rows by name, with `None` for known absence or deletion.
pub type Rows = BTreeMap<String, Option<Bytes>>;

/// One net change to a row, including its previous bytes.
#[derive(Debug, PartialEq, Eq)]
pub struct Replacement {
    /// Name of the changed row.
    pub key: String,
    /// Original value, absent for an insertion.
    pub before: Option<Bytes>,
    /// Final value, absent for a deletion.
    pub after: Option<Bytes>,
}

/// An ordered plan of event positions and the rows each event can access.
pub struct Batch {
    events: Vec<(u64, BTreeSet<String>)>,
    keys: BTreeSet<String>,
}

impl Batch {
    /// Collect dependencies and reject repeated or decreasing positions.
    pub fn new<K: Into<String>, I: IntoIterator<Item = K>>(
        events: impl IntoIterator<Item = (u64, I)>,
    ) -> Result<Self, Error> {
        let mut plan = Vec::new();
        let mut keys = BTreeSet::new();
        for (position, names) in events {
            if plan.last().is_some_and(|(last, _)| position <= *last) {
                return Err(Error::Order { position });
            }
            let names = names.into_iter().map(Into::into).collect::<BTreeSet<_>>();
            keys.extend(names.iter().cloned());
            plan.push((position, names));
        }
        Ok(Self { events: plan, keys })
    }

    /// All required row names, sorted and deduplicated across events.
    pub fn dependencies(&self) -> &BTreeSet<String> {
        &self.keys
    }

    /// Apply events in input order and return only changed rows in key order.
    ///
    /// Supply one initial value per dependency. Each reducer returns just its
    /// writes. Omitted rows remain unchanged. Reducers must be deterministic
    /// and free of side effects, as a later event can fail the whole fold.
    pub fn fold(
        &self,
        initial: Rows,
        mut reduce: impl FnMut(u64, &Rows) -> Result<Rows, BoxError>,
    ) -> Result<Vec<Replacement>, Error> {
        if !self.keys.iter().eq(initial.keys()) {
            return Err(Error::Dependencies);
        }
        let mut state = initial.clone();
        for (position, names) in &self.events {
            let visible = names
                .iter()
                .map(|k| (k.clone(), state[k].clone()))
                .collect();
            let updates =
                reduce(*position, &visible).map_err(|source| Error::Reducer { source })?;
            for (key, value) in updates {
                if !names.contains(&key) {
                    return Err(Error::Undeclared {
                        position: *position,
                        key,
                    });
                }
                state.insert(key, value);
            }
        }
        Ok(initial
            .into_iter()
            .zip(state)
            .filter_map(|((key, before), (_, after))| {
                (before != after).then_some(Replacement { key, before, after })
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::{Batch, Error, Part::*, Rows, encode_key};

    #[test]
    fn golden_keys() {
        let vectors: &[(&[super::Part<'_>], &str)] = &[
            (&[], ""),
            (&[Null], "00"),
            (&[false.into()], "028000000000000000"),
            (&[true.into()], "028000000000000001"),
            (&[Integer(i64::MIN)], "020000000000000000"),
            (&[Integer(-1)], "027fffffffffffffff"),
            (&[Integer(0)], "028000000000000000"),
            (&[Integer(1)], "028000000000000001"),
            (&[Integer(i64::MAX)], "02ffffffffffffffff"),
            (&[Text("")], "030000"),
            (&[Text("a")], "03610000"),
            (&[Text("a\0b")], "036100ff620000"),
            (&[Text("é")], "03c3a90000"),
            (&[Text("a"), Null], "0361000000"),
            (
                &[Null, Integer(-1), Text("é")],
                "00027fffffffffffffff03c3a90000",
            ),
        ];
        for &(key, hex) in vectors {
            assert_eq!(
                data_encoding::HEXLOWER.encode(&encode_key(key.iter().copied())),
                hex
            );
        }
    }

    #[test]
    fn encoding_preserves_tuple_order_and_prefixes() {
        let atoms = [
            Null,
            Integer(i64::MIN),
            Integer(-1),
            Integer(0),
            Integer(1),
            Integer(i64::MAX),
            Text(""),
            Text("\0"),
            Text("\0a"),
            Text("a"),
            Text("a\0"),
            Text("é"),
        ];
        let mut keys = vec![Vec::new()];
        for a in atoms {
            keys.push(vec![a]);
            for b in atoms {
                let encoded = encode_key([a, b]);
                assert_eq!(encoded, [encode_key([a]), encode_key([b])].concat());
                keys.push(vec![a, b]);
            }
        }
        keys.sort();
        let encoded = keys.into_iter().map(encode_key).collect::<Vec<_>>();
        assert!(encoded.is_sorted_by(|a, b| a < b));
    }

    #[test]
    fn supersession_retries_only_unresolved_groups() {
        let rows = [
            (2, "a", "t", Some(0)),
            (3, "a", "t", Some(0)),
            (4, "a", "t", Some(1)),
            (5, "b", "t", Some(0)),
            (6, "a", "other", Some(0)),
            (7, "a", "t", None),
            (8, "a", "t", None),
            (9, "a", "t", Some(0)),
            (10, "a", "t", Some(1)),
            (11, "a", "t", Some(0)),
        ]
        .map(|(position, subject, topic, key)| super::Revision {
            position,
            through: if subject == "a" { 2 } else { 0 },
            group: (subject, topic, key.unwrap_or(position)),
        });
        let mut rounds = Vec::new();
        let selected = super::fold_revisions(&rows, |offsets| {
            let positions: Vec<_> = offsets.iter().map(|&i| rows[i].position).collect();
            let results = positions
                .iter()
                .map(|&p| match p {
                    11 => None,
                    9 | 10 => Some((2, p)),
                    _ => Some((p, p)),
                })
                .collect();
            rounds.push(positions);
            Ok(results)
        })
        .unwrap();
        assert_eq!(rounds, [vec![11, 10, 5, 6, 7, 8], vec![9, 4], vec![3]]);
        assert_eq!(selected, [3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn revisions_reject_impossible_origins_and_incomplete_batches() {
        let rows = [super::Revision {
            position: 4,
            through: 0,
            group: "a",
        }];
        for results in [vec![Some((0, ()))], vec![Some((5, ()))], vec![]] {
            assert!(super::fold_revisions(&rows, |_| Ok(results.clone())).is_err());
        }
    }

    #[test]
    fn a_batch_and_its_two_halves_produce_the_same_state() {
        let events = [(1, ["b", "a"]), (4, ["a", "a"]), (7, ["b", "a"])];
        let initial = Rows::from([
            ("b".into(), Some(b"b".as_slice().into())),
            ("a".into(), None),
        ]);
        let apply = |batch: Batch, state: &mut Rows| {
            let snapshot = batch
                .dependencies()
                .iter()
                .map(|k| (k.clone(), state[k].clone()))
                .collect();
            let changes = batch
                .fold(snapshot, |position, visible| {
                    let mut value = visible["a"].as_deref().unwrap_or_default().to_vec();
                    value.push(position as u8);
                    let mut writes = Rows::from([("a".into(), Some(value.into()))]);
                    if position == 7 {
                        writes.insert("b".into(), None);
                    }
                    Ok(writes)
                })
                .unwrap();
            for change in changes {
                assert_eq!(change.before, state[&change.key]);
                state.insert(change.key, change.after);
            }
        };
        let mut all = initial.clone();
        apply(Batch::new(events).unwrap(), &mut all);
        let mut split = initial;
        apply(Batch::new([events[0]]).unwrap(), &mut split);
        apply(Batch::new([events[1], events[2]]).unwrap(), &mut split);
        assert_eq!(split, all);
        assert_eq!(all["a"].as_deref(), Some(&[1, 4, 7][..]));
        assert_eq!(all["b"], None);
    }

    #[test]
    fn a_later_dependency_does_not_grant_earlier_access() {
        let batch = Batch::new([(2, ["x"]), (3, ["y"])]).unwrap();
        let initial = Rows::from([("x".into(), None), ("y".into(), None)]);
        let result = batch.fold(initial, |_, visible| {
            assert!(!visible.contains_key("y"));
            Ok(Rows::from([("y".into(), None)]))
        });
        assert!(matches!(result, Err(Error::Undeclared { position: 2, .. })));
    }
}

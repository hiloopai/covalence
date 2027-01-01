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

/// A component of a secondary key, in encoded type order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Part<'a> {
    /// A signed 64-bit integer.
    Integer(i64),
    /// Exact UTF-8 text, without normalization.
    Text(&'a str),
    /// An arbitrary byte string.
    Binary(&'a [u8]),
}

/// Encode a tuple so byte order agrees with lexicographic component order.
///
/// Concatenation preserves tuple boundaries. The empty tuple encodes to
/// empty bytes and each tuple prefix encodes to a byte prefix.
pub fn encode_key<'a>(parts: impl IntoIterator<Item = Part<'a>>) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        match part {
            Part::Integer(i) => {
                out.push(1);
                out.extend((i ^ i64::MIN).to_be_bytes());
            }
            Part::Text(text) => variable(&mut out, 2, text.as_bytes()),
            Part::Binary(bytes) => variable(&mut out, 3, bytes),
        }
    }
    out
}

fn variable(out: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    out.push(tag);
    for &byte in bytes {
        out.push(byte);
        if byte == 0 {
            out.push(0xff);
        }
    }
    out.extend([0, 0]);
}

/// A failed projection, with no changes returned.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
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
    fn encoding_preserves_tuple_order_and_prefixes() {
        let atoms = [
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
            Binary(b""),
            Binary(b"\0"),
            Binary(b"\xff"),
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

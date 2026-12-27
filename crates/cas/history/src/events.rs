//! Ordered event links and the latest link per subject under one immutable root.
//!
//! [`EventIndex`] describes a pinned history. [`ProllyEventIndex`] stores
//! the cursor at the empty key and links at [`event_key`] and [`subject_key`].
//! Append trusts the existing history. Replay checks the entire index.
//!
//! ```
//! use covalence_cas_history::events::{EventIndex, ProllyEventIndex};
//! use covalence_cas_memory::MemoryCas;
//! use covalence_cas_trait::{Cas, PutDrisl};
//! use covalence_lib_dasl::Value;
//!
//! let store = MemoryCas::default().into_dyn();
//! let cid = store.put_drisl(Value::Integer(21).encode().unwrap().into())?;
//! let empty = ProllyEventIndex::open(store.clone(), None, None)?;
//! let mut project = |_, _, _| Ok("east".to_owned());
//! let root = empty.append(&mut [Ok((1, cid))].into_iter(), &mut project)?;
//! let head = ProllyEventIndex::open(store, Some(root), None)?;
//! head.check_anchor(Some((1, cid)))?;
//! head.replay(&mut project)?;
//! assert_eq!(empty.position(), 0);
//! # Ok::<(), covalence_cas_history::events::Error>(())
//! ```

use std::{
    collections::{BTreeMap, HashSet},
    ops::Bound::{Excluded, Included, Unbounded},
};

use covalence_cas_client::get_drisl;
use covalence_cas_prolly::{Edit, Map, prefix_end};
use covalence_lib_cid::Format;
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::Bytes;
use covalence_lib_error::{BoxError, snafu::Snafu};

use crate::{Link, Store};

/// A failure to open, read, check or extend an event history.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The cursor, event history or subject index violates the format.
    #[snafu(display("{reason}"))]
    Invalid {
        /// The failed check.
        reason: &'static str,
    },
    /// Caller metadata contains the reserved cursor field.
    #[snafu(display("position is reserved"))]
    ReservedPosition,
    /// The store returned no block for an event.
    #[snafu(display("missing event at position {position}"))]
    MissingEvent {
        /// Position of the absent record.
        position: u64,
    },
    /// A checked event read failed.
    #[snafu(context(false), display("{source}"))]
    Record {
        /// The storage, digest or decoding failure.
        source: covalence_cas_trait::Error,
    },
    /// A map operation failed.
    #[snafu(context(false), display("{source}"))]
    Map {
        /// The underlying map error.
        source: covalence_cas_prolly::Error,
    },
    /// The caller could not supply or project an event.
    #[snafu(display("{source}"))]
    Callback {
        /// The original application error.
        source: BoxError,
    },
}

fn invalid(reason: &'static str) -> Error {
    Error::Invalid { reason }
}

/// A callback that validates a verified record and returns its subject.
pub type Project<'a> = dyn FnMut(u64, Link, Value) -> Result<String, Error> + 'a;

/// An owned, fallible iterator over a pinned root.
#[cfg(not(target_arch = "wasm32"))]
pub type Scan<T> = Box<dyn Iterator<Item = Result<T, Error>> + Send + Sync>;
/// An owned, fallible iterator over a pinned root.
#[cfg(target_arch = "wasm32")]
pub type Scan<T> = Box<dyn Iterator<Item = Result<T, Error>>>;

/// A changed key with its previous and current values.
pub type Change = (Bytes, Option<Value>, Option<Value>);

/// An immutable index of ordered events and the last event for each subject.
///
/// Projections can run before a later check fails. Keep effects local until
/// append or replay succeeds. The caller checks any required linked payloads.
pub trait EventIndex {
    /// Identify this pinned history.
    fn root(&self) -> Link;
    /// Return the last position, or zero for an empty history.
    fn position(&self) -> u64;
    /// Return the cursor fields other than position.
    fn metadata(&self) -> &BTreeMap<String, Value>;
    /// Require the supplied last event, or no anchor for an empty history.
    fn check_anchor(&self, anchor: Option<(u64, Link)>) -> Result<(), Error>;
    /// Check one page of new events and return a new root.
    ///
    /// Positions must increase strictly from the last position, but may skip
    /// numbers. Duplicate links within the page fail. Prior history is trusted.
    fn append(
        &self,
        rows: &mut dyn Iterator<Item = Result<(u64, Link), Error>>,
        project: &mut Project<'_>,
    ) -> Result<Link, Error>;
    /// Yield events from start inclusive to end exclusive, or through the last position.
    fn range(&self, start: u64, end: Option<u64>) -> Result<Scan<(u64, Link)>, Error>;
    /// Yield matching subjects and their latest links in UTF-8 byte order.
    fn prefix(&self, subject: &str) -> Result<Scan<(String, Link)>, Error>;
    /// Yield changes in key order from a root with matching metadata.
    fn diff(&self, previous: Link) -> Result<Scan<Change>, Error>;
    /// Verify the whole index and project each record in order.
    ///
    /// Check the event count and last position. Reject duplicate event links
    /// and missing, extra or stale subject heads.
    fn replay(&self, project: &mut Project<'_>) -> Result<(), Error>;
}

/// Encode a position as `e/` followed by eight big-endian bytes.
pub fn event_key(position: u64) -> Bytes {
    [b"e/".as_slice(), &position.to_be_bytes()].concat().into()
}

/// Encode a subject or prefix as `s/` followed by its exact UTF-8 bytes.
pub fn subject_key(subject: &str) -> Bytes {
    [b"s/".as_slice(), subject.as_bytes()].concat().into()
}

fn link(value: Value) -> Result<Link, Error> {
    match value {
        Value::Link(cid) if cid.format() == Format::DRISL_BLAKE3 => Ok(cid),
        _ => Err(invalid("expected a DRISL BLAKE3 event link")),
    }
}

fn event_position(key: &[u8], last: u64) -> Result<u64, Error> {
    key.strip_prefix(b"e/")
        .and_then(|k| k.try_into().ok())
        .map(u64::from_be_bytes)
        .filter(|n| (1..=last).contains(n))
        .ok_or_else(|| invalid("invalid event key"))
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Cursor {
    position: u64,
    count: u64,
}

impl Cursor {
    fn advance(&mut self, position: u64) -> Result<(), Error> {
        if position <= self.position || position > i64::MAX as u64 {
            return Err(invalid("non-increasing or out-of-range event position"));
        }
        self.position = position;
        self.count += 1;
        Ok(())
    }

    fn value(self, metadata: &BTreeMap<String, Value>) -> Value {
        let mut fields = metadata.clone();
        let mut position = Value::Integer(self.position as i64);
        if self.count != self.position {
            position = Value::List(vec![position, Value::Integer(self.count as i64)]);
        }
        fields.insert("position".into(), position);
        Value::Map(fields)
    }
}

fn cursor(map: &Map) -> Result<(Cursor, BTreeMap<String, Value>), Error> {
    let Some(Value::Map(mut fields)) = map.get(b"")? else {
        return Err(invalid("missing or invalid event cursor"));
    };
    let (position, count) = match fields.remove("position") {
        Some(Value::Integer(n)) if n >= 0 => (n, n),
        Some(Value::List(pair)) => match pair.as_slice() {
            [Value::Integer(n), Value::Integer(count)] if 0 < *count && count < n => (*n, *count),
            _ => return Err(invalid("invalid cursor position or count")),
        },
        _ => return Err(invalid("invalid cursor position")),
    };
    Ok((
        Cursor {
            position: position as u64,
            count: count as u64,
        },
        fields,
    ))
}

/// An event index in a read-through Prolly map.
///
/// Positions range from one to [`i64::MAX`]. For consecutive events starting
/// at one, the cursor's `position` field is both the last position and the
/// event count (zero if empty). With gaps it is `[last_position, count]`,
/// where `0 < count < last_position`. No other metadata keys are reserved.
pub struct ProllyEventIndex {
    store: Store,
    map: Map,
    cursor: Cursor,
    metadata: BTreeMap<String, Value>,
}

impl ProllyEventIndex {
    /// Open a root and read its cursor, or store an empty index if root is absent.
    ///
    /// Supplied metadata must match exactly. Only `position` is reserved.
    pub fn open(
        store: Store,
        root: Option<Link>,
        metadata: Option<BTreeMap<String, Value>>,
    ) -> Result<Self, Error> {
        if metadata
            .as_ref()
            .is_some_and(|m| m.contains_key("position"))
        {
            return Err(Error::ReservedPosition);
        }
        let root = match root {
            Some(root) => root,
            None => {
                let empty = BTreeMap::new();
                let fields = metadata.as_ref().unwrap_or(&empty);
                Map::build(
                    store.clone(),
                    [(Bytes::new(), Cursor::default().value(fields))],
                )?
                .root()
            }
        };
        let map = Map::open_read_through(store.clone(), root);
        let (cursor, fields) = cursor(&map)?;
        if metadata.is_some_and(|expected| expected != fields) {
            return Err(invalid("event index metadata mismatch"));
        }
        Ok(Self {
            store,
            map,
            cursor,
            metadata: fields,
        })
    }

    fn subject(&self, position: u64, cid: Link, project: &mut Project<'_>) -> Result<Bytes, Error> {
        let record = get_drisl(&self.store, cid.into(), DecodeProfile::Bdasl)?
            .ok_or(Error::MissingEvent { position })?;
        Ok(subject_key(&project(position, cid, record)?))
    }
}

impl EventIndex for ProllyEventIndex {
    fn root(&self) -> Link {
        self.map.root()
    }

    fn position(&self) -> u64 {
        self.cursor.position
    }

    fn metadata(&self) -> &BTreeMap<String, Value> {
        &self.metadata
    }

    fn check_anchor(&self, anchor: Option<(u64, Link)>) -> Result<(), Error> {
        match anchor {
            None if self.cursor.position == 0 => Ok(()),
            Some((n, cid))
                if n > 0
                    && n == self.cursor.position
                    && self.map.get(&event_key(n))?.map(link).transpose()? == Some(cid) =>
            {
                Ok(())
            }
            _ => Err(invalid("anchor disagrees with event history")),
        }
    }

    fn append(
        &self,
        rows: &mut dyn Iterator<Item = Result<(u64, Link), Error>>,
        project: &mut Project<'_>,
    ) -> Result<Link, Error> {
        let mut cursor = self.cursor;
        let mut edits = BTreeMap::new();
        let mut seen = HashSet::new();
        for row in rows {
            let (n, cid) = row?;
            cursor.advance(n)?;
            if !seen.insert(cid) {
                return Err(invalid("duplicate event in page"));
            }
            let subject = self.subject(n, link(Value::Link(cid))?, project)?;
            edits.insert(event_key(n), Value::Link(cid));
            edits.insert(subject, Value::Link(cid));
        }
        if edits.is_empty() {
            return Ok(self.root());
        }
        edits.insert(Bytes::new(), cursor.value(&self.metadata));
        Ok(self
            .map
            .apply(edits.into_iter().map(|(k, v)| Edit::Insert(k, v)))?
            .root())
    }

    fn range(&self, start: u64, end: Option<u64>) -> Result<Scan<(u64, Link)>, Error> {
        let last = self.cursor.position;
        let lower = event_key(start);
        let upper = event_key(end.unwrap_or(last + 1));
        let entries = self
            .map
            .range((Included(&lower[..]), Excluded(&upper[..])))?;
        Ok(Box::new(entries.map(move |row| {
            let (key, value) = row?;
            Ok((event_position(&key, last)?, link(value)?))
        })))
    }

    fn prefix(&self, subject: &str) -> Result<Scan<(String, Link)>, Error> {
        let lower = subject_key(subject);
        let upper = prefix_end(&lower);
        let entries = self.map.range((
            Included(&lower[..]),
            upper.as_deref().map_or(Unbounded, Excluded),
        ))?;
        Ok(Box::new(entries.map(|row| {
            let (key, value) = row?;
            let name = str::from_utf8(&key[2..]).map_err(|_| invalid("invalid subject key"))?;
            Ok((name.to_owned(), link(value)?))
        })))
    }

    fn diff(&self, previous: Link) -> Result<Scan<Change>, Error> {
        let old = self.map.at(previous);
        if cursor(&old)?.1 != self.metadata {
            return Err(invalid("event index metadata mismatch"));
        }
        Ok(Box::new(old.diff_iter(&self.map)?.map(|row| {
            let change = row?;
            Ok((change.key, change.old, change.new))
        })))
    }

    fn replay(&self, project: &mut Project<'_>) -> Result<(), Error> {
        self.map.verify()?;
        let mut cursor = Cursor::default();
        let mut seen = HashSet::new();
        let mut latest = BTreeMap::new();
        for row in self.map.range((Excluded(b"".as_slice()), Unbounded))? {
            let (key, value) = row?;
            if key.starts_with(b"e/") {
                let position = event_position(&key, self.cursor.position)?;
                cursor.advance(position)?;
                let cid = link(value)?;
                if !seen.insert(cid) {
                    return Err(invalid("duplicate event in history"));
                }
                latest.insert(self.subject(position, cid, project)?, cid);
            } else if latest.remove(&key) != Some(link(value)?) {
                return Err(invalid("subject index disagrees with event history"));
            }
        }
        if cursor != self.cursor || !latest.is_empty() {
            return Err(invalid("incomplete event index"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use covalence_cas_memory::MemoryCas;
    use covalence_cas_trait::PutDrisl;

    use super::*;

    fn legacy_cursor(position: i64) -> Value {
        Value::Map(BTreeMap::from([(
            "position".into(),
            Value::Integer(position),
        )]))
    }

    #[test]
    fn legacy_roots_are_unchanged_and_can_be_extended_across_gaps() -> Result<(), Error> {
        let cas = Arc::new(MemoryCas::default());
        let a = cas.put_drisl(Value::Integer(1).encode().unwrap().into())?;
        let b = cas.put_drisl(Value::Integer(2).encode().unwrap().into())?;
        let mut project = |_, _, _| Ok("x".to_owned());
        let empty = ProllyEventIndex::open(cas.clone(), None, None)?;
        let legacy = Map::build(
            cas.clone(),
            [
                (Bytes::new(), legacy_cursor(1)),
                (event_key(1), Value::Link(a)),
                (subject_key("x"), Value::Link(a)),
            ],
        )?;
        assert_eq!(
            empty.append(&mut [Ok((1, a))].into_iter(), &mut project)?,
            legacy.root()
        );
        let first = ProllyEventIndex::open(cas.clone(), Some(legacy.root()), None)?;
        first.replay(&mut project)?;
        let last = i64::MAX as u64;
        let root = first.append(&mut [Ok((last, b))].into_iter(), &mut project)?;
        let head = ProllyEventIndex::open(cas.clone(), Some(root), None)?;
        head.check_anchor(Some((last, b)))?;
        let mut rows = Vec::new();
        head.replay(&mut |n, cid, _| {
            rows.push((n, cid));
            Ok("x".to_owned())
        })?;
        assert_eq!(rows, [(1, a), (last, b)]);
        for n in [last - 1, last, last + 1] {
            assert!(
                head.append(&mut [Ok((n, a))].into_iter(), &mut project)
                    .is_err()
            );
        }

        // Neither the anchor nor the subject head reveals this deletion.
        let dropped = head.map.apply([Edit::Remove(event_key(1))])?;
        let broken = ProllyEventIndex::open(cas, Some(dropped.root()), None)?;
        broken.check_anchor(Some((last, b)))?;
        assert!(matches!(
            broken.replay(&mut project),
            Err(Error::Invalid { .. })
        ));
        Ok(())
    }

    #[test]
    fn an_invalid_page_writes_no_nodes_and_replay_checks_earlier_pages() -> Result<(), Error> {
        let cas = Arc::new(MemoryCas::default());
        let cid = cas.put_drisl(Value::Null.encode().unwrap().into())?;
        let index = ProllyEventIndex::open(cas.clone(), None, None)?;
        let mut project = |_, _, _| Ok("subject".to_owned());
        let blocks = cas.len();
        let mut duplicate = [Ok((1, cid)), Ok((2, cid))].into_iter();
        assert!(index.append(&mut duplicate, &mut project).is_err());
        assert_eq!(cas.len(), blocks);

        let first = index.append(&mut [Ok((1, cid))].into_iter(), &mut project)?;
        let first = ProllyEventIndex::open(cas.clone(), Some(first), None)?;
        let root = first.append(&mut [Ok((2, cid))].into_iter(), &mut project)?;
        let after = ProllyEventIndex::open(cas, Some(root), None)?;
        assert!(matches!(
            after.replay(&mut project),
            Err(Error::Invalid { .. })
        ));
        first.replay(&mut project)?;
        Ok(())
    }

    #[test]
    fn scans_check_keys_and_links_as_they_are_read() -> Result<(), Error> {
        let cas = Arc::new(MemoryCas::default());
        let cid = cas.put_drisl(Value::Null.encode().unwrap().into())?;
        let root = Map::build(
            cas.clone(),
            [
                (Bytes::new(), legacy_cursor(2)),
                (event_key(1), Value::Link(cid)),
                (event_key(2), Value::Null),
                (Bytes::from_static(b"s/\xff"), Value::Link(cid)),
            ],
        )?
        .root();
        let index = ProllyEventIndex::open(cas, Some(root), None)?;
        let mut rows = index.range(1, None)?;
        assert_eq!(rows.next().unwrap()?, (1, cid));
        assert!(matches!(rows.next(), Some(Err(Error::Invalid { .. }))));
        assert!(matches!(
            index.prefix("")?.next(),
            Some(Err(Error::Invalid { .. }))
        ));
        Ok(())
    }
}

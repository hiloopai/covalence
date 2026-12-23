//! Project a pinned Covalence event index into the lifecycle of one root.

use std::collections::BTreeMap;

use covalence_cas_history::{
    Store,
    events::{Error, EventIndex, ProllyEventIndex},
};
use covalence_cas_trait::PutDrisl;
use covalence_lib_dasl::Value;

use crate::{
    Link, Record, RootId,
    event::{Event, Lifecycle},
};

/// A checked index and its lifecycle projection.
///
/// Each row is the standard position and link from [`EventIndex`]. The
/// subject is the root CID. Index metadata binds even an empty log to it.
pub struct History<Id> {
    store: Store,
    index: ProllyEventIndex,
    lifecycle: Lifecycle<Id>,
}

fn callback(source: impl Into<covalence_lib_error::BoxError>) -> Error {
    Error::Callback {
        source: source.into(),
    }
}

fn project<Id: RootId>(lifecycle: &mut Lifecycle<Id>, value: Value) -> Result<String, Error> {
    let change = Event::from_value(value).map_err(callback)?;
    lifecycle.apply(&change).map_err(callback)?;
    Ok(lifecycle.root().to_string())
}

impl<Id: RootId> History<Id> {
    /// Create an empty index or replay and verify an existing one.
    ///
    /// Linked items are references. Load them separately before using them.
    pub fn open(store: Store, id: Id, head: Option<Link>) -> Result<Self, Error> {
        let metadata = BTreeMap::from([("root".into(), Value::Link(id.into()))]);
        let index = ProllyEventIndex::open(store.clone(), head, Some(metadata))?;
        let mut lifecycle = Lifecycle::new(id);
        index.replay(&mut |_, _, record| project(&mut lifecycle, record))?;
        Ok(Self {
            store,
            index,
            lifecycle,
        })
    }

    /// Access the pinned root, cursor, range, subject and diff operations.
    pub fn index(&self) -> &impl EventIndex {
        &self.index
    }

    /// State computed at exactly this root.
    pub fn lifecycle(&self) -> &Lifecycle<Id> {
        &self.lifecycle
    }

    /// Store a transition and advance the local head only after validation.
    ///
    /// Idempotent requests and repeated attachments leave the head unchanged.
    /// On failure, unreferenced blocks can remain in the store. Publishing the
    /// new root to concurrent readers requires an external compare-and-swap.
    pub fn append(&mut self, event: &Event<Id>) -> Result<Link, Error> {
        let mut next = self.lifecycle.clone();
        next.apply(event).map_err(callback)?;
        if next == self.lifecycle {
            return Ok(self.index.root());
        }
        let bytes = event.encode().map_err(callback)?;
        let cid = self.store.put_bdasl(bytes.into())?;
        let mut rows = std::iter::once(Ok((self.index.position() + 1, cid)));
        let root = self.index.append(&mut rows, &mut |_, _, record| {
            if Event::<Id>::from_value(record).map_err(callback)? != *event {
                return Err(Error::Invalid {
                    reason: "stored transition mismatch",
                });
            }
            Ok(next.root().to_string())
        })?;
        self.index = ProllyEventIndex::open(
            self.store.clone(),
            Some(root),
            Some(self.index.metadata().clone()),
        )?;
        self.lifecycle = next;
        Ok(root)
    }
}

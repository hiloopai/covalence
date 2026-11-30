//! Checked nodes kept in memory, so that maps derived from one another load
//! and check each node once.
//!
//! How much is kept, and which nodes go first, is private to this module:
//! callers only load nodes through [`Cache::load`] and test the boundary rule
//! through [`Cache::is_chunk`].

use std::sync::{Arc, Mutex, MutexGuard};

use covalence_cas_trait::{Cas, GetExt};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_error::snafu::{OptionExt, ensure};
use hashlink::LruCache;

use crate::{
    Error, Layout, MalformedSnafu, MissingSnafu, NodeOf,
    build::is_chunk,
    node::{decode, names_node},
};

/// The most encoded bytes a [`Cache`] keeps.
const BUDGET: usize = 16 << 20;
const MAX_NODES: usize = 4096;

/// Decoded nodes by CID.
///
/// A node is kept once its bytes hash to its CID and decode. Up to
/// [`BUDGET`] bytes of encoded nodes and [`MAX_NODES`] nodes are kept, dropping the least recently
/// used; a larger node is returned but not kept, so it does not push out the
/// others.
///
/// For each kept node, the cache also remembers where the boundary rule was
/// found to end it: the level, and whether the node was closed (not the last
/// of its level). Checks that depend on the node's place in a tree are not
/// cached; the caller makes them at every load.
pub(crate) struct Cache<L: Layout> {
    nodes: Mutex<Nodes<L>>,
    read_through: bool,
}

impl<L: Layout> Default for Cache<L> {
    fn default() -> Self {
        Self {
            nodes: Mutex::default(),
            read_through: false,
        }
    }
}

struct Nodes<L: Layout> {
    lru: LruCache<Cid<Bdasl>, Kept<L>>,
    bytes: usize,
}

impl<L: Layout> Default for Nodes<L> {
    fn default() -> Self {
        let lru = LruCache::new_unbounded();
        Self { lru, bytes: 0 }
    }
}

struct Kept<L: Layout> {
    node: Arc<NodeOf<L>>,
    size: usize,
    // The allowed levels are 0 through 64. Bitsets also prevent concurrent
    // misses for the same level from accumulating duplicate records.
    open_ends: u128,
    closed_ends: u128,
}

impl<L: Layout> Cache<L> {
    pub(crate) fn read_through() -> Self {
        Self {
            read_through: true,
            ..Self::default()
        }
    }

    fn nodes(&self) -> MutexGuard<'_, Nodes<L>> {
        self.nodes.lock().unwrap()
    }

    /// The node at `cid`, checked as [`decode`] checks it.
    pub(crate) fn load(&self, cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Arc<NodeOf<L>>, Error> {
        ensure!(names_node(cid), MalformedSnafu { cid });
        // The store may enforce live authorization. In read-through mode the
        // cache skips decoding, never the checked read (not even on a miss).
        let fresh = if self.read_through {
            Some(cas.get_fact(&cid.into())?.context(MissingSnafu { cid })?)
        } else {
            None
        };
        if let Some(node) = self.nodes().lru.get(&cid).map(|kept| kept.node.clone()) {
            return Ok(node);
        }
        let fact = match fresh {
            Some(fact) => fact,
            None => cas.get_fact(&cid.into())?.context(MissingSnafu { cid })?,
        };
        let node = Arc::new(decode::<L>(fact.bytes()).context(MalformedSnafu { cid })?);
        let size = fact.bytes().len();
        if size <= BUDGET {
            self.nodes()
                .keep(cid, node.clone(), size, self.read_through);
        }
        Ok(node)
    }

    /// Whether the rule ends `node`, loaded from `cid`, at `level`, as
    /// [`is_chunk`] decides. A node that ends closed also ends open.
    pub(crate) fn is_chunk(
        &self,
        cid: Cid<Bdasl>,
        node: &NodeOf<L>,
        level: usize,
        closed: bool,
    ) -> bool {
        let bit = 1 << level;
        let known = self.nodes().lru.peek(&cid).is_some_and(|kept| {
            let ends = if closed {
                kept.closed_ends
            } else {
                kept.open_ends
            };
            ends & bit != 0
        });
        if known {
            return true;
        }
        let ends = is_chunk(level, &node.keys(), closed);
        if ends && let Some(kept) = self.nodes().lru.peek_mut(&cid) {
            kept.open_ends |= bit;
            if closed {
                kept.closed_ends |= bit;
            }
        }
        ends
    }
}

impl<L: Layout> Nodes<L> {
    fn keep(&mut self, cid: Cid<Bdasl>, node: Arc<NodeOf<L>>, size: usize, limit_nodes: bool) {
        let kept = Kept {
            node,
            size,
            open_ends: 0,
            closed_ends: 0,
        };
        if let Some(old) = self.lru.insert(cid, kept) {
            self.bytes -= old.size;
        }
        self.bytes += size;
        while (self.bytes > BUDGET || (limit_nodes && self.lru.len() > MAX_NODES))
            && let Some((_, old)) = self.lru.remove_lru()
        {
            self.bytes -= old.size;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_cas_memory::MemoryCas;
    use covalence_cas_trait::Cas;
    use covalence_lib_cid::{Codec, HashFn};

    #[test]
    fn read_through_reuses_decode_and_bounds_both_dimensions() {
        let store = MemoryCas::default().into_dyn();
        use crate::{LexiconLayout, LexiconTree};

        let empty = LexiconTree::empty(store.clone()).unwrap().root();
        let cache = Cache::<LexiconLayout>::read_through();
        let decoded = cache.load(&*store, empty).unwrap();
        assert!(Arc::ptr_eq(&decoded, &cache.load(&*store, empty).unwrap()));

        let mut kept = cache.nodes();
        for i in 0..MAX_NODES {
            let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &i.to_be_bytes());
            kept.keep(cid, decoded.clone(), 1, true);
        }
        assert_eq!(kept.lru.len(), MAX_NODES);
        assert_eq!(kept.bytes, MAX_NODES);
        assert!(kept.lru.peek(&empty).is_none());
        kept.keep(empty, decoded, BUDGET, true);
        assert_eq!(kept.lru.len(), 1);
        assert_eq!(kept.bytes, BUDGET);
    }
}

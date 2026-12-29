//! Loading and storing nodes on a [`Cas`]: the crate's only I/O.

use std::sync::Arc;

use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_error::snafu::ensure;

use crate::{
    Error, Layout, MalformedSnafu, RekeyedSnafu,
    build::MAX_HEIGHT,
    cache::Cache,
    decoded::{Branch, Decoded, Upper, upper_key},
    node::Block,
};

/// Store an encoded node, checking that the store finds it by its CID.
pub(crate) fn store(cas: &dyn Cas, (cid, bytes): Block) -> Result<(), Error> {
    let key = cas.put(bytes)?;
    ensure!(key.same_multihash(&cid.into()), RekeyedSnafu { cid });
    Ok(())
}

/// Loads nodes and checks their key bounds, counts and levels in the tree.
///
/// A leaf gives the tree's height. [`Loader::assume_height`] can also set it.
/// Once the height is known, the loader checks that each node is cut at its
/// level and that leaves occur at level zero.
pub(crate) struct Loader<L: Layout> {
    cas: Arc<dyn Cas>,
    cache: Arc<Cache<L>>,
    cache_leaves: bool,
    height: Option<usize>,
    waiting: Vec<Waiting<L>>,
    child_key: Vec<u8>,
    upper_key: Vec<u8>,
    fit_key: Vec<u8>,
}

/// A loaded node whose level is not yet known.
struct Waiting<L: Layout> {
    cid: Cid<Bdasl>,
    node: Arc<Decoded<L>>,
    depth: usize,
    leaf: bool,
    /// Whether the node is not the last of its level.
    closed: bool,
}

impl<L: Layout> Loader<L> {
    pub(crate) fn new(cas: Arc<dyn Cas>, cache: Arc<Cache<L>>) -> Self {
        Self {
            cas,
            cache,
            cache_leaves: true,
            height: None,
            waiting: Vec::new(),
            child_key: Vec::new(),
            upper_key: Vec::new(),
            fit_key: Vec::new(),
        }
    }

    pub(crate) fn streaming(mut self) -> Self {
        self.cache_leaves = false;
        self
    }

    pub(crate) fn height(&self) -> Option<usize> {
        self.height
    }

    /// Load the root at `cid`: a leaf, or a branch of at least two children.
    pub(crate) fn root(&mut self, cid: Cid<Bdasl>) -> Result<Arc<Decoded<L>>, Error> {
        let node = self.cache.load_for(&*self.cas, cid, self.cache_leaves)?;
        let one_child = node.branch().is_some_and(|branch| branch.len() < 2);
        ensure!(!one_child, MalformedSnafu { cid });
        self.check(cid, &node, 0, false)?;
        Ok(node)
    }

    /// Load a child and check its count, key, upper bound and position.
    pub(crate) fn child(
        &mut self,
        branch: &Branch<'_, L::Key>,
        i: usize,
        upper: &Upper<L>,
        depth: usize,
    ) -> Result<Arc<Decoded<L>>, Error> {
        let cid = branch.cid(i);
        let node = self.cache.load_for(&*self.cas, cid, self.cache_leaves)?;
        let key = branch.key(i, &mut self.child_key);
        let upper = upper_key(upper, &mut self.upper_key);
        ensure!(
            node.fits(key, branch.count(i), upper, &mut self.fit_key),
            MalformedSnafu { cid }
        );
        let closed = upper.is_some();
        self.check(cid, &node, depth, closed)?;
        Ok(node)
    }

    pub(crate) fn load_child(
        &mut self,
        cid: Cid<Bdasl>,
        key: &[u8],
        count: u64,
        upper: Option<&[u8]>,
        depth: usize,
    ) -> Result<Arc<Decoded<L>>, Error> {
        let node = self.cache.load_for(&*self.cas, cid, self.cache_leaves)?;
        ensure!(
            node.fits(key, count, upper, &mut self.fit_key),
            MalformedSnafu { cid }
        );
        self.check(cid, &node, depth, upper.is_some())?;
        Ok(node)
    }

    /// Load the leftmost path below `root`, which this loaded, and return
    /// the height.
    pub(crate) fn spine(&mut self, root: &Arc<Decoded<L>>) -> Result<usize, Error> {
        let (mut node, mut upper, mut depth) = (root.clone(), None, 0);
        while let Some(branch) = node.branch() {
            upper = node.upper(0, &upper);
            depth += 1;
            node = self.child(&branch, 0, &upper, depth)?;
        }
        Ok(depth)
    }

    /// Set the height, unknown so far, learned from another tree.
    pub(crate) fn assume_height(&mut self, height: usize) -> Result<(), Error> {
        self.height = Some(height);
        self.flush()
    }

    fn check(
        &mut self,
        cid: Cid<Bdasl>,
        node: &Arc<Decoded<L>>,
        depth: usize,
        closed: bool,
    ) -> Result<(), Error> {
        let leaf = node.branch().is_none();
        ensure!(leaf || depth < MAX_HEIGHT, MalformedSnafu { cid });
        if leaf {
            match self.height {
                Some(height) => ensure!(height == depth, MalformedSnafu { cid }),
                None => self.height = Some(depth),
            }
            // Only the root, the empty map, can be empty: others must fit a
            // child.
            if node.count() == 0 {
                return Ok(());
            }
        }
        self.waiting.push(Waiting {
            cid,
            node: node.clone(),
            depth,
            leaf,
            closed,
        });
        self.flush()
    }

    fn flush(&mut self) -> Result<(), Error> {
        let Some(height) = self.height else {
            return Ok(());
        };
        for node in self.waiting.drain(..) {
            let level = height
                .checked_sub(node.depth)
                .filter(|&level| level <= MAX_HEIGHT);
            let ok = level.is_some_and(|level| {
                (level == 0) == node.leaf
                    && self
                        .cache
                        .is_chunk(node.cid, &node.node, level, node.closed)
            });
            ensure!(ok, MalformedSnafu { cid: node.cid });
        }
        Ok(())
    }
}

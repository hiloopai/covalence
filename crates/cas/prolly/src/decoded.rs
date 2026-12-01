//! Cached nodes and a common view of both branch representations.

use std::sync::{Arc, Mutex};

use covalence_lib_cid::{Bdasl, Cid};

use crate::{Child, CidDict, CompactBranch, Entry, Layout, Node, NodeOf, build::ends_node};

pub(crate) type Dictionary = Arc<Mutex<CidDict>>;

/// A bound can point at a sibling key in an already loaded branch.
pub(crate) type Upper<L> = Option<(Arc<Decoded<L>>, usize)>;

pub(crate) fn upper_key<'a, L: Layout>(
    upper: &'a Upper<L>,
    scratch: &'a mut Vec<u8>,
) -> Option<&'a [u8]> {
    upper.as_ref().map(|(node, i)| node.key(*i, scratch))
}

pub(crate) enum Decoded<L: Layout> {
    Leaf(Vec<Entry<L>>),
    Branch(Vec<Child<L::Key>>),
    Compact(Box<CompactNode>),
}

pub(crate) struct CompactNode {
    branch: CompactBranch,
    dict: Dictionary,
}

impl Drop for CompactNode {
    fn drop(&mut self) {
        self.branch.release_slots(&mut self.dict.lock().unwrap());
    }
}

impl<L: Layout> Decoded<L> {
    pub(crate) fn new(node: NodeOf<L>, dict: Option<&Dictionary>) -> Self {
        match node {
            Node::Leaf(entries) => Self::Leaf(entries),
            Node::Branch(children) => {
                // Keep typed keys for layouts that cannot recover them.
                if let Some(dict) = dict
                    && L::decode_key(children[0].key.as_ref()).is_some()
                    && let Ok(branch) =
                        CompactBranch::from_children(&children, &mut dict.lock().unwrap())
                {
                    return Self::Compact(Box::new(CompactNode {
                        branch,
                        dict: dict.clone(),
                    }));
                }
                Self::Branch(children)
            }
        }
    }

    pub(crate) fn entries(&self) -> &[Entry<L>] {
        match self {
            Self::Leaf(entries) => entries,
            _ => &[],
        }
    }

    pub(crate) fn branch(&self) -> Option<Branch<'_, L::Key>> {
        match self {
            Self::Leaf(_) => None,
            Self::Branch(children) => Some(Branch::Plain(children)),
            Self::Compact(node) => Some(Branch::Compact(node)),
        }
    }

    pub(crate) fn upper(self: &Arc<Self>, i: usize, inherited: &Upper<L>) -> Upper<L> {
        if i + 1 == self.len() {
            inherited.clone()
        } else {
            Some((self.clone(), i + 1))
        }
    }

    pub(crate) fn count(&self) -> u64 {
        match self {
            Self::Leaf(entries) => entries.len() as u64,
            Self::Branch(children) => children.iter().map(|child| child.count).sum(),
            Self::Compact(node) => node.branch.total_count(),
        }
    }

    fn len(&self) -> usize {
        self.branch()
            .map_or_else(|| self.entries().len(), |branch| branch.len())
    }

    fn key<'a>(&'a self, i: usize, scratch: &'a mut Vec<u8>) -> &'a [u8] {
        self.branch().map_or_else(
            || self.entries()[i].0.as_ref(),
            |branch| branch.key(i, scratch),
        )
    }

    pub(crate) fn fits(
        &self,
        key: &[u8],
        count: u64,
        upper: Option<&[u8]>,
        scratch: &mut Vec<u8>,
    ) -> bool {
        let len = self.len();
        len != 0
            && self.count() == count
            && self.key(0, scratch) == key
            && upper.is_none_or(|upper| self.key(len - 1, scratch) < upper)
    }

    pub(crate) fn is_chunk(&self, level: usize, closed: bool) -> bool {
        let len = self.len();
        let mut scratch = Vec::new();
        len != 0
            && (0..len - 1).all(|i| !ends_node(level, self.key(i, &mut scratch), i + 1))
            && (!closed || ends_node(level, self.key(len - 1, &mut scratch), len))
    }
}

pub(crate) enum Branch<'a, K> {
    Plain(&'a [Child<K>]),
    Compact(&'a CompactNode),
}

impl<'a, K: AsRef<[u8]>> Branch<'a, K> {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Plain(children) => children.len(),
            Self::Compact(node) => node.branch.len(),
        }
    }

    pub(crate) fn key<'b>(&self, i: usize, scratch: &'b mut Vec<u8>) -> &'b [u8]
    where
        'a: 'b,
    {
        match self {
            Self::Plain(children) => children[i].key.as_ref(),
            Self::Compact(node) => {
                node.branch.key_into(i, scratch);
                scratch
            }
        }
    }

    pub(crate) fn cid(&self, i: usize) -> Cid<Bdasl> {
        match self {
            Self::Plain(children) => children[i].cid,
            Self::Compact(node) => node.dict.lock().unwrap().get(node.branch.slot(i)).unwrap(),
        }
    }

    pub(crate) fn count(&self, i: usize) -> u64 {
        match self {
            Self::Plain(children) => children[i].count,
            Self::Compact(node) => node.branch.count(i),
        }
    }

    pub(crate) fn child_for(&self, key: &[u8]) -> Option<usize> {
        match self {
            Self::Plain(children) => children
                .partition_point(|child| child.key.as_ref() <= key)
                .checked_sub(1),
            Self::Compact(node) => node.branch.child_for(key),
        }
    }
}

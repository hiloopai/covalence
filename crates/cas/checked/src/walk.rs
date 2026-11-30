use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use covalence_lib_cid::{Cid, Fact};

use crate::{Error, Operation, View};

/// Work limits retained across the entire legacy closure walk.
#[derive(Clone, Copy, Debug)]
pub struct WalkLimits {
    /// Number of unique blocks to read.
    pub blocks: usize,
    /// Total verified block bytes read.
    pub bytes: usize,
    /// Maximum link depth (roots are at depth zero).
    pub depth: usize,
    /// Number of root and child references to consider, including duplicates.
    pub references: usize,
}

/// The graph budget that stopped a traversal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetLimit {
    /// Unique verified blocks.
    Blocks,
    /// Verified payload bytes.
    Bytes,
    /// Longest path from a root.
    Depth,
    /// Reference occurrences.
    References,
    /// Link occurrences emitted by one block.
    LinksPerBlock,
    /// Metered operations.
    Work,
}

/// Limits on one checked graph operation.
#[derive(Clone, Copy, Debug)]
pub struct GraphLimits {
    /// Maximum unique verified blocks.
    pub max_blocks: usize,
    /// Maximum verified payload bytes.
    pub max_bytes: usize,
    /// Maximum path length in edges.
    pub max_depth: usize,
    /// Maximum edge occurrences, including duplicate links.
    pub max_references: usize,
    /// Maximum links emitted by one block, including duplicates.
    pub max_links_per_block: usize,
    /// Maximum reads, decode and extraction operations, policy calls and ID resolutions.
    pub max_work: usize,
}

/// Resources used by a successful checked graph operation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BudgetUsage {
    /// Unique verified blocks.
    pub blocks: usize,
    /// Verified payload bytes.
    pub bytes: usize,
    /// Longest path in edges from a selected root.
    pub max_path_depth: usize,
    /// Edge occurrences, including duplicate links.
    pub references: usize,
    /// Metered operations.
    pub work: usize,
    /// Cut-pinned entity ID resolver calls, also included in work.
    pub id_resolutions: usize,
}

pub(crate) fn exceeded(limit: BudgetLimit) -> Error {
    Error::BudgetExceeded { limit }
}

pub(crate) struct Work {
    used: AtomicUsize,
    limit: usize,
}

impl Work {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            limit,
        }
    }

    pub(crate) fn charge(&self) -> Result<(), Error> {
        self.used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                (used < self.limit).then(|| used + 1)
            })
            .map(|_| ())
            .map_err(|_| exceeded(BudgetLimit::Work))
    }

    pub(crate) fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }
}

enum Job {
    Enter(Cid, usize),
    Close(Cid, usize),
}

enum Node {
    Active,
    Closed(usize),
}

/// A live, in-process cursor bound to the original scope, roots and link decoder.
///
/// Pausing preserves the original lease and accumulated limits.
pub struct Walk<'a, F> {
    view: &'a View,
    links: F,
    pending: Vec<Job>,
    nodes: HashMap<Cid, Node>,
    heights: Vec<usize>,
    limits: GraphLimits,
    usage: BudgetUsage,
    work: Option<Arc<Work>>,
    selected_root: Option<Cid>,
    failed: bool,
}

impl<F> Walk<'_, F> {
    pub(crate) fn has_pending(&self) -> bool {
        self.pending.iter().any(|job| matches!(job, Job::Enter(..)))
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = Cid> + '_ {
        self.nodes.keys().copied()
    }

    /// Return the resources consumed so far, including the deepest observed path.
    ///
    /// Cursors from [`View::walk`] leave the work counter at zero.
    pub fn usage(&self) -> BudgetUsage {
        BudgetUsage {
            work: self.work.as_deref().map_or(0, Work::used),
            ..self.usage
        }
    }
}

impl View {
    /// Walk verified blocks depth first, in root and link order.
    ///
    /// The decoder must pass every link to the visitor and propagate its errors.
    /// Use checked export for a work limit and precise budget errors.
    pub fn walk<F>(&self, roots: &[Cid], limits: WalkLimits, links: F) -> Result<Walk<'_, F>, Error>
    where
        F: FnMut(&Fact, &mut dyn FnMut(Cid) -> Result<(), Error>) -> Result<(), Error>,
    {
        let references = limits
            .references
            .checked_sub(roots.len())
            .ok_or(Error::Budget)?;
        for key in roots {
            self.query(Operation::Read, *key, limits.bytes)?;
        }
        Ok(self.graph_walk(
            roots,
            GraphLimits {
                max_blocks: limits.blocks,
                max_bytes: limits.bytes,
                max_depth: limits.depth,
                max_references: references,
                max_links_per_block: usize::MAX,
                max_work: usize::MAX,
            },
            None,
            links,
        ))
    }

    /// Walk with strict graph and work budgets and report the exact limit exceeded.
    ///
    /// Each checked read, decoder invocation and live authority call costs one
    /// work unit. The decoder must enumerate every edge and propagate visitor errors.
    pub fn walk_bounded<F>(
        &self,
        roots: &[Cid],
        limits: GraphLimits,
        links: F,
    ) -> Result<Walk<'_, F>, Error>
    where
        F: FnMut(&Fact, &mut dyn FnMut(Cid) -> Result<(), Error>) -> Result<(), Error>,
    {
        if roots.len() > limits.max_work {
            return Err(exceeded(BudgetLimit::Work));
        }
        Ok(self.graph_walk(
            roots,
            limits,
            Some(Arc::new(Work::new(limits.max_work))),
            links,
        ))
    }

    pub(crate) fn graph_walk<'a, F>(
        &'a self,
        roots: &[Cid],
        limits: GraphLimits,
        work: Option<Arc<Work>>,
        links: F,
    ) -> Walk<'a, F> {
        Walk {
            view: self,
            links,
            limits,
            work,
            pending: roots.iter().rev().map(|key| Job::Enter(*key, 0)).collect(),
            nodes: HashMap::new(),
            heights: Vec::new(),
            usage: BudgetUsage::default(),
            selected_root: roots.first().copied(),
            failed: false,
        }
    }
}

impl<F> Walk<'_, F>
where
    F: FnMut(&Fact, &mut dyn FnMut(Cid) -> Result<(), Error>) -> Result<(), Error>,
{
    fn observe_depth(&mut self, depth: usize) -> Result<(), Error> {
        if depth > self.limits.max_depth {
            return Err(exceeded(BudgetLimit::Depth));
        }
        self.usage.max_path_depth = self.usage.max_path_depth.max(depth);
        Ok(())
    }

    fn next_block(&mut self) -> Result<Option<Fact>, Error> {
        while let Some(job) = self.pending.pop() {
            let (key, depth) = match job {
                Job::Enter(key, depth) => (key, depth),
                Job::Close(key, depth) => {
                    // The open frame accumulated the maximum child path using
                    // closed heights, including children skipped on this path.
                    let height = self.heights.pop().expect("open frame");
                    self.nodes.insert(key, Node::Closed(height));
                    self.record_height(depth, height);
                    continue;
                }
            };
            let bytes_left = self.limits.max_bytes - self.usage.bytes;
            match self.nodes.get(&key) {
                Some(Node::Active) => return Err(Error::Cycle),
                Some(Node::Closed(height)) => {
                    let height = *height;
                    self.view
                        .read_query(Operation::Read, key, bytes_left, self.work.as_deref())?;
                    self.observe_depth(
                        depth
                            .checked_add(height)
                            .ok_or_else(|| exceeded(BudgetLimit::Depth))?,
                    )?;
                    self.record_height(depth, height);
                    continue;
                }
                None => {}
            }
            self.observe_depth(depth)?;
            if self.usage.blocks == self.limits.max_blocks {
                return Err(exceeded(BudgetLimit::Blocks));
            }
            let found = match self.work.as_deref() {
                Some(work) => self.view.get_metered(key, bytes_left, work)?,
                None => self.view.get(key, bytes_left)?,
            };
            let fact = found.ok_or(
                match (self.work.is_some(), Some(key) == self.selected_root) {
                    (true, true) => Error::Absent,
                    (true, false) => Error::MissingDependency,
                    (false, _) => Error::Incomplete,
                },
            )?;
            self.usage.bytes += fact.bytes().len();
            self.usage.blocks += 1;
            self.nodes.insert(key, Node::Active);
            self.heights.push(0);
            self.pending.push(Job::Close(key, depth));
            let start = self.pending.len();
            if let Some(work) = &self.work {
                work.charge()?;
            }
            let mut edge_limit = None;
            let decoded = (self.links)(&fact, &mut |child| {
                let limit = if self.pending.len() - start == self.limits.max_links_per_block {
                    Some(BudgetLimit::LinksPerBlock)
                } else if self.usage.references == self.limits.max_references {
                    Some(BudgetLimit::References)
                } else {
                    None
                };
                if let Some(limit) = limit {
                    edge_limit = Some(limit);
                    return Err(exceeded(limit));
                }
                self.usage.references += 1;
                let next = depth
                    .checked_add(1)
                    .ok_or_else(|| exceeded(BudgetLimit::Depth))?;
                self.pending.push(Job::Enter(child, next));
                Ok(())
            });
            if let Some(limit) = edge_limit {
                return Err(exceeded(limit));
            }
            decoded?;
            self.pending[start..].reverse();
            self.view
                .read_query(Operation::Read, key, bytes_left, self.work.as_deref())?;
            return Ok(Some(fact));
        }
        Ok(None)
    }

    fn record_height(&mut self, depth: usize, height: usize) {
        if depth != 0 {
            let parent = self.heights.last_mut().expect("parent frame");
            *parent = (*parent).max(height + 1);
        }
    }
}

impl<F> Iterator for Walk<'_, F>
where
    F: FnMut(&Fact, &mut dyn FnMut(Cid) -> Result<(), Error>) -> Result<(), Error>,
{
    type Item = Result<Fact, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let step = self.next_block().map_err(|error| match error {
            Error::BudgetExceeded { .. } if self.work.is_none() => Error::Budget,
            other => other,
        });
        self.failed = step.is_err();
        step.transpose()
    }
}

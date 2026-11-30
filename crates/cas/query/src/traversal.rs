use std::{collections::VecDeque, sync::Arc};

use covalence_cas_set::{TypedSet, query_id};
use covalence_cas_trait::{Cas, map};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::BoxError;

use crate::{Answer, Boundary, Error, Gap, Work, require_kind};

/// A versioned edge in one immutable, caller-authorized view.
pub struct EdgeSpec<'a> {
    /// Versioned name of the edge rules.
    pub name: &'a str,
    /// Source row schema.
    pub input: &'a str,
    /// Target row schema.
    pub output: &'a str,
    /// Name of the pinned parameters, grant scope and semantic traversal boundaries.
    pub view: Cid<Bdasl>,
}

/// Coverage of one source's outgoing edges.
#[derive(Debug, Clone, Copy)]
pub enum Expansion {
    /// Every authorized edge required by the query was checked.
    Complete,
    /// Only the emitted positives are known; the source must be revisited.
    Partial(Boundary),
}

/// A deterministic, checked producer of one source row's outgoing edges.
pub trait Edge {
    /// Describe the same pinned relation throughout this evaluation.
    fn spec(&self) -> EdgeSpec<'_>;

    /// Emit only verified, authorized targets, in deterministic order.
    ///
    /// Stop when `emit` returns false. Missing evidence or a policy boundary
    /// leaves coverage partial; corrupt evidence is an error, not absence.
    fn expand(
        &mut self,
        source: &[u8],
        emit: &mut dyn FnMut(Bytes) -> bool,
    ) -> Result<Expansion, BoxError>;
}

/// Independent per-operation execution limits, not semantic traversal boundaries.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum number of source rows passed to the adapter.
    pub expansions: usize,
    /// Maximum number of distinct result rows, including seeds of a closure.
    pub rows: usize,
}

/// Take one edge step from every established input row.
pub fn image(
    cas: Arc<dyn Cas>,
    input: &Answer,
    edge: &mut dyn Edge,
    limits: Limits,
) -> Result<Answer, Error> {
    traverse(cas, input, edge, None, limits)
}

/// Follow zero through `max_depth` steps, including the seeds at depth zero.
///
/// A depth boundary is part of the query, so reaching it needs no more
/// evidence. Exhausting an execution limit with work left is partial instead.
/// A breadth-first walk expands each distinct row at most once.
pub fn closure(
    cas: Arc<dyn Cas>,
    seeds: &Answer,
    edge: &mut dyn Edge,
    max_depth: u32,
    limits: Limits,
) -> Result<Answer, Error> {
    traverse(cas, seeds, edge, Some(max_depth), limits)
}

fn traverse(
    cas: Arc<dyn Cas>,
    input: &Answer,
    edge: &mut dyn Edge,
    depth_limit: Option<u32>,
    limits: Limits,
) -> Result<Answer, Error> {
    let spec = edge.spec();
    require_kind(spec.input, input.known.kind())?;
    if depth_limit.is_some() {
        require_kind(spec.input, spec.output)?;
    }
    let kind = spec.output.to_owned();
    let operation = if depth_limit.is_some() {
        "closure.v1"
    } else {
        "image.v1"
    };
    let query = query_id(
        operation,
        &[input.query, spec.view],
        map([
            ("edge", Value::String(spec.name.into())),
            ("input", Value::String(spec.input.into())),
            ("output", Value::String(kind.clone())),
            (
                "depth",
                depth_limit.map_or(Value::Null, |depth| Value::Integer(depth.into())),
            ),
        ]),
    )?;

    let mut frontier = input.frontier.clone();
    let mut rows = std::collections::BTreeSet::new();
    let mut pending = VecDeque::new();
    let mut seeds = input.known.rows().iter();
    if let Some(max_depth) = depth_limit {
        for seed in seeds.by_ref() {
            if rows.len() == limits.rows {
                frontier.insert(Gap {
                    query,
                    work: Work::Suffix(seed.clone()),
                    boundary: Boundary::Rows,
                });
                break;
            }
            rows.insert(seed.clone());
            if max_depth > 0 {
                pending.push_back((seed.clone(), 0));
            }
        }
    }
    let mut fuel = limits.expansions;
    loop {
        let next = match depth_limit {
            None => seeds.next().map(|row| (row.clone(), 0)),
            Some(_) => pending.pop_front(),
        };
        let Some((source, depth)) = next else { break };
        let work = Work::Expand {
            source: source.clone(),
            depth,
        };
        if fuel == 0 {
            if depth_limit.is_none() {
                frontier.insert(Gap {
                    query,
                    work: Work::Suffix(source),
                    boundary: Boundary::Expansions,
                });
                break;
            }
            frontier.insert(Gap {
                query,
                work,
                boundary: Boundary::Expansions,
            });
            continue;
        }
        fuel -= 1;
        let mut overflow = false;
        let coverage = edge
            .expand(&source, &mut |row| {
                if overflow {
                    return false;
                }
                if rows.contains(&row) {
                    return true;
                }
                if rows.len() == limits.rows {
                    overflow = true;
                    return false;
                }
                if depth_limit.is_some_and(|bound| depth + 1 < bound) {
                    pending.push_back((row.clone(), depth + 1));
                }
                rows.insert(row);
                true
            })
            .map_err(|source| Error::Edge { source })?;
        if overflow {
            frontier.insert(Gap {
                query,
                work: work.clone(),
                boundary: Boundary::Rows,
            });
        }
        if let Expansion::Partial(boundary) = coverage {
            frontier.insert(Gap {
                query,
                work,
                boundary,
            });
        }
    }
    Ok(Answer {
        query,
        known: TypedSet::build(cas, &kind, rows)?,
        frontier,
    })
}

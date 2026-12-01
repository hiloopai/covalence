//! The built-in analyses, one per file, and the helpers they share.
//!
//! **Adding an analysis** takes one file and one line:
//!
//! 1. write `analyses/my_analysis.rs`: `use super::*;`, a unit struct, and
//!    an [`Analysis`] impl whose `run` reads the [`Ctx`] (the graph, the
//!    filtered [`View`], the roots, the trust profile and the analysis's
//!    `--param my_analysis.key=value` parameters) and returns an [`Output`]
//!    (metrics named `my_analysis.*`, per-declaration and per-module scores,
//!    groups, report lines);
//! 2. add `my_analysis::MyAnalysis` to the `analyses!` list below.
//!
//! `lean-graph analyses` lists it, `analyze`/`metrics` run it, its scores
//! land in `analysis_decl` (under `--scope`), and the viewer's "Top" tab
//! offers them without code changes. The Python package has the same path
//! for analyses written over NetworkX graphs (`lean_graph.store_scores`).

use crate::{Analysis, Ctx, algo, algo::Csr, format_value, metric_key};
use lean_graph_model::{
    EdgeKind, Kind, ModId,
    output::Output,
    view::{ConeMode, KindMask, View},
};
use rustc_hash::{FxHashMap, FxHashSet};

/// Declares the analysis modules and the registry, in report order.
macro_rules! analyses {
    ($($module:ident :: $ty:ident),* $(,)?) => {
        $(mod $module; pub use $module::$ty;)*
        /// The built-in analyses, in report order.
        pub fn registry() -> Vec<Box<dyn Analysis>> {
            vec![$(Box::new($ty)),*]
        }
    };
}

analyses! {
    size::Size,
    meta::Meta,
    degree::Degree,
    pagerank::PageRank,
    betweenness::Betweenness,
    cones::Cones,
    trust::Trust,
    dominators::Dominators,
    chains::Chains,
    kcore::KCore,
    leaves::Leaves,
    scc::Scc,
    imports::Imports,
    communities::Communities,
    duplicates::Duplicates,
    blowup::Blowup,
}

const TYPE: KindMask = 1 << EdgeKind::Type as u8;
const VALUE: KindMask = 1 << EdgeKind::Value as u8;
const CTOR: KindMask = 1 << EdgeKind::Ctor as u8;
const INDUCT: KindMask = 1 << EdgeKind::Induct as u8;

/// The view's edges as a weighted directed CSR.
pub fn csr(v: &View) -> Csr {
    Csr {
        off: v.out_off.clone(),
        to: v.out.clone(),
        w: v.out_weight.iter().map(|&w| w as f64).collect(),
    }
}

/// Indices of the `n` largest scores.
fn top(scores: &[f64], n: usize) -> Vec<u32> {
    let mut idx: Vec<u32> = (0..scores.len() as u32).collect();
    idx.sort_by(|a, b| {
        scores[*b as usize]
            .partial_cmp(&scores[*a as usize])
            .unwrap()
            .then(a.cmp(b))
    });
    idx.truncate(n);
    idx
}

fn describe(ctx: &Ctx, v: u32) -> String {
    let d = ctx.view.decl(v);
    format!(
        "{} [{}{}] ({})",
        ctx.name(v),
        d.kind.as_str(),
        d.subkind().map(|s| format!("/{s}")).unwrap_or_default(),
        ctx.graph.module_name(ctx.view.nodes[v as usize])
    )
}

/// A cone inside a view: roots, mode and subjects (local ids). Same rules
/// as [`lean_graph_model::view::cone_cut`].
pub struct ConeSpec<'a> {
    #[doc = "The root declaration indices."]
    pub roots: &'a [u32],
    #[doc = "The mode recorded for this value."]
    pub mode: ConeMode,
    #[doc = "The subjects recorded for this value."]
    pub subjects: &'a [u32],
    /// When set, only these view nodes may be entered (see [`raw_statement_mask`]).
    pub allowed: Option<&'a [bool]>,
}

/// The statement cone computed on the raw (unfolded) graph, mapped onto the
/// view. Folding merges a definition's abstracted proofs (`_proof_N`,
/// theorems) into it, which would let proof dependencies leak into a
/// statement cone; on the raw graph theorems are never entered.
pub fn raw_statement_mask(ctx: &Ctx, root: u32, subjects: &[u32]) -> Vec<bool> {
    let g = ctx.graph;
    let v = ctx.view;
    let out = lean_graph_model::view::Adj::new(g, false);
    let subj: Vec<u32> = subjects.iter().map(|&s| v.nodes[s as usize]).collect();
    let raw = lean_graph_model::view::cone_cut(
        g,
        &out,
        &[v.nodes[root as usize]],
        ConeMode::Statement,
        &subj,
    );
    let mut allowed = vec![false; v.len()];
    for (d, &inside) in raw.iter().enumerate() {
        if inside {
            // A folded member marks its representative.
            let r = lean_graph_model::aux::root(g, d as u32);
            for x in [d as u32, r] {
                if let Some(l) = v.local_of(x) {
                    allowed[l as usize] = true;
                }
            }
        }
    }
    allowed
}

impl ConeSpec<'_> {
    /// Which out-edges the cone follows from `v`.
    fn mask(&self, view: &View, v: u32) -> KindMask {
        match self.mode {
            ConeMode::Proof => !0,
            ConeMode::Statement => {
                if self.roots.contains(&v)
                    || self.subjects.contains(&v)
                    || !view.decl(v).kind.value_is_meaning()
                {
                    TYPE | INDUCT
                } else {
                    TYPE | INDUCT | VALUE | CTOR
                }
            }
        }
    }

    fn enters(&self, view: &View, t: u32) -> bool {
        (self.mode == ConeMode::Proof || view.decl(t).kind != Kind::Theorem)
            && self.allowed.is_none_or(|a| a[t as usize])
    }

    /// Successors of `v` inside the cone.
    pub fn succ(&self, view: &View, v: u32) -> Vec<u32> {
        let m = self.mask(view, v);
        view.succ_kinds(v)
            .filter(|&(t, k)| k & m != 0 && self.enters(view, t))
            .map(|(t, _)| t)
            .collect()
    }

    /// Membership mask.
    pub fn members(&self, view: &View) -> Vec<bool> {
        let mut seen = vec![false; view.len()];
        let mut stack = self.roots.to_vec();
        for &r in self.roots {
            seen[r as usize] = true;
        }
        while let Some(v) = stack.pop() {
            for t in self.succ(view, v) {
                if !seen[t as usize] {
                    seen[t as usize] = true;
                    stack.push(t);
                }
            }
        }
        seen
    }
}

/// The cone of local roots inside a view (no subjects).
pub fn view_cone(view: &View, roots: &[u32], mode: ConeMode) -> Vec<bool> {
    ConeSpec {
        roots,
        mode,
        subjects: &[],
        allowed: None,
    }
    .members(view)
}

/// The `subjects` parameter: declarations whose bodies a statement cone
/// does not enter (local ids of those in the view).
fn subjects(ctx: &Ctx) -> Vec<u32> {
    ctx.params
        .get("subjects")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_str())
        .filter_map(|s| ctx.graph.decl(s))
        .filter_map(|d| ctx.view.local_of(d))
        .collect()
}

fn local_roots(ctx: &Ctx) -> Vec<(String, u32)> {
    ctx.roots
        .iter()
        .filter_map(|&r| {
            ctx.view
                .local_of(r)
                .map(|l| (ctx.graph.key(r).into_owned(), l))
        })
        .collect()
}

fn lines_of(view: &View, v: u32) -> u64 {
    view.decl(v)
        .lines
        .map_or(0, |(a, b)| (b.saturating_sub(a) + 1) as u64)
}

/// A constructor's inductive (local id) when both are in the view, else the node.
fn family(v: &View, x: u32) -> u32 {
    let d = v.decl(x);
    if d.kind == Kind::Ctor
        && let Some(l) = d.ctor_of.and_then(|i| v.local_of(i))
    {
        return l;
    }
    x
}

/// Successors for condensation: an inductive and its constructors count as
/// one family (a constructor points only at its inductive, and uses of a
/// constructor are uses of its inductive), since otherwise every inductive
/// would form a cycle with its constructors through its folded recursors.
fn family_succ(v: &View, x: u32) -> Vec<u32> {
    let f = family(v, x);
    if f != x {
        return vec![f];
    }
    let mut out: Vec<u32> = v
        .succ(x)
        .iter()
        .map(|&t| family(v, t))
        .filter(|&t| t != x)
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// The SCC condensation of a view over [`family_succ`]: component of each
/// node, components in reverse topological order.
fn condense(v: &View) -> (Vec<u32>, usize) {
    let succ = |x: u32| family_succ(v, x);
    algo::scc(v.len(), &succ)
}

/// A shortest dependency path from `a` to `b` in a view (BFS), as local ids.
pub fn shortest_path(v: &View, a: u32, b: u32) -> Option<Vec<u32>> {
    let mut prev = vec![u32::MAX; v.len()];
    prev[a as usize] = a;
    let mut queue = std::collections::VecDeque::from([a]);
    while let Some(x) = queue.pop_front() {
        if x == b {
            let mut path = vec![b];
            let mut y = b;
            while y != a {
                y = prev[y as usize];
                path.push(y);
            }
            path.reverse();
            return Some(path);
        }
        for &t in v.succ(x) {
            if prev[t as usize] == u32::MAX {
                prev[t as usize] = x;
                queue.push_back(t);
            }
        }
    }
    None
}

/// Module dependencies derived from declaration edges (Makwana's
/// `DEPENDS_ON`, weighted by the number of declaration edges).
pub fn module_uses(v: &View) -> FxHashMap<(ModId, ModId), u64> {
    let mut w: FxHashMap<(ModId, ModId), u64> = FxHashMap::default();
    for s in 0..v.len() as u32 {
        let Some(sm) = v.decl(s).module else { continue };
        let a = v.out_off[s as usize] as usize;
        for (p, &t) in v.succ(s).iter().enumerate() {
            if let Some(tm) = v.decl(t).module
                && tm != sm
            {
                *w.entry((sm, tm)).or_default() += v.out_weight[a + p] as u64;
            }
        }
    }
    w
}

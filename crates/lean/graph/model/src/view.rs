//! Compressed views of the graph, and cones.
//!
//! [`Adj`] is the raw graph in compressed sparse row form (one per
//! direction). [`View`] is a *filtered, folded* subgraph with dense local
//! node ids, deduplicated edges (a bit mask of the edge kinds merged into
//! each, and a weight), and both directions; every analysis runs on a view.

use crate::{DeclId, EdgeKind, Graph, aux};

/// A bit mask of [`EdgeKind`]s.
pub type KindMask = u8;

#[doc = "Return or compute mask from the supplied inputs."]
pub fn mask(kinds: &[EdgeKind]) -> KindMask {
    kinds.iter().fold(0, |m, k| m | (1 << *k as u8))
}

#[doc = "The all kinds tag or flag."]
pub const ALL_KINDS: KindMask = 0x7f;

/// Compressed adjacency of the raw graph in one direction.
pub struct Adj {
    off: Vec<u32>,
    to: Vec<DeclId>,
    kind: Vec<EdgeKind>,
}

impl Adj {
    /// Out-edges (`reverse = false`) or in-edges (`reverse = true`).
    pub fn new(g: &Graph, reverse: bool) -> Adj {
        let n = g.decls.len();
        let mut deg = vec![0u32; n + 1];
        for e in &g.edges {
            let s = if reverse { e.dst } else { e.src };
            deg[s as usize + 1] += 1;
        }
        for i in 0..n {
            deg[i + 1] += deg[i];
        }
        let mut fill = deg.clone();
        let mut to = vec![0; g.edges.len()];
        let mut kind = vec![EdgeKind::Type; g.edges.len()];
        for e in &g.edges {
            let (s, t) = if reverse {
                (e.dst, e.src)
            } else {
                (e.src, e.dst)
            };
            let p = fill[s as usize] as usize;
            to[p] = t;
            kind[p] = e.kind;
            fill[s as usize] += 1;
        }
        Adj { off: deg, to, kind }
    }

    #[doc = "Typed declaration dependencies."]
    pub fn edges(&self, d: DeclId) -> impl Iterator<Item = (DeclId, EdgeKind)> + '_ {
        let (a, b) = (
            self.off[d as usize] as usize,
            self.off[d as usize + 1] as usize,
        );
        self.to[a..b]
            .iter()
            .copied()
            .zip(self.kind[a..b].iter().copied())
    }
}

/// Which cone of a set of roots.
#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConeMode {
    /// Everything the roots depend on, through types, values and
    /// constructors (what the kernel checks: the proof cone).
    Proof,
    /// What one must read to understand the roots' *statements*: the roots'
    /// types, then for each declaration reached its type, and its value and
    /// constructors. Theorems are never entered (proof irrelevance: which
    /// proof a term mentions does not change its meaning).
    Statement,
}

/// The cone of `roots` in the raw graph (`out` = [`Adj::new`]`(g, false)`):
/// a membership mask over all declarations, roots included.
pub fn cone(g: &Graph, out: &Adj, roots: &[DeclId], mode: ConeMode) -> Vec<bool> {
    cone_with(g, out, roots, mode, &Cut::default())
}

/// Where a cone stops.
///
/// - **Subjects** (statement cones only): declarations under verification,
///   e.g. the compiler in a compiler-correctness statement. Their types are
///   read but not their bodies: those are what is being proved about, not
///   part of the specification.
/// - **Trusted** declarations ([`crate::trust`]): a base whose meaning is
///   assumed. They are included when reached (the frontier) but not
///   entered at all, in either mode.
///
/// Roots are always entered. Empty masks cut nothing.
#[derive(Clone, Debug, Default)]
pub struct Cut {
    #[doc = "The subjects recorded for this value."]
    pub subjects: Vec<bool>,
    #[doc = "The trusted recorded for this value."]
    pub trusted: Vec<bool>,
}

impl Cut {
    /// Subjects from a list, trusted declarations from a mask.
    pub fn new(g: &Graph, subjects: &[DeclId], trusted: Vec<bool>) -> Cut {
        let mut s = vec![
            false;
            if subjects.is_empty() {
                0
            } else {
                g.decls.len()
            }
        ];
        for &d in subjects {
            s[d as usize] = true;
        }
        Cut {
            subjects: s,
            trusted,
        }
    }

    #[doc = "Return or compute is subject from the supplied inputs."]
    pub fn is_subject(&self, d: DeclId) -> bool {
        self.subjects.get(d as usize).copied().unwrap_or(false)
    }

    #[doc = "Return or compute is trusted from the supplied inputs."]
    pub fn is_trusted(&self, d: DeclId) -> bool {
        self.trusted.get(d as usize).copied().unwrap_or(false)
    }
}

/// [`cone`] with subjects (see [`Cut`]).
pub fn cone_cut(
    g: &Graph,
    out: &Adj,
    roots: &[DeclId],
    mode: ConeMode,
    subjects: &[DeclId],
) -> Vec<bool> {
    cone_with(g, out, roots, mode, &Cut::new(g, subjects, Vec::new()))
}

/// [`cone`], cut at subjects and at a trusted base.
pub fn cone_with(g: &Graph, out: &Adj, roots: &[DeclId], mode: ConeMode, cut: &Cut) -> Vec<bool> {
    cone_visit(g, out, roots, mode, cut, |_, _| {})
}

/// [`cone_with`], calling `on_edge(from, to)` for every edge the cone
/// follows (whether or not `to` was already reached).
pub fn cone_visit(
    g: &Graph,
    out: &Adj,
    roots: &[DeclId],
    mode: ConeMode,
    cut: &Cut,
    mut on_edge: impl FnMut(DeclId, DeclId),
) -> Vec<bool> {
    let mut seen = vec![false; g.decls.len()];
    let mut is_root = vec![false; g.decls.len()];
    let mut stack: Vec<DeclId> = Vec::new();
    for &r in roots {
        is_root[r as usize] = true;
        if !seen[r as usize] {
            seen[r as usize] = true;
            stack.push(r);
        }
    }
    while let Some(d) = stack.pop() {
        let root = is_root[d as usize];
        if !root && cut.is_trusted(d) {
            continue;
        }
        let kind = g.decls[d as usize].kind;
        let body = !root && kind.value_is_meaning() && !cut.is_subject(d);
        for (t, k) in out.edges(d) {
            let follow = match mode {
                ConeMode::Proof => k != EdgeKind::AuxOf,
                ConeMode::Statement => {
                    g.decls[t as usize].kind != crate::Kind::Theorem
                        && match k {
                            EdgeKind::Type | EdgeKind::Induct => true,
                            EdgeKind::Value | EdgeKind::Ctor => body,
                            _ => false,
                        }
                }
            };
            if follow {
                on_edge(d, t);
                if !seen[t as usize] {
                    seen[t as usize] = true;
                    stack.push(t);
                }
            }
        }
    }
    seen
}

/// The reverse cone: every declaration that (transitively) uses a root,
/// through any use edge (`inn` = [`Adj::new`]`(g, true)`).
pub fn reverse_cone(g: &Graph, inn: &Adj, roots: &[DeclId]) -> Vec<bool> {
    let mut seen = vec![false; g.decls.len()];
    let mut stack: Vec<DeclId> = roots.to_vec();
    for &r in roots {
        seen[r as usize] = true;
    }
    while let Some(d) = stack.pop() {
        for (s, k) in inn.edges(d) {
            if k != EdgeKind::AuxOf && !seen[s as usize] {
                seen[s as usize] = true;
                stack.push(s);
            }
        }
    }
    seen
}

/// How auxiliary declarations are treated when building a view.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Fold {
    /// Keep every declaration as its own node.
    #[serde(rename = "none")]
    None,
    /// Merge each auxiliary declaration into its non-auxiliary ancestor.
    #[default]
    #[serde(rename = "aux")]
    Aux,
    /// Also merge constructors into their inductive.
    #[serde(rename = "aux+ctors")]
    AuxCtors,
}

/// The representative of every declaration under `fold`.
pub fn representatives(g: &Graph, fold: Fold) -> Vec<DeclId> {
    (0..g.decls.len() as DeclId)
        .map(|d| match fold {
            Fold::None => d,
            Fold::Aux | Fold::AuxCtors => {
                let mut r = aux::root(g, d);
                if fold == Fold::AuxCtors
                    && g.decls[r as usize].kind == crate::Kind::Ctor
                    && let Some(i) = g.decls[r as usize].ctor_of
                {
                    r = aux::root(g, i);
                }
                r
            }
        })
        .collect()
}

/// A filtered and folded subgraph with dense local ids.
pub struct View<'g> {
    #[doc = "The underlying declaration dependency graph."]
    pub graph: &'g Graph,
    /// Local id → declaration.
    pub nodes: Vec<DeclId>,
    /// Declaration → local id (`u32::MAX` when not in the view).
    pub local: Vec<u32>,
    /// Out-edges: offsets into `out`.
    pub out_off: Vec<u32>,
    #[doc = "Targets of outgoing edges."]
    pub out: Vec<u32>,
    #[doc = "Kind masks of outgoing edges."]
    pub out_kinds: Vec<KindMask>,
    #[doc = "Weights of outgoing edges."]
    pub out_weight: Vec<u32>,
    #[doc = "Offsets into incoming adjacency arrays."]
    pub in_off: Vec<u32>,
    #[doc = "Sources of incoming edges."]
    pub inn: Vec<u32>,
    /// Number of declarations folded into each node (itself included).
    pub members: Vec<u32>,
}

#[doc = "Sentinel for an absent local node index."]
pub const NONE: u32 = u32::MAX;

impl<'g> View<'g> {
    /// Builds the view of the declarations with `keep[d]`, merging each into
    /// `rep[d]` (which must also be kept, or the declaration is dropped), and
    /// keeping edges whose kind is in `kinds` and that `edge_ok` accepts.
    pub fn build(
        g: &'g Graph,
        keep: &[bool],
        rep: &[DeclId],
        kinds: KindMask,
        edge_ok: &dyn Fn(&crate::Edge) -> bool,
    ) -> View<'g> {
        let n = g.decls.len();
        let mut local = vec![NONE; n];
        let mut nodes = Vec::new();
        let mut members = Vec::new();
        for d in 0..n {
            let r = rep[d] as usize;
            if keep[d] && keep[r] {
                if local[r] == NONE {
                    local[r] = nodes.len() as u32;
                    nodes.push(r as DeclId);
                    members.push(0);
                }
                members[local[r] as usize] += 1;
            }
        }
        // Map folded members to their representative's local id.
        let mut lid = vec![NONE; n];
        for d in 0..n {
            let r = rep[d] as usize;
            if keep[d] && keep[r] {
                lid[d] = local[r];
            }
        }
        let mut pairs: Vec<(u32, u32, KindMask)> = Vec::new();
        for e in &g.edges {
            if kinds & (1 << e.kind as u8) == 0 {
                continue;
            }
            let (s, t) = (lid[e.src as usize], lid[e.dst as usize]);
            if s == NONE || t == NONE || s == t || !edge_ok(e) {
                continue;
            }
            pairs.push((s, t, 1 << e.kind as u8));
        }
        pairs.sort_unstable_by_key(|p| (p.0, p.1));
        let m = nodes.len();
        let mut out_off = vec![0u32; m + 1];
        let mut out = Vec::new();
        let mut out_kinds = Vec::new();
        let mut out_weight = Vec::new();
        let mut i = 0;
        while i < pairs.len() {
            let (s, t, _) = pairs[i];
            let mut km = 0;
            let mut w = 0;
            while i < pairs.len() && pairs[i].0 == s && pairs[i].1 == t {
                km |= pairs[i].2;
                w += 1;
                i += 1;
            }
            out.push(t);
            out_kinds.push(km);
            out_weight.push(w);
            out_off[s as usize + 1] += 1;
        }
        for i in 0..m {
            out_off[i + 1] += out_off[i];
        }
        let mut in_off = vec![0u32; m + 1];
        for &t in &out {
            in_off[t as usize + 1] += 1;
        }
        for i in 0..m {
            in_off[i + 1] += in_off[i];
        }
        let mut fill = in_off.clone();
        let mut inn = vec![0u32; out.len()];
        for s in 0..m {
            for &t in &out[out_off[s] as usize..out_off[s + 1] as usize] {
                let t = t as usize;
                inn[fill[t] as usize] = s as u32;
                fill[t] += 1;
            }
        }
        View {
            graph: g,
            nodes,
            local,
            out_off,
            out,
            out_kinds,
            out_weight,
            in_off,
            inn,
            members,
        }
    }

    #[doc = "Return the number of entries."]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    #[doc = "Whether there are no entries."]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    #[doc = "Return the number of edges in this view."]
    pub fn edge_count(&self) -> usize {
        self.out.len()
    }

    #[doc = "The successor indices of a local view node."]
    pub fn succ(&self, v: u32) -> &[u32] {
        &self.out[self.out_off[v as usize] as usize..self.out_off[v as usize + 1] as usize]
    }

    #[doc = "The predecessor indices of a local view node."]
    pub fn pred(&self, v: u32) -> &[u32] {
        &self.inn[self.in_off[v as usize] as usize..self.in_off[v as usize + 1] as usize]
    }

    /// Out-edges with their kind masks.
    pub fn succ_kinds(&self, v: u32) -> impl Iterator<Item = (u32, KindMask)> + '_ {
        let (a, b) = (
            self.out_off[v as usize] as usize,
            self.out_off[v as usize + 1] as usize,
        );
        self.out[a..b]
            .iter()
            .copied()
            .zip(self.out_kinds[a..b].iter().copied())
    }

    #[doc = "Return or compute decl from the supplied inputs."]
    pub fn decl(&self, v: u32) -> &crate::Decl {
        &self.graph.decls[self.nodes[v as usize] as usize]
    }

    /// Local id of a declaration (or of its representative), if in the view.
    pub fn local_of(&self, d: DeclId) -> Option<u32> {
        let l = self.local[d as usize];
        (l != NONE).then_some(l)
    }
}

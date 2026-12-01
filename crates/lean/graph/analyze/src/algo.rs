//! Generic graph algorithms over adjacency given as closures or CSR arrays.
//! Nothing here knows about Lean.

use rustc_hash::FxHashMap;

/// Compressed adjacency: `off[v]..off[v+1]` indexes `to` (and `w`).
#[derive(Clone, Debug, Default)]
pub struct Csr {
    #[doc = "The off recorded for this value."]
    pub off: Vec<u32>,
    #[doc = "The to recorded for this value."]
    pub to: Vec<u32>,
    #[doc = "The w recorded for this value."]
    pub w: Vec<f64>,
}

impl Csr {
    #[doc = "Return or compute n from the supplied inputs."]
    pub fn n(&self) -> usize {
        self.off.len().saturating_sub(1)
    }

    #[doc = "Return or compute nbrs from the supplied inputs."]
    pub fn nbrs(&self, v: u32) -> impl Iterator<Item = (u32, f64)> + '_ {
        let (a, b) = (
            self.off[v as usize] as usize,
            self.off[v as usize + 1] as usize,
        );
        self.to[a..b]
            .iter()
            .copied()
            .zip(self.w[a..b].iter().copied())
    }

    /// From `(u, v, w)` triples over `n` nodes; duplicate pairs are summed.
    pub fn from_edges(n: usize, mut edges: Vec<(u32, u32, f64)>) -> Csr {
        edges.sort_unstable_by_key(|e| (e.0, e.1));
        let mut off = vec![0u32; n + 1];
        let mut to = Vec::with_capacity(edges.len());
        let mut w = Vec::with_capacity(edges.len());
        let mut i = 0;
        while i < edges.len() {
            let (u, v, mut x) = edges[i];
            i += 1;
            while i < edges.len() && edges[i].0 == u && edges[i].1 == v {
                x += edges[i].2;
                i += 1;
            }
            to.push(v);
            w.push(x);
            off[u as usize + 1] += 1;
        }
        for i in 0..n {
            off[i + 1] += off[i];
        }
        Csr { off, to, w }
    }

    /// The undirected version of a directed graph (`u–v` with summed weights,
    /// no self-loops).
    pub fn undirected(&self) -> Csr {
        let mut e = Vec::with_capacity(self.to.len() * 2);
        for u in 0..self.n() as u32 {
            for (v, w) in self.nbrs(u) {
                if u != v {
                    e.push((u, v, w));
                    e.push((v, u, w));
                }
            }
        }
        Csr::from_edges(self.n(), e)
    }
}

/// Strongly connected components (iterative Tarjan). Returns the component
/// of each node; components are numbered in reverse topological order
/// (a component's successors have smaller numbers).
pub fn scc(n: usize, succ: &dyn Fn(u32) -> Vec<u32>) -> (Vec<u32>, usize) {
    const UNSEEN: u32 = u32::MAX;
    let mut index = vec![UNSEEN; n];
    let mut low = vec![0u32; n];
    let mut on = vec![false; n];
    let mut comp = vec![UNSEEN; n];
    let mut stack: Vec<u32> = Vec::new();
    let mut next = 0u32;
    let mut ncomp = 0u32;
    for s in 0..n as u32 {
        if index[s as usize] != UNSEEN {
            continue;
        }
        let mut call: Vec<(u32, Vec<u32>, usize)> = vec![(s, succ(s), 0)];
        index[s as usize] = next;
        low[s as usize] = next;
        next += 1;
        stack.push(s);
        on[s as usize] = true;
        while let Some((v, ns, i)) = call.last_mut() {
            let v = *v;
            if *i < ns.len() {
                let w = ns[*i];
                *i += 1;
                if index[w as usize] == UNSEEN {
                    index[w as usize] = next;
                    low[w as usize] = next;
                    next += 1;
                    stack.push(w);
                    on[w as usize] = true;
                    call.push((w, succ(w), 0));
                } else if on[w as usize] {
                    low[v as usize] = low[v as usize].min(index[w as usize]);
                }
            } else {
                call.pop();
                if let Some((p, _, _)) = call.last() {
                    let p = *p as usize;
                    low[p] = low[p].min(low[v as usize]);
                }
                if low[v as usize] == index[v as usize] {
                    loop {
                        let w = stack.pop().unwrap();
                        on[w as usize] = false;
                        comp[w as usize] = ncomp;
                        if w == v {
                            break;
                        }
                    }
                    ncomp += 1;
                }
            }
        }
    }
    (comp, ncomp as usize)
}

/// PageRank with damping `d`: rank flows along edges `u → v` (from user to
/// used); dangling mass is spread uniformly. Stops when the L1 change is
/// below `tol` or after `iters` iterations.
pub fn pagerank(n: usize, out: &Csr, d: f64, iters: usize, tol: f64) -> (Vec<f64>, usize) {
    if n == 0 {
        return (Vec::new(), 0);
    }
    let mut r = vec![1.0 / n as f64; n];
    let outdeg: Vec<f64> = (0..n as u32)
        .map(|u| out.nbrs(u).map(|(_, w)| w).sum())
        .collect();
    let mut it = 0;
    for _ in 0..iters {
        it += 1;
        let mut next = vec![0.0; n];
        let mut dangling = 0.0;
        for u in 0..n {
            if outdeg[u] == 0.0 {
                dangling += r[u];
                continue;
            }
            let share = r[u] / outdeg[u];
            for (v, w) in out.nbrs(u as u32) {
                next[v as usize] += share * w;
            }
        }
        let base = (1.0 - d) / n as f64 + d * dangling / n as f64;
        let mut diff = 0.0;
        for v in 0..n {
            let x = base + d * next[v];
            diff += (x - r[v]).abs();
            next[v] = x;
        }
        r = next;
        if diff < tol {
            break;
        }
    }
    (r, it)
}

/// Immediate dominators from `root` over the nodes reachable from it
/// (Cooper, Harvey and Kennedy, "A Simple, Fast Dominance Algorithm").
/// Returns `idom[v]` (`u32::MAX` when unreachable; `idom[root] = root`).
pub fn dominators(n: usize, root: u32, succ: &dyn Fn(u32) -> Vec<u32>) -> Vec<u32> {
    const NONE: u32 = u32::MAX;
    // Reverse postorder by iterative DFS.
    let mut order: Vec<u32> = Vec::new();
    let mut seen = vec![false; n];
    let mut stack: Vec<(u32, Vec<u32>, usize)> = vec![(root, succ(root), 0)];
    seen[root as usize] = true;
    while let Some((v, ns, i)) = stack.last_mut() {
        if *i < ns.len() {
            let w = ns[*i];
            *i += 1;
            if !seen[w as usize] {
                seen[w as usize] = true;
                stack.push((w, succ(w), 0));
            }
        } else {
            order.push(*v);
            stack.pop();
        }
    }
    order.reverse();
    let mut rpo = vec![NONE; n];
    for (i, &v) in order.iter().enumerate() {
        rpo[v as usize] = i as u32;
    }
    let mut preds: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    for &v in &order {
        for w in succ(v) {
            if rpo[w as usize] != NONE {
                preds.entry(w).or_default().push(v);
            }
        }
    }
    let mut idom = vec![NONE; n];
    idom[root as usize] = root;
    let intersect = |idom: &[u32], mut a: u32, mut b: u32| {
        while a != b {
            while rpo[a as usize] > rpo[b as usize] {
                a = idom[a as usize];
            }
            while rpo[b as usize] > rpo[a as usize] {
                b = idom[b as usize];
            }
        }
        a
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &v in order.iter().skip(1) {
            let mut new = NONE;
            for &p in preds.get(&v).into_iter().flatten() {
                if idom[p as usize] == NONE {
                    continue;
                }
                new = if new == NONE {
                    p
                } else {
                    intersect(&idom, p, new)
                };
            }
            if new != NONE && idom[v as usize] != new {
                idom[v as usize] = new;
                changed = true;
            }
        }
    }
    idom
}

/// Core numbers of an undirected graph (Batagelj and Zaversnik, O(m)).
pub fn core_numbers(g: &Csr) -> Vec<u32> {
    let n = g.n();
    let mut deg: Vec<u32> = (0..n).map(|v| g.off[v + 1] - g.off[v]).collect();
    let maxd = deg.iter().copied().max().unwrap_or(0) as usize;
    let mut bins = vec![0u32; maxd + 2];
    for &d in &deg {
        bins[d as usize] += 1;
    }
    let mut start = 0;
    for b in bins.iter_mut() {
        let c = *b;
        *b = start;
        start += c;
    }
    let mut pos = vec![0u32; n];
    let mut vert = vec![0u32; n];
    for v in 0..n {
        pos[v] = bins[deg[v] as usize];
        vert[pos[v] as usize] = v as u32;
        bins[deg[v] as usize] += 1;
    }
    for d in (1..bins.len()).rev() {
        bins[d] = bins[d - 1];
    }
    bins[0] = 0;
    for i in 0..n {
        let v = vert[i] as usize;
        for (u, _) in g.nbrs(v as u32) {
            let u = u as usize;
            if deg[u] > deg[v] {
                let du = deg[u] as usize;
                let pu = pos[u] as usize;
                let pw = bins[du] as usize;
                let w = vert[pw] as usize;
                if u != w {
                    pos[u] = pw as u32;
                    vert[pu] = w as u32;
                    pos[w] = pu as u32;
                    vert[pw] = u as u32;
                }
                bins[du] += 1;
                deg[u] -= 1;
            }
        }
    }
    deg
}

/// Newman modularity of a partition of an undirected weighted graph.
pub fn modularity(g: &Csr, part: &[u32]) -> f64 {
    let m2: f64 = g.w.iter().sum();
    if m2 == 0.0 {
        return 0.0;
    }
    let k = part.iter().copied().max().map_or(0, |x| x as usize + 1);
    let mut inside = vec![0.0; k];
    let mut tot = vec![0.0; k];
    for u in 0..g.n() as u32 {
        for (v, w) in g.nbrs(u) {
            tot[part[u as usize] as usize] += w;
            if part[u as usize] == part[v as usize] {
                inside[part[u as usize] as usize] += w;
            }
        }
    }
    (0..k).map(|c| inside[c] / m2 - (tot[c] / m2).powi(2)).sum()
}

/// Louvain community detection (Blondel et al. 2008) on an undirected
/// weighted graph: local moving, then aggregation, until no improvement.
/// Deterministic (nodes visited in index order).
pub fn louvain(g: &Csr, resolution: f64) -> Vec<u32> {
    let n0 = g.n();
    let mut membership: Vec<u32> = (0..n0 as u32).collect();
    let mut cur = g.clone();
    loop {
        let n = cur.n();
        let m2: f64 = cur.w.iter().sum();
        if m2 == 0.0 {
            break;
        }
        let k: Vec<f64> = (0..n as u32)
            .map(|u| cur.nbrs(u).map(|(_, w)| w).sum())
            .collect();
        let mut comm: Vec<u32> = (0..n as u32).collect();
        let mut tot: Vec<f64> = k.clone();
        let mut moved_any = false;
        let mut nbw: FxHashMap<u32, f64> = FxHashMap::default();
        loop {
            let mut moved = 0usize;
            for u in 0..n {
                let cu = comm[u];
                nbw.clear();
                let mut self_loop = 0.0;
                for (v, w) in cur.nbrs(u as u32) {
                    if v as usize == u {
                        self_loop += w;
                        continue;
                    }
                    *nbw.entry(comm[v as usize]).or_default() += w;
                }
                let _ = self_loop;
                tot[cu as usize] -= k[u];
                let base = nbw.get(&cu).copied().unwrap_or(0.0)
                    - resolution * tot[cu as usize] * k[u] / m2;
                let mut best = cu;
                let mut best_gain = base;
                let mut cands: Vec<(u32, f64)> = nbw.iter().map(|(c, w)| (*c, *w)).collect();
                cands.sort_unstable_by_key(|c| c.0);
                for (c, w) in cands {
                    let gain = w - resolution * tot[c as usize] * k[u] / m2;
                    if gain > best_gain + 1e-12 {
                        best_gain = gain;
                        best = c;
                    }
                }
                tot[best as usize] += k[u];
                if best != cu {
                    comm[u] = best;
                    moved += 1;
                }
            }
            if moved == 0 {
                break;
            }
            moved_any = true;
        }
        if !moved_any {
            break;
        }
        // Renumber and aggregate.
        let mut ids: FxHashMap<u32, u32> = FxHashMap::default();
        for c in comm.iter_mut() {
            let next = ids.len() as u32;
            *c = *ids.entry(*c).or_insert(next);
        }
        for m in membership.iter_mut() {
            *m = comm[*m as usize];
        }
        let nc = ids.len();
        if nc == n {
            break;
        }
        let mut e = Vec::with_capacity(cur.to.len());
        for u in 0..n as u32 {
            for (v, w) in cur.nbrs(u) {
                e.push((comm[u as usize], comm[v as usize], w));
            }
        }
        cur = Csr::from_edges(nc, e);
    }
    membership
}

/// Label propagation (Raghavan et al. 2007), deterministic: nodes in index
/// order, ties to the smallest label, at most `iters` sweeps.
pub fn label_propagation(g: &Csr, iters: usize) -> Vec<u32> {
    let n = g.n();
    let mut label: Vec<u32> = (0..n as u32).collect();
    let mut cnt: FxHashMap<u32, f64> = FxHashMap::default();
    for _ in 0..iters {
        let mut changed = 0;
        for u in 0..n {
            cnt.clear();
            for (v, w) in g.nbrs(u as u32) {
                *cnt.entry(label[v as usize]).or_default() += w;
            }
            if let Some((&l, _)) = cnt
                .iter()
                .max_by(|a, b| a.1.partial_cmp(b.1).unwrap().then(b.0.cmp(a.0)))
                && l != label[u]
            {
                label[u] = l;
                changed += 1;
            }
        }
        if changed == 0 {
            break;
        }
    }
    label
}

/// Normalised mutual information of two labelings, `2 I / (H(a) + H(b))`.
pub fn nmi(a: &[u32], b: &[u32]) -> f64 {
    let n = a.len() as f64;
    if a.is_empty() {
        return 0.0;
    }
    let mut ca: FxHashMap<u32, f64> = FxHashMap::default();
    let mut cb: FxHashMap<u32, f64> = FxHashMap::default();
    let mut cab: FxHashMap<(u32, u32), f64> = FxHashMap::default();
    for (&x, &y) in a.iter().zip(b) {
        *ca.entry(x).or_default() += 1.0;
        *cb.entry(y).or_default() += 1.0;
        *cab.entry((x, y)).or_default() += 1.0;
    }
    let h = |c: &FxHashMap<u32, f64>| -c.values().map(|&k| (k / n) * (k / n).ln()).sum::<f64>();
    let (ha, hb) = (h(&ca), h(&cb));
    let i: f64 = cab
        .iter()
        .map(|(&(x, y), &k)| (k / n) * ((k * n) / (ca[&x] * cb[&y])).ln())
        .sum();
    if ha + hb == 0.0 {
        1.0
    } else {
        2.0 * i / (ha + hb)
    }
}

/// Gini coefficient of non-negative values (0 = equal, → 1 = concentrated).
pub fn gini(xs: &[f64]) -> f64 {
    let mut v: Vec<f64> = xs.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = v.len() as f64;
    let s: f64 = v.iter().sum();
    if v.is_empty() || s == 0.0 {
        return 0.0;
    }
    let weighted: f64 = v
        .iter()
        .enumerate()
        .map(|(i, x)| (i as f64 + 1.0) * x)
        .sum();
    (2.0 * weighted) / (n * s) - (n + 1.0) / n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn csr(n: usize, e: &[(u32, u32)]) -> Csr {
        Csr::from_edges(n, e.iter().map(|&(a, b)| (a, b, 1.0)).collect())
    }

    #[test]
    fn scc_finds_cycles() {
        let g = csr(5, &[(0, 1), (1, 2), (2, 0), (2, 3), (3, 4)]);
        let succ = |v: u32| g.nbrs(v).map(|x| x.0).collect();
        let (c, k) = scc(5, &succ);
        assert_eq!(k, 3);
        assert_eq!(c[0], c[1]);
        assert_eq!(c[1], c[2]);
        assert_ne!(c[3], c[4]);
        assert!(c[4] < c[3] && c[3] < c[0], "reverse topological numbering");
    }

    #[test]
    fn dominators_of_a_diamond() {
        // 0 → 1, 0 → 2, 1 → 3, 2 → 3, 3 → 4
        let g = csr(5, &[(0, 1), (0, 2), (1, 3), (2, 3), (3, 4)]);
        let succ = |v: u32| g.nbrs(v).map(|x| x.0).collect();
        let idom = dominators(5, 0, &succ);
        assert_eq!(idom, vec![0, 0, 0, 0, 3]);
    }

    #[test]
    fn pagerank_favours_the_used() {
        let g = csr(3, &[(0, 2), (1, 2)]);
        let (r, _) = pagerank(3, &g, 0.85, 100, 1e-12);
        assert!(r[2] > r[0] && (r.iter().sum::<f64>() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn cores_and_communities() {
        // Two triangles joined by one edge.
        let g = csr(6, &[(0, 1), (1, 2), (2, 0), (3, 4), (4, 5), (5, 3), (2, 3)]).undirected();
        let c = core_numbers(&g);
        assert_eq!(c, vec![2, 2, 2, 2, 2, 2]);
        let p = louvain(&g, 1.0);
        assert_eq!(p[0], p[1]);
        assert_eq!(p[0], p[2]);
        assert_eq!(p[3], p[5]);
        assert_ne!(p[0], p[3]);
        assert!(modularity(&g, &p) > 0.3);
        assert!((nmi(&p, &[0, 0, 0, 1, 1, 1]) - 1.0).abs() < 1e-9);
        let l = label_propagation(&g, 20);
        assert_eq!(l[0], l[1]);
    }

    #[test]
    fn gini_bounds() {
        assert!(gini(&[1.0, 1.0, 1.0]).abs() < 1e-12);
        assert!(gini(&[0.0, 0.0, 10.0]) > 0.6);
    }
}

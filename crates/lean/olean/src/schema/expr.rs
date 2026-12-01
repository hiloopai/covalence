//! Expression traversals. Expressions are DAGs with sharing (the compactor
//! max-shares structurally equal objects), so every walk memoises by object
//! address and visits each distinct node once per walk.
//!
//! [`Walker::walk`] does one post-order pass over a constant's expressions and
//! returns, per expression, the set of constants it mentions (Lean's
//! `Expr.getUsedConstants`: `const` names and `proj` structure names) and its *canonical hash* (below).
//!
//! # Canonical hash (`lcm1`)
//!
//! The `lcm1` *shape hash* of the Lean-inspection design
//! (specified below): a
//! BLAKE3 Merkle digest of an expression up to `≡lcm1`, which drops binder
//! names, `mdata` and the `nondep` flag of `let`, keeps binder info, replaces
//! universe parameters by their index in the constant's `levelParams`, and
//! hashes constants by a structural name hash. It is injective on what it
//! keeps (every node starts with a one-byte tag; strings and sequences are
//! length-prefixed). Two constants with equal type hashes have the same
//! statement up to `≡lcm1`; constants are *by name*, so this is the
//! statement (shape) hash, not the deep hash of the definitions it uses.
//!
//! Each node is a fresh hasher over the bytes below; children enter by their
//! 32-byte digests, naturals as `u64 count ++ u64 limbs` (little-endian,
//! minimal, zero has no limbs), strings as `u64 length ++ UTF-8`.
//!
//! | node | bytes |
//! |---|---|
//! | `bvar i` | `00` nat(i) |
//! | `fvar` / `mvar` | `01` / `02` (never in a closed constant) |
//! | `sort l` | `03` level |
//! | `const n us` | `04` name u64(len us) level… |
//! | `app f a` | `05` f a |
//! | `lam bi t b` / `forallE bi t b` | `06`/`07` u8(bi) t b |
//! | `letE t v b` | `08` t v b |
//! | `lit (natVal n)` / `lit (strVal s)` | `09 00` nat(n) / `09 01` str(s) |
//! | `mdata _ e` | the digest of `e` |
//! | `proj s i e` | `0b` name nat(i) e |
//! | name `anonymous` / `str p s` / `num p n` | `10` / `11` p str(s) / `12` p nat(n) |
//! | level `zero`/`succ`/`max`/`imax` | `20` / `21` l / `22` l l / `23` l l |
//! | level `param` (index k / not a parameter) / `mvar` | `24` u64(k) / `25` name / `26` |
//!
//! The constant's hash is `BLAKE3("lcm1" ++ u64(len levelParams) ++ e)`
//! ([`root_digest`]). `BinderInfo` is `0` default, `1` implicit, `2` strict
//! implicit, `3` instance implicit.

use crate::schema::{
    Error,
    format::Heap,
    layout::{NameId, Names, expr_children, expr_num_objs, expr_tag, level_tag},
    object::{Nat, Val},
};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

/// A 32-byte canonical digest.
pub type Digest = [u8; 32];

/// The `lcm1` version tag mixed into every constant-level digest.
pub const LCM1: &[u8] = b"lcm1";

/// A constant-level digest: `BLAKE3("lcm1" ++ u64(levelParams) ++ e)`.
pub fn root_digest(num_level_params: usize, e: &Digest) -> Digest {
    let mut h = blake3::Hasher::new();
    h.update(LCM1);
    h.update(&(num_level_params as u64).to_le_bytes());
    h.update(e);
    *h.finalize().as_bytes()
}

fn put_nat(h: &mut blake3::Hasher, n: &Nat) {
    match n {
        Nat::Small(0) => {
            h.update(&0u64.to_le_bytes());
        }
        Nat::Small(x) => {
            h.update(&1u64.to_le_bytes());
            h.update(&x.to_le_bytes());
        }
        Nat::Big(limbs) => {
            let n = limbs.iter().rposition(|&l| l != 0).map_or(0, |i| i + 1);
            h.update(&(n as u64).to_le_bytes());
            for l in &limbs[..n] {
                h.update(&l.to_le_bytes());
            }
        }
    }
}

fn put_str(h: &mut blake3::Hasher, s: &str) {
    h.update(&(s.len() as u64).to_le_bytes());
    h.update(s.as_bytes());
}

/// The result of walking one expression.
#[derive(Clone, Debug)]
pub struct ExprFacts {
    /// Constants mentioned, sorted and without duplicates.
    pub consts: Vec<NameId>,
    #[doc = "The hash recorded for this value."]
    pub hash: Digest,
    /// Distinct expression nodes visited (the DAG size).
    pub nodes: usize,
    /// Nodes of the expression as a tree, every shared subterm counted at
    /// each occurrence (saturating at `u64::MAX`).
    pub tree: u64,
    /// The longest path from the root to a leaf, in nodes.
    pub depth: u32,
}

/// Reusable state for walking expressions of one module.
pub struct Walker {
    memo: HashMap<u64, Digest>,
    level_memo: HashMap<u64, Digest>,
    /// Names of `const` nodes by name-object address.
    const_names: HashMap<u64, NameId>,
    /// Structural name digests by name-object address (context-free, kept
    /// across constants).
    name_digests: HashMap<u64, Digest>,
    /// Level parameter name digest → index, for the constant being walked.
    params: HashMap<Digest, u64>,
    stack: Vec<(Val, bool)>,
    seen_consts: HashSet<NameId>,
    /// Tree size and depth by node address. They do not depend on the
    /// constant being walked, so this memo lives as long as the walker (one
    /// module).
    shape: HashMap<u64, (u64, u32)>,
}

impl Default for Walker {
    fn default() -> Self {
        Self::new()
    }
}

impl Walker {
    #[doc = "Construct an instance from the supplied inputs."]
    pub fn new() -> Walker {
        Walker {
            memo: HashMap::default(),
            level_memo: HashMap::default(),
            const_names: HashMap::default(),
            name_digests: HashMap::default(),
            params: HashMap::default(),
            stack: Vec::new(),
            seen_consts: HashSet::default(),
            shape: HashMap::default(),
        }
    }

    /// Starts a new constant: clears the memo (hashes depend on its universe
    /// parameters) and records its `levelParams`.
    pub fn begin(&mut self, heap: &Heap, level_params: &[Val]) -> Result<(), Error> {
        self.memo.clear();
        self.level_memo.clear();
        self.params.clear();
        for (i, p) in level_params.iter().enumerate() {
            let d = self.name_digest(heap, *p)?;
            self.params.insert(d, i as u64);
        }
        Ok(())
    }

    /// Walks `e`, sharing the memo with earlier walks since [`Walker::begin`]
    /// (so a constant's type and value are walked as one DAG). Constants
    /// reported are those first reached in *this* walk plus earlier ones it
    /// shares, i.e. exactly `e.getUsedConstants`.
    pub fn walk(&mut self, heap: &Heap, names: &mut Names, e: Val) -> Result<ExprFacts, Error> {
        // Constants are collected per walk with a separate visited set, since
        // the hash memo is shared across walks of one constant.
        let mut visited: HashSet<u64> = HashSet::default();
        let mut active = HashSet::default();
        self.seen_consts.clear();
        let mut nodes = 0usize;
        self.stack.clear();
        self.stack.push((e, false));
        while let Some((v, done)) = self.stack.pop() {
            if !done {
                if active.contains(&v.0) {
                    return Err(Error::layout(v.0, "cyclic Expr"));
                }
                if !visited.insert(v.0) {
                    continue;
                }
                active.insert(v.0);
                nodes += 1;
                let o = heap.ctor(v, "Expr")?;
                let tag = o.tag();
                if expr_num_objs(tag) != Some(o.num_objs()) {
                    return Err(Error::layout(
                        v.0,
                        format!("Expr constructor {tag} with {} object fields", o.num_objs()),
                    ));
                }
                // As in Lean's `foldConsts`: constants and projections' structure names.
                if tag == expr_tag::CONST || tag == expr_tag::PROJ {
                    let n = self.const_name(heap, names, o.field(0)?)?;
                    self.seen_consts.insert(n);
                }
                self.stack.push((v, true));
                for &i in expr_children(tag) {
                    let c = o.field(i)?;
                    if !visited.contains(&c.0) || active.contains(&c.0) {
                        self.stack.push((c, false));
                    }
                }
            } else {
                active.remove(&v.0);
                if !self.memo.contains_key(&v.0) {
                    let d = self.hash_node(heap, v)?;
                    self.memo.insert(v.0, d);
                }
                if !self.shape.contains_key(&v.0) {
                    let s = self.shape_node(heap, v)?;
                    self.shape.insert(v.0, s);
                }
            }
        }
        // Nodes shared with an earlier walk were hashed then, but their
        // constants must still be reported: they were visited above.
        let mut consts: Vec<NameId> = self.seen_consts.iter().copied().collect();
        consts.sort();
        let (tree, depth) = self.shape[&e.0];
        Ok(ExprFacts {
            consts,
            hash: self.memo[&e.0],
            nodes,
            tree,
            depth,
        })
    }

    /// Tree size and depth of a node whose children are done (memoised
    /// counting: each distinct node is computed once, from its children).
    fn shape_node(&self, heap: &Heap, v: Val) -> Result<(u64, u32), Error> {
        let o = heap.ctor(v, "Expr")?;
        let (mut tree, mut depth) = (1u64, 0u32);
        for &i in expr_children(o.tag()) {
            let (t, d) = self.shape[&o.field(i)?.0];
            tree = tree.saturating_add(t);
            depth = depth.max(d);
        }
        Ok((tree, depth + 1))
    }

    /// The head constant of `e`'s conclusion: strip `∀`s and `mdata`, then
    /// take the application head (for an instance, its class).
    pub fn conclusion_head(
        &mut self,
        heap: &Heap,
        names: &mut Names,
        mut e: Val,
    ) -> Result<Option<NameId>, Error> {
        let mut seen = HashSet::default();
        loop {
            if !seen.insert(e.0) {
                return Err(Error::layout(e.0, "cyclic Expr head"));
            }
            let o = heap.ctor(e, "Expr")?;
            match o.tag() {
                expr_tag::FORALL => e = o.field(2)?,
                expr_tag::MDATA => e = o.field(1)?,
                expr_tag::APP => e = o.field(0)?,
                expr_tag::CONST => return Ok(Some(self.const_name(heap, names, o.field(0)?)?)),
                _ => return Ok(None),
            }
        }
    }

    fn const_name(&mut self, heap: &Heap, names: &mut Names, n: Val) -> Result<NameId, Error> {
        if let Some(&id) = self.const_names.get(&n.0) {
            return Ok(id);
        }
        let id = names.decode(heap, n)?;
        self.const_names.insert(n.0, id);
        Ok(id)
    }

    fn child(&self, v: Val) -> &Digest {
        &self.memo[&v.0]
    }

    /// Structural digest of a `Name` (memoised by address).
    pub fn name_digest(&mut self, heap: &Heap, v: Val) -> Result<Digest, Error> {
        self.name_digest_bounded(heap, v, 0)
    }

    fn name_digest_bounded(&mut self, heap: &Heap, v: Val, depth: usize) -> Result<Digest, Error> {
        if depth >= 256 {
            return Err(Error::layout(v.0, "Lean object nesting limit exceeded"));
        }
        if v.unbox() == Some(0) {
            return Ok(*blake3::hash(&[0x10]).as_bytes());
        }
        if let Some(d) = self.name_digests.get(&v.0) {
            return Ok(*d);
        }
        let o = heap.ctor(v, "Name")?;
        let p = self.name_digest_bounded(heap, o.field(0)?, depth + 1)?;
        let mut h = blake3::Hasher::new();
        match o.tag() {
            1 => {
                h.update(&[0x11]);
                h.update(&p);
                put_str(&mut h, heap.string(o.field(1)?)?);
            }
            2 => {
                h.update(&[0x12]);
                h.update(&p);
                put_nat(&mut h, &heap.nat(o.field(1)?)?);
            }
            t => return Err(Error::layout(v.0, format!("Name tag {t}"))),
        }
        let d = *h.finalize().as_bytes();
        self.name_digests.insert(v.0, d);
        Ok(d)
    }

    fn hash_node(&mut self, heap: &Heap, v: Val) -> Result<Digest, Error> {
        let o = heap.ctor(v, "Expr")?;
        let mut h = blake3::Hasher::new();
        let tag = o.tag();
        match tag {
            expr_tag::BVAR => {
                h.update(&[0x00]);
                put_nat(&mut h, &heap.nat(o.field(0)?)?);
            }
            expr_tag::FVAR | expr_tag::MVAR => {
                h.update(&[tag]);
            }
            expr_tag::SORT => {
                h.update(&[0x03]);
                let l = self.level(heap, o.field(0)?)?;
                h.update(&l);
            }
            expr_tag::CONST => {
                h.update(&[0x04]);
                h.update(&self.name_digest(heap, o.field(0)?)?);
                let us = heap.list(o.field(1)?)?;
                h.update(&(us.len() as u64).to_le_bytes());
                for l in us {
                    let d = self.level(heap, l)?;
                    h.update(&d);
                }
            }
            expr_tag::APP => {
                h.update(&[0x05]);
                h.update(self.child(o.field(0)?));
                h.update(self.child(o.field(1)?));
            }
            expr_tag::LAM | expr_tag::FORALL => {
                // Scalars: Expr.Data (u64) at 0, BinderInfo (u8) at 8.
                h.update(&[tag, o.scalar_u8(8)?]);
                h.update(self.child(o.field(1)?));
                h.update(self.child(o.field(2)?));
            }
            expr_tag::LET => {
                h.update(&[0x08]);
                h.update(self.child(o.field(1)?));
                h.update(self.child(o.field(2)?));
                h.update(self.child(o.field(3)?));
            }
            expr_tag::LIT => {
                let lit = heap.ctor(o.field(0)?, "Literal")?;
                match lit.tag() {
                    0 => {
                        h.update(&[0x09, 0x00]);
                        put_nat(&mut h, &heap.nat(lit.field(0)?)?);
                    }
                    1 => {
                        h.update(&[0x09, 0x01]);
                        put_str(&mut h, heap.string(lit.field(0)?)?);
                    }
                    t => return Err(Error::layout(v.0, format!("Literal tag {t}"))),
                }
            }
            expr_tag::MDATA => return Ok(*self.child(o.field(1)?)),
            expr_tag::PROJ => {
                h.update(&[0x0b]);
                h.update(&self.name_digest(heap, o.field(0)?)?);
                put_nat(&mut h, &heap.nat(o.field(1)?)?);
                h.update(self.child(o.field(2)?));
            }
            t => return Err(Error::layout(v.0, format!("Expr tag {t}"))),
        }
        Ok(*h.finalize().as_bytes())
    }

    /// Canonical digest of a `Level` (memoised per constant).
    fn level(&mut self, heap: &Heap, v: Val) -> Result<Digest, Error> {
        self.level_bounded(heap, v, 0)
    }

    fn level_bounded(&mut self, heap: &Heap, v: Val, depth: usize) -> Result<Digest, Error> {
        if depth >= 256 {
            return Err(Error::layout(v.0, "Lean object nesting limit exceeded"));
        }
        // `Level.zero` is sometimes boxed (when built by the C++ kernel).
        if v.unbox() == Some(level_tag::ZERO as u64) {
            return Ok(*blake3::hash(&[0x20]).as_bytes());
        }
        if let Some(d) = self.level_memo.get(&v.0) {
            return Ok(*d);
        }
        let o = heap.ctor(v, "Level")?;
        let mut h = blake3::Hasher::new();
        match o.tag() {
            level_tag::ZERO => {
                h.update(&[0x20]);
            }
            level_tag::SUCC => {
                h.update(&[0x21]);
                h.update(&self.level_bounded(heap, o.field(0)?, depth + 1)?);
            }
            level_tag::MAX | level_tag::IMAX => {
                h.update(&[0x20 + o.tag()]);
                h.update(&self.level_bounded(heap, o.field(0)?, depth + 1)?);
                h.update(&self.level_bounded(heap, o.field(1)?, depth + 1)?);
            }
            level_tag::PARAM => {
                let n = self.level_param_name(heap, o.field(0)?)?;
                match self.params.get(&n) {
                    Some(i) => {
                        h.update(&[0x24]);
                        h.update(&i.to_le_bytes());
                    }
                    None => {
                        h.update(&[0x25]);
                        h.update(&self.name_digest(heap, o.field(0)?)?);
                    }
                }
            }
            level_tag::MVAR => {
                h.update(&[0x26]);
            }
            t => return Err(Error::layout(v.0, format!("Level tag {t}"))),
        }
        let d = *h.finalize().as_bytes();
        self.level_memo.insert(v.0, d);
        Ok(d)
    }

    /// Level parameters are matched by name digest.
    fn level_param_name(&mut self, heap: &Heap, v: Val) -> Result<Digest, Error> {
        self.name_digest(heap, v)
    }
}

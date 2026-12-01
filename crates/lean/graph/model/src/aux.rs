//! Auto-generated ("auxiliary") declarations and the declarations they
//! belong to. Most compiled constants are not written by anyone: matchers,
//! equation lemmas, structural-recursion helpers, `casesOn`/`below`/`brecOn`,
//! `noConfusion`, size-of lemmas, abstracted proofs, compiler stages.
//! Analyses usually *fold* them into their parent (see [`crate::view`]).
//!
//! Classification uses the environment-extension flags when present
//! (`auxRecExt`, `noConfusionExt`, the matcher extension) and otherwise the
//! name patterns Lean uses for generated names. The parent is the longest
//! proper prefix of the name that is itself a declaration.

use crate::{DeclId, Graph, Kind, flag, user_name};
use serde::{Deserialize, Serialize};

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[doc = "The aux kind representation."]
pub enum AuxKind {
    /// `match_N` and matcher splitters.
    Matcher,
    /// Abstracted proofs: `_proof_N`, `proof_N`, `_auxLemma`, `_simp_N`.
    Proof,
    /// Equation lemmas and unfolding: `eq_N`, `eq_def`, `_unfold`, `_sunfold`.
    Equation,
    /// Constructions on inductives: recursors, `casesOn`, `recOn`, `below`,
    /// `brecOn`, `noConfusion`, `ctorIdx`, `injEq`, `sizeOf_spec`, ….
    Construction,
    /// Definition helpers: `_f`, `_unsafe_rec`, `_mutual`, `_sparseCasesOn`,
    /// and compiler stages (`_cstage`, `_spec_`, `_elambda`, `_closed`).
    Helper,
    /// Hygienic (macro-scoped) names: `_@`, `_hyg`.
    Hygienic,
}

impl AuxKind {
    #[doc = "Return the stable textual name."]
    pub fn as_str(self) -> &'static str {
        match self {
            AuxKind::Matcher => "matcher",
            AuxKind::Proof => "proof",
            AuxKind::Equation => "equation",
            AuxKind::Construction => "construction",
            AuxKind::Helper => "helper",
            AuxKind::Hygienic => "hygienic",
        }
    }

    #[doc = "Parse the supplied textual representation."]
    pub fn parse(s: &str) -> Option<AuxKind> {
        [
            AuxKind::Matcher,
            AuxKind::Proof,
            AuxKind::Equation,
            AuxKind::Construction,
            AuxKind::Helper,
            AuxKind::Hygienic,
        ]
        .into_iter()
        .find(|k| k.as_str() == s)
    }
}

/// `stem` followed by digits, possibly in several `_`-separated groups
/// (`_simp_1_2`, `_sparseCasesOn_1_9`).
/// Version of the classification rules; stores re-classify when it changes.
pub const AUX_VERSION: u32 = 3;

fn numbered(s: &str, stem: &str) -> bool {
    s.strip_prefix(stem).is_some_and(|n| {
        !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit() || b == b'_')
            && n.bytes().next().is_some_and(|b| b.is_ascii_digit())
            && n.bytes().last().is_some_and(|b| b.is_ascii_digit())
    })
}

const CONSTRUCTIONS: &[&str] = &[
    "rec",
    "recOn",
    "casesOn",
    "below",
    "ibelow",
    "brecOn",
    "binductionOn",
    "noConfusion",
    "noConfusionType",
    "ctorIdx",
    "toCtorIdx",
    "ctorElim",
    "ctorElimType",
    "injEq",
    "inj",
    "sizeOf_spec",
    "_sizeOf_inst",
    "mk.injEq",
    "induct",
    "induct_unfolding",
    "mutual_induct",
    "fun_cases",
    "fun_cases_unfolding",
];

const EQUATIONS: &[&str] = &["eq_def", "eq_unfold", "_unfold", "_sunfold", "unfold"];

const HELPERS: &[&str] = &[
    "_f",
    "_unsafe_rec",
    "_mutual",
    "_unary",
    "_binary",
    "_autoParam",
    "_default",
    "_redArg",
    "_boxed",
    "_override",
    "_uniq",
];

/// The auxiliary category of a declaration, from its name, kind and flags.
pub fn classify(name: &str, kind: Kind, flags: u16) -> Option<AuxKind> {
    if flags & flag::MATCHER != 0 {
        return Some(AuxKind::Matcher);
    }
    if flags & flag::AUX_RECURSOR != 0 || kind == Kind::Recursor {
        return Some(AuxKind::Construction);
    }
    let u = user_name(name);
    if u.contains("._@.") || u.contains("._hyg.") {
        return Some(AuxKind::Hygienic);
    }
    let last = u.rsplit('.').next().unwrap_or(u);
    if numbered(last, "match_") || numbered(last, "splitter_") || last == "splitter" {
        return Some(AuxKind::Matcher);
    }
    if numbered(last, "_proof_")
        || numbered(last, "proof_")
        || numbered(last, "_simp_")
        || u.contains("._auxLemma.")
        || numbered(last, "_auxLemma")
    {
        return Some(AuxKind::Proof);
    }
    if numbered(last, "eq_") || EQUATIONS.contains(&last) {
        return Some(AuxKind::Equation);
    }
    if CONSTRUCTIONS.contains(&last) || numbered(last, "_sizeOf_") {
        return Some(AuxKind::Construction);
    }
    // Deriving handlers' helpers: `instReprFoo.repr_3`, `instDecidableEqFoo.decEq_2`.
    let parent_last = u.rsplit('.').nth(1).unwrap_or("");
    if parent_last.starts_with("inst")
        && last
            .rsplit_once('_')
            .is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    {
        return Some(AuxKind::Helper);
    }
    if HELPERS.contains(&last)
        || numbered(last, "_sparseCasesOn_")
        || last.starts_with("_cstage")
        || numbered(last, "_spec_")
        || numbered(last, "_elambda_")
        || numbered(last, "_lambda_")
        || numbered(last, "_closed_")
        || numbered(last, "_lam_")
        || numbered(last, "_private_")
    {
        return Some(AuxKind::Helper);
    }
    // Any other final component starting with `_` is generated
    // (`_arg_pusher`, `_auto_1`, `_example`, …); people do not write such names.
    if last.starts_with('_') {
        return Some(AuxKind::Helper);
    }
    None
}

/// Candidate parent names of `name`: its proper prefixes, longest first.
fn prefixes(name: &str) -> impl Iterator<Item = &str> {
    name.rmatch_indices('.').map(move |(i, _)| &name[..i])
}

/// The parent of an auxiliary declaration: the longest proper prefix of its
/// name (or of its user-facing name, for private names) that `exists`.
pub fn parent_name(name: &str, exists: impl Fn(&str) -> bool) -> Option<&str> {
    prefixes(name)
        .chain(prefixes(user_name(name)))
        .find(|p| exists(p))
}

/// Fills in `aux` and `parent` for every declaration.
pub fn classify_all(g: &mut Graph) {
    for d in &mut g.decls {
        d.aux = if d.kind == Kind::External {
            None
        } else {
            classify(&d.name, d.kind, d.flags)
        };
        d.parent = None;
    }
    let parents: Vec<Option<DeclId>> = g
        .decls
        .iter()
        .map(|d| {
            d.aux?;
            prefixes(&d.name)
                .find_map(|p| g.decl(p))
                .or_else(|| prefixes(user_name(&d.name)).find_map(|p| g.decl(p)))
        })
        .collect();
    let ctor_of: Vec<Option<DeclId>> = g
        .decls
        .iter()
        .map(|d| {
            (d.kind == Kind::Ctor)
                .then(|| prefixes(&d.name).next().and_then(|p| g.decl(p)))
                .flatten()
        })
        .collect();
    for ((d, p), c) in g.decls.iter_mut().zip(parents).zip(ctor_of) {
        d.parent = p;
        d.ctor_of = c;
    }
}

/// The non-auxiliary ancestor of `d` (itself when it is not auxiliary or
/// has no parent). Parent chains are short; cycles cannot occur because a
/// parent's name is a proper prefix.
pub fn root(g: &Graph, mut d: DeclId) -> DeclId {
    while let Some(p) = g.decls[d as usize].parent {
        d = p;
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        let c = |n: &str| classify(n, Kind::Def, 0);
        assert_eq!(c("Foo.bar.match_1"), Some(AuxKind::Matcher));
        assert_eq!(c("Foo.bar._proof_2"), Some(AuxKind::Proof));
        assert_eq!(c("Foo.bar.proof_1"), Some(AuxKind::Proof));
        assert_eq!(c("Foo.bar.eq_3"), Some(AuxKind::Equation));
        assert_eq!(c("Foo.bar.eq_def"), Some(AuxKind::Equation));
        assert_eq!(c("Foo.below"), Some(AuxKind::Construction));
        assert_eq!(c("Foo.mk.injEq"), Some(AuxKind::Construction));
        assert_eq!(c("Foo.bar._f"), Some(AuxKind::Helper));
        assert_eq!(c("_private.A.B.0.Foo.bar.match_2"), Some(AuxKind::Matcher));
        assert_eq!(c("Foo.bar._@.A.B._hyg.12"), Some(AuxKind::Hygienic));
        assert_eq!(c("_private.A.0.Foo.bar._simp_1_2"), Some(AuxKind::Proof));
        assert_eq!(c("Foo.bar._sparseCasesOn_1_9"), Some(AuxKind::Helper));
        assert_eq!(c("Foo.bar._autoParam"), Some(AuxKind::Helper));
        assert_eq!(c("Foo.bar._unary"), Some(AuxKind::Helper));
        assert_eq!(c("Foo.instReprArg.repr_12"), Some(AuxKind::Helper));
        assert_eq!(c("Foo.mul_one_2"), None);
        assert_eq!(
            c("_private.A.0.PSigma.casesOn._arg_pusher"),
            Some(AuxKind::Helper)
        );
        assert_eq!(c("Foo.bar._auto_1"), Some(AuxKind::Helper));
        assert_eq!(c("Foo.eq_iff"), None);
        assert_eq!(c("Foo.matches"), None);
        assert_eq!(c("Foo.proof"), None);
        assert_eq!(
            classify("Foo.rec", Kind::Recursor, 0),
            Some(AuxKind::Construction)
        );
        assert_eq!(
            classify("Foo.weird", Kind::Def, flag::MATCHER),
            Some(AuxKind::Matcher)
        );
    }
}

//! Static analysis of the supported fragment into a development graph, following Hets' static
//! analysis of structured specifications (Mossakowski 2005, §5.5, "verification semantics",
//! `papers/model-theory/mossakowski-2005-habilitation-hets.pdf`, printed pages 136–137, PDF
//! pages 138–139) with one node per named spec and per anonymous union, renaming and extension:
//!
//! * `SP₁ and SP₂`: a node over the union signature with global definition links (inclusions)
//!   from the nodes of `SP₁` and `SP₂`;
//! * `SP with σ`: a node over `σ(Σ)` with a global definition link along `σ`;
//! * `SP then BI`: a node over `Σ ∪ Σ_BI` with the axioms of `BI` and a global definition link
//!   (inclusion) from `SP`; `SP then %implies SP'` adds the global theorem link `SP' ⇢ SP`;
//! * `view V : SP₁ to SP₂ = σ`: the global theorem link `SP₁ ⇢σ SP₂`;
//! * operation attributes become axioms (`assoc`, `comm`, `idem`, left and right `unit`).
//!
//! The result is written to the SQLite IR (`node`, `signature`, `symbol`, `morphism`,
//! `sentence`, `link`; `schema.sql`), from which `emit` reads.

use covalence_lib_error::miette;
use serde::{Deserialize, Serialize};

use crate::ast::{Formula, Library};

/// A finite signature by positions, as in Lean's `Hets.CASL.FinSig`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinSig {
    #[doc = "The sorts recorded for this value."]
    pub sorts: Vec<String>,
    /// `(name, argument sort positions, result sort position)`.
    pub ops: Vec<(String, Vec<usize>, usize)>,
    /// `(name, argument sort positions)`.
    pub preds: Vec<(String, Vec<usize>)>,
}

/// A signature morphism by index maps, as in Lean's `FinSig.Mor`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mor {
    #[doc = "The sorts recorded for this value."]
    pub sorts: Vec<usize>,
    #[doc = "The ops recorded for this value."]
    pub ops: Vec<usize>,
    #[doc = "The preds recorded for this value."]
    pub preds: Vec<usize>,
}

impl Mor {
    /// The identity on a signature.
    pub fn id(sig: &FinSig) -> Mor {
        Mor {
            sorts: (0..sig.sorts.len()).collect(),
            ops: (0..sig.ops.len()).collect(),
            preds: (0..sig.preds.len()).collect(),
        }
    }

    /// Composition `self ; other`.
    pub fn then(&self, other: &Mor) -> Mor {
        Mor {
            sorts: self.sorts.iter().map(|&i| other.sorts[i]).collect(),
            ops: self.ops.iter().map(|&i| other.ops[i]).collect(),
            preds: self.preds.iter().map(|&i| other.preds[i]).collect(),
        }
    }

    /// Whether `self : src → tgt` respects arities (Lean's `ops_ar`, `preds_ar`).
    pub fn well_typed(&self, src: &FinSig, tgt: &FinSig) -> bool {
        self.sorts.len() == src.sorts.len()
            && self.ops.len() == src.ops.len()
            && self.preds.len() == src.preds.len()
            && self.sorts.iter().all(|&s| s < tgt.sorts.len())
            && self.ops.iter().enumerate().all(|(i, &j)| {
                j < tgt.ops.len() && {
                    let (_, args, res) = &src.ops[i];
                    let (_, args2, res2) = &tgt.ops[j];
                    args.iter()
                        .map(|&a| self.sorts[a])
                        .eq(args2.iter().copied())
                        && self.sorts[*res] == *res2
                }
            })
            && self.preds.iter().enumerate().all(|(i, &j)| {
                j < tgt.preds.len() && {
                    let (_, args) = &src.preds[i];
                    let (_, args2) = &tgt.preds[j];
                    args.iter()
                        .map(|&a| self.sorts[a])
                        .eq(args2.iter().copied())
                }
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The node kind representation."]
pub enum NodeKind {
    #[doc = "The basic case."]
    Basic,
    #[doc = "The union case."]
    Union,
    #[doc = "The rename case."]
    Rename,
    #[doc = "The extension case."]
    Extension,
    #[doc = "The hide case."]
    Hide,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The node representation."]
pub struct Node {
    /// The Lean constructor name.
    pub lean: String,
    #[doc = "The spec recorded for this value."]
    pub spec: Option<String>,
    #[doc = "The declaration or dependency kind."]
    pub kind: NodeKind,
    #[doc = "The sig recorded for this value."]
    pub sig: FinSig,
    /// Resolved local axioms with their labels.
    pub axioms: Vec<(Option<String>, Formula)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The link kind representation."]
pub enum LinkKind {
    #[doc = "The global def case."]
    GlobalDef,
    #[doc = "The global thm case."]
    GlobalThm,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The link representation."]
pub struct Link {
    #[doc = "The source declaration index."]
    pub src: usize,
    #[doc = "The tgt recorded for this value."]
    pub tgt: usize,
    #[doc = "The mor recorded for this value."]
    pub mor: Mor,
    #[doc = "The declaration or dependency kind."]
    pub kind: LinkKind,
    /// `implies`, `cons`, `def`, `mono` or `view`, for theorem links.
    pub origin: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The dev graph representation."]
pub struct DevGraph {
    #[doc = "Declaration indices selected for this view."]
    pub nodes: Vec<Node>,
    #[doc = "The links recorded for this value."]
    pub links: Vec<Link>,
}

impl DevGraph {
    /// A rank with every definition link going upwards (the graph is acyclic), as emitted for
    /// the Lean well-foundedness proof.
    pub fn ranks(&self) -> Option<Vec<usize>> {
        let n = self.nodes.len();
        let mut rank = vec![0usize; n];
        // Bellman-Ford style longest path; a cycle shows as a rank exceeding n.
        for _ in 0..=n {
            let mut changed = false;
            for l in self.links.iter().filter(|l| l.kind == LinkKind::GlobalDef) {
                if rank[l.tgt] < rank[l.src] + 1 {
                    rank[l.tgt] = rank[l.src] + 1;
                    changed = true;
                }
            }
            if !changed {
                return Some(rank);
            }
        }
        None
    }
}

/// Resolve the mixfix terms and atoms of a library against the declared symbols and its
/// `%prec`/`%left_assoc` annotations.
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn resolve_mixfix(_lib: &mut Library) -> miette::Result<()> {
    todo!("mixfix resolution (docs/HetsImport.md)")
}

/// The development graph of the named specifications and views (and what they depend on).
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn analyse(_lib: &Library, _select: &[String]) -> miette::Result<DevGraph> {
    todo!("static analysis to development graphs (docs/HetsImport.md)")
}

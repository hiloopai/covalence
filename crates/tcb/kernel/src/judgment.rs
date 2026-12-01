use covalence_lib_dasl::MAX_DEPTH;

use crate::{Error, Result, Sequent, Tm, TmKind, Ty, TyKind, Var};

/// Bounds on the expanded syntax in a reported sequent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JudgmentLimits {
    /// Maximum term, type, and binder-variable occurrences across both sides.
    pub max_nodes: usize,
    /// Maximum total bytes of names, natural magnitudes, and packed literals.
    ///
    /// Includes a conservative allowance for canonical binder names.
    pub max_payload_bytes: usize,
}

impl Default for JudgmentLimits {
    fn default() -> Self {
        Self {
            max_nodes: 100_000,
            max_payload_bytes: 16 * 1024 * 1024,
        }
    }
}

enum Node<'a> {
    Term(&'a Tm),
    Type(&'a Ty),
    Variable(&'a Var),
}

struct Preflight<'a> {
    pending: Vec<(Node<'a>, usize)>,
    remaining: JudgmentLimits,
    variables: usize,
    canonical_name_bytes: usize,
}

impl<'a> Preflight<'a> {
    fn push(&mut self, node: Node<'a>, depth: usize) -> Result<()> {
        check_depth(depth)?;
        charge(&mut self.remaining.max_nodes, 1)?;
        self.pending.push((node, depth));
        Ok(())
    }

    fn terms(&mut self, terms: &'a [Tm], depth: usize) -> Result<()> {
        for term in terms {
            self.push(Node::Term(term), depth)?;
        }
        Ok(())
    }

    fn types(&mut self, types: &'a [Ty], depth: usize) -> Result<()> {
        for ty in types {
            self.push(Node::Type(ty), depth)?;
        }
        Ok(())
    }

    fn variable(&mut self, var: &'a Var, depth: usize) -> Result<()> {
        let name = var.name();
        charge(&mut self.remaining.max_payload_bytes, name.len())?;
        self.variables += 1;
        // Canonicalization uses _b<depth> and appends apostrophes to avoid
        // collisions with free names. Bound names also give a safe upper bound.
        if let Some(suffix) = name.strip_prefix("_b") {
            let digits = suffix.trim_end_matches('\'');
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                self.canonical_name_bytes = self.canonical_name_bytes.max(name.len() + 1);
            }
        }
        self.push(Node::Type(var.ty()), depth + 1)
    }

    fn visit(&mut self, node: Node<'a>, depth: usize) -> Result<()> {
        let child = depth + 1;
        match node {
            Node::Variable(var) => self.variable(var, depth)?,
            Node::Type(ty) => match ty.kind() {
                TyKind::Var(name) => charge(&mut self.remaining.max_payload_bytes, name.len())?,
                TyKind::App { arguments, .. } => {
                    check_depth(child)?;
                    self.types(arguments, child + 1)?;
                }
                TyKind::Fun(domain, codomain) => {
                    self.push(Node::Type(domain), child)?;
                    self.push(Node::Type(codomain), child)?;
                }
                TyKind::Bool | TyKind::Nat | TyKind::Const(_) => {}
            },
            Node::Term(term) => match term.kind() {
                TmKind::Bool(_) => {}
                TmKind::Nat(n) => charge(
                    &mut self.remaining.max_payload_bytes,
                    usize::try_from(n.bits().div_ceil(8)).map_err(|_| Error::Limit)?,
                )?,
                TmKind::Const { .. } => {
                    check_depth(child)?;
                    self.push(Node::Type(term.ty()), child)?;
                }
                TmKind::Scheme { arguments, .. } => {
                    check_depth(child)?;
                    self.types(arguments, child + 1)?;
                    self.push(Node::Type(term.ty()), child)?;
                }
                TmKind::List { element, items } => {
                    check_depth(child)?;
                    self.push(Node::Type(element), child)?;
                    self.terms(items, child + 1)?;
                }
                TmKind::Bytes { abs, value } => {
                    charge(&mut self.remaining.max_payload_bytes, value.len())?;
                    self.push(Node::Term(abs), child)?;
                }
                TmKind::ListOp {
                    element,
                    accumulator,
                    ..
                } => {
                    self.push(Node::Type(element), child)?;
                    self.types(accumulator.as_slice(), child)?;
                }
                TmKind::Var(var) => self.variable(var, depth)?,
                TmKind::All(args) | TmKind::Eq(args) => {
                    check_depth(child)?;
                    self.terms(args, child + 1)?;
                }
                TmKind::App(function, arg) => {
                    self.push(Node::Type(term.ty()), child)?;
                    self.push(Node::Term(function), child)?;
                    self.push(Node::Term(arg), child)?;
                }
                TmKind::Cons { head, tail } => {
                    self.push(Node::Term(head), child)?;
                    self.push(Node::Term(tail), child)?;
                }
                TmKind::Forall { var, body }
                | TmKind::Lambda { var, body }
                | TmKind::Select { var, body } => {
                    self.push(Node::Variable(var), child)?;
                    self.push(Node::Term(body), child)?;
                }
                TmKind::Succ(arg) => self.push(Node::Term(arg), child)?,
                TmKind::Natrec { base, step, count } => {
                    self.push(Node::Term(base), child)?;
                    self.push(Node::Term(step), child)?;
                    self.push(Node::Term(count), child)?;
                }
                TmKind::If {
                    condition,
                    then_branch,
                    else_branch,
                } => {
                    self.push(Node::Term(condition), child)?;
                    self.push(Node::Term(then_branch), child)?;
                    self.push(Node::Term(else_branch), child)?;
                }
            },
        }
        Ok(())
    }
}

fn check_depth(depth: usize) -> Result<()> {
    if depth >= MAX_DEPTH {
        return Err(Error::Limit);
    }
    Ok(())
}

fn charge(remaining: &mut usize, size: usize) -> Result<()> {
    *remaining = remaining.checked_sub(size).ok_or(Error::Limit)?;
    Ok(())
}

pub(crate) fn preflight(sequent: &Sequent, limits: JudgmentLimits) -> Result<()> {
    let mut check = Preflight {
        pending: Vec::new(),
        remaining: limits,
        variables: 0,
        canonical_name_bytes: 5, // _b plus at most three digits under MAX_DEPTH.
    };
    // The judgment map occupies depth zero.
    check.push(Node::Term(&sequent.lhs), 1)?;
    check.push(Node::Term(&sequent.rhs), 1)?;
    while let Some((node, depth)) = check.pending.pop() {
        check.visit(node, depth)?;
    }
    let canonical_bytes = check
        .variables
        .checked_mul(check.canonical_name_bytes)
        .ok_or(Error::Limit)?;
    charge(&mut check.remaining.max_payload_bytes, canonical_bytes)
}

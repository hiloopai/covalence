//! Alpha-canonical declaration records: Milawa syntax as Covalence term wire
//! values, normalized by `covalence_lib_term::canonicalize`.

use std::collections::BTreeSet;

use covalence_cas_trait::{Cas, map};
use covalence_lib_dasl::Value;

use crate::{
    Error, Event, EventKind, Id, NodeId, SyntaxArena, SyntaxNode, invalid, load, nat, num, put,
    record, string,
};

const DECLARATION: &str = "vc.cov.milawa.decl.v1";
const VAR: &str = "vc.cov.tm#var";
const CONST: &str = "vc.cov.tm#const";
const APP: &str = "vc.cov.tm#app";
const QUOTE: &str = "vc.cov.tm#quote";
const LAMBDA: &str = "vc.cov.tm#lambda";
const FORALL: &str = "vc.cov.tm#forall";
const SELECT: &str = "vc.cov.tm#select";

/// What a declaration introduces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclarationKind {
    /// A function defined by `DEFINE` or `DEFUN`.
    Define,
    /// A theorem from `VERIFY` or `THEOREM`.
    Theorem,
    /// A kernel axiom from `(AXIOM name formula)`.
    Axiom,
    /// A witness function from `SKOLEM`.
    Skolem,
}

impl DeclarationKind {
    fn name(self) -> &'static str {
        match self {
            Self::Define => "define",
            Self::Theorem => "theorem",
            Self::Axiom => "axiom",
            Self::Skolem => "skolem",
        }
    }

    fn parse(text: &str) -> Result<Self, Error> {
        Ok(match text {
            "define" => Self::Define,
            "theorem" => Self::Theorem,
            "axiom" => Self::Axiom,
            "skolem" => Self::Skolem,
            _ => return Err(invalid("unknown declaration kind")),
        })
    }
}

/// A `vc.cov.milawa.decl.v1` record: a declaration's meaning without its
/// name or variable spellings.
///
/// The term is a Covalence term wire value in canonical binder spelling:
///
/// - a definition is `lambda` over its formals, in order;
/// - a theorem or axiom formula is closed by `forall` over its free
///   variables, in the order a structural walk first meets them;
/// - a Skolem witness is `lambda` over its free variables of `select` over
///   its bound variable;
/// - `LAMBDA`, `LET`, `FORALL` and `EXISTS` forms bind their variables;
///   `(EXISTS (x) p)` is the application of the constant `EXISTS` to
///   `lambda x. p`, and `LET` applies a `lambda`.
///
/// So alpha-equivalent declarations, under any names, share one CID:
///
/// ```
/// use covalence_proof_milawa::{Event, Reader, SyntaxArena, declaration};
/// let decl = |text: &str| {
///     let mut arena = SyntaxArena::default();
///     let root = Reader::new(text).read(&mut arena).unwrap().unwrap();
///     declaration(&Event::new(&arena, root).unwrap()).unwrap().unwrap()
/// };
/// let a = decl("(DEFUN F (X Y) (LET ((Z (G X))) (H Z Y)))");
/// let b = decl("(DEFUN K (A B) (LET ((C (G A))) (H C B)))");
/// assert_eq!(a.cid()?, b.cid()?);
/// assert_ne!(a.cid()?, decl("(DEFUN F (X Y) (H (G Y) X))").cid()?);
/// # Ok::<(), covalence_proof_milawa::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration {
    /// What the declaration introduces.
    pub kind: DeclarationKind,
    /// Formals of a definition or free variables of a Skolem witness; 0 for
    /// theorems and axioms.
    pub arity: u32,
    /// The canonical term.
    pub term: Value,
}

impl Declaration {
    fn value(&self) -> Value {
        map([
            ("$type", Value::String(DECLARATION.into())),
            ("kind", Value::String(self.kind.name().into())),
            ("arity", num(self.arity)),
            ("term", self.term.clone()),
        ])
    }

    /// The record's DRISL bytes.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        Ok(self.value().encode()?)
    }

    /// The record's CID, computed without storing it.
    pub fn cid(&self) -> Result<Id, Error> {
        Ok(self.value().cid()?)
    }

    /// Store the record.
    pub fn store(&self, cas: &dyn Cas) -> Result<Id, Error> {
        put(cas, &self.value())
    }

    /// Decode a record value.
    pub(crate) fn from_value(value: Value) -> Result<Self, Error> {
        let [kind, arity, term] = record(value, DECLARATION, ["kind", "arity", "term"])?;
        Ok(Self {
            kind: DeclarationKind::parse(&string(kind)?)?,
            arity: nat(arity)?,
            term,
        })
    }

    /// Read a stored record.
    pub fn load(cas: &dyn Cas, cid: Id) -> Result<Self, Error> {
        Self::from_value(load(cas, cid)?)
    }

    /// The names of the functions the term calls.
    pub fn references(&self) -> BTreeSet<String> {
        fn walk(value: &Value, out: &mut BTreeSet<String>) {
            match value {
                Value::Map(fields) => {
                    if fields.get("$type") == Some(&Value::String(CONST.into()))
                        && let Some(Value::String(name)) = fields.get("name")
                    {
                        out.insert(name.clone());
                    }
                    if fields.get("$type") != Some(&Value::String(QUOTE.into())) {
                        fields.values().for_each(|v| walk(v, out));
                    }
                }
                Value::List(items) => items.iter().for_each(|v| walk(v, out)),
                _ => {}
            }
        }
        let mut out = BTreeSet::new();
        walk(&self.term, &mut out);
        out
    }
}

/// The canonical declaration an event introduces, or `None` for events that
/// declare nothing (switches, finish markers and custom events other than
/// `AXIOM`).
///
/// The event must not contain imports; inline them first. Fails with
/// [`Error::Invalid`] if formals or bound variables are not proper lists of
/// symbols.
pub fn declaration(event: &Event) -> Result<Option<Declaration>, Error> {
    let arena = event.arena();
    let args = event.arguments();
    let (kind, arity, term) = match event.kind() {
        EventKind::Define => {
            let formals = variables(arena, args[1])?;
            let arity = crate::arena_count(formals.len())?;
            (
                DeclarationKind::Define,
                arity,
                lambdas(&formals, term(arena, args[2])?),
            )
        }
        EventKind::Verify => (DeclarationKind::Theorem, 0, closed(term(arena, args[1])?)),
        EventKind::Custom(tag) if tag == "AXIOM" && args.len() == 2 => {
            if arena.symbol(args[0]).is_none() {
                return Err(invalid("expected axiom name"));
            }
            (DeclarationKind::Axiom, 0, closed(term(arena, args[1])?))
        }
        EventKind::Skolem => {
            let bound = variables(arena, args[1])?;
            let [bound] = bound.as_slice() else {
                return Err(invalid("a Skolem witness binds one variable"));
            };
            let free = variables(arena, args[2])?;
            let body = binder(SELECT, bound, term(arena, args[3])?);
            (
                DeclarationKind::Skolem,
                crate::arena_count(free.len())?,
                lambdas(&free, body),
            )
        }
        _ => return Ok(None),
    };
    Ok(Some(Declaration {
        kind,
        arity,
        term: covalence_lib_term::canonicalize(&term),
    }))
}

/// The canonical closed term of a formula: the meaning a theorem or axiom
/// lookup compares.
pub(crate) fn formula_term(arena: &SyntaxArena, formula: NodeId) -> Result<Value, Error> {
    Ok(covalence_lib_term::canonicalize(&closed(term(
        arena, formula,
    )?)))
}

/// The canonical term of a definition with these formals and body.
pub(crate) fn definition_term(
    arena: &SyntaxArena,
    formals: &[NodeId],
    body: NodeId,
) -> Result<Value, Error> {
    let names = formals
        .iter()
        .map(|&id| variable(arena, id))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(covalence_lib_term::canonicalize(&lambdas(
        &names,
        term(arena, body)?,
    )))
}

fn variables(arena: &SyntaxArena, list: NodeId) -> Result<Vec<String>, Error> {
    arena
        .list(list)
        .ok_or_else(|| invalid("expected a list of variables"))?
        .into_iter()
        .map(|id| variable(arena, id))
        .collect()
}

fn variable(arena: &SyntaxArena, id: NodeId) -> Result<String, Error> {
    match arena.symbol(id) {
        Some(name) if name != "T" => Ok(name.to_owned()),
        _ => Err(invalid("expected a variable")),
    }
}

fn object_type() -> Value {
    map([
        ("$type", Value::String("vc.cov.ty#const".into())),
        ("name", Value::String("milawa.object".into())),
    ])
}

fn var(name: &str) -> Value {
    map([
        ("$type", Value::String(VAR.into())),
        ("name", Value::String(name.into())),
        ("ty", object_type()),
    ])
}

fn binder(tag: &str, name: &str, body: Value) -> Value {
    map([
        ("$type", Value::String(tag.into())),
        ("var", var(name)),
        ("body", body),
    ])
}

fn lambdas(names: &[String], body: Value) -> Value {
    names
        .iter()
        .rev()
        .fold(body, |body, name| binder(LAMBDA, name, body))
}

fn apply(head: Value, args: Vec<Value>) -> Value {
    args.into_iter().fold(head, |head, arg| {
        map([
            ("$type", Value::String(APP.into())),
            ("fn", head),
            ("arg", arg),
        ])
    })
}

fn constant(name: &str, arity: usize) -> Result<Value, Error> {
    Ok(map([
        ("$type", Value::String(CONST.into())),
        ("name", Value::String(name.into())),
        ("arity", num(crate::arena_count(arity)?)),
    ]))
}

/// Close a term over its free variables, outermost first in walk order.
fn closed(term: Value) -> Value {
    fn free(value: &Value, bound: &mut Vec<String>, out: &mut Vec<String>) {
        let Value::Map(fields) = value else {
            if let Value::List(items) = value {
                items.iter().for_each(|v| free(v, bound, out));
            }
            return;
        };
        let tag = match fields.get("$type") {
            Some(Value::String(tag)) => tag.as_str(),
            _ => "",
        };
        let name_of = |v: &Value| match v {
            Value::Map(f) => match f.get("name") {
                Some(Value::String(n)) => Some(n.clone()),
                _ => None,
            },
            _ => None,
        };
        match tag {
            VAR => {
                if let Some(name) = name_of(value)
                    && !bound.contains(&name)
                    && !out.contains(&name)
                {
                    out.push(name);
                }
            }
            LAMBDA | FORALL | SELECT => {
                let name = fields.get("var").and_then(name_of).unwrap_or_default();
                bound.push(name);
                if let Some(body) = fields.get("body") {
                    free(body, bound, out);
                }
                bound.pop();
            }
            QUOTE => {}
            _ => fields.values().for_each(|v| free(v, bound, out)),
        }
    }
    let mut names = Vec::new();
    free(&term, &mut Vec::new(), &mut names);
    names
        .iter()
        .rev()
        .fold(term, |body, name| binder(FORALL, name, body))
}

/// Quoted data as plain DASL: nil is null, a pair is a two-element list, and
/// atoms are single-field maps.
fn datum(arena: &SyntaxArena, id: NodeId) -> Result<Value, Error> {
    Ok(
        match arena.node(id).ok_or_else(|| invalid("dangling node"))? {
            SyntaxNode::Nil => Value::Null,
            SyntaxNode::Sym(_) => map([(
                "sym",
                Value::String(arena.symbol(id).unwrap_or_default().into()),
            )]),
            SyntaxNode::Int(_) => map([(
                "int",
                Value::String(arena.integer(id).unwrap_or_default().into()),
            )]),
            SyntaxNode::Str(_) => map([(
                "str",
                Value::String(arena.string(id).unwrap_or_default().into()),
            )]),
            SyntaxNode::Cons { car, cdr } => {
                Value::List(vec![datum(arena, car)?, datum(arena, cdr)?])
            }
            SyntaxNode::ImportRef(_) => {
                return Err(invalid("inline imports before canonicalizing"));
            }
        },
    )
}

fn quoted(arena: &SyntaxArena, id: NodeId) -> Result<Value, Error> {
    Ok(map([
        ("$type", Value::String(QUOTE.into())),
        ("datum", datum(arena, id)?),
    ]))
}

/// The wire value of a Milawa term, before binder canonicalization.
///
/// Symbols other than `T` are variables; `T`, `NIL`, numbers and strings
/// denote themselves, as their quotations do.
fn term(arena: &SyntaxArena, id: NodeId) -> Result<Value, Error> {
    let node = arena.node(id).ok_or_else(|| invalid("dangling node"))?;
    let (head, rest) = match node {
        SyntaxNode::Sym(_) if arena.symbol(id) != Some("T") => {
            return Ok(var(arena.symbol(id).unwrap_or_default()));
        }
        SyntaxNode::Cons { car, cdr } => (car, cdr),
        SyntaxNode::ImportRef(_) => return Err(invalid("inline imports before canonicalizing")),
        _ => return quoted(arena, id),
    };
    let Some(args) = arena.list(rest) else {
        return Err(invalid("expected a proper argument list"));
    };
    let terms = |ids: &[NodeId]| {
        ids.iter()
            .map(|&a| term(arena, a))
            .collect::<Result<Vec<_>, _>>()
    };
    match arena.symbol(head) {
        Some("QUOTE") if args.len() == 1 => quoted(arena, args[0]),
        Some(binder_form @ ("FORALL" | "EXISTS")) if args.len() == 2 => {
            let names = variables(arena, args[0])?;
            let body = term(arena, args[1])?;
            Ok(names
                .iter()
                .rev()
                .try_fold(body, |body, name| -> Result<_, Error> {
                    Ok(if binder_form == "FORALL" {
                        binder(FORALL, name, body)
                    } else {
                        apply(constant("EXISTS", 1)?, vec![binder(LAMBDA, name, body)])
                    })
                })?)
        }
        Some("LET") if args.len() == 2 => {
            let bindings = arena
                .list(args[0])
                .ok_or_else(|| invalid("expected LET bindings"))?;
            let mut names = Vec::new();
            let mut values = Vec::new();
            for binding in bindings {
                match arena.list(binding).as_deref() {
                    Some(&[name, value]) => {
                        names.push(variable(arena, name)?);
                        values.push(term(arena, value)?);
                    }
                    _ => return Err(invalid("expected a LET binding")),
                }
            }
            Ok(apply(lambdas(&names, term(arena, args[1])?), values))
        }
        Some(name) => Ok(apply(constant(name, args.len())?, terms(&args)?)),
        None => match arena.cons(head) {
            Some((lambda, lambda_rest))
                if arena.symbol(lambda) == Some("LAMBDA")
                    && let Some(parts) = arena.list(lambda_rest)
                    && parts.len() == 2 =>
            {
                let formals = variables(arena, parts[0])?;
                Ok(apply(
                    lambdas(&formals, term(arena, parts[1])?),
                    terms(&args)?,
                ))
            }
            _ => Err(invalid("expected a function symbol or LAMBDA form")),
        },
    }
}

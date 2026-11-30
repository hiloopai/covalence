use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use covalence_cas_trait::{Cas, map};
use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_dasl::Value;

use crate::reader::{Graph, Raw, integer};
use crate::{Error, invalid, link, list, load, nat, num, put, record, string};

const PROFILE: &str = "vc.cov.milawa.arena.v1";

/// A zero-based node index in an arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub u32);

/// One node in the dense syntax arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Node {
    /// The empty list.
    Nil,
    /// A symbol table index.
    Sym(u32),
    /// An atom table index for a canonical decimal integer.
    Int(u32),
    /// An atom table index for a string.
    Str(u32),
    /// A pair of earlier nodes.
    Cons {
        /// Head of the pair.
        car: NodeId,
        /// Tail of the pair.
        cdr: NodeId,
    },
    /// An import table index naming a foreign arena root.
    Import(u32),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Atom {
    Int(String),
    Str(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Term<'a> {
    Nil,
    Sym(&'a str),
    Int(&'a str),
    Str(&'a str),
    Cons(NodeId, NodeId),
    Import(Cid<Bdasl>),
}

/// A canonical, hash-consed S-expression DAG.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arena {
    symbols: Vec<String>,
    atoms: Vec<Atom>,
    nodes: Vec<Node>,
    imports: Vec<Cid<Bdasl>>,
    root: NodeId,
}

impl Arena {
    pub(crate) fn lower(graph: &Graph, root: NodeId) -> Result<Self, Error> {
        Self::canonical(root, |id| {
            Ok(match &graph.nodes[id.0 as usize] {
                Raw::Nil => Term::Nil,
                Raw::Sym(n) => Term::Sym(&graph.atoms[*n as usize]),
                Raw::Int(n) => Term::Int(&graph.atoms[*n as usize]),
                Raw::Str(n) => Term::Str(&graph.atoms[*n as usize]),
                Raw::Cons(car, cdr) => Term::Cons(*car, *cdr),
            })
        })
    }

    fn canonical<'a>(
        root: NodeId,
        term: impl Fn(NodeId) -> Result<Term<'a>, Error>,
    ) -> Result<Self, Error> {
        let mut stack = vec![(root, false)];
        let mut visited = HashMap::new();
        let mut interned = HashMap::new();
        let mut terms = Vec::new();
        let mut symbols = BTreeSet::new();
        let mut atoms = BTreeSet::new();
        let mut imports = BTreeSet::new();
        while let Some((id, expanded)) = stack.pop() {
            if visited.contains_key(&id) {
                continue;
            }
            let mut node = term(id)?;
            match node {
                Term::Cons(car, cdr) if !expanded => {
                    if car.0 >= id.0 || cdr.0 >= id.0 {
                        return Err(invalid("cons children must precede the parent"));
                    }
                    stack.extend([(id, true), (cdr, false), (car, false)]);
                    continue;
                }
                Term::Cons(car, cdr) => node = Term::Cons(visited[&car], visited[&cdr]),
                _ => {}
            }
            let canonical = match interned.get(&node).copied() {
                Some(id) => id,
                None => {
                    let id = NodeId(index(terms.len())?);
                    match node {
                        Term::Sym(s) => {
                            symbols.insert(s.to_owned());
                        }
                        Term::Int(s) => {
                            atoms.insert(Atom::Int(s.to_owned()));
                        }
                        Term::Str(s) => {
                            atoms.insert(Atom::Str(s.to_owned()));
                        }
                        Term::Import(cid) => {
                            imports.insert(cid);
                        }
                        _ => {}
                    }
                    interned.insert(node, id);
                    terms.push(node);
                    id
                }
            };
            visited.insert(id, canonical);
        }
        let symbols: Vec<_> = symbols.into_iter().collect();
        let atoms: Vec<_> = atoms.into_iter().collect();
        let imports: Vec<_> = imports.into_iter().collect();
        let nodes = terms
            .into_iter()
            .map(|term| {
                Ok(match term {
                    Term::Nil => Node::Nil,
                    Term::Sym(s) => Node::Sym(index(
                        symbols.binary_search_by(|x| x.as_str().cmp(s)).unwrap(),
                    )?),
                    Term::Int(s) => Node::Int(index(find_atom(&atoms, false, s))?),
                    Term::Str(s) => Node::Str(index(find_atom(&atoms, true, s))?),
                    Term::Cons(car, cdr) => Node::Cons { car, cdr },
                    Term::Import(cid) => Node::Import(index(imports.binary_search(&cid).unwrap())?),
                })
            })
            .collect::<Result<_, Error>>()?;
        Ok(Self {
            symbols,
            atoms,
            nodes,
            imports,
            root: visited[&root],
        })
    }

    /// Return the root node ID.
    pub fn root(&self) -> NodeId {
        self.root
    }

    /// Return the topologically ordered nodes.
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    /// Return the sorted imported arena CIDs.
    pub fn imports(&self) -> &[Cid<Bdasl>] {
        &self.imports
    }

    /// Look up a node by ID.
    pub fn node(&self, id: NodeId) -> Option<Node> {
        self.nodes.get(id.0 as usize).copied()
    }

    /// Read the children of a cons.
    pub fn cons(&self, id: NodeId) -> Option<(NodeId, NodeId)> {
        match self.node(id)? {
            Node::Cons { car, cdr } => Some((car, cdr)),
            _ => None,
        }
    }

    /// Read the name of a symbol node.
    pub fn symbol(&self, id: NodeId) -> Option<&str> {
        match self.node(id)? {
            Node::Sym(n) => self.symbols.get(n as usize).map(String::as_str),
            _ => None,
        }
    }

    /// Read the canonical decimal spelling of an integer node.
    pub fn integer(&self, id: NodeId) -> Option<&str> {
        match self.node(id)? {
            Node::Int(n) => match self.atoms.get(n as usize)? {
                Atom::Int(text) => Some(text),
                _ => None,
            },
            _ => None,
        }
    }

    /// Read the contents of a string node.
    pub fn string(&self, id: NodeId) -> Option<&str> {
        match self.node(id)? {
            Node::Str(n) => match self.atoms.get(n as usize)? {
                Atom::Str(text) => Some(text),
                _ => None,
            },
            _ => None,
        }
    }

    /// Create an arena consisting of one link to another arena's root.
    pub fn import(cid: Cid<Bdasl>) -> Result<Self, Error> {
        if cid.format() != Format::DRISL_BLAKE3 {
            return Err(invalid("expected DRISL BLAKE3 import"));
        }
        Ok(Self {
            symbols: Vec::new(),
            atoms: Vec::new(),
            nodes: vec![Node::Import(0)],
            imports: vec![cid],
            root: NodeId(0),
        })
    }

    /// Join two arena roots with a cons while preserving import edges.
    pub fn pair(car: &Self, cdr: &Self) -> Result<Self, Error> {
        let offset = index(car.nodes.len())?;
        let parent = index(
            car.nodes
                .len()
                .checked_add(cdr.nodes.len())
                .ok_or_else(|| invalid("arena exceeds u32 indexing"))?,
        )?;
        let shift = |id: NodeId| NodeId(id.0 + offset);
        Self::canonical(NodeId(parent), |id| {
            if id.0 == parent {
                return Ok(Term::Cons(car.root, shift(cdr.root)));
            }
            if id.0 < offset {
                return car.term(id);
            }
            Ok(match cdr.term(NodeId(id.0 - offset))? {
                Term::Cons(a, b) => Term::Cons(shift(a), shift(b)),
                atom => atom,
            })
        })
    }

    /// Compute the DRISL BLAKE3 CID of this arena.
    pub fn cid(&self) -> Result<Cid<Bdasl>, Error> {
        Ok(self.value().cid()?)
    }

    /// Encode the canonical arena record as DRISL.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        Ok(self.value().encode()?)
    }

    /// Store this arena by its DRISL BLAKE3 CID.
    pub fn store(&self, cas: &dyn Cas) -> Result<Cid<Bdasl>, Error> {
        put(cas, self.value())
    }

    /// Read and validate an arena block.
    pub fn load(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Self, Error> {
        Self::from_value(load(cas, cid)?)
    }

    /// Decode canonical DRISL and validate the entire arena.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        Self::from_value(Value::decode(bytes)?)
    }

    fn value(&self) -> Value {
        let mut packed = Vec::new();
        for node in &self.nodes {
            let (tag, a, b) = match *node {
                Node::Nil => (0, None, None),
                Node::Sym(n) => (1, Some(n), None),
                Node::Int(n) => (2, Some(n), None),
                Node::Str(n) => (3, Some(n), None),
                Node::Cons { car, cdr } => (4, Some(car.0), Some(cdr.0)),
                Node::Import(n) => (5, Some(n), None),
            };
            packed.push(tag);
            for operand in [a, b].into_iter().flatten() {
                packed.extend_from_slice(&operand.to_le_bytes());
            }
        }
        map([
            ("$type", Value::String(PROFILE.into())),
            (
                "symbols",
                Value::List(self.symbols.iter().cloned().map(Value::String).collect()),
            ),
            (
                "atoms",
                Value::List(
                    self.atoms
                        .iter()
                        .map(|a| match a {
                            Atom::Int(s) => Value::List(vec![num(0), Value::String(s.clone())]),
                            Atom::Str(s) => Value::List(vec![num(1), Value::String(s.clone())]),
                        })
                        .collect(),
                ),
            ),
            ("nodes", Value::Bytes(packed.into())),
            (
                "imports",
                Value::List(self.imports.iter().copied().map(Value::Link).collect()),
            ),
            ("root", num(self.root.0)),
        ])
    }

    fn from_value(value: Value) -> Result<Self, Error> {
        let [symbols, atoms, nodes, imports, root] = record(
            value,
            PROFILE,
            ["symbols", "atoms", "nodes", "imports", "root"],
        )?;
        let symbols = list(symbols)?
            .into_iter()
            .map(string)
            .collect::<Result<_, _>>()?;
        let atoms = list(atoms)?
            .into_iter()
            .map(|value| {
                let [tag, text]: [Value; 2] =
                    list(value)?.try_into().map_err(|_| invalid("atom shape"))?;
                let text = string(text)?;
                match nat(tag)? {
                    0 if integer(&text).as_ref() == Some(&text) => Ok(Atom::Int(text)),
                    1 => Ok(Atom::Str(text)),
                    _ => Err(invalid("invalid atom tag or integer spelling")),
                }
            })
            .collect::<Result<_, _>>()?;
        let imports = list(imports)?
            .into_iter()
            .map(|value| {
                let cid = link(value)?;
                if cid.format() != Format::DRISL_BLAKE3 {
                    return Err(invalid("expected DRISL BLAKE3 import"));
                }
                Ok(cid)
            })
            .collect::<Result<_, _>>()?;
        let Value::Bytes(bytes) = nodes else {
            return Err(invalid("expected packed nodes"));
        };
        let mut bytes: &[u8] = &bytes;
        let mut nodes = Vec::new();
        while let Some((&tag, rest)) = bytes.split_first() {
            bytes = rest;
            let mut operand = || {
                let (n, rest) = bytes
                    .split_first_chunk::<4>()
                    .ok_or_else(|| invalid("truncated node"))?;
                bytes = rest;
                Ok::<_, Error>(u32::from_le_bytes(*n))
            };
            nodes.push(match tag {
                0 => Node::Nil,
                1 => Node::Sym(operand()?),
                2 => Node::Int(operand()?),
                3 => Node::Str(operand()?),
                4 => Node::Cons {
                    car: NodeId(operand()?),
                    cdr: NodeId(operand()?),
                },
                5 => Node::Import(operand()?),
                _ => return Err(invalid("unknown node tag")),
            });
        }
        let arena = Self {
            symbols,
            atoms,
            nodes,
            imports,
            root: NodeId(nat(root)?),
        };
        if arena != Self::canonical(arena.root, |id| arena.term(id))? {
            return Err(invalid("noncanonical arena"));
        }
        Ok(arena)
    }

    fn term(&self, id: NodeId) -> Result<Term<'_>, Error> {
        let term = match self.node(id) {
            Some(Node::Nil) => Some(Term::Nil),
            Some(Node::Sym(_)) => self.symbol(id).filter(|s| *s != "NIL").map(Term::Sym),
            Some(Node::Int(_)) => self.integer(id).map(Term::Int),
            Some(Node::Str(_)) => self.string(id).map(Term::Str),
            Some(Node::Cons { car, cdr }) => Some(Term::Cons(car, cdr)),
            Some(Node::Import(n)) => self.imports.get(n as usize).copied().map(Term::Import),
            None => None,
        };
        term.ok_or_else(|| invalid("invalid node or table index"))
    }

    /// Reconstruct local Lisp text with labels for shared cons cells.
    pub fn to_sexpr(&self) -> Result<String, Error> {
        self.print(None)
    }

    /// Reconstruct Lisp text, fetching and checking imported arena roots.
    pub fn to_sexpr_with(&self, cas: &dyn Cas) -> Result<String, Error> {
        self.print(Some(cas))
    }

    fn print(&self, cas: Option<&dyn Cas>) -> Result<String, Error> {
        enum Action {
            Visit(usize, NodeId),
            Dot,
            Close,
        }
        struct PrintArena<'a> {
            arena: std::borrow::Cow<'a, Arena>,
            shared: Vec<bool>,
            labels: HashMap<NodeId, usize>,
        }
        impl<'a> PrintArena<'a> {
            fn new(arena: std::borrow::Cow<'a, Arena>) -> Self {
                let mut seen = vec![false; arena.nodes.len()];
                let mut shared = seen.clone();
                for node in &arena.nodes {
                    if let Node::Cons { car, cdr } = *node {
                        for id in [car, cdr] {
                            let slot = id.0 as usize;
                            shared[slot] |= std::mem::replace(&mut seen[slot], true);
                        }
                    }
                }
                Self {
                    arena,
                    shared,
                    labels: HashMap::new(),
                }
            }
        }
        let mut arenas = vec![PrintArena::new(std::borrow::Cow::Borrowed(self))];
        let mut by_cid = HashMap::new();
        let mut next_label = 0;
        let mut out = String::new();
        let mut stack = vec![Action::Visit(0, self.root)];
        while let Some(action) = stack.pop() {
            let (index, id) = match action {
                Action::Dot => {
                    out.push_str(" . ");
                    continue;
                }
                Action::Close => {
                    out.push(')');
                    continue;
                }
                Action::Visit(index, id) => (index, id),
            };
            let current = &mut arenas[index];
            match current.arena.term(id)? {
                Term::Nil => out.push_str("NIL"),
                Term::Int(n) => out.push_str(n),
                Term::Sym(s) => escaped(&mut out, s, '|'),
                Term::Str(s) => escaped(&mut out, s, '"'),
                Term::Cons(car, cdr) => {
                    if current.shared[id.0 as usize] || (index != 0 && id == current.arena.root) {
                        if let Some(label) = current.labels.get(&id) {
                            write!(out, "#{label}#").unwrap();
                            continue;
                        }
                        write!(out, "#{next_label}=").unwrap();
                        current.labels.insert(id, next_label);
                        next_label += 1;
                    }
                    out.push('(');
                    stack.extend([
                        Action::Close,
                        Action::Visit(index, cdr),
                        Action::Dot,
                        Action::Visit(index, car),
                    ]);
                }
                Term::Import(cid) => {
                    let target = match by_cid.get(&cid) {
                        Some(&target) => target,
                        None => {
                            let cas =
                                cas.ok_or_else(|| invalid("arena imports require a store"))?;
                            let arena = Self::load(cas, cid)?;
                            let target = arenas.len();
                            by_cid.insert(cid, target);
                            arenas.push(PrintArena::new(std::borrow::Cow::Owned(arena)));
                            target
                        }
                    };
                    stack.push(Action::Visit(target, arenas[target].arena.root));
                }
            }
        }
        Ok(out)
    }
}

fn index(n: usize) -> Result<u32, Error> {
    u32::try_from(n).map_err(|_| invalid("arena exceeds u32 indexing"))
}

fn find_atom(atoms: &[Atom], string: bool, text: &str) -> usize {
    atoms
        .binary_search_by(|atom| {
            let (is_string, value) = match atom {
                Atom::Int(s) => (false, s),
                Atom::Str(s) => (true, s),
            };
            (is_string, value.as_str()).cmp(&(string, text))
        })
        .unwrap()
}

fn escaped(out: &mut String, text: &str, delimiter: char) {
    out.push(delimiter);
    for c in text.chars() {
        if c == delimiter || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push(delimiter);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Reader;
    use covalence_cas_memory::MemoryCas;

    fn parse(text: &str) -> Arena {
        Reader::new(text).read_arena().unwrap().unwrap()
    }

    #[test]
    fn packed_validation_rejects_invalid_topology_and_tables() {
        let value = parse("(X . 1)").value();
        for mutation in [
            ("root", num(100)),
            ("root", num(0)),
            (
                "symbols",
                Value::List(vec![
                    Value::String("X".into()),
                    Value::String("unused".into()),
                ]),
            ),
            (
                "atoms",
                Value::List(vec![Value::List(vec![num(0), Value::String("01".into())])]),
            ),
            ("nodes", Value::Bytes(vec![2, 1, 0, 0, 0].into())),
            (
                "nodes",
                Value::Bytes(vec![4, 0, 0, 0, 0, 0, 0, 0, 0].into()),
            ),
            ("nodes", Value::Bytes(vec![5, 0].into())),
        ] {
            let Value::Map(mut record) = value.clone() else {
                unreachable!()
            };
            record.insert(mutation.0.into(), mutation.1);
            assert!(matches!(
                Arena::decode(&Value::Map(record).encode().unwrap()),
                Err(Error::Invalid { .. })
            ));
        }
    }

    #[test]
    fn imports_round_trip_and_read_checked_foreign_syntax() {
        let cas = MemoryCas::default();
        let foreign = parse("(PAIR . |Tail|)");
        let cid = foreign.store(&cas).unwrap();
        let import = Arena::import(cid).unwrap();
        assert_eq!(Arena::decode(&import.encode().unwrap()).unwrap(), import);
        assert_eq!(parse(&import.to_sexpr_with(&cas).unwrap()), foreign);
        assert!(
            matches!(import.to_sexpr_with(&MemoryCas::default()), Err(Error::Missing { cid: missing }) if missing == cid)
        );
    }
}

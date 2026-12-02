//! Dense, hash-consed S-expression arenas and their `vc.cov.milawa.arena.v1`
//! wire form.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::num::NonZeroU32;

use covalence_cas_trait::{Cas, map};
use covalence_lib_cid::Format;
use covalence_lib_dasl::Value;

use crate::{Error, Id, invalid, list, load, nat, num, put, record, string};

pub(crate) const ARENA: &str = "vc.cov.milawa.arena.v1";

/// A zero-based node index in a [`SyntaxArena`], as E3 arenas number nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub u32);

/// A one-based node index, as E2's dense arenas number nodes.
///
/// It converts losslessly to and from [`NodeId`]: one-based `n + 1` is
/// zero-based `n`. The conversion from [`NodeId`] fails only for
/// `NodeId(u32::MAX)`, which has no one-based counterpart.
///
/// ```
/// use covalence_proof_milawa::{NodeId, OneBasedNodeId};
/// let one = OneBasedNodeId::try_from(NodeId(0)).unwrap();
/// assert_eq!(one.get(), 1);
/// assert_eq!(NodeId::from(one), NodeId(0));
/// assert!(OneBasedNodeId::try_from(NodeId(u32::MAX)).is_err());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OneBasedNodeId(pub NonZeroU32);

impl OneBasedNodeId {
    /// The one-based index.
    pub fn get(self) -> u32 {
        self.0.get()
    }
}

impl TryFrom<NodeId> for OneBasedNodeId {
    type Error = Error;

    fn try_from(id: NodeId) -> Result<Self, Error> {
        id.0.checked_add(1)
            .and_then(NonZeroU32::new)
            .map(Self)
            .ok_or_else(|| invalid("node index has no one-based counterpart"))
    }
}

impl From<OneBasedNodeId> for NodeId {
    fn from(id: OneBasedNodeId) -> Self {
        NodeId(id.0.get() - 1)
    }
}

/// One node of a [`SyntaxArena`]: 12 bytes, with `u32` table and node indices.
///
/// A cons names two earlier nodes, so every arena is a topologically ordered
/// DAG (`car < id` and `cdr < id`), and shared subterms are stored once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyntaxNode {
    /// The empty list, which is also the symbol `NIL`.
    Nil,
    /// A symbol, by index into the arena's symbol table.
    Sym(u32),
    /// A canonical decimal integer, by index into the integer table.
    Int(u32),
    /// A string, by index into the string table.
    Str(u32),
    /// A pair of earlier nodes.
    Cons {
        /// Head of the pair.
        car: NodeId,
        /// Tail of the pair.
        cdr: NodeId,
    },
    /// The root of another arena, by index into the import table of
    /// `Cid<Bdasl>` links.
    ImportRef(u32),
}

/// A growable, hash-consed S-expression DAG with dense `u32` node IDs.
///
/// Interning a node that already exists returns its ID, so structurally equal
/// terms always have equal IDs. Any node can be encoded as the root of a
/// canonical `vc.cov.milawa.arena.v1` record. This is a syntax arena; it is
/// unrelated to `covalence_cas_prolly::Arena`, which holds Prolly maps.
///
/// ```
/// use covalence_proof_milawa::{Reader, SyntaxArena};
/// let mut arena = SyntaxArena::default();
/// let shared = Reader::new("(F #1=(G X Y) #1#)").read(&mut arena)?.unwrap();
/// let inline = Reader::new("(F (G X Y) (G X Y))").read(&mut arena)?.unwrap();
/// assert_eq!(shared, inline);
/// assert_eq!(arena.cid(shared)?, arena.cid(inline)?);
/// # Ok::<(), covalence_proof_milawa::Error>(())
/// ```
#[derive(Debug, Clone, Default)]
pub struct SyntaxArena {
    nodes: Vec<SyntaxNode>,
    index: HashMap<SyntaxNode, NodeId>,
    symbols: Table<String>,
    integers: Table<String>,
    strings: Table<String>,
    imports: Table<Id>,
}

#[derive(Debug, Clone)]
struct Table<T> {
    items: Vec<T>,
    index: HashMap<T, u32>,
}

impl<T> Default for Table<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            index: HashMap::new(),
        }
    }
}

impl<T: Clone + Eq + std::hash::Hash> Table<T> {
    fn intern(&mut self, item: T) -> Result<u32, Error> {
        if let Some(&n) = self.index.get(&item) {
            return Ok(n);
        }
        let n = index(self.items.len())?;
        self.items.push(item.clone());
        self.index.insert(item, n);
        Ok(n)
    }
}

fn index(n: usize) -> Result<u32, Error> {
    u32::try_from(n).map_err(|_| invalid("arena exceeds u32 indexing"))
}

/// Whether `text` is a canonical decimal integer: `0`, or an optional `-`
/// followed by digits without a leading zero.
pub(crate) fn is_canonical_integer(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    !digits.is_empty()
        && digits.bytes().all(|c| c.is_ascii_digit())
        && (digits == "0" && !text.starts_with('-') || !digits.starts_with('0'))
}

impl SyntaxArena {
    /// The number of nodes.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether the arena has no nodes.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The nodes in topological order.
    pub fn nodes(&self) -> &[SyntaxNode] {
        &self.nodes
    }

    /// The node with this ID.
    pub fn node(&self, id: NodeId) -> Option<SyntaxNode> {
        self.nodes.get(id.0 as usize).copied()
    }

    fn intern(&mut self, node: SyntaxNode) -> Result<NodeId, Error> {
        if let Some(&id) = self.index.get(&node) {
            return Ok(id);
        }
        let id = NodeId(index(self.nodes.len())?);
        if let SyntaxNode::Cons { car, cdr } = node
            && (car >= id || cdr >= id)
        {
            return Err(invalid("cons children must precede the parent"));
        }
        self.nodes.push(node);
        self.index.insert(node, id);
        Ok(id)
    }

    /// Intern the empty list.
    pub fn intern_nil(&mut self) -> Result<NodeId, Error> {
        self.intern(SyntaxNode::Nil)
    }

    /// Intern a symbol. The symbol `NIL` is the empty list.
    pub fn intern_sym(&mut self, name: &str) -> Result<NodeId, Error> {
        if name == "NIL" {
            return self.intern_nil();
        }
        let n = self.symbols.intern(name.to_owned())?;
        self.intern(SyntaxNode::Sym(n))
    }

    /// Intern an integer given in canonical decimal spelling.
    ///
    /// Fails with [`Error::Invalid`] for any other spelling, such as `+1`,
    /// `007` or `-0`.
    pub fn intern_int(&mut self, text: &str) -> Result<NodeId, Error> {
        if !is_canonical_integer(text) {
            return Err(invalid("noncanonical integer spelling"));
        }
        let n = self.integers.intern(text.to_owned())?;
        self.intern(SyntaxNode::Int(n))
    }

    /// Intern a string.
    pub fn intern_str(&mut self, text: &str) -> Result<NodeId, Error> {
        let n = self.strings.intern(text.to_owned())?;
        self.intern(SyntaxNode::Str(n))
    }

    /// Intern a pair of existing nodes.
    ///
    /// Fails with [`Error::Invalid`] if either child is not in the arena.
    pub fn intern_cons(&mut self, car: NodeId, cdr: NodeId) -> Result<NodeId, Error> {
        if self.node(car).is_none() || self.node(cdr).is_none() {
            return Err(invalid("cons child is not in the arena"));
        }
        self.intern(SyntaxNode::Cons { car, cdr })
    }

    /// Intern a reference to the root of another arena, named by its DRISL
    /// BLAKE3 CID.
    pub fn intern_import(&mut self, cid: Id) -> Result<NodeId, Error> {
        if cid.format() != Format::DRISL_BLAKE3 {
            return Err(invalid("expected a DRISL BLAKE3 import"));
        }
        let n = self.imports.intern(cid)?;
        self.intern(SyntaxNode::ImportRef(n))
    }

    /// Intern a proper list, or a dotted one ending in `tail`.
    pub fn intern_list(&mut self, items: &[NodeId], tail: Option<NodeId>) -> Result<NodeId, Error> {
        let mut cdr = match tail {
            Some(tail) => tail,
            None => self.intern_nil()?,
        };
        for &car in items.iter().rev() {
            cdr = self.intern_cons(car, cdr)?;
        }
        Ok(cdr)
    }

    /// The children of a cons.
    pub fn cons(&self, id: NodeId) -> Option<(NodeId, NodeId)> {
        match self.node(id)? {
            SyntaxNode::Cons { car, cdr } => Some((car, cdr)),
            _ => None,
        }
    }

    /// The name of a symbol node.
    pub fn symbol(&self, id: NodeId) -> Option<&str> {
        match self.node(id)? {
            SyntaxNode::Sym(n) => self.symbols.items.get(n as usize).map(String::as_str),
            _ => None,
        }
    }

    /// The canonical decimal spelling of an integer node.
    pub fn integer(&self, id: NodeId) -> Option<&str> {
        match self.node(id)? {
            SyntaxNode::Int(n) => self.integers.items.get(n as usize).map(String::as_str),
            _ => None,
        }
    }

    /// The contents of a string node.
    pub fn string(&self, id: NodeId) -> Option<&str> {
        match self.node(id)? {
            SyntaxNode::Str(n) => self.strings.items.get(n as usize).map(String::as_str),
            _ => None,
        }
    }

    /// The arena an import node names.
    pub fn import(&self, id: NodeId) -> Option<Id> {
        match self.node(id)? {
            SyntaxNode::ImportRef(n) => self.imports.items.get(n as usize).copied(),
            _ => None,
        }
    }

    /// The elements of a proper list, or `None` for any other node.
    pub fn list(&self, mut id: NodeId) -> Option<Vec<NodeId>> {
        let mut items = Vec::new();
        loop {
            match self.node(id)? {
                SyntaxNode::Nil => return Some(items),
                SyntaxNode::Cons { car, cdr } => {
                    items.push(car);
                    id = cdr;
                }
                _ => return None,
            }
        }
    }

    /// Copy the term at `root` of `other` into this arena, sharing every node
    /// that already exists here.
    pub fn copy_from(&mut self, other: &SyntaxArena, root: NodeId) -> Result<NodeId, Error> {
        let mut copied: HashMap<NodeId, NodeId> = HashMap::new();
        for id in other.post_order(root)? {
            let node = other.node(id).ok_or_else(|| invalid("dangling node"))?;
            let new = match node {
                SyntaxNode::Nil => self.intern_nil()?,
                SyntaxNode::Sym(_) => self.intern_sym(other.symbol(id).unwrap_or_default())?,
                SyntaxNode::Int(_) => self.intern_int(other.integer(id).unwrap_or_default())?,
                SyntaxNode::Str(_) => self.intern_str(other.string(id).unwrap_or_default())?,
                SyntaxNode::ImportRef(_) => {
                    self.intern_import(other.import(id).ok_or_else(|| invalid("dangling import"))?)?
                }
                SyntaxNode::Cons { car, cdr } => self.intern_cons(copied[&car], copied[&cdr])?,
            };
            copied.insert(id, new);
        }
        Ok(copied[&root])
    }

    /// Replace every import reachable from `root` by the imported arena's
    /// term, fetched with `fetch`, recursively. Each CID is fetched once.
    ///
    /// Fails with [`Error::Invalid`] after 4096 distinct imports.
    pub(crate) fn inline_imports(
        &mut self,
        root: NodeId,
        fetch: &mut dyn FnMut(Id) -> Result<(SyntaxArena, NodeId), Error>,
    ) -> Result<NodeId, Error> {
        let mut imported: HashMap<Id, NodeId> = HashMap::new();
        self.inline_with(root, fetch, &mut imported)
    }

    fn inline_with(
        &mut self,
        root: NodeId,
        fetch: &mut dyn FnMut(Id) -> Result<(SyntaxArena, NodeId), Error>,
        imported: &mut HashMap<Id, NodeId>,
    ) -> Result<NodeId, Error> {
        let mut done: HashMap<NodeId, NodeId> = HashMap::new();
        for id in self.post_order(root)? {
            let new = match self.nodes[id.0 as usize] {
                SyntaxNode::ImportRef(_) => {
                    let cid = self.import(id).ok_or_else(|| invalid("dangling import"))?;
                    match imported.get(&cid) {
                        Some(&node) => node,
                        None => {
                            if imported.len() >= 4096 {
                                return Err(invalid("too many imports"));
                            }
                            let (foreign, foreign_root) = fetch(cid)?;
                            let copied = self.copy_from(&foreign, foreign_root)?;
                            let node = self.inline_with(copied, fetch, imported)?;
                            imported.insert(cid, node);
                            node
                        }
                    }
                }
                SyntaxNode::Cons { car, cdr } => self.intern_cons(done[&car], done[&cdr])?,
                _ => id,
            };
            done.insert(id, new);
        }
        Ok(done[&root])
    }

    /// Nodes reachable from `root`, each once, children before parents, heads
    /// before tails: the order E3 assigns canonical IDs in.
    fn post_order(&self, root: NodeId) -> Result<Vec<NodeId>, Error> {
        if self.node(root).is_none() {
            return Err(invalid("root is not in the arena"));
        }
        let mut seen = vec![false; self.nodes.len()];
        let mut order = Vec::new();
        let mut stack = vec![(root, false)];
        while let Some((id, expanded)) = stack.pop() {
            if seen[id.0 as usize] {
                continue;
            }
            match self.nodes[id.0 as usize] {
                SyntaxNode::Cons { car, cdr } if !expanded => {
                    stack.extend([(id, true), (cdr, false), (car, false)]);
                }
                _ => {
                    seen[id.0 as usize] = true;
                    order.push(id);
                }
            }
        }
        Ok(order)
    }

    /// The canonical `vc.cov.milawa.arena.v1` record of the term at `root`.
    ///
    /// It holds only nodes and table entries reachable from `root`, numbered
    /// and sorted as E3 specifies, so equal terms have equal records however
    /// they were built or shared.
    pub fn to_value(&self, root: NodeId) -> Result<Value, Error> {
        let order = self.post_order(root)?;
        let mut symbols = BTreeSet::new();
        let mut atoms = BTreeSet::new();
        let mut imports = BTreeSet::new();
        for &id in &order {
            match self.nodes[id.0 as usize] {
                SyntaxNode::Sym(_) => {
                    symbols.insert(self.symbol(id).unwrap_or_default());
                }
                SyntaxNode::Int(_) => {
                    atoms.insert((0u32, self.integer(id).unwrap_or_default()));
                }
                SyntaxNode::Str(_) => {
                    atoms.insert((1u32, self.string(id).unwrap_or_default()));
                }
                SyntaxNode::ImportRef(_) => {
                    imports.insert(self.import(id).ok_or_else(|| invalid("dangling import"))?);
                }
                _ => {}
            }
        }
        let symbols: Vec<&str> = symbols.into_iter().collect();
        let atoms: Vec<(u32, &str)> = atoms.into_iter().collect();
        let imports: Vec<Id> = imports.into_iter().collect();
        let mut renumber = HashMap::with_capacity(order.len());
        for (n, &id) in order.iter().enumerate() {
            renumber.insert(id, index(n)?);
        }
        let find = |n: Result<usize, usize>| index(n.map_err(|_| invalid("table entry"))?);
        let mut packed = Vec::with_capacity(order.len() * 5);
        for &id in &order {
            let (tag, operands): (u8, [Option<u32>; 2]) = match self.nodes[id.0 as usize] {
                SyntaxNode::Nil => (0, [None, None]),
                SyntaxNode::Sym(_) => {
                    let name = self.symbol(id).unwrap_or_default();
                    (1, [Some(find(symbols.binary_search(&name))?), None])
                }
                SyntaxNode::Int(_) => {
                    let text = self.integer(id).unwrap_or_default();
                    (2, [Some(find(atoms.binary_search(&(0, text)))?), None])
                }
                SyntaxNode::Str(_) => {
                    let text = self.string(id).unwrap_or_default();
                    (3, [Some(find(atoms.binary_search(&(1, text)))?), None])
                }
                SyntaxNode::Cons { car, cdr } => (4, [Some(renumber[&car]), Some(renumber[&cdr])]),
                SyntaxNode::ImportRef(_) => {
                    let cid = self.import(id).ok_or_else(|| invalid("dangling import"))?;
                    (5, [Some(find(imports.binary_search(&cid))?), None])
                }
            };
            packed.push(tag);
            for operand in operands.into_iter().flatten() {
                packed.extend_from_slice(&operand.to_le_bytes());
            }
        }
        Ok(map([
            ("$type", Value::String(ARENA.into())),
            (
                "symbols",
                Value::List(symbols.iter().map(|s| Value::String((*s).into())).collect()),
            ),
            (
                "atoms",
                Value::List(
                    atoms
                        .iter()
                        .map(|(tag, text)| {
                            Value::List(vec![num(*tag), Value::String((*text).into())])
                        })
                        .collect(),
                ),
            ),
            ("nodes", Value::Bytes(packed.into())),
            (
                "imports",
                Value::List(imports.into_iter().map(Value::Link).collect()),
            ),
            ("root", num(renumber[&root])),
        ]))
    }

    /// The canonical DRISL bytes of the term at `root`.
    pub fn encode(&self, root: NodeId) -> Result<Vec<u8>, Error> {
        Ok(self.to_value(root)?.encode()?)
    }

    /// The DRISL BLAKE3 CID of the term at `root`.
    pub fn cid(&self, root: NodeId) -> Result<Id, Error> {
        Ok(self.to_value(root)?.cid()?)
    }

    /// Store the term at `root` as an arena record and return its CID.
    pub fn store(&self, cas: &dyn Cas, root: NodeId) -> Result<Id, Error> {
        put(cas, &self.to_value(root)?)
    }

    /// Decode and validate a canonical arena record.
    ///
    /// Fails with [`Error::Invalid`] unless every operand is in range, every
    /// cons names earlier nodes, every table entry is reachable and sorted,
    /// and the record is exactly the canonical encoding of its root.
    pub fn from_value(value: Value) -> Result<(Self, NodeId), Error> {
        let original = value.clone();
        let [symbols, atoms, nodes, imports, root] = record(
            value,
            ARENA,
            ["symbols", "atoms", "nodes", "imports", "root"],
        )?;
        let symbols: Vec<String> = list(symbols)?
            .into_iter()
            .map(string)
            .collect::<Result<_, _>>()?;
        let atoms: Vec<(u32, String)> = list(atoms)?
            .into_iter()
            .map(|value| {
                let [tag, text]: [Value; 2] =
                    list(value)?.try_into().map_err(|_| invalid("atom shape"))?;
                Ok((nat(tag)?, string(text)?))
            })
            .collect::<Result<_, Error>>()?;
        let imports: Vec<Id> = list(imports)?
            .into_iter()
            .map(crate::link)
            .collect::<Result<_, _>>()?;
        let Value::Bytes(bytes) = nodes else {
            return Err(invalid("expected packed nodes"));
        };
        let mut arena = Self::default();
        let mut ids = Vec::new();
        let mut rest: &[u8] = &bytes;
        while let Some((&tag, tail)) = rest.split_first() {
            rest = tail;
            let mut operand = || -> Result<u32, Error> {
                let (n, tail) = rest
                    .split_first_chunk::<4>()
                    .ok_or_else(|| invalid("truncated node"))?;
                rest = tail;
                Ok(u32::from_le_bytes(*n))
            };
            let entry = |n: u32, len: usize| {
                if (n as usize) < len {
                    Ok(n as usize)
                } else {
                    Err(invalid("table index out of range"))
                }
            };
            let earlier = |n: u32, ids: &Vec<NodeId>| {
                ids.get(n as usize)
                    .copied()
                    .ok_or_else(|| invalid("cons children must precede the parent"))
            };
            let id = match tag {
                0 => arena.intern_nil()?,
                1 => {
                    let name = &symbols[entry(operand()?, symbols.len())?];
                    if name == "NIL" {
                        return Err(invalid("the symbol NIL must be encoded as nil"));
                    }
                    arena.intern_sym(name)?
                }
                2 | 3 => {
                    let (kind, text) = &atoms[entry(operand()?, atoms.len())?];
                    match (tag, kind) {
                        (2, 0) => arena.intern_int(text)?,
                        (3, 1) => arena.intern_str(text)?,
                        _ => return Err(invalid("atom tag does not match its node")),
                    }
                }
                4 => {
                    let car = earlier(operand()?, &ids)?;
                    let cdr = earlier(operand()?, &ids)?;
                    arena.intern_cons(car, cdr)?
                }
                5 => arena.intern_import(imports[entry(operand()?, imports.len())?])?,
                _ => return Err(invalid("unknown node tag")),
            };
            ids.push(id);
        }
        let root = *ids
            .get(nat(root)? as usize)
            .ok_or_else(|| invalid("root out of range"))?;
        if arena.to_value(root)? != original {
            return Err(invalid("noncanonical arena"));
        }
        Ok((arena, root))
    }

    /// Decode and validate canonical arena bytes; see [`SyntaxArena::from_value`].
    pub fn decode(bytes: &[u8]) -> Result<(Self, NodeId), Error> {
        Self::from_value(Value::decode(bytes)?)
    }

    /// Read and validate a stored arena.
    pub fn load(cas: &dyn Cas, cid: Id) -> Result<(Self, NodeId), Error> {
        Self::from_value(load(cas, cid)?)
    }

    /// Print the term at `root` as Lisp text, labelling shared conses with
    /// `#n=` and `#n#`. Imports print as `#<cid>`, which the reader rejects.
    pub fn to_sexpr(&self, root: NodeId) -> Result<String, Error> {
        enum Step {
            Visit(NodeId),
            Text(&'static str),
        }
        let order = self.post_order(root)?;
        let mut uses: HashMap<NodeId, u32> = HashMap::new();
        for &id in &order {
            if let SyntaxNode::Cons { car, cdr } = self.nodes[id.0 as usize] {
                *uses.entry(car).or_default() += 1;
                *uses.entry(cdr).or_default() += 1;
            }
        }
        let mut labels: HashMap<NodeId, usize> = HashMap::new();
        let mut out = String::new();
        let mut stack = vec![Step::Visit(root)];
        while let Some(step) = stack.pop() {
            let id = match step {
                Step::Text(text) => {
                    out.push_str(text);
                    continue;
                }
                Step::Visit(id) => id,
            };
            match self.nodes[id.0 as usize] {
                SyntaxNode::Nil => out.push_str("NIL"),
                SyntaxNode::Sym(_) => escaped(&mut out, self.symbol(id).unwrap_or_default(), '|'),
                SyntaxNode::Int(_) => out.push_str(self.integer(id).unwrap_or_default()),
                SyntaxNode::Str(_) => escaped(&mut out, self.string(id).unwrap_or_default(), '"'),
                SyntaxNode::ImportRef(_) => {
                    let cid = self.import(id).ok_or_else(|| invalid("dangling import"))?;
                    write!(out, "#<{cid}>").expect("writing to a string");
                }
                SyntaxNode::Cons { car, cdr } => {
                    if uses.get(&id).copied().unwrap_or(0) > 1 {
                        if let Some(label) = labels.get(&id) {
                            write!(out, "#{label}#").expect("writing to a string");
                            continue;
                        }
                        let label = labels.len();
                        labels.insert(id, label);
                        write!(out, "#{label}=").expect("writing to a string");
                    }
                    out.push('(');
                    stack.extend([
                        Step::Text(")"),
                        Step::Visit(cdr),
                        Step::Text(" . "),
                        Step::Visit(car),
                    ]);
                }
            }
        }
        Ok(out)
    }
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

    fn parse(text: &str) -> (SyntaxArena, NodeId) {
        let mut arena = SyntaxArena::default();
        let root = Reader::new(text).read(&mut arena).unwrap().unwrap();
        (arena, root)
    }

    #[test]
    fn nodes_are_twelve_bytes() {
        assert_eq!(std::mem::size_of::<SyntaxNode>(), 12);
    }

    #[test]
    fn one_based_ids_round_trip() {
        for n in [0, 1, 41, u32::MAX - 1] {
            let one = OneBasedNodeId::try_from(NodeId(n)).unwrap();
            assert_eq!(one.get(), n + 1);
            assert_eq!(NodeId::from(one), NodeId(n));
        }
    }

    #[test]
    fn records_round_trip_and_share_dags() {
        let (arena, root) = parse("(A #1=(B . \"s\") #1# 12 -3 |x y|)");
        let bytes = arena.encode(root).unwrap();
        let (decoded, decoded_root) = SyntaxArena::decode(&bytes).unwrap();
        assert_eq!(decoded.encode(decoded_root).unwrap(), bytes);
        // Sharing keeps one copy of (B . "s").
        assert_eq!(decoded.len(), arena.post_order(root).unwrap().len());
        assert_eq!(
            arena.to_sexpr(root).unwrap(),
            "(|A| . (#0=(|B| . \"s\") . (#0# . (12 . (-3 . (|x y| . NIL))))))"
        );
    }

    #[test]
    fn decode_rejects_noncanonical_records() {
        let (arena, root) = parse("(X . 1)");
        let value = arena.to_value(root).unwrap();
        for (field, bad) in [
            ("root", num(100)),
            ("root", num(0)),
            (
                "symbols",
                Value::List(vec![Value::String("X".into()), Value::String("Y".into())]),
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
            let Value::Map(mut fields) = value.clone() else {
                unreachable!()
            };
            fields.insert(field.into(), bad);
            assert!(
                matches!(
                    SyntaxArena::from_value(Value::Map(fields)),
                    Err(Error::Invalid { .. })
                ),
                "{field}"
            );
        }
    }

    #[test]
    fn imports_are_links_to_arena_roots() {
        let (foreign, root) = parse("(PAIR . |Tail|)");
        let cid = foreign.cid(root).unwrap();
        let mut arena = SyntaxArena::default();
        let import = arena.intern_import(cid).unwrap();
        let head = arena.intern_sym("USE").unwrap();
        let term = arena.intern_list(&[head, import], None).unwrap();
        let (decoded, decoded_root) = SyntaxArena::decode(&arena.encode(term).unwrap()).unwrap();
        let items = decoded.list(decoded_root).unwrap();
        assert_eq!(decoded.import(items[1]), Some(cid));
        assert!(
            arena
                .intern_import(covalence_lib_cid::Cid::<covalence_lib_cid::Bdasl>::of(
                    covalence_lib_cid::Codec::Raw,
                    covalence_lib_cid::HashFn::Blake3,
                    b"x"
                ))
                .is_err()
        );
    }

    #[test]
    fn integers_must_be_canonical() {
        let mut arena = SyntaxArena::default();
        for good in ["0", "7", "-12", "123456789012345678901234567890"] {
            arena.intern_int(good).unwrap();
        }
        for bad in ["", "-0", "+1", "007", "1a", "-"] {
            assert!(arena.intern_int(bad).is_err(), "{bad}");
        }
    }
}

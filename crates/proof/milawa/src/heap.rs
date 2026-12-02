//! A copying heap of cons cells for proof-checking runs.
//!
//! [`Heap`] stores conses in dense `u32`-indexed cells and reclaims them with
//! a textbook Cheney copying collector over two semi-spaces. Atoms are
//! immediate [`Cell`] values that index tables the heap owns.
//!
//! This is a clean-room design patterned on the BSD-3-Clause CakeML/HOL Jitawa
//! work: no code is taken from it, ACL2, Milawa or Jitawa.
//!
//! ```
//! use covalence_proof_milawa::{Heap, Reader, SyntaxArena};
//! let mut arena = SyntaxArena::default();
//! let term = Reader::new("(F #1=(G X) #1#)").read(&mut arena)?.unwrap();
//! let mut heap = Heap::new(16);
//! heap.load(&arena, term)?; // garbage: nothing keeps it alive
//! let mut roots = [heap.load(&arena, term)?];
//! assert_eq!(heap.used(), 10);
//! let stats = heap.collect(&mut roots)?;
//! assert_eq!((stats.live, stats.reclaimed), (5, 5));
//! let mut fresh = SyntaxArena::default();
//! let back = heap.store(roots[0], &mut fresh)?;
//! assert_eq!(fresh.cid(back)?, arena.cid(term)?);
//! # Ok::<(), covalence_proof_milawa::Error>(())
//! ```

use std::borrow::Borrow;
use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;

use covalence_lib_cid::Format;

use crate::arena::is_canonical_integer;
use crate::{Error, Id, NodeId, SyntaxArena, SyntaxNode, invalid};

/// The index of a cons cell in a [`Heap`]'s active space.
///
/// A collection moves cells, so a pointer is only valid until the next
/// [`Heap::collect`], unless it was passed in as a root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ptr(pub u32);

/// A heap value: an immediate atom or a pointer to a cons cell.
///
/// Atom payloads index tables owned by the [`Heap`] that made the cell, so a
/// cell is meaningful only with that heap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cell {
    /// The empty list, which is also the symbol `NIL`.
    Nil,
    /// A symbol, by index into the heap's symbol table.
    Sym(u32),
    /// A canonical decimal integer, by index into the heap's integer table.
    Int(u32),
    /// A string, by index into the heap's string table.
    Str(u32),
    /// The root of another arena, by index into the heap's import table.
    Import(u32),
    /// A cons cell in the active space.
    Cons(Ptr),
}

/// Why a [`Heap`] refused an allocation or collection.
///
/// It converts to [`Error::Invalid`] with `?`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HeapError {
    /// The active space has no free cell. The heap never collects on its
    /// own; call [`Heap::collect`] or use a larger heap.
    Full,
    /// A cell points past the used part of the active space, or names an
    /// atom missing from the heap's tables.
    Dangling,
}

impl fmt::Display for HeapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for HeapError {}

impl HeapError {
    fn reason(self) -> &'static str {
        match self {
            Self::Full => "heap is full",
            Self::Dangling => "heap cell is dangling",
        }
    }
}

impl From<HeapError> for Error {
    fn from(error: HeapError) -> Self {
        invalid(error.reason())
    }
}

/// What one [`Heap::collect`] kept and freed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollectStats {
    /// Cons cells reachable from the roots, now at indices `0..live`.
    pub live: u32,
    /// Cons cells freed.
    pub reclaimed: u32,
}

/// One slot of a semi-space: a live pair, or, during a collection, the new
/// address of a pair that has already been copied.
#[derive(Debug, Clone, Copy)]
enum Slot {
    Pair(Cell, Cell),
    Forward(Ptr),
}

/// An append-only table of distinct atoms with dense `u32` indices.
#[derive(Debug, Clone)]
struct Interner<T> {
    items: Vec<T>,
    index: HashMap<T, u32>,
}

impl<T> Default for Interner<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            index: HashMap::new(),
        }
    }
}

impl<T: Eq + Hash + Clone> Interner<T> {
    fn intern<Q>(&mut self, item: &Q) -> Result<u32, Error>
    where
        T: Borrow<Q>,
        Q: ToOwned<Owned = T> + Eq + Hash + ?Sized,
    {
        if let Some(&n) = self.index.get(item) {
            return Ok(n);
        }
        let n = u32::try_from(self.items.len())
            .map_err(|_| invalid("heap atom table exceeds u32 indexing"))?;
        let owned = item.to_owned();
        self.items.push(owned.clone());
        self.index.insert(owned, n);
        Ok(n)
    }

    fn get(&self, n: u32) -> Option<&T> {
        self.items.get(n as usize)
    }

    fn contains(&self, n: u32) -> bool {
        (n as usize) < self.items.len()
    }
}

/// A bounded semi-space heap of cons cells with a Cheney copying collector.
///
/// - Allocation bumps a pointer in the active space and fails with
///   [`HeapError::Full`] when the space holds `capacity` cells.
/// - Nothing is collected implicitly: the caller chooses when to call
///   [`Heap::collect`] and which cells are roots, so runs are deterministic.
/// - Collection copies the cells reachable from the roots, once each, to the
///   start of the other space and swaps the spaces.
/// - Atom tables only grow; collection reclaims cons cells, not atoms.
///
/// The two spaces grow on demand up to `capacity` cells each.
///
/// ```
/// use covalence_proof_milawa::{Cell, Heap, HeapError};
/// let mut heap = Heap::new(1);
/// let x = heap.intern_sym("X")?;
/// let pair = heap.alloc_cons(x, Cell::Nil)?;
/// assert_eq!(heap.car(pair), Some(x));
/// assert_eq!(heap.alloc_cons(x, pair), Err(HeapError::Full));
/// # Ok::<(), covalence_proof_milawa::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct Heap {
    active: Vec<Slot>,
    spare: Vec<Slot>,
    capacity: u32,
    collections: u64,
    symbols: Interner<String>,
    integers: Interner<String>,
    strings: Interner<String>,
    imports: Interner<Id>,
}

impl Heap {
    /// Create an empty heap whose spaces each hold up to `capacity` cons cells.
    pub fn new(capacity: u32) -> Self {
        Self {
            active: Vec::new(),
            spare: Vec::new(),
            capacity,
            collections: 0,
            symbols: Interner::default(),
            integers: Interner::default(),
            strings: Interner::default(),
            imports: Interner::default(),
        }
    }

    /// The most cons cells the active space can hold.
    pub fn capacity(&self) -> u32 {
        self.capacity
    }

    /// The number of cons cells allocated in the active space, live or not.
    pub fn used(&self) -> u32 {
        // The active space never exceeds `capacity`, a `u32`.
        self.active.len() as u32
    }

    /// The number of completed collections.
    pub fn collections(&self) -> u64 {
        self.collections
    }

    /// Allocate a cons cell holding `car` and `cdr`.
    ///
    /// Errors:
    ///
    /// - [`HeapError::Dangling`] if either argument is not a valid cell of
    ///   this heap;
    /// - [`HeapError::Full`] if the active space is full. The heap is left
    ///   unchanged and no collection runs.
    pub fn alloc_cons(&mut self, car: Cell, cdr: Cell) -> Result<Cell, HeapError> {
        if !self.is_valid(car) || !self.is_valid(cdr) {
            return Err(HeapError::Dangling);
        }
        let ptr = self.used();
        if ptr >= self.capacity {
            return Err(HeapError::Full);
        }
        self.active.push(Slot::Pair(car, cdr));
        Ok(Cell::Cons(Ptr(ptr)))
    }

    /// The head of a cons cell, or `None` if `cell` is not a valid cons.
    pub fn car(&self, cell: Cell) -> Option<Cell> {
        self.pair(cell).map(|(car, _)| car)
    }

    /// The tail of a cons cell, or `None` if `cell` is not a valid cons.
    pub fn cdr(&self, cell: Cell) -> Option<Cell> {
        self.pair(cell).map(|(_, cdr)| cdr)
    }

    fn pair(&self, cell: Cell) -> Option<(Cell, Cell)> {
        let Cell::Cons(Ptr(p)) = cell else {
            return None;
        };
        match self.active.get(p as usize)? {
            Slot::Pair(car, cdr) => Some((*car, *cdr)),
            Slot::Forward(_) => None,
        }
    }

    /// Whether `cell` is an atom in this heap's tables or a cons in the used
    /// part of the active space.
    fn is_valid(&self, cell: Cell) -> bool {
        match cell {
            Cell::Nil => true,
            Cell::Sym(n) => self.symbols.contains(n),
            Cell::Int(n) => self.integers.contains(n),
            Cell::Str(n) => self.strings.contains(n),
            Cell::Import(n) => self.imports.contains(n),
            Cell::Cons(Ptr(p)) => p < self.used(),
        }
    }

    /// Collect garbage, keeping only cells reachable from `roots`.
    ///
    /// This is Cheney's algorithm: roots are copied to the other space, then
    /// a scan pointer walks the copies breadth first, copying each child on
    /// first sight and leaving a forwarding address behind; then the spaces
    /// swap. As a result:
    ///
    /// - every root is rewritten in place to its new address; atom roots are
    ///   unchanged;
    /// - live cells occupy `0..live`, so [`Heap::used`] equals `live`;
    /// - a cell reachable along several paths, or from several roots, is
    ///   copied once and stays shared;
    /// - any [`Cell::Cons`] not passed as a root, or reachable from one, is
    ///   invalid afterwards.
    ///
    /// Fails with [`HeapError::Dangling`], changing nothing, if a root is not
    /// a valid cell of this heap.
    ///
    /// ```
    /// use covalence_proof_milawa::{Cell, Heap};
    /// let mut heap = Heap::new(8);
    /// let shared = heap.alloc_cons(Cell::Nil, Cell::Nil)?;
    /// heap.alloc_cons(Cell::Nil, Cell::Nil)?; // garbage
    /// let pair = heap.alloc_cons(shared, shared)?;
    /// let mut roots = [pair, shared];
    /// let stats = heap.collect(&mut roots)?;
    /// assert_eq!((stats.live, stats.reclaimed), (2, 1));
    /// assert_eq!(heap.car(roots[0]), Some(roots[1]));
    /// assert_eq!(heap.cdr(roots[0]), Some(roots[1]));
    /// # Ok::<(), covalence_proof_milawa::HeapError>(())
    /// ```
    pub fn collect(&mut self, roots: &mut [Cell]) -> Result<CollectStats, HeapError> {
        if !roots.iter().all(|&root| self.is_valid(root)) {
            return Err(HeapError::Dangling);
        }
        let before = self.used();
        let mut to = std::mem::take(&mut self.spare);
        to.clear();
        for root in roots.iter_mut() {
            *root = evacuate(&mut self.active, &mut to, *root);
        }
        let mut scan = 0;
        while scan < to.len() {
            if let Slot::Pair(car, cdr) = to[scan] {
                let car = evacuate(&mut self.active, &mut to, car);
                let cdr = evacuate(&mut self.active, &mut to, cdr);
                to[scan] = Slot::Pair(car, cdr);
            }
            scan += 1;
        }
        self.spare = std::mem::replace(&mut self.active, to);
        self.spare.clear();
        self.collections += 1;
        let live = self.used();
        Ok(CollectStats {
            live,
            reclaimed: before - live,
        })
    }

    /// Intern a symbol. The symbol `NIL` is [`Cell::Nil`].
    ///
    /// Fails with [`Error::Invalid`] only if the symbol table is full.
    pub fn intern_sym(&mut self, name: &str) -> Result<Cell, Error> {
        if name == "NIL" {
            return Ok(Cell::Nil);
        }
        Ok(Cell::Sym(self.symbols.intern(name)?))
    }

    /// Intern an integer given in canonical decimal spelling.
    ///
    /// Fails with [`Error::Invalid`] for any other spelling, such as `+1`,
    /// `007` or `-0`, or if the integer table is full.
    pub fn intern_int(&mut self, text: &str) -> Result<Cell, Error> {
        if !is_canonical_integer(text) {
            return Err(invalid("noncanonical integer spelling"));
        }
        Ok(Cell::Int(self.integers.intern(text)?))
    }

    /// Intern a string.
    ///
    /// Fails with [`Error::Invalid`] only if the string table is full.
    pub fn intern_str(&mut self, text: &str) -> Result<Cell, Error> {
        Ok(Cell::Str(self.strings.intern(text)?))
    }

    /// Intern a reference to the root of another arena, named by its DRISL
    /// BLAKE3 CID.
    ///
    /// Fails with [`Error::Invalid`] for any other CID format, or if the
    /// import table is full.
    pub fn intern_import(&mut self, cid: Id) -> Result<Cell, Error> {
        if cid.format() != Format::DRISL_BLAKE3 {
            return Err(invalid("expected a DRISL BLAKE3 import"));
        }
        Ok(Cell::Import(self.imports.intern(&cid)?))
    }

    /// The name of a symbol cell.
    pub fn symbol(&self, cell: Cell) -> Option<&str> {
        match cell {
            Cell::Sym(n) => self.symbols.get(n).map(String::as_str),
            _ => None,
        }
    }

    /// The canonical decimal spelling of an integer cell.
    pub fn integer(&self, cell: Cell) -> Option<&str> {
        match cell {
            Cell::Int(n) => self.integers.get(n).map(String::as_str),
            _ => None,
        }
    }

    /// The contents of a string cell.
    pub fn string(&self, cell: Cell) -> Option<&str> {
        match cell {
            Cell::Str(n) => self.strings.get(n).map(String::as_str),
            _ => None,
        }
    }

    /// The arena an import cell names.
    pub fn import(&self, cell: Cell) -> Option<Id> {
        match cell {
            Cell::Import(n) => self.imports.get(n).copied(),
            _ => None,
        }
    }

    /// Copy the term at `root` of `arena` into the heap.
    ///
    /// Each distinct cons node reachable from `root` becomes exactly one heap
    /// cell, so arena sharing is kept. Errors are [`Error::Invalid`]:
    ///
    /// - `heap is full` if the term does not fit in the free space. Cells
    ///   allocated by this call are released again; no collection runs.
    /// - if `root` or a node it reaches is not in the arena, or an atom table
    ///   is full.
    pub fn load(&mut self, arena: &SyntaxArena, root: NodeId) -> Result<Cell, Error> {
        let mark = self.active.len();
        let result = self.load_term(arena, root);
        if result.is_err() {
            // Nothing outside this call can refer to the cells it allocated.
            self.active.truncate(mark);
        }
        result
    }

    fn load_term(&mut self, arena: &SyntaxArena, root: NodeId) -> Result<Cell, Error> {
        let mut done: HashMap<NodeId, Cell> = HashMap::new();
        let loaded = |done: &HashMap<NodeId, Cell>, id| {
            done.get(&id)
                .copied()
                .ok_or_else(|| invalid("cons child was not loaded"))
        };
        // Arena conses name earlier nodes, so this walk always terminates.
        let mut stack = vec![(root, false)];
        while let Some((id, expanded)) = stack.pop() {
            if done.contains_key(&id) {
                continue;
            }
            let missing = || invalid("node is not in the arena");
            let cell = match arena.node(id).ok_or_else(missing)? {
                SyntaxNode::Nil => Cell::Nil,
                SyntaxNode::Sym(_) => self.intern_sym(arena.symbol(id).ok_or_else(missing)?)?,
                SyntaxNode::Int(_) => self.intern_int(arena.integer(id).ok_or_else(missing)?)?,
                SyntaxNode::Str(_) => self.intern_str(arena.string(id).ok_or_else(missing)?)?,
                SyntaxNode::ImportRef(_) => {
                    self.intern_import(arena.import(id).ok_or_else(missing)?)?
                }
                SyntaxNode::Cons { car, cdr } if !expanded => {
                    stack.extend([(id, true), (cdr, false), (car, false)]);
                    continue;
                }
                SyntaxNode::Cons { car, cdr } => {
                    self.alloc_cons(loaded(&done, car)?, loaded(&done, cdr)?)?
                }
            };
            done.insert(id, cell);
        }
        loaded(&done, root)
    }

    /// Intern the term at `root` into `arena` and return its node.
    ///
    /// The arena hash-conses, so equal subterms share a node there whether or
    /// not they shared a cell here. Fails with [`Error::Invalid`] if `root`
    /// is not a valid cell of this heap, or the arena is full.
    pub fn store(&self, root: Cell, arena: &mut SyntaxArena) -> Result<NodeId, Error> {
        let Cell::Cons(top) = root else {
            return self.store_atom(root, arena);
        };
        let mut done: HashMap<Ptr, NodeId> = HashMap::new();
        // Cells only name cells that existed when they were allocated, and
        // nothing mutates a cell, so the heap is acyclic and this terminates.
        let mut stack = vec![(top, false)];
        while let Some((ptr, expanded)) = stack.pop() {
            if done.contains_key(&ptr) {
                continue;
            }
            let (car, cdr) = self
                .pair(Cell::Cons(ptr))
                .ok_or_else(|| invalid(HeapError::Dangling.reason()))?;
            if !expanded {
                stack.push((ptr, true));
                for child in [cdr, car] {
                    if let Cell::Cons(child) = child {
                        stack.push((child, false));
                    }
                }
                continue;
            }
            let car = self.store_child(car, &done, arena)?;
            let cdr = self.store_child(cdr, &done, arena)?;
            done.insert(ptr, arena.intern_cons(car, cdr)?);
        }
        done.get(&top)
            .copied()
            .ok_or_else(|| invalid(HeapError::Dangling.reason()))
    }

    fn store_child(
        &self,
        cell: Cell,
        done: &HashMap<Ptr, NodeId>,
        arena: &mut SyntaxArena,
    ) -> Result<NodeId, Error> {
        match cell {
            Cell::Cons(ptr) => done
                .get(&ptr)
                .copied()
                .ok_or_else(|| invalid("cons child was not stored")),
            atom => self.store_atom(atom, arena),
        }
    }

    fn store_atom(&self, cell: Cell, arena: &mut SyntaxArena) -> Result<NodeId, Error> {
        let dangling = || invalid(HeapError::Dangling.reason());
        match cell {
            Cell::Nil => arena.intern_nil(),
            Cell::Sym(_) => arena.intern_sym(self.symbol(cell).ok_or_else(dangling)?),
            Cell::Int(_) => arena.intern_int(self.integer(cell).ok_or_else(dangling)?),
            Cell::Str(_) => arena.intern_str(self.string(cell).ok_or_else(dangling)?),
            Cell::Import(_) => arena.intern_import(self.import(cell).ok_or_else(dangling)?),
            Cell::Cons(_) => Err(invalid("expected an atom")),
        }
    }
}

/// Copy the cons `cell` names from `from` to `to`, once, and return its new
/// address. Atoms are returned unchanged.
fn evacuate(from: &mut [Slot], to: &mut Vec<Slot>, cell: Cell) -> Cell {
    let Cell::Cons(Ptr(p)) = cell else {
        return cell;
    };
    let slot = &mut from[p as usize];
    match *slot {
        Slot::Forward(new) => Cell::Cons(new),
        pair @ Slot::Pair(..) => {
            // `to` never holds more cells than `from`, whose length is a `u32`.
            let new = Ptr(to.len() as u32);
            to.push(pair);
            *slot = Slot::Forward(new);
            Cell::Cons(new)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::Reader;

    fn parse(arena: &mut SyntaxArena, text: &str) -> NodeId {
        Reader::new(text).read(arena).unwrap().unwrap()
    }

    /// The distinct cons cells reachable from `roots`.
    fn reachable(heap: &Heap, roots: &[Cell]) -> HashSet<Ptr> {
        let mut seen = HashSet::new();
        let mut stack: Vec<Cell> = roots.to_vec();
        while let Some(cell) = stack.pop() {
            if let Cell::Cons(ptr) = cell
                && seen.insert(ptr)
            {
                stack.push(heap.car(cell).unwrap());
                stack.push(heap.cdr(cell).unwrap());
            }
        }
        seen
    }

    fn store_cid(heap: &Heap, root: Cell) -> Id {
        let mut arena = SyntaxArena::default();
        let node = heap.store(root, &mut arena).unwrap();
        arena.cid(node).unwrap()
    }

    #[test]
    fn collection_preserves_denotation() {
        let mut arena = SyntaxArena::default();
        let foreign = parse(&mut arena, "(PAIR . |Tail|)");
        let import = arena.intern_import(arena.cid(foreign).unwrap()).unwrap();
        let body = parse(
            &mut arena,
            "(LET #1=(F X \"s\" 12 -7) (G #1# (H #1#)) |q r| . DOT)",
        );
        let term = arena.intern_cons(import, body).unwrap();
        let junk = parse(&mut arena, "(JUNK (MORE \"junk\") 99)");

        let mut heap = Heap::new(256);
        heap.load(&arena, junk).unwrap();
        let mut roots = [heap.load(&arena, term).unwrap()];
        heap.load(&arena, junk).unwrap();
        let stats = heap.collect(&mut roots).unwrap();
        assert!(stats.reclaimed > 0);

        let mut fresh = SyntaxArena::default();
        let back = heap.store(roots[0], &mut fresh).unwrap();
        assert_eq!(fresh.cid(back).unwrap(), arena.cid(term).unwrap());
        assert_eq!(fresh.to_sexpr(back).unwrap(), arena.to_sexpr(term).unwrap());
    }

    #[test]
    fn collection_preserves_sharing() {
        let mut arena = SyntaxArena::default();
        let term = parse(&mut arena, "(#1=(A B) #1# #1#)");
        let mut heap = Heap::new(64);
        let garbage = parse(&mut arena, "(GARBAGE)");
        heap.load(&arena, garbage).unwrap();
        let cell = heap.load(&arena, term).unwrap();
        // Three spine conses plus the two of the shared (A B).
        assert_eq!(heap.used(), 1 + 5);
        let mut roots = [cell, cell, heap.car(cell).unwrap()];
        let stats = heap.collect(&mut roots).unwrap();
        assert_eq!(
            stats,
            CollectStats {
                live: 5,
                reclaimed: 1
            }
        );
        assert_eq!(reachable(&heap, &roots).len(), 5);
        assert_eq!(roots[0], roots[1]);
        let spine = |n: usize| {
            let mut cell = roots[0];
            for _ in 0..n {
                cell = heap.cdr(cell).unwrap();
            }
            heap.car(cell).unwrap()
        };
        assert_eq!(spine(0), roots[2]);
        assert_eq!(spine(1), roots[2]);
        assert_eq!(spine(2), roots[2]);
    }

    #[test]
    fn collection_reclaims_garbage_and_compacts() {
        let mut arena = SyntaxArena::default();
        let mut heap = Heap::new(128);
        let mut roots = Vec::new();
        for n in 0..6 {
            let term = parse(&mut arena, &format!("(TERM {n} (NESTED {n}))"));
            let cell = heap.load(&arena, term).unwrap();
            if n % 2 == 0 {
                roots.push(cell);
            }
        }
        let before = heap.used();
        let cids: Vec<Id> = roots.iter().map(|&r| store_cid(&heap, r)).collect();
        let stats = heap.collect(&mut roots).unwrap();
        let live = reachable(&heap, &roots);
        assert_eq!(stats.live as usize, live.len());
        assert_eq!(stats.live + stats.reclaimed, before);
        assert_eq!(heap.used(), stats.live);
        assert!(heap.used() < before);
        assert!(live.iter().all(|ptr| ptr.0 < stats.live));
        let after: Vec<Id> = roots.iter().map(|&r| store_cid(&heap, r)).collect();
        assert_eq!(after, cids);
        assert_eq!(heap.collections(), 1);
    }

    #[test]
    fn repeated_collections_are_stable() {
        let mut arena = SyntaxArena::default();
        let term = parse(&mut arena, "(A #1=(B (C #2=(D E))) #1# #2#)");
        let mut heap = Heap::new(64);
        heap.load(&arena, term).unwrap();
        let mut roots = [heap.load(&arena, term).unwrap()];
        let cid = store_cid(&heap, roots[0]);
        let first = heap.collect(&mut roots).unwrap();
        let snapshot = (roots, heap.used());
        let second = heap.collect(&mut roots).unwrap();
        assert_eq!(
            second,
            CollectStats {
                live: first.live,
                reclaimed: 0
            }
        );
        assert_eq!((roots, heap.used()), snapshot);
        let third = heap.collect(&mut roots).unwrap();
        assert_eq!(third, second);
        assert_eq!(store_cid(&heap, roots[0]), cid);
        assert_eq!(heap.collections(), 3);
    }

    #[test]
    fn full_heap_waits_for_an_explicit_collection() {
        let mut heap = Heap::new(4);
        let x = heap.intern_sym("X").unwrap();
        let keep = heap.alloc_cons(x, Cell::Nil).unwrap();
        for _ in 0..3 {
            heap.alloc_cons(Cell::Nil, Cell::Nil).unwrap();
        }
        assert_eq!(heap.alloc_cons(x, keep), Err(HeapError::Full));
        assert_eq!((heap.used(), heap.collections()), (4, 0));

        // Loading into a full heap fails without leaking cells.
        let mut arena = SyntaxArena::default();
        let term = parse(&mut arena, "(Y Z)");
        assert!(matches!(
            heap.load(&arena, term),
            Err(Error::Invalid {
                reason: "heap is full"
            })
        ));
        assert_eq!(heap.used(), 4);

        let mut roots = [keep];
        let stats = heap.collect(&mut roots).unwrap();
        assert_eq!(
            stats,
            CollectStats {
                live: 1,
                reclaimed: 3
            }
        );
        let pair = heap.alloc_cons(x, roots[0]).unwrap();
        assert_eq!(heap.cdr(pair), Some(roots[0]));
        assert_eq!(heap.car(roots[0]), Some(x));
        let loaded = heap.load(&arena, term).unwrap();
        assert_eq!(heap.used(), 4);
        assert_eq!(heap.symbol(heap.car(loaded).unwrap()), Some("Y"));
    }

    #[test]
    fn atom_roots_are_untouched() {
        let mut heap = Heap::new(8);
        let sym = heap.intern_sym("S").unwrap();
        let int = heap.intern_int("-42").unwrap();
        let text = heap.intern_str("text").unwrap();
        heap.alloc_cons(sym, int).unwrap();
        let mut roots = [Cell::Nil, sym, int, text];
        let original = roots;
        let stats = heap.collect(&mut roots).unwrap();
        assert_eq!(
            stats,
            CollectStats {
                live: 0,
                reclaimed: 1
            }
        );
        assert_eq!(roots, original);
        assert_eq!(heap.symbol(roots[1]), Some("S"));
        assert_eq!(heap.integer(roots[2]), Some("-42"));
        assert_eq!(heap.string(roots[3]), Some("text"));
        assert_eq!(heap.intern_sym("NIL").unwrap(), Cell::Nil);
    }

    #[test]
    fn dangling_cells_are_refused() {
        let mut heap = Heap::new(8);
        let pair = heap.alloc_cons(Cell::Nil, Cell::Nil).unwrap();
        let bad = Cell::Cons(Ptr(5));
        assert_eq!(heap.alloc_cons(bad, pair), Err(HeapError::Dangling));
        assert_eq!(
            heap.alloc_cons(Cell::Sym(0), pair),
            Err(HeapError::Dangling)
        );
        let mut roots = [pair, bad];
        assert_eq!(heap.collect(&mut roots), Err(HeapError::Dangling));
        assert_eq!((roots[0], heap.used(), heap.collections()), (pair, 1, 0));
        assert!(heap.store(bad, &mut SyntaxArena::default()).is_err());
        assert!(heap.intern_int("007").is_err());
    }
}

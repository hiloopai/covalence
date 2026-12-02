use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, LazyLock},
};

use covalence_cas_trait::Cas;
use covalence_lib_data::Symbol;

use crate::wire::{
    cid_value, field, intern, link, list, object, read_with_limit, record, tag, text,
};
use crate::{Cid, Error, Nat, Result, Value, invalid, require};

/// Shared Boolean type, independent of a session or store.
pub static BOOL: LazyLock<Ty> = LazyLock::new(|| Ty(Arc::new(TyKind::Bool)));
/// Shared natural-number type.
pub static NAT: LazyLock<Ty> = LazyLock::new(|| Ty(Arc::new(TyKind::Nat)));
/// Shared true literal.
pub static TRUE: LazyLock<Tm> = LazyLock::new(|| Tm::from_kind(TmKind::Bool(true), Ty::bool()));
/// Shared false literal.
pub static FALSE: LazyLock<Tm> = LazyLock::new(|| Tm::from_kind(TmKind::Bool(false), Ty::bool()));

/// Execution bounds for syntax decoding and transitive constant loading.
///
/// Defaults allow fewer than 128 nested syntax/loading calls and at most one
/// million visited type, term and declaration nodes across the entire call.
/// A limit is an execution failure; it never supplies logical evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeLimits {
    /// Exclusive nesting-depth bound; the root has depth zero.
    pub max_depth: usize,
    /// Total visited syntax and declaration nodes, including annotations.
    pub max_nodes: usize,
    /// Maximum encoded bytes in each authenticated dependency block (16 MiB).
    pub max_block_bytes: usize,
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_depth: 128,
            max_nodes: 1_000_000,
            max_block_bytes: 16 * 1024 * 1024,
        }
    }
}

struct DecodeBudget<'a> {
    limits: DecodeLimits,
    nodes: usize,
    /// Deepest visited depth, recorded so a cached load can be charged again.
    deepest: usize,
    /// Largest block or packed literal compared with `max_block_bytes`.
    bytes: usize,
    cache: Option<&'a mut ConstantCache>,
}

impl<'a> DecodeBudget<'a> {
    fn new(limits: DecodeLimits) -> Self {
        Self::with_cache(limits, None)
    }

    fn with_cache(limits: DecodeLimits, cache: Option<&'a mut ConstantCache>) -> Self {
        Self {
            limits,
            nodes: 0,
            deepest: 0,
            bytes: 0,
            cache,
        }
    }

    fn visit(&mut self, depth: usize) -> Result<()> {
        if depth >= self.limits.max_depth || self.nodes >= self.limits.max_nodes {
            return Err(Error::Limit);
        }
        self.nodes += 1;
        self.deepest = self.deepest.max(depth);
        Ok(())
    }

    /// Check a block or literal size against the per-block byte bound.
    fn bytes(&mut self, size: usize) -> Result<()> {
        if size > self.limits.max_block_bytes {
            return Err(Error::Limit);
        }
        self.bytes = self.bytes.max(size);
        Ok(())
    }

    /// Authenticate a dependency block within the per-block byte bound.
    fn read(&mut self, cas: &dyn Cas, cid: Cid) -> Result<(usize, Value)> {
        let (bytes, value) = read_with_limit(cas, cid, self.limits.max_block_bytes)?;
        self.bytes(bytes.len())?;
        Ok((bytes.len(), value))
    }

    /// Run the body of a constant loaded at `depth` and record what it charged.
    fn measure<T>(
        &mut self,
        depth: usize,
        load: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<(T, Cost)> {
        let nodes = self.nodes;
        let deepest = std::mem::replace(&mut self.deepest, depth);
        let bytes = std::mem::take(&mut self.bytes);
        let result = load(self);
        let cost = Cost {
            nodes: self.nodes - nodes,
            depth: self.deepest - depth,
            bytes: self.bytes,
        };
        self.deepest = self.deepest.max(deepest);
        self.bytes = self.bytes.max(bytes);
        Ok((result?, cost))
    }

    /// Charge a recorded body cost exactly as decoding it again would.
    ///
    /// Each visit fails when its depth reaches `max_depth` or when `max_nodes`
    /// nodes were already visited, and each block or literal fails above
    /// `max_block_bytes`. Every such failure is [`Error::Limit`], so the
    /// aggregate test below fails exactly when one of the original visits or
    /// size checks would.
    fn charge(&mut self, depth: usize, cost: Cost) -> Result<()> {
        if depth.saturating_add(cost.depth) >= self.limits.max_depth
            || self.nodes.saturating_add(cost.nodes) > self.limits.max_nodes
            || cost.bytes > self.limits.max_block_bytes
        {
            return Err(Error::Limit);
        }
        self.nodes += cost.nodes;
        self.deepest = self.deepest.max(depth + cost.depth);
        self.bytes = self.bytes.max(cost.bytes);
        Ok(())
    }

    fn cached(&self, cid: &Cid) -> Option<Arc<Loaded>> {
        self.cache.as_ref()?.entries.get(cid).cloned()
    }

    fn remember(&mut self, cid: Cid, block: usize, body: Cost, kind: impl FnOnce() -> LoadedKind) {
        let Some(cache) = self.cache.as_mut() else {
            return;
        };
        let retained = cache.retained.saturating_add(body.nodes);
        if retained > cache.max_retained || cache.entries.contains_key(&cid) {
            return;
        }
        cache.retained = retained;
        cache.entries.insert(
            cid,
            Arc::new(Loaded {
                block,
                body,
                kind: kind(),
            }),
        );
    }
}

/// The decoding work one constant body charged, relative to the constant.
#[derive(Clone, Copy, Debug)]
struct Cost {
    /// Visited syntax and declaration nodes.
    nodes: usize,
    /// Deepest visit, counted from the constant's own depth.
    depth: usize,
    /// Largest nested block or packed literal.
    bytes: usize,
}

/// An authenticated, fully checked constant or scheme declaration.
#[derive(Debug)]
struct Loaded {
    /// Encoded size of the constant's own block.
    block: usize,
    /// Work charged while decoding its type or body.
    body: Cost,
    kind: LoadedKind,
}

#[derive(Debug)]
enum LoadedKind {
    /// A legacy declaration or closed definition; it takes no type arguments.
    Constant(Tm),
    /// An explicit scheme, instantiated again for each reference.
    Scheme(Scheme),
}

#[derive(Clone, Debug)]
struct Scheme {
    /// Checked, distinct type parameter names in declaration order.
    parameters: Vec<Symbol>,
    shape: SchemeShape,
}

#[derive(Clone, Debug)]
enum SchemeShape {
    /// An opaque declaration and its declared type.
    Declaration(Ty),
    /// A closed definition and its uninstantiated body.
    Definition(Tm),
}

/// Constants and schemes that cached decoding has already authenticated and
/// checked, keyed by CID.
///
/// Only the kernel adds entries, and only after loading a constant's block and
/// checking it completely. A later reference reuses that result instead of
/// reading, hashing and decoding the block and its dependencies again:
///
/// - The result is the same term: a CID fixes its block's bytes, and the
///   check depends only on those bytes and on the reference's type arguments,
///   which are applied again on each use.
/// - The [`DecodeLimits`] of each call still apply. The cache records how many
///   nodes, how much depth and how many bytes the first load charged, and
///   charges the same amounts again, so a decode fails with [`Error::Limit`]
///   exactly when an uncached decode would.
/// - A cached constant is not read again, so removing its block from the store
///   later does not make it missing.
///
/// - Entries are not tied to a store. A cache filled through one store answers
///   for another, even one that lacks the blocks; the content is the same
///   because the store's checked read matched each block to its exact CID.
///
/// Entries hold checked terms, not authority: a theorem still needs inference.
/// Constants are cached even when the term or certificate that loaded them is
/// later refused. To bound memory, a cache retains at most a fixed total of
/// decoded nodes ([`ConstantCache::DEFAULT_MAX_RETAINED_NODES`] by default),
/// counted as each body was charged when first loaded. Constants past that
/// total are decoded again on every reference; the bound never changes a result.
pub struct ConstantCache {
    entries: BTreeMap<Cid, Arc<Loaded>>,
    retained: usize,
    max_retained: usize,
}

impl Default for ConstantCache {
    fn default() -> Self {
        Self::with_max_retained_nodes(Self::DEFAULT_MAX_RETAINED_NODES)
    }
}

impl ConstantCache {
    /// The default bound on retained decoded nodes, equal to the default
    /// [`DecodeLimits::max_nodes`] of a single decode.
    pub const DEFAULT_MAX_RETAINED_NODES: usize = 1_000_000;

    /// An empty cache with the default retention bound.
    pub fn new() -> Self {
        Self::default()
    }
    /// An empty cache that retains at most `max_nodes` decoded nodes in total.
    pub fn with_max_retained_nodes(max_nodes: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            retained: 0,
            max_retained: max_nodes,
        }
    }
    /// The number of cached constants and schemes.
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    /// Whether no constant has been cached.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl std::fmt::Debug for ConstantCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConstantCache")
            .field("len", &self.entries.len())
            .field("retained_nodes", &self.retained)
            .field("max_retained_nodes", &self.max_retained)
            .finish()
    }
}

/// An opaque type operator name with an explicit arity label. The pair
/// (CID, arity) is nominal identity, independent of available descriptor bytes.
/// A mismatched application remains an inhabited opaque type; interpretation
/// rules must check the complete operator and argument shape.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TypeOp {
    cid: Cid,
    arity: usize,
}

impl TypeOp {
    /// Name a type operator without consulting a store.
    pub fn new(cid: Cid, arity: usize) -> Result<Self> {
        let _: covalence_lib_cid::Cid<covalence_lib_cid::Bdasl> = cid.try_into()?;
        require(arity <= 1024, "type operator arity exceeds 1024")?;
        Ok(Self { cid, arity })
    }
    /// Opaque operator address.
    pub fn cid(&self) -> Cid {
        self.cid
    }
    /// Nominal arity label; naming does not validate a descriptor's signature.
    pub fn arity(&self) -> usize {
        self.arity
    }
    /// Primitive list datatype operator. Its fixed descriptor is hash-tested.
    pub fn list() -> Self {
        Self {
            cid: (*LIST_OPERATOR_CID).into(),
            arity: 1,
        }
    }
    /// Canonical primitive list operator descriptor; syntax only.
    pub fn list_descriptor() -> Value {
        object("vc.cov.typeOp#list", [("arity", Value::Integer(1))])
    }
}

/// Fixed identity of the primitive list operator descriptor.
/// Production never hashes syntax to discover this identity.
pub static LIST_OPERATOR_CID: LazyLock<covalence_lib_cid::Cid<covalence_lib_cid::Bdasl>> =
    LazyLock::new(|| {
        covalence_lib_cid::Cid::from_digest(
            covalence_lib_cid::Codec::Drisl,
            covalence_lib_cid::HashFn::Blake3,
            [
                0xb1, 0xf5, 0xde, 0xe5, 0x43, 0x9f, 0xa0, 0xf3, 0x37, 0x9e, 0xf4, 0x78, 0x06, 0xe4,
                0xd6, 0xdf, 0xf0, 0x24, 0x09, 0x5d, 0x80, 0xb0, 0x11, 0x3a, 0x0f, 0xb1, 0xee, 0x81,
                0x64, 0x21, 0xeb, 0xa9,
            ],
        )
    });

/// Primitive homogeneous list operations, each with an explicit element type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListOp {
    Len,
    At,
    Cat,
    Foldl,
    Foldr,
    Flatten,
}

impl ListOp {
    /// Stable canonical operator spelling.
    pub fn name(self) -> &'static str {
        match self {
            Self::Len => "len",
            Self::At => "at",
            Self::Cat => "cat",
            Self::Foldl => "foldl",
            Self::Foldr => "foldr",
            Self::Flatten => "flatten",
        }
    }
    fn parse(name: &str) -> Result<Self> {
        match name {
            "len" => Ok(Self::Len),
            "at" => Ok(Self::At),
            "cat" => Ok(Self::Cat),
            "foldl" => Ok(Self::Foldl),
            "foldr" => Ok(Self::Foldr),
            "flatten" => Ok(Self::Flatten),
            _ => Err(invalid("unsupported list operation")),
        }
    }
}

/// Immutable, validated type. Its representation is shared across sessions.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ty(Arc<TyKind>);

/// Read-only type view; constructing a view cannot bypass [`Ty`] validation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TyKind {
    /// Propositions.
    Bool,
    /// Unbounded natural numbers.
    Nat,
    /// A named type variable.
    Var(Symbol),
    /// An opaque nominal name. Its CID need not identify available content.
    Const(Cid),
    /// An opaque operator with ordered arguments, including arity mismatches.
    App {
        operator: TypeOp,
        arguments: Vec<Ty>,
    },
    /// A function domain and codomain.
    Fun(Ty, Ty),
}

impl Ty {
    /// Boolean type.
    pub fn bool() -> Self {
        BOOL.clone()
    }
    /// Natural-number type.
    pub fn nat() -> Self {
        NAT.clone()
    }
    /// A function type.
    pub fn function(dom: Self, cod: Self) -> Self {
        Self(Arc::new(TyKind::Fun(dom, cod)))
    }
    /// Name an inhabited opaque type, without loading any declaration or law.
    ///
    /// An arity mismatch is preserved in the type's identity, not repaired or
    /// identified with another malformed application. Definition and builtin
    /// interpretation require their exact valid application shape separately.
    pub fn application(operator: TypeOp, arguments: Vec<Self>) -> Result<Self> {
        Ok(Self(Arc::new(TyKind::App {
            operator,
            arguments,
        })))
    }
    /// Primitive homogeneous list type.
    pub fn list(element: Self) -> Self {
        Self(Arc::new(TyKind::App {
            operator: TypeOp::list(),
            arguments: vec![element],
        }))
    }
    /// Element type of the primitive list datatype, when applicable.
    pub fn list_element(&self) -> Option<&Self> {
        match self.kind() {
            TyKind::App {
                operator,
                arguments,
            } if operator == &TypeOp::list() && arguments.len() == 1 => arguments.first(),
            _ => None,
        }
    }
    /// A type variable. Type variables are distinct from opaque nominal names.
    pub fn variable(name: impl Into<Symbol>) -> Result<Self> {
        let name = name.into();
        require(!name.is_empty(), "type variable name must not be empty")?;
        Ok(Self(Arc::new(TyKind::Var(name))))
    }
    /// Name an opaque type by CID without interpreting or fetching its content.
    /// This introduces no subtype witness, representation law or theorem.
    /// Only the CID's representability as a DASL link is checked.
    pub fn constant(cid: Cid) -> Result<Self> {
        // DASL links support BDASL CIDs. Check that wire representation here,
        // without interpreting its codec, looking it up, or checking content.
        let _: covalence_lib_cid::Cid<covalence_lib_cid::Bdasl> = cid.try_into()?;
        Ok(Self(Arc::new(TyKind::Const(cid))))
    }
    /// Compatibility constructor for an opaque nominal name. The CAS is unused;
    /// content validation belongs to checked definitions, not type naming.
    pub fn nominal(_cas: &dyn Cas, cid: Cid) -> Result<Self> {
        Self::constant(cid)
    }
    /// Immutable view.
    pub fn kind(&self) -> &TyKind {
        &self.0
    }
    /// Substitute named type variables without a store dependency.
    pub fn instantiate(&self, variables: &BTreeMap<String, Self>) -> Self {
        match self.kind() {
            TyKind::Var(name) => variables
                .get(name.as_str())
                .cloned()
                .unwrap_or_else(|| self.clone()),
            TyKind::Fun(dom, cod) => {
                Self::function(dom.instantiate(variables), cod.instantiate(variables))
            }
            TyKind::App {
                operator,
                arguments,
            } => Self(Arc::new(TyKind::App {
                operator: operator.clone(),
                arguments: arguments
                    .iter()
                    .map(|ty| ty.instantiate(variables))
                    .collect(),
            })),
            _ => self.clone(),
        }
    }
    fn type_variables(&self) -> BTreeSet<Symbol> {
        let mut result = BTreeSet::new();
        self.collect_type_variables(&mut result);
        result
    }
    fn collect_type_variables(&self, result: &mut BTreeSet<Symbol>) {
        match self.kind() {
            TyKind::Var(name) => {
                result.insert(name.clone());
            }
            TyKind::App { arguments, .. } => {
                for argument in arguments {
                    argument.collect_type_variables(result);
                }
            }
            TyKind::Fun(domain, codomain) => {
                domain.collect_type_variables(result);
                codomain.collect_type_variables(result);
            }
            _ => {}
        }
    }
    /// Canonical debugging value; metadata is absent from mathematical syntax.
    pub fn value(&self) -> Value {
        match self.kind() {
            TyKind::Bool => object("vc.cov.ty#bool", []),
            TyKind::Nat => object("vc.cov.ty#nat", []),
            TyKind::Var(name) => {
                object("vc.cov.ty#var", [("name", Value::String(name.to_string()))])
            }
            TyKind::Const(cid) => object("vc.cov.ty#const", [("def", cid_value(*cid))]),
            TyKind::App {
                operator,
                arguments,
            } => object(
                "vc.cov.ty#app",
                [
                    ("op", cid_value(operator.cid())),
                    ("arity", Value::Integer(operator.arity() as i64)),
                    (
                        "args",
                        Value::List(arguments.iter().map(Self::value).collect()),
                    ),
                ],
            ),
            TyKind::Fun(dom, cod) => object(
                "vc.cov.ty#fun",
                [("dom", dom.value()), ("cod", cod.value())],
            ),
        }
    }
    /// Parse a type. Nominal references are opaque names and require no content.
    pub fn decode(cas: &dyn Cas, value: &Value) -> Result<Self> {
        Self::decode_with_limits(cas, value, DecodeLimits::default())
    }
    /// Parse using explicit execution bounds.
    pub fn decode_with_limits(cas: &dyn Cas, value: &Value, limits: DecodeLimits) -> Result<Self> {
        Self::decode_in(cas, value, 0, &mut DecodeBudget::new(limits))
    }
    fn decode_in(
        cas: &dyn Cas,
        value: &Value,
        depth: usize,
        budget: &mut DecodeBudget,
    ) -> Result<Self> {
        budget.visit(depth)?;
        let t = tag(value)?;
        Ok(match t {
            "vc.cov.ty#bool" => {
                record(value, t, &[])?;
                Self::bool()
            }
            "vc.cov.ty#nat" => {
                record(value, t, &[])?;
                Self::nat()
            }
            "vc.cov.ty#var" => {
                let fields = record(value, t, &["name"])?;
                Self::variable(text(field(fields, "name")?)?)?
            }
            "vc.cov.ty#const" => {
                let fields = record(value, t, &["def"])?;
                Self::nominal(cas, link(field(fields, "def")?)?)?
            }
            "vc.cov.ty#app" => {
                let fields = record(value, t, &["op", "arity", "args"])?;
                let Value::Integer(arity) = field(fields, "arity")? else {
                    return Err(invalid("type operator arity must be an integer"));
                };
                let arity =
                    usize::try_from(*arity).map_err(|_| invalid("negative type operator arity"))?;
                let operator = TypeOp::new(link(field(fields, "op")?)?, arity)?;
                let values = list(field(fields, "args")?)?;
                let arguments = values
                    .iter()
                    .map(|value| Self::decode_in(cas, value, depth + 1, budget))
                    .collect::<Result<_>>()?;
                Self::application(operator, arguments)?
            }
            "vc.cov.ty#fun" => {
                let fields = record(value, t, &["dom", "cod"])?;
                Self::function(
                    Self::decode_in(cas, field(fields, "dom")?, depth + 1, budget)?,
                    Self::decode_in(cas, field(fields, "cod")?, depth + 1, budget)?,
                )
            }
            _ => return Err(invalid(format!("unsupported type record {t}"))),
        })
    }
}

/// A classical HOL variable is identified by both its name and type.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Var {
    name: Symbol,
    ty: Ty,
}

impl Var {
    /// A named typed variable; names must be nonempty.
    pub fn new(name: impl Into<Symbol>, ty: Ty) -> Result<Self> {
        let name = name.into();
        require(!name.is_empty(), "variable name must not be empty")?;
        Ok(Self { name, ty })
    }
    /// Variable name.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// Variable type.
    pub fn ty(&self) -> &Ty {
        &self.ty
    }
    /// This variable as an immutable term.
    pub fn term(&self) -> Tm {
        Tm::from_kind(TmKind::Var(self.clone()), self.ty.clone())
    }
    fn value(&self) -> Value {
        object(
            "vc.cov.tm#var",
            [
                ("name", Value::String(self.name.to_string())),
                ("ty", self.ty.value()),
            ],
        )
    }
}

/// Shared, validated typed term. All construction goes through checked methods.
#[derive(Clone, Debug)]
pub struct Tm(Arc<TmData>);

#[derive(Debug)]
struct TmData {
    kind: TmKind,
    ty: Ty,
}

/// Immutable term view. A constant's body has already been checked closed.
#[derive(Clone, Debug)]
pub enum TmKind {
    /// Boolean literal.
    Bool(bool),
    /// Canonical arbitrary-precision natural literal.
    Nat(Nat),
    /// Authenticated opaque or defined constant.
    Const { cid: Cid, body: Option<Tm> },
    /// An authenticated explicit type-scheme instance; body is already substituted.
    Scheme {
        cid: Cid,
        arguments: Vec<Ty>,
        body: Option<Tm>,
        /// Checked bound parameter names from the authenticated declaration.
        parameters: Vec<Symbol>,
        /// Original schematic body, retained for deterministic instantiation.
        template: Option<Tm>,
        /// Original exposed type before substituting the ordered arguments.
        declared_ty: Ty,
    },
    /// Compact homogeneous literal, including its explicit empty-list type.
    List { element: Ty, items: Vec<Tm> },
    /// Packed octets interpreted by a closed Nat → A function, in byte order.
    /// This is a list literal representation, never a subtype validity claim.
    Bytes {
        abs: Tm,
        value: covalence_lib_data::Bytes,
    },
    /// Symbolic list constructor; its tail has exactly the list element type.
    Cons { head: Tm, tail: Tm },
    /// Primitive operation with checked polymorphic type arguments.
    ListOp {
        op: ListOp,
        element: Ty,
        accumulator: Option<Ty>,
    },
    /// Named typed variable.
    Var(Var),
    /// Ordered conjunction, including the empty conjunction.
    All(Vec<Tm>),
    /// An equality class with at least two same-typed members.
    Eq(Vec<Tm>),
    /// Typed application.
    App(Tm, Tm),
    /// Universal quantification.
    Forall { var: Var, body: Tm },
    /// Lambda abstraction.
    Lambda { var: Var, body: Tm },
    /// Natural successor.
    Succ(Tm),
    /// Primitive natural recursion; step has type Nat → A → A.
    Natrec { base: Tm, step: Tm, count: Tm },
    /// Typed conditional; branches have the same checked type.
    If {
        condition: Tm,
        then_branch: Tm,
        else_branch: Tm,
    },
    /// Hilbert selection of a value satisfying a Boolean predicate, if any.
    /// The constructor supplies syntax only; the choice principle is a rule.
    Select { var: Var, body: Tm },
}

impl PartialEq for Tm {
    fn eq(&self, other: &Self) -> bool {
        // This shortcut is sound only before introducing binding contexts.
        // A shared subtree can be bound on one side and free on the other.
        Arc::ptr_eq(&self.0, &other.0) || alpha_eq(self, other, &mut BoundPairs::default())
    }
}
impl Eq for Tm {}

impl Tm {
    fn from_kind(kind: TmKind, ty: Ty) -> Self {
        Self(Arc::new(TmData { kind, ty }))
    }
    /// Read-only syntax view.
    pub fn kind(&self) -> &TmKind {
        &self.0.kind
    }
    /// Content identity of a constant, if this is a constant term.
    pub fn constant_cid(&self) -> Option<Cid> {
        if let TmKind::Const { cid, .. } | TmKind::Scheme { cid, .. } = self.kind() {
            Some(*cid)
        } else {
            None
        }
    }
    /// The checked type, available without fetching any content.
    pub fn ty(&self) -> &Ty {
        &self.0.ty
    }
    /// A Boolean literal.
    pub fn bool(value: bool) -> Self {
        if value { TRUE.clone() } else { FALSE.clone() }
    }
    /// A natural literal.
    pub fn nat(value: impl Into<Nat>) -> Self {
        Self::from_kind(TmKind::Nat(value.into()), Ty::nat())
    }
    /// Compact list literal. Every item must have exactly the supplied element type.
    pub fn list(element: Ty, items: Vec<Self>) -> Result<Self> {
        require(
            items.iter().all(|item| item.ty() == &element),
            "list literal element has the wrong type",
        )?;
        Ok(Self::from_kind(
            TmKind::List {
                element: element.clone(),
                items,
            },
            Ty::list(element),
        ))
    }
    /// A compact octet buffer interpreted as the list [abs(0..255), ...].
    /// The function must be closed and have domain Nat. Passing a subtype
    /// abstraction does not make that abstraction modulo conversion.
    pub fn packed_bytes(abs: Self, value: covalence_lib_data::Bytes) -> Result<Self> {
        require(
            abs.free_vars().is_empty(),
            "packed byte interpretation must be closed",
        )?;
        let TyKind::Fun(domain, element) = abs.ty().kind() else {
            return Err(invalid("packed byte interpretation must be a function"));
        };
        require(
            domain == &Ty::nat(),
            "packed byte interpretation domain must be Nat",
        )?;
        let ty = Ty::list(element.clone());
        Ok(Self::from_kind(TmKind::Bytes { abs, value }, ty))
    }
    /// Checked symbolic cons; no implicit coercion is performed.
    pub fn cons(head: Self, tail: Self) -> Result<Self> {
        require(
            tail.ty() == &Ty::list(head.ty().clone()),
            "list constructor tail has the wrong type",
        )?;
        let ty = tail.ty().clone();
        Ok(Self::from_kind(TmKind::Cons { head, tail }, ty))
    }
    /// First-class list builtin. Folds have an independent accumulator type.
    /// `at` is zero-based; an out-of-range result is logically unspecified and
    /// has no computational reduction certificate.
    pub fn list_op(op: ListOp, element: Ty, accumulator: Option<Ty>) -> Result<Self> {
        let fold = matches!(op, ListOp::Foldl | ListOp::Foldr);
        require(
            fold == accumulator.is_some(),
            "only folds require an accumulator type",
        )?;
        let list = Ty::list(element.clone());
        let ty = match op {
            ListOp::Len => Ty::function(list, Ty::nat()),
            ListOp::At => Ty::function(list, Ty::function(Ty::nat(), element.clone())),
            ListOp::Cat => Ty::function(list.clone(), Ty::function(list.clone(), list)),
            ListOp::Flatten => Ty::function(Ty::list(list.clone()), list),
            ListOp::Foldl | ListOp::Foldr => {
                let accumulator = accumulator.as_ref().expect("validated accumulator").clone();
                let step = if op == ListOp::Foldl {
                    Ty::function(
                        accumulator.clone(),
                        Ty::function(element.clone(), accumulator.clone()),
                    )
                } else {
                    Ty::function(
                        element.clone(),
                        Ty::function(accumulator.clone(), accumulator.clone()),
                    )
                };
                Ty::function(
                    step,
                    Ty::function(accumulator.clone(), Ty::function(list, accumulator)),
                )
            }
        };
        Ok(Self::from_kind(
            TmKind::ListOp {
                op,
                element,
                accumulator,
            },
            ty,
        ))
    }
    /// A named free variable. Binders and substitution use the same typed identity.
    pub fn variable(name: impl Into<Symbol>, ty: Ty) -> Result<Self> {
        Ok(Var::new(name, ty)?.term())
    }
    /// Ordered conjunction. Every operand must be Boolean.
    pub fn all(args: Vec<Self>) -> Result<Self> {
        require(
            args.iter().all(|arg| arg.ty() == &Ty::bool()),
            "conjunction operands must be Boolean",
        )?;
        Ok(Self::from_kind(TmKind::All(args), Ty::bool()))
    }
    /// The empty conjunction used for an assumption-free sequent.
    pub fn truth() -> Self {
        Self::from_kind(TmKind::All(vec![]), Ty::bool())
    }
    /// N-ary equality. It is an ordered equality class, not an arbitrary claim.
    pub fn eq(args: Vec<Self>) -> Result<Self> {
        require(args.len() >= 2, "equality needs at least two operands")?;
        require(
            args.iter().all(|arg| arg.ty() == args[0].ty()),
            "equality operands have different types",
        )?;
        Ok(Self::from_kind(TmKind::Eq(args), Ty::bool()))
    }
    /// Apply a function. Its result type is derived, never trusted from input.
    pub fn app(function: Self, arg: Self) -> Result<Self> {
        let TyKind::Fun(dom, cod) = function.ty().kind() else {
            return Err(invalid("application needs a function"));
        };
        require(dom == arg.ty(), "application argument has the wrong type")?;
        let ty = cod.clone();
        Ok(Self::from_kind(TmKind::App(function, arg), ty))
    }
    /// Bind a named typed variable in a Boolean body.
    pub fn forall(var: Var, body: Self) -> Result<Self> {
        require(body.ty() == &Ty::bool(), "universal body must be Boolean")?;
        Ok(Self::from_kind(TmKind::Forall { var, body }, Ty::bool()))
    }
    /// Bind a named typed variable in any body.
    pub fn lambda(var: Var, body: Self) -> Self {
        let ty = Ty::function(var.ty.clone(), body.ty().clone());
        Self::from_kind(TmKind::Lambda { var, body }, ty)
    }
    /// Successor of a natural term.
    pub fn succ(arg: Self) -> Result<Self> {
        require(arg.ty() == &Ty::nat(), "successor argument must be Nat")?;
        Ok(Self::from_kind(TmKind::Succ(arg), Ty::nat()))
    }
    /// Primitive recursion, independent of arithmetic operator names or CIDs.
    pub fn natrec(base: Self, step: Self, count: Self) -> Result<Self> {
        let ty = base.ty().clone();
        require(count.ty() == &Ty::nat(), "recursor count must be Nat")?;
        require(
            step.ty() == &Ty::function(Ty::nat(), Ty::function(ty.clone(), ty.clone())),
            "recursor step must have type Nat → A → A",
        )?;
        Ok(Self::from_kind(TmKind::Natrec { base, step, count }, ty))
    }
    /// A Boolean conditional with equal-typed branches. The result type is
    /// derived from the branches, including explicit type variables.
    pub fn if_then_else(condition: Self, then_branch: Self, else_branch: Self) -> Result<Self> {
        require(
            condition.ty() == &Ty::bool(),
            "conditional test must be Boolean",
        )?;
        require(
            then_branch.ty() == else_branch.ty(),
            "conditional branches have different types",
        )?;
        let ty = then_branch.ty().clone();
        Ok(Self::from_kind(
            TmKind::If {
                condition,
                then_branch,
                else_branch,
            },
            ty,
        ))
    }
    /// Hilbert epsilon syntax. It has the bound variable's type and requires a
    /// Boolean body. Constructing selection does not prove its predicate.
    pub fn select(var: Var, body: Self) -> Result<Self> {
        require(
            body.ty() == &Ty::bool(),
            "selection predicate must be Boolean",
        )?;
        let ty = var.ty().clone();
        Ok(Self::from_kind(TmKind::Select { var, body }, ty))
    }
    /// A canonical explicit scheme definition. All and only body type variables
    /// are bound by the distinct ordered parameter names. Closed term variables
    /// and transitive hidden type annotations are checked before interning.
    pub fn scheme_definition(parameters: &[Symbol], body: &Self) -> Result<Value> {
        validate_parameters(parameters, &body.type_variables())?;
        require(
            body.free_vars().is_empty(),
            "scheme definition must be closed",
        )?;
        Ok(object(
            "vc.cov.def#schemeTerm",
            [
                (
                    "params",
                    Value::List(
                        parameters
                            .iter()
                            .map(|name| Value::String(name.to_string()))
                            .collect(),
                    ),
                ),
                ("body", body.value()),
            ],
        ))
    }
    /// A canonical opaque constant scheme declaration. Naming confers no truth.
    pub fn scheme_declaration(name: &str, parameters: &[Symbol], ty: &Ty) -> Result<Value> {
        require(
            !name.is_empty(),
            "scheme declaration name must not be empty",
        )?;
        validate_parameters(parameters, &ty.type_variables())?;
        Ok(object(
            "vc.cov.def#schemeDecl",
            [
                ("name", Value::String(name.into())),
                (
                    "params",
                    Value::List(
                        parameters
                            .iter()
                            .map(|name| Value::String(name.to_string()))
                            .collect(),
                    ),
                ),
                ("ty", ty.value()),
            ],
        ))
    }
    /// Authenticate and explicitly instantiate a checked constant scheme.
    pub fn scheme(cas: &dyn Cas, cid: Cid, arguments: Vec<Ty>) -> Result<Self> {
        Self::scheme_in(
            cas,
            cid,
            arguments,
            0,
            &mut DecodeBudget::new(DecodeLimits::default()),
        )
    }
    /// Authenticate a scheme using one budget for every dependency and annotation.
    pub fn scheme_with_limits(
        cas: &dyn Cas,
        cid: Cid,
        arguments: Vec<Ty>,
        limits: DecodeLimits,
    ) -> Result<Self> {
        Self::scheme_in(cas, cid, arguments, 0, &mut DecodeBudget::new(limits))
    }
    fn constant_or_scheme_in(
        cas: &dyn Cas,
        cid: Cid,
        arguments: Vec<Ty>,
        depth: usize,
        budget: &mut DecodeBudget,
    ) -> Result<Self> {
        if let Some(loaded) = budget.cached(&cid) {
            return Self::cached_in(cid, &loaded, arguments, depth, budget);
        }
        let value = budget.read(cas, cid)?.1;
        if matches!(
            tag(&value)?,
            "vc.cov.def#schemeDecl" | "vc.cov.def#schemeTerm"
        ) {
            Self::scheme_in(cas, cid, arguments, depth, budget)
        } else {
            require(
                arguments.is_empty(),
                "legacy constant does not accept type arguments",
            )?;
            Self::constant_in(cas, cid, depth, budget)
        }
    }
    /// Reuse a checked constant, repeating the uncached path's checks in order:
    /// the block size, the argument count, the constant's own visit and then
    /// its body's recorded cost.
    fn cached_in(
        cid: Cid,
        loaded: &Loaded,
        arguments: Vec<Ty>,
        depth: usize,
        budget: &mut DecodeBudget,
    ) -> Result<Self> {
        budget.bytes(loaded.block)?;
        match &loaded.kind {
            LoadedKind::Constant(term) => {
                require(
                    arguments.is_empty(),
                    "legacy constant does not accept type arguments",
                )?;
                budget.visit(depth)?;
                budget.charge(depth, loaded.body)?;
                Ok(term.clone())
            }
            LoadedKind::Scheme(scheme) => {
                budget.visit(depth)?;
                let substitution = scheme_substitution(&scheme.parameters, &arguments)?;
                budget.charge(depth, loaded.body)?;
                Self::scheme_instance(cid, arguments, scheme, &substitution)
            }
        }
    }
    fn scheme_in(
        cas: &dyn Cas,
        cid: Cid,
        arguments: Vec<Ty>,
        depth: usize,
        budget: &mut DecodeBudget,
    ) -> Result<Self> {
        budget.visit(depth)?;
        let (block, value) = budget.read(cas, cid)?;
        let t = tag(&value)?;
        let fields = match t {
            "vc.cov.def#schemeDecl" => record(&value, t, &["name", "params", "ty"])?,
            "vc.cov.def#schemeTerm" => record(&value, t, &["params", "body"])?,
            _ => return Err(invalid("constant reference is not an explicit scheme")),
        };
        let parameters = list(field(fields, "params")?)?
            .iter()
            .map(|value| text(value).map(Symbol::from))
            .collect::<Result<Vec<_>>>()?;
        let substitution = scheme_substitution(&parameters, &arguments)?;
        let (shape, cost) = budget.measure(depth, |budget| {
            if t == "vc.cov.def#schemeDecl" {
                require(
                    !text(field(fields, "name")?)?.is_empty(),
                    "scheme declaration name must not be empty",
                )?;
                let ty = Ty::decode_in(cas, field(fields, "ty")?, depth + 1, budget)?;
                validate_parameters(&parameters, &ty.type_variables())?;
                Ok(SchemeShape::Declaration(ty))
            } else {
                let body = Self::decode_in(cas, field(fields, "body")?, depth + 1, budget)?;
                validate_parameters(&parameters, &body.type_variables())?;
                require(
                    body.free_vars().is_empty(),
                    "scheme definition must be closed",
                )?;
                Ok(SchemeShape::Definition(body))
            }
        })?;
        let scheme = Scheme { parameters, shape };
        budget.remember(cid, block, cost, || LoadedKind::Scheme(scheme.clone()));
        Self::scheme_instance(cid, arguments, &scheme, &substitution)
    }
    /// Instantiate a checked scheme with already counted type arguments.
    fn scheme_instance(
        cid: Cid,
        arguments: Vec<Ty>,
        scheme: &Scheme,
        substitution: &BTreeMap<String, Ty>,
    ) -> Result<Self> {
        let parameters = &scheme.parameters;
        match &scheme.shape {
            SchemeShape::Declaration(ty) => Ok(Self::from_kind(
                TmKind::Scheme {
                    cid,
                    arguments,
                    body: None,
                    parameters: parameters.clone(),
                    template: None,
                    declared_ty: ty.clone(),
                },
                ty.instantiate(substitution),
            )),
            SchemeShape::Definition(template) => {
                let declared_ty = template.ty().clone();
                let body = template.instantiate_types(substitution)?;
                let ty = body.ty().clone();
                Ok(Self::from_kind(
                    TmKind::Scheme {
                        cid,
                        arguments,
                        body: Some(body),
                        parameters: parameters.clone(),
                        template: Some(template.clone()),
                        declared_ty,
                    },
                    ty,
                ))
            }
        }
    }
    /// Authenticate a declaration or a closed term definition.
    /// Definition body type variables must occur in its exposed result type.
    pub fn constant(cas: &dyn Cas, cid: Cid) -> Result<Self> {
        Self::constant_with_limits(cas, cid, DecodeLimits::default())
    }
    /// Authenticate a constant and all its dependencies with explicit bounds.
    pub fn constant_with_limits(cas: &dyn Cas, cid: Cid, limits: DecodeLimits) -> Result<Self> {
        Self::constant_in(cas, cid, 0, &mut DecodeBudget::new(limits))
    }
    fn constant_in(
        cas: &dyn Cas,
        cid: Cid,
        depth: usize,
        budget: &mut DecodeBudget,
    ) -> Result<Self> {
        budget.visit(depth)?;
        let (block, value) = budget.read(cas, cid)?;
        let (term, cost) = budget.measure(depth, |budget| match tag(&value)? {
            "vc.cov.def#decl" => {
                let fields = record(&value, "vc.cov.def#decl", &["name", "params", "ty"])?;
                text(field(fields, "name")?)?;
                require(
                    field(fields, "params")? == &Value::Integer(0),
                    "declaration must be monomorphic",
                )?;
                let ty = Ty::decode_in(cas, field(fields, "ty")?, depth + 1, budget)?;
                Ok(Self::from_kind(TmKind::Const { cid, body: None }, ty))
            }
            "vc.cov.def#term" => {
                let fields = record(&value, "vc.cov.def#term", &["body"])?;
                let body = Self::decode_in(cas, field(fields, "body")?, depth + 1, budget)?;
                body.validate_definition()?;
                let ty = body.ty().clone();
                Ok(Self::from_kind(
                    TmKind::Const {
                        cid,
                        body: Some(body),
                    },
                    ty,
                ))
            }
            _ => Err(invalid(
                "constant reference is not a declaration or term definition",
            )),
        })?;
        budget.remember(cid, block, cost, || LoadedKind::Constant(term.clone()));
        Ok(term)
    }
    /// Free typed variables. Defined constants are closed and never traversed.
    pub fn free_vars(&self) -> BTreeSet<Var> {
        let mut result = BTreeSet::new();
        self.collect_free(&mut vec![], &mut result);
        result
    }
    fn collect_free(&self, bound: &mut Vec<Var>, result: &mut BTreeSet<Var>) {
        match self.kind() {
            TmKind::Var(var) if !bound.contains(var) => {
                result.insert(var.clone());
            }
            TmKind::Bytes { .. } => {}
            TmKind::List { items, .. } => {
                for item in items {
                    item.collect_free(bound, result);
                }
            }
            TmKind::Cons { head, tail } => {
                head.collect_free(bound, result);
                tail.collect_free(bound, result);
            }
            TmKind::All(args) | TmKind::Eq(args) => {
                for arg in args {
                    arg.collect_free(bound, result);
                }
            }
            TmKind::App(function, arg) => {
                function.collect_free(bound, result);
                arg.collect_free(bound, result);
            }
            TmKind::Forall { var, body }
            | TmKind::Lambda { var, body }
            | TmKind::Select { var, body } => {
                bound.push(var.clone());
                body.collect_free(bound, result);
                bound.pop();
            }
            TmKind::Succ(arg) => arg.collect_free(bound, result),
            TmKind::Natrec { base, step, count } => {
                for arg in [base, step, count] {
                    arg.collect_free(bound, result);
                }
            }
            TmKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                for arg in [condition, then_branch, else_branch] {
                    arg.collect_free(bound, result);
                }
            }
            _ => {}
        }
    }
    /// Capture-avoiding named substitution; constants never fetch the CAS.
    pub fn substitute(&self, variable: &Var, arg: &Self) -> Result<Self> {
        require(
            variable.ty() == arg.ty(),
            "substitution argument has the wrong type",
        )?;
        if !self.free_vars().contains(variable) {
            return Ok(self.clone());
        }
        Ok(match self.kind() {
            TmKind::Var(var) if var == variable => arg.clone(),
            TmKind::List { element, items } => Self::list(
                element.clone(),
                items
                    .iter()
                    .map(|item| item.substitute(variable, arg))
                    .collect::<Result<_>>()?,
            )?,
            TmKind::Cons { head, tail } => Self::cons(
                head.substitute(variable, arg)?,
                tail.substitute(variable, arg)?,
            )?,
            TmKind::All(args) => Self::all(
                args.iter()
                    .map(|term| term.substitute(variable, arg))
                    .collect::<Result<_>>()?,
            )?,
            TmKind::Eq(args) => Self::eq(
                args.iter()
                    .map(|term| term.substitute(variable, arg))
                    .collect::<Result<_>>()?,
            )?,
            TmKind::App(function, operand) => Self::app(
                function.substitute(variable, arg)?,
                operand.substitute(variable, arg)?,
            )?,
            TmKind::Forall { var, body }
            | TmKind::Lambda { var, body }
            | TmKind::Select { var, body } => {
                if var == variable {
                    return Ok(self.clone());
                }
                let (var, body) = if arg.free_vars().contains(var) {
                    let mut names = BTreeSet::new();
                    body.collect_names(&mut names);
                    arg.collect_names(&mut names);
                    names.insert(variable.name().to_string());
                    let mut fresh = var.name().to_string();
                    while names.contains(&fresh) {
                        fresh.push('\'');
                    }
                    let renamed = Var::new(fresh, var.ty.clone())?;
                    (renamed.clone(), body.substitute(var, &renamed.term())?)
                } else {
                    (var.clone(), body.clone())
                };
                let body = body.substitute(variable, arg)?;
                if matches!(self.kind(), TmKind::Forall { .. }) {
                    Self::forall(var, body)?
                } else if matches!(self.kind(), TmKind::Select { .. }) {
                    Self::select(var, body)?
                } else {
                    Self::lambda(var, body)
                }
            }
            TmKind::Succ(operand) => Self::succ(operand.substitute(variable, arg)?)?,
            TmKind::Natrec { base, step, count } => Self::natrec(
                base.substitute(variable, arg)?,
                step.substitute(variable, arg)?,
                count.substitute(variable, arg)?,
            )?,
            TmKind::If {
                condition,
                then_branch,
                else_branch,
            } => Self::if_then_else(
                condition.substitute(variable, arg)?,
                then_branch.substitute(variable, arg)?,
                else_branch.substitute(variable, arg)?,
            )?,
            _ => self.clone(),
        })
    }
    /// Simultaneously instantiate named type variables, renaming bound term
    /// variables to avoid capture when distinct typed identities become equal.
    /// Legacy constants cannot change exposed or transitive internal types.
    /// Explicit scheme instances substitute their ordered type arguments and
    /// already-authenticated defining bodies together.
    pub fn instantiate_types(&self, variables: &BTreeMap<String, Ty>) -> Result<Self> {
        let free = self
            .free_vars()
            .into_iter()
            .map(|var| Var::new(var.name(), var.ty().instantiate(variables)))
            .collect::<Result<BTreeSet<_>>>()?;
        let mut names = BTreeSet::new();
        self.collect_names(&mut names);
        self.instantiate_types_in(variables, &mut vec![], &free, &mut names)
    }

    /// Includes internal binder types and the bodies of all loaded definitions.
    /// A Boolean result type can hide type variables in its defining syntax.
    pub(crate) fn type_variables(&self) -> BTreeSet<Symbol> {
        let mut result = BTreeSet::new();
        self.collect_type_variables(&mut result);
        result
    }

    /// The same conservative-definition side conditions apply to construction
    /// and authenticated loading. Hidden type parameters have no checked scheme
    /// or retained proof provenance, so they cannot enter a defining equation.
    pub(crate) fn validate_definition(&self) -> Result<()> {
        require(
            self.free_vars().is_empty(),
            "term definition must be closed",
        )?;
        require(
            self.type_variables().is_subset(&self.ty().type_variables()),
            "definition body has type variables absent from its result type",
        )
    }

    fn collect_type_variables(&self, result: &mut BTreeSet<Symbol>) {
        self.ty().collect_type_variables(result);
        match self.kind() {
            TmKind::Const {
                body: Some(body), ..
            } => body.collect_type_variables(result),
            // Scheme binders are scoped in the original declaration. The stored
            // body and explicit arguments here are already an instance.
            TmKind::Scheme {
                arguments, body, ..
            } => {
                for argument in arguments {
                    argument.collect_type_variables(result);
                }
                if let Some(body) = body {
                    body.collect_type_variables(result);
                }
            }
            TmKind::Bytes { abs, .. } => abs.collect_type_variables(result),
            TmKind::List { element, items } => {
                element.collect_type_variables(result);
                for item in items {
                    item.collect_type_variables(result);
                }
            }
            TmKind::ListOp {
                element,
                accumulator,
                ..
            } => {
                element.collect_type_variables(result);
                if let Some(ty) = accumulator {
                    ty.collect_type_variables(result);
                }
            }
            TmKind::Cons { head, tail } => {
                head.collect_type_variables(result);
                tail.collect_type_variables(result);
            }
            TmKind::All(args) | TmKind::Eq(args) => {
                for arg in args {
                    arg.collect_type_variables(result);
                }
            }
            TmKind::App(function, argument) => {
                function.collect_type_variables(result);
                argument.collect_type_variables(result);
            }
            TmKind::Forall { var, body }
            | TmKind::Lambda { var, body }
            | TmKind::Select { var, body } => {
                var.ty().collect_type_variables(result);
                body.collect_type_variables(result);
            }
            TmKind::Succ(argument) => argument.collect_type_variables(result),
            TmKind::Natrec { base, step, count } => {
                for argument in [base, step, count] {
                    argument.collect_type_variables(result);
                }
            }
            TmKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                for argument in [condition, then_branch, else_branch] {
                    argument.collect_type_variables(result);
                }
            }
            _ => {}
        }
    }

    fn instantiate_types_in(
        &self,
        variables: &BTreeMap<String, Ty>,
        bound: &mut Vec<(Var, Var)>,
        free: &BTreeSet<Var>,
        names: &mut BTreeSet<String>,
    ) -> Result<Self> {
        Ok(match self.kind() {
            TmKind::Bool(_) | TmKind::Nat(_) => self.clone(),
            TmKind::Scheme {
                cid,
                arguments,
                parameters,
                template,
                declared_ty,
                ..
            } => {
                let arguments = arguments
                    .iter()
                    .map(|ty| ty.instantiate(variables))
                    .collect::<Vec<_>>();
                let substitution = parameters
                    .iter()
                    .zip(&arguments)
                    .map(|(name, ty)| (name.to_string(), ty.clone()))
                    .collect::<BTreeMap<_, _>>();
                // Always start at the authenticated template. Composing cached
                // instantiated bodies can produce different fresh binder names
                // from decoding the same final type arguments directly.
                let body = template
                    .as_ref()
                    .map(|body| body.instantiate_types(&substitution))
                    .transpose()?;
                Self::from_kind(
                    TmKind::Scheme {
                        cid: *cid,
                        arguments,
                        body,
                        parameters: parameters.clone(),
                        template: template.clone(),
                        declared_ty: declared_ty.clone(),
                    },
                    declared_ty.instantiate(&substitution),
                )
            }
            TmKind::Bytes { abs, value } => {
                Self::packed_bytes(abs.instantiate_types(variables)?, value.clone())?
            }
            TmKind::List { element, items } => Self::list(
                element.instantiate(variables),
                items
                    .iter()
                    .map(|item| item.instantiate_types_in(variables, bound, free, names))
                    .collect::<Result<_>>()?,
            )?,
            TmKind::Cons { head, tail } => Self::cons(
                head.instantiate_types_in(variables, bound, free, names)?,
                tail.instantiate_types_in(variables, bound, free, names)?,
            )?,
            TmKind::ListOp {
                op,
                element,
                accumulator,
            } => Self::list_op(
                *op,
                element.instantiate(variables),
                accumulator.as_ref().map(|ty| ty.instantiate(variables)),
            )?,
            TmKind::Const { .. } => {
                require(
                    self.type_variables().iter().all(|name| {
                        variables.get(name.as_str()).is_none_or(
                            |ty| matches!(ty.kind(), TyKind::Var(unchanged) if unchanged == name),
                        )
                    }),
                    "type instantiation requires an explicit polymorphic constant scheme",
                )?;
                self.clone()
            }
            TmKind::Var(var) => bound
                .iter()
                .rev()
                .find(|(original, _)| original == var)
                .map(|(_, renamed)| renamed.term())
                .unwrap_or(Var::new(var.name(), var.ty().instantiate(variables))?.term()),
            TmKind::All(args) | TmKind::Eq(args) => {
                let args = args
                    .iter()
                    .map(|arg| arg.instantiate_types_in(variables, bound, free, names))
                    .collect::<Result<_>>()?;
                if matches!(self.kind(), TmKind::All(_)) {
                    Self::all(args)?
                } else {
                    Self::eq(args)?
                }
            }
            TmKind::App(function, arg) => Self::app(
                function.instantiate_types_in(variables, bound, free, names)?,
                arg.instantiate_types_in(variables, bound, free, names)?,
            )?,
            TmKind::Forall { var, body }
            | TmKind::Lambda { var, body }
            | TmKind::Select { var, body } => {
                let ty = var.ty().instantiate(variables);
                let mut renamed = Var::new(var.name(), ty.clone())?;
                if free.contains(&renamed) || bound.iter().any(|(_, old)| old == &renamed) {
                    let mut name = var.name().to_string();
                    while names.contains(&name) {
                        name.push('\'');
                    }
                    names.insert(name.clone());
                    renamed = Var::new(name, ty)?;
                }
                // Match occurrences against their original typed identities,
                // before type substitution can collapse those identities.
                bound.push((var.clone(), renamed.clone()));
                let body = body.instantiate_types_in(variables, bound, free, names);
                bound.pop();
                let body = body?;
                match self.kind() {
                    TmKind::Forall { .. } => Self::forall(renamed, body)?,
                    TmKind::Select { .. } => Self::select(renamed, body)?,
                    _ => Self::lambda(renamed, body),
                }
            }
            TmKind::Succ(arg) => {
                Self::succ(arg.instantiate_types_in(variables, bound, free, names)?)?
            }
            TmKind::Natrec { base, step, count } => Self::natrec(
                base.instantiate_types_in(variables, bound, free, names)?,
                step.instantiate_types_in(variables, bound, free, names)?,
                count.instantiate_types_in(variables, bound, free, names)?,
            )?,
            TmKind::If {
                condition,
                then_branch,
                else_branch,
            } => Self::if_then_else(
                condition.instantiate_types_in(variables, bound, free, names)?,
                then_branch.instantiate_types_in(variables, bound, free, names)?,
                else_branch.instantiate_types_in(variables, bound, free, names)?,
            )?,
        })
    }
    fn collect_names(&self, names: &mut BTreeSet<String>) {
        match self.kind() {
            TmKind::Var(var) => {
                names.insert(var.name().to_string());
            }
            TmKind::Bytes { abs, .. } => abs.collect_names(names),
            TmKind::List { items, .. } => {
                for item in items {
                    item.collect_names(names);
                }
            }
            TmKind::Cons { head, tail } => {
                head.collect_names(names);
                tail.collect_names(names);
            }
            TmKind::All(args) | TmKind::Eq(args) => {
                for arg in args {
                    arg.collect_names(names);
                }
            }
            TmKind::App(function, arg) => {
                function.collect_names(names);
                arg.collect_names(names);
            }
            TmKind::Forall { var, body }
            | TmKind::Lambda { var, body }
            | TmKind::Select { var, body } => {
                names.insert(var.name().to_string());
                body.collect_names(names);
            }
            TmKind::Succ(arg) => arg.collect_names(names),
            TmKind::Natrec { base, step, count } => {
                for arg in [base, step, count] {
                    arg.collect_names(names);
                }
            }
            TmKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                for arg in [condition, then_branch, else_branch] {
                    arg.collect_names(names);
                }
            }
            _ => {}
        }
    }
    /// Replace one exact typed subterm. Rewriting into binders is deliberately
    /// excluded: a separate binder-aware inference rule must discharge freshness.
    pub fn replace(&self, path: &[Value], before: &Self, after: &Self) -> Result<Self> {
        require(
            before.ty() == after.ty(),
            "replacement operands have different types",
        )?;
        let Some((head, tail)) = path.split_first() else {
            require(self == before, "selected subterm does not match equation")?;
            return Ok(after.clone());
        };
        Ok(match (self.kind(), head) {
            (
                TmKind::Cons {
                    head,
                    tail: list_tail,
                },
                Value::String(side),
            ) if side == "head" => {
                Self::cons(head.replace(tail, before, after)?, list_tail.clone())?
            }
            (
                TmKind::Cons {
                    head,
                    tail: list_tail,
                },
                Value::String(side),
            ) if side == "tail" => {
                Self::cons(head.clone(), list_tail.replace(tail, before, after)?)?
            }
            (TmKind::List { element, items }, Value::Integer(index)) => {
                let index =
                    usize::try_from(*index).map_err(|_| invalid("negative replacement index"))?;
                let mut items = items.clone();
                let item = items
                    .get_mut(index)
                    .ok_or_else(|| invalid("replacement index out of range"))?;
                *item = item.replace(tail, before, after)?;
                Self::list(element.clone(), items)?
            }
            (TmKind::App(function, arg), Value::String(side)) if side == "fn" => {
                Self::app(function.replace(tail, before, after)?, arg.clone())?
            }
            (TmKind::App(function, arg), Value::String(side)) if side == "arg" => {
                Self::app(function.clone(), arg.replace(tail, before, after)?)?
            }
            (TmKind::Succ(arg), Value::String(side)) if side == "arg" => {
                Self::succ(arg.replace(tail, before, after)?)?
            }
            (TmKind::Natrec { base, step, count }, Value::String(side)) if side == "base" => {
                Self::natrec(
                    base.replace(tail, before, after)?,
                    step.clone(),
                    count.clone(),
                )?
            }
            (TmKind::Natrec { base, step, count }, Value::String(side)) if side == "step" => {
                Self::natrec(
                    base.clone(),
                    step.replace(tail, before, after)?,
                    count.clone(),
                )?
            }
            (TmKind::Natrec { base, step, count }, Value::String(side)) if side == "count" => {
                Self::natrec(
                    base.clone(),
                    step.clone(),
                    count.replace(tail, before, after)?,
                )?
            }
            (
                TmKind::If {
                    condition,
                    then_branch,
                    else_branch,
                },
                Value::String(side),
            ) => match side.as_str() {
                "cond" => Self::if_then_else(
                    condition.replace(tail, before, after)?,
                    then_branch.clone(),
                    else_branch.clone(),
                )?,
                "then" => Self::if_then_else(
                    condition.clone(),
                    then_branch.replace(tail, before, after)?,
                    else_branch.clone(),
                )?,
                "else" => Self::if_then_else(
                    condition.clone(),
                    then_branch.clone(),
                    else_branch.replace(tail, before, after)?,
                )?,
                _ => {
                    return Err(invalid(
                        "replacement path does not select a supported child",
                    ));
                }
            },
            (TmKind::Eq(args), Value::String(side))
                if args.len() == 2 && (side == "lhs" || side == "rhs") =>
            {
                let mut args = args.clone();
                let i = usize::from(side == "rhs");
                args[i] = args[i].replace(tail, before, after)?;
                Self::eq(args)?
            }
            (TmKind::All(args) | TmKind::Eq(args), Value::Integer(index)) => {
                let index =
                    usize::try_from(*index).map_err(|_| invalid("negative replacement index"))?;
                let mut args = args.clone();
                let selected = args
                    .get_mut(index)
                    .ok_or_else(|| invalid("replacement index out of range"))?;
                *selected = selected.replace(tail, before, after)?;
                if matches!(self.kind(), TmKind::All(_)) {
                    Self::all(args)?
                } else {
                    Self::eq(args)?
                }
            }
            _ => {
                return Err(invalid(
                    "replacement path does not select a supported child",
                ));
            }
        })
    }
    /// Canonical alpha identity of this term. Bound display spellings remain in
    /// memory, while the wire value uses capture-safe deterministic names.
    /// Free typed variables and all type annotations retain their identities.
    pub fn value(&self) -> Value {
        covalence_lib_term::canonicalize(&self.named_value())
    }
    fn named_value(&self) -> Value {
        match self.kind() {
            TmKind::Bool(value) => object("vc.cov.tm#boolLit", [("value", Value::Bool(*value))]),
            TmKind::Nat(value) => object(
                "vc.cov.tm#natLit",
                [("value", Value::Bytes(value.to_canonical_bytes().into()))],
            ),
            TmKind::Const { cid, .. } => object(
                "vc.cov.tm#const",
                [
                    ("def", cid_value(*cid)),
                    ("tys", Value::List(vec![])),
                    ("ty", self.ty().value()),
                ],
            ),
            TmKind::Scheme { cid, arguments, .. } => object(
                "vc.cov.tm#const",
                [
                    ("def", cid_value(*cid)),
                    (
                        "tys",
                        Value::List(arguments.iter().map(Ty::value).collect()),
                    ),
                    ("ty", self.ty().value()),
                ],
            ),
            TmKind::List { element, items } => object(
                "vc.cov.tm#list",
                [
                    ("element", element.value()),
                    (
                        "items",
                        Value::List(items.iter().map(Self::named_value).collect()),
                    ),
                ],
            ),
            TmKind::Bytes { abs, value } => object(
                "vc.cov.tm#bytes",
                [
                    ("abs", abs.named_value()),
                    ("value", Value::Bytes(value.clone())),
                ],
            ),
            TmKind::Cons { head, tail } => object(
                "vc.cov.tm#cons",
                [("head", head.named_value()), ("tail", tail.named_value())],
            ),
            TmKind::ListOp {
                op,
                element,
                accumulator,
            } => object(
                "vc.cov.tm#listOp",
                [
                    ("op", Value::String(op.name().into())),
                    ("element", element.value()),
                    (
                        "accumulator",
                        accumulator.as_ref().map(Ty::value).unwrap_or(Value::Null),
                    ),
                ],
            ),
            TmKind::Var(var) => var.value(),
            TmKind::All(args) => object(
                "vc.cov.tm#all",
                [(
                    "args",
                    Value::List(args.iter().map(Self::named_value).collect()),
                )],
            ),
            TmKind::Eq(args) => object(
                "vc.cov.tm#eq",
                [(
                    "args",
                    Value::List(args.iter().map(Self::named_value).collect()),
                )],
            ),
            TmKind::App(function, arg) => object(
                "vc.cov.tm#app",
                [
                    ("fn", function.named_value()),
                    ("arg", arg.named_value()),
                    ("ty", self.ty().value()),
                ],
            ),
            TmKind::Forall { var, body } => object(
                "vc.cov.tm#forall",
                [("var", var.value()), ("body", body.named_value())],
            ),
            TmKind::Lambda { var, body } => object(
                "vc.cov.tm#lambda",
                [("var", var.value()), ("body", body.named_value())],
            ),
            TmKind::Select { var, body } => object(
                "vc.cov.tm#select",
                [("var", var.value()), ("body", body.named_value())],
            ),
            TmKind::If {
                condition,
                then_branch,
                else_branch,
            } => object(
                "vc.cov.tm#if",
                [
                    ("cond", condition.named_value()),
                    ("then", then_branch.named_value()),
                    ("else", else_branch.named_value()),
                ],
            ),
            TmKind::Succ(arg) => object("vc.cov.tm#succ", [("arg", arg.named_value())]),
            TmKind::Natrec { base, step, count } => object(
                "vc.cov.tm#natrec",
                [
                    ("base", base.named_value()),
                    ("step", step.named_value()),
                    ("count", count.named_value()),
                ],
            ),
        }
    }
    /// Intern syntax. A term CID is never a theorem.
    pub fn intern(&self, cas: &dyn Cas) -> Result<Cid> {
        intern(cas, &self.value())
    }
    /// Decode checked syntax using this call's untrusted store.
    pub fn decode(cas: &dyn Cas, value: &Value) -> Result<Self> {
        Self::decode_with_limits(cas, value, DecodeLimits::default())
    }
    /// Decode checked syntax with a single budget across annotations and CAS
    /// dependencies. No nested decoder resets these execution bounds.
    pub fn decode_with_limits(cas: &dyn Cas, value: &Value, limits: DecodeLimits) -> Result<Self> {
        Self::decode_in(cas, value, 0, &mut DecodeBudget::new(limits))
    }
    /// Decode like [`Tm::decode_with_limits`], reusing constants that `cache`
    /// has already checked.
    ///
    /// The result, including every [`Error::Limit`] failure, is the same as
    /// decoding without the cache while the store still holds each cached
    /// constant's blocks. See [`ConstantCache`] for the conditions.
    pub fn decode_with_cache(
        cas: &dyn Cas,
        value: &Value,
        limits: DecodeLimits,
        cache: &mut ConstantCache,
    ) -> Result<Self> {
        Self::decode_in(
            cas,
            value,
            0,
            &mut DecodeBudget::with_cache(limits, Some(cache)),
        )
    }
    fn decode_in(
        cas: &dyn Cas,
        value: &Value,
        depth: usize,
        budget: &mut DecodeBudget,
    ) -> Result<Self> {
        budget.visit(depth)?;
        let t = tag(value)?;
        let mut child = |value: &Value| Self::decode_in(cas, value, depth + 1, budget);
        Ok(match t {
            "vc.cov.tm#boolLit" => {
                let fields = record(value, t, &["value"])?;
                let Value::Bool(value) = field(fields, "value")? else {
                    return Err(invalid("Boolean literal must be Boolean"));
                };
                Self::bool(*value)
            }
            "vc.cov.tm#natLit" => {
                let fields = record(value, t, &["value"])?;
                let Value::Bytes(bytes) = field(fields, "value")? else {
                    return Err(invalid("natural literal must use canonical bytes"));
                };
                let nat =
                    Nat::from_canonical_bytes(bytes).map_err(|error| invalid(error.to_string()))?;
                Self::nat(nat)
            }
            "vc.cov.tm#var" => {
                let fields = record(value, t, &["name", "ty"])?;
                Self::variable(
                    text(field(fields, "name")?)?,
                    Ty::decode_in(cas, field(fields, "ty")?, depth + 1, budget)?,
                )?
            }
            "vc.cov.tm#const" => {
                let fields = record(value, t, &["def", "tys", "ty"])?;
                let arguments = list(field(fields, "tys")?)?
                    .iter()
                    .map(|value| Ty::decode_in(cas, value, depth + 1, budget))
                    .collect::<Result<Vec<_>>>()?;
                let cid = link(field(fields, "def")?)?;
                let term = Self::constant_or_scheme_in(cas, cid, arguments, depth + 1, budget)?;
                require(
                    term.ty() == &Ty::decode_in(cas, field(fields, "ty")?, depth + 1, budget)?,
                    "constant annotation disagrees with declaration",
                )?;
                term
            }
            "vc.cov.tm#list" => {
                let fields = record(value, t, &["element", "items"])?;
                let element = Ty::decode_in(cas, field(fields, "element")?, depth + 1, budget)?;
                let items = list(field(fields, "items")?)?
                    .iter()
                    .map(|value| Self::decode_in(cas, value, depth + 1, budget))
                    .collect::<Result<_>>()?;
                Self::list(element, items)?
            }
            "vc.cov.tm#bytes" => {
                let fields = record(value, t, &["abs", "value"])?;
                let Value::Bytes(value) = field(fields, "value")? else {
                    return Err(invalid("packed bytes literal must contain bytes"));
                };
                budget.bytes(value.len())?;
                let abs = Self::decode_in(cas, field(fields, "abs")?, depth + 1, budget)?;
                Self::packed_bytes(abs, value.clone())?
            }
            "vc.cov.tm#cons" => {
                let fields = record(value, t, &["head", "tail"])?;
                Self::cons(
                    child(field(fields, "head")?)?,
                    child(field(fields, "tail")?)?,
                )?
            }
            "vc.cov.tm#listOp" => {
                let fields = record(value, t, &["op", "element", "accumulator"])?;
                let op = ListOp::parse(text(field(fields, "op")?)?)?;
                let element = Ty::decode_in(cas, field(fields, "element")?, depth + 1, budget)?;
                let accumulator = match field(fields, "accumulator")? {
                    Value::Null => None,
                    value => Some(Ty::decode_in(cas, value, depth + 1, budget)?),
                };
                Self::list_op(op, element, accumulator)?
            }
            "vc.cov.tm#all" | "vc.cov.tm#eq" => {
                let fields = record(value, t, &["args"])?;
                let args = list(field(fields, "args")?)?
                    .iter()
                    .map(child)
                    .collect::<Result<_>>()?;
                if t == "vc.cov.tm#all" {
                    Self::all(args)?
                } else {
                    Self::eq(args)?
                }
            }
            "vc.cov.tm#app" => {
                let fields = record(value, t, &["fn", "arg", "ty"])?;
                let term = Self::app(child(field(fields, "fn")?)?, child(field(fields, "arg")?)?)?;
                require(
                    term.ty() == &Ty::decode_in(cas, field(fields, "ty")?, depth + 1, budget)?,
                    "application annotation has the wrong result type",
                )?;
                term
            }
            "vc.cov.tm#forall" | "vc.cov.tm#lambda" | "vc.cov.tm#select" => {
                let fields = record(value, t, &["var", "body"])?;
                let variable = child(field(fields, "var")?)?;
                let TmKind::Var(var) = variable.kind() else {
                    return Err(invalid("binder must be a typed named variable"));
                };
                let body = child(field(fields, "body")?)?;
                if t == "vc.cov.tm#forall" {
                    Self::forall(var.clone(), body)?
                } else if t == "vc.cov.tm#select" {
                    Self::select(var.clone(), body)?
                } else {
                    Self::lambda(var.clone(), body)
                }
            }
            "vc.cov.tm#succ" => {
                let fields = record(value, t, &["arg"])?;
                Self::succ(child(field(fields, "arg")?)?)?
            }
            "vc.cov.tm#natrec" => {
                let fields = record(value, t, &["base", "step", "count"])?;
                Self::natrec(
                    child(field(fields, "base")?)?,
                    child(field(fields, "step")?)?,
                    child(field(fields, "count")?)?,
                )?
            }
            "vc.cov.tm#if" => {
                let fields = record(value, t, &["cond", "then", "else"])?;
                Self::if_then_else(
                    child(field(fields, "cond")?)?,
                    child(field(fields, "then")?)?,
                    child(field(fields, "else")?)?,
                )?
            }
            _ => return Err(invalid(format!("unsupported term record {t}"))),
        })
    }
}

impl From<Var> for Tm {
    fn from(variable: Var) -> Self {
        variable.term()
    }
}

impl From<Nat> for Tm {
    fn from(value: Nat) -> Self {
        Self::nat(value)
    }
}

impl From<bool> for Tm {
    fn from(value: bool) -> Self {
        Self::bool(value)
    }
}

/// Corresponding binders in lexical order. The nearest matching typed name
/// determines binding; shared syntax pointers do not determine that context.
#[derive(Default)]
struct BoundPairs(Vec<(Var, Var)>);

impl BoundPairs {
    fn variables_equal(&self, lhs: &Var, rhs: &Var) -> bool {
        match (
            self.0.iter().rposition(|(var, _)| var == lhs),
            self.0.iter().rposition(|(_, var)| var == rhs),
        ) {
            (Some(lhs_level), Some(rhs_level)) => lhs_level == rhs_level,
            (None, None) => lhs == rhs,
            _ => false,
        }
    }
}

fn alpha_eq(lhs: &Tm, rhs: &Tm, bound: &mut BoundPairs) -> bool {
    if lhs.ty() != rhs.ty() {
        return false;
    }
    match (lhs.kind(), rhs.kind()) {
        (TmKind::Bool(lhs), TmKind::Bool(rhs)) => lhs == rhs,
        (TmKind::Nat(lhs), TmKind::Nat(rhs)) => lhs == rhs,
        (TmKind::Const { cid: lhs, .. }, TmKind::Const { cid: rhs, .. }) => lhs == rhs,
        (
            TmKind::Scheme {
                cid: lhs,
                arguments: lhs_args,
                ..
            },
            TmKind::Scheme {
                cid: rhs,
                arguments: rhs_args,
                ..
            },
        ) => lhs == rhs && lhs_args == rhs_args,
        (
            TmKind::List {
                element: lhs_ty,
                items: lhs,
            },
            TmKind::List {
                element: rhs_ty,
                items: rhs,
            },
        ) => {
            lhs_ty == rhs_ty
                && lhs.len() == rhs.len()
                && lhs
                    .iter()
                    .zip(rhs)
                    .all(|(lhs, rhs)| alpha_eq(lhs, rhs, bound))
        }
        (
            TmKind::Bytes {
                abs: lhs_abs,
                value: lhs_value,
            },
            TmKind::Bytes {
                abs: rhs_abs,
                value: rhs_value,
            },
        ) => lhs_value == rhs_value && alpha_eq(lhs_abs, rhs_abs, bound),
        (
            TmKind::Cons {
                head: lhs_head,
                tail: lhs_tail,
            },
            TmKind::Cons {
                head: rhs_head,
                tail: rhs_tail,
            },
        ) => alpha_eq(lhs_head, rhs_head, bound) && alpha_eq(lhs_tail, rhs_tail, bound),
        (
            TmKind::ListOp {
                op: lhs_op,
                element: lhs_ty,
                accumulator: lhs_acc,
            },
            TmKind::ListOp {
                op: rhs_op,
                element: rhs_ty,
                accumulator: rhs_acc,
            },
        ) => lhs_op == rhs_op && lhs_ty == rhs_ty && lhs_acc == rhs_acc,
        (TmKind::Var(lhs), TmKind::Var(rhs)) => bound.variables_equal(lhs, rhs),
        (TmKind::All(lhs), TmKind::All(rhs)) | (TmKind::Eq(lhs), TmKind::Eq(rhs)) => {
            lhs.len() == rhs.len()
                && lhs
                    .iter()
                    .zip(rhs)
                    .all(|(lhs, rhs)| alpha_eq(lhs, rhs, bound))
        }
        (TmKind::App(lhs_fn, lhs_arg), TmKind::App(rhs_fn, rhs_arg)) => {
            alpha_eq(lhs_fn, rhs_fn, bound) && alpha_eq(lhs_arg, rhs_arg, bound)
        }
        (TmKind::Succ(lhs), TmKind::Succ(rhs)) => alpha_eq(lhs, rhs, bound),
        (
            TmKind::Forall {
                var: lhs_var,
                body: lhs_body,
            },
            TmKind::Forall {
                var: rhs_var,
                body: rhs_body,
            },
        )
        | (
            TmKind::Lambda {
                var: lhs_var,
                body: lhs_body,
            },
            TmKind::Lambda {
                var: rhs_var,
                body: rhs_body,
            },
        )
        | (
            TmKind::Select {
                var: lhs_var,
                body: lhs_body,
            },
            TmKind::Select {
                var: rhs_var,
                body: rhs_body,
            },
        ) => {
            if lhs_var.ty() != rhs_var.ty() {
                return false;
            }
            bound.0.push((lhs_var.clone(), rhs_var.clone()));
            let result = alpha_eq(lhs_body, rhs_body, bound);
            bound.0.pop();
            result
        }
        (
            TmKind::Natrec {
                base: lhs_base,
                step: lhs_step,
                count: lhs_count,
            },
            TmKind::Natrec {
                base: rhs_base,
                step: rhs_step,
                count: rhs_count,
            },
        ) => {
            alpha_eq(lhs_base, rhs_base, bound)
                && alpha_eq(lhs_step, rhs_step, bound)
                && alpha_eq(lhs_count, rhs_count, bound)
        }
        (
            TmKind::If {
                condition: lhs_cond,
                then_branch: lhs_then,
                else_branch: lhs_else,
            },
            TmKind::If {
                condition: rhs_cond,
                then_branch: rhs_then,
                else_branch: rhs_else,
            },
        ) => {
            alpha_eq(lhs_cond, rhs_cond, bound)
                && alpha_eq(lhs_then, rhs_then, bound)
                && alpha_eq(lhs_else, rhs_else, bound)
        }
        _ => false,
    }
}

/// Pair scheme parameters with exactly as many ordered type arguments.
fn scheme_substitution(parameters: &[Symbol], arguments: &[Ty]) -> Result<BTreeMap<String, Ty>> {
    require(
        parameters.len() == arguments.len(),
        "constant scheme argument arity mismatch",
    )?;
    Ok(parameters
        .iter()
        .zip(arguments)
        .map(|(name, ty)| (name.to_string(), ty.clone()))
        .collect())
}

fn validate_parameters(parameters: &[Symbol], expected: &BTreeSet<Symbol>) -> Result<()> {
    require(
        parameters.iter().all(|name| !name.is_empty()),
        "scheme parameter names must be nonempty",
    )?;
    let actual = parameters.iter().cloned().collect::<BTreeSet<_>>();
    require(
        actual.len() == parameters.len(),
        "scheme parameter names must be distinct",
    )?;
    require(
        &actual == expected,
        "scheme parameters must exactly declare every type variable",
    )
}

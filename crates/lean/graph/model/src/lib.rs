#![deny(missing_docs)]
//! The graph of a Lean development: declarations and modules as nodes, typed
//! edges between them, and the generic machinery the analyses and viewers
//! share.
//!
//! - [`Graph`]: nodes and edges, as loaded from the store;
//! - [`aux`]: which declarations are auto-generated helpers, and their parents;
//! - [`filter`]: the [`filter::Filter`] plug-in trait, the built-in filters and
//!   their declarative configuration (TOML/JSON);
//! - [`view`]: a filtered, optionally aux-folded subgraph in compressed form,
//!   which is what analyses run on;
//! - [`trust`]: trusted bases (patterns, profiles) and libraries;
//! - [`export`]: JSON, node-link JSON (NetworkX), GraphML, CSV and
//!   `sil.graph.v1` writers.
//!
//! Nothing here knows about `.olean` files or SQLite.

pub mod aux;
pub mod export;
pub mod filter;
pub mod output;
pub mod trust;
pub mod view;

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

/// Dense index of a declaration in a [`Graph`].
pub type DeclId = u32;
/// Dense index of a module in a [`Graph`].
pub type ModId = u32;

/// Declaration kinds (`ConstantInfo` constructors, plus `external` for names
/// referenced but not defined in any scanned module).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[doc = "A theorem declaration."]
    Theorem,
    #[doc = "A definition declaration."]
    Def,
    #[doc = "An axiom declaration."]
    Axiom,
    #[doc = "An opaque declaration."]
    Opaque,
    #[doc = "A quotient primitive declaration."]
    Quot,
    #[doc = "An inductive type declaration."]
    Inductive,
    #[doc = "An inductive constructor declaration."]
    Ctor,
    #[doc = "An inductive recursor declaration."]
    Recursor,
    #[doc = "A referenced name not defined in the scanned modules."]
    External,
}

impl Kind {
    #[doc = "All supported values in stable order."]
    pub const ALL: [Kind; 9] = [
        Kind::Theorem,
        Kind::Def,
        Kind::Axiom,
        Kind::Opaque,
        Kind::Quot,
        Kind::Inductive,
        Kind::Ctor,
        Kind::Recursor,
        Kind::External,
    ];

    #[doc = "Return the stable textual name."]
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Theorem => "theorem",
            Kind::Def => "def",
            Kind::Axiom => "axiom",
            Kind::Opaque => "opaque",
            Kind::Quot => "quot",
            Kind::Inductive => "inductive",
            Kind::Ctor => "ctor",
            Kind::Recursor => "recursor",
            Kind::External => "external",
        }
    }

    #[doc = "Parse the supplied textual representation."]
    pub fn parse(s: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// Kinds whose value is read to understand a statement that mentions
    /// them (everything but theorems: a proof is irrelevant to meaning).
    pub fn value_is_meaning(self) -> bool {
        !matches!(self, Kind::Theorem)
    }
}

/// Edge kinds. The numeric codes are stored in the database.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    /// The source's type mentions the target.
    Type = 0,
    /// The source's value (body, proof, recursor rules) mentions the target.
    Value = 1,
    /// Inductive → constructor (`CONSTRUCTED_BY`).
    Ctor = 2,
    /// Constructor or recursor → its inductive (`OF_INDUCTIVE`).
    Induct = 3,
    /// Structure → parent structure (`EXTENDS`).
    Extends = 4,
    /// Instance → class (`INSTANCE_OF`).
    InstanceOf = 5,
    /// Auxiliary declaration → the declaration it was generated for (`AUX_OF`).
    AuxOf = 6,
}

impl EdgeKind {
    #[doc = "All supported values in stable order."]
    pub const ALL: [EdgeKind; 7] = [
        EdgeKind::Type,
        EdgeKind::Value,
        EdgeKind::Ctor,
        EdgeKind::Induct,
        EdgeKind::Extends,
        EdgeKind::InstanceOf,
        EdgeKind::AuxOf,
    ];

    #[doc = "Return the stable textual name."]
    pub fn as_str(self) -> &'static str {
        match self {
            EdgeKind::Type => "type",
            EdgeKind::Value => "value",
            EdgeKind::Ctor => "ctor",
            EdgeKind::Induct => "induct",
            EdgeKind::Extends => "extends",
            EdgeKind::InstanceOf => "instance_of",
            EdgeKind::AuxOf => "aux_of",
        }
    }

    #[doc = "Parse the supplied textual representation."]
    pub fn parse(s: &str) -> Option<EdgeKind> {
        EdgeKind::ALL.into_iter().find(|k| k.as_str() == s)
    }

    #[doc = "Return or compute from code from the supplied inputs."]
    pub fn from_code(c: u8) -> Option<EdgeKind> {
        EdgeKind::ALL.get(c as usize).copied()
    }

    /// The *use* edges: what a declaration needs (type and value).
    pub fn is_use(self) -> bool {
        matches!(self, EdgeKind::Type | EdgeKind::Value)
    }
}

/// Declaration flags (the same bits as `olean::facts::flag`).
pub mod flag {
    #[doc = "Flag marking an unsafe declaration."]
    pub const UNSAFE: u16 = 1;
    #[doc = "Flag marking a partial definition."]
    pub const PARTIAL: u16 = 2;
    #[doc = "Flag marking a typeclass instance."]
    pub const INSTANCE: u16 = 4;
    #[doc = "Flag marking a noncomputable declaration."]
    pub const NONCOMPUTABLE: u16 = 8;
    #[doc = "Flag marking a structure declaration."]
    pub const STRUCTURE: u16 = 16;
    #[doc = "Flag marking a typeclass declaration."]
    pub const CLASS: u16 = 32;
    #[doc = "Flag marking an auxiliary recursor."]
    pub const AUX_RECURSOR: u16 = 64;
    #[doc = "Flag marking a generated matcher."]
    pub const MATCHER: u16 = 128;
    #[doc = "Flag marking a structure projection."]
    pub const PROJECTION: u16 = 256;

    /// Names of the set bits, for display.
    pub fn names(f: u16) -> Vec<&'static str> {
        [
            (UNSAFE, "unsafe"),
            (PARTIAL, "partial"),
            (INSTANCE, "instance"),
            (NONCOMPUTABLE, "noncomputable"),
            (STRUCTURE, "structure"),
            (CLASS, "class"),
            (AUX_RECURSOR, "aux_recursor"),
            (MATCHER, "matcher"),
            (PROJECTION, "projection"),
        ]
        .into_iter()
        .filter(|(b, _)| f & b != 0)
        .map(|(_, n)| n)
        .collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[doc = "The decl representation."]
pub struct Decl {
    #[doc = "The Lean name."]
    pub name: String,
    #[doc = "The declaration or dependency kind."]
    pub kind: Kind,
    /// `None` for external declarations.
    pub module: Option<ModId>,
    #[doc = "Declaration classification flags."]
    pub flags: u16,
    /// Auxiliary category, if auto-generated ([`aux::classify`]).
    pub aux: Option<aux::AuxKind>,
    /// For auxiliaries: the declaration they belong to.
    pub parent: Option<DeclId>,
    /// For constructors: their inductive.
    pub ctor_of: Option<DeclId>,
    /// Distinct expression nodes (DAG size) of the type and the value.
    pub type_size: u32,
    #[doc = "Distinct expression nodes in the value."]
    pub value_size: u32,
    /// Source lines (first, last), from `declRangeExt`.
    pub lines: Option<(u32, u32)>,
    /// Bytes of the source range, when the `.lean` file was found.
    pub src_bytes: Option<u32>,
    /// Elaborated tree sizes, depths and constant counts.
    pub sizes: Sizes,
    /// First 128 bits of the `lcm1` shape hashes.
    pub type_hash: Option<u128>,
    #[doc = "The shape digest of the declaration value."]
    pub value_hash: Option<u128>,
}

/// Sizes of a declaration's elaborated type and value, besides the DAG
/// sizes ([`Decl::type_size`], [`Decl::value_size`]).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sizes {
    /// Nodes as a tree: every shared subterm counted at each occurrence.
    pub type_tree: u64,
    #[doc = "Expression-tree size of the value, counting shared nodes repeatedly."]
    pub value_tree: u64,
    /// Longest root-to-leaf path, in nodes.
    pub type_depth: u32,
    #[doc = "Maximum expression depth of the value."]
    pub value_depth: u32,
    /// Distinct constants mentioned.
    pub type_consts: u32,
    #[doc = "The value consts recorded for this value."]
    pub value_consts: u32,
}

impl Decl {
    /// An external declaration (referenced, defined in no scanned module).
    pub fn external(name: String) -> Decl {
        Decl {
            name,
            kind: Kind::External,
            module: None,
            flags: 0,
            aux: None,
            parent: None,
            ctor_of: None,
            type_size: 0,
            value_size: 0,
            lines: None,
            src_bytes: None,
            sizes: Sizes::default(),
            type_hash: None,
            value_hash: None,
        }
    }

    /// Source lines spanned (0 when unknown).
    pub fn line_count(&self) -> u32 {
        self.lines.map_or(0, |(a, b)| b.saturating_sub(a) + 1)
    }

    /// The subkind shown to users: instance, class, structure, projection.
    pub fn subkind(&self) -> Option<&'static str> {
        let f = self.flags;
        if f & flag::INSTANCE != 0 {
            Some("instance")
        } else if f & flag::CLASS != 0 {
            Some("class")
        } else if f & flag::STRUCTURE != 0 {
            Some("structure")
        } else if f & flag::PROJECTION != 0 {
            Some("projection")
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[doc = "The module representation."]
pub struct Module {
    #[doc = "The Lean name."]
    pub name: String,
    /// Package (Lake package or `lean4` for the toolchain), if scanned.
    pub package: Option<String>,
    /// Whether the module's `.olean` was read (otherwise it is only imported).
    pub scanned: bool,
    #[doc = "The lines recorded for this value."]
    pub lines: u32,
}

/// `import` flags of a module edge.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ImportKind {
    #[doc = "The exported recorded for this value."]
    pub exported: bool,
    #[doc = "The meta recorded for this value."]
    pub meta: bool,
    #[doc = "The all recorded for this value."]
    pub all: bool,
}

impl ImportKind {
    #[doc = "Return or compute label from the supplied inputs."]
    pub fn label(self) -> String {
        let mut s = String::new();
        if self.exported {
            s.push_str("public ");
        }
        if self.meta {
            s.push_str("meta ");
        }
        s.push_str("import");
        if self.all {
            s.push_str(" all");
        }
        s
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[doc = "The edge representation."]
pub struct Edge {
    #[doc = "The source declaration index."]
    pub src: DeclId,
    #[doc = "The target declaration index."]
    pub dst: DeclId,
    #[doc = "The declaration or dependency kind."]
    pub kind: EdgeKind,
}

/// The whole graph.
///
/// Declarations are identified by (module, name): two modules that never
/// import each other can both define a name (Lean generates equation
/// lemmas such as `f.eq_1` lazily, in whichever module first needs them,
/// and every executable has a `main`). Such *homonyms* are separate
/// declarations; [`Graph::key`] tells them apart as `name@Module`.
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct Graph {
    #[doc = "Declarations in dense index order."]
    pub decls: Vec<Decl>,
    #[doc = "Modules in dense index order."]
    pub modules: Vec<Module>,
    #[doc = "Typed declaration dependencies."]
    pub edges: Vec<Edge>,
    /// Module imports: (importer, imported, kind).
    pub imports: Vec<(ModId, ModId, ImportKind)>,
    /// Modules used other than through declarations (`extraModUses`).
    pub extra_mod_uses: Vec<(ModId, ModId)>,
    /// The first declaration of each name.
    #[serde(skip)]
    by_name: FxHashMap<String, DeclId>,
    /// Every declaration of the names defined more than once.
    #[serde(skip)]
    homonyms: FxHashMap<String, Vec<DeclId>>,
    #[serde(skip)]
    mod_by_name: FxHashMap<String, ModId>,
}

impl Graph {
    /// Rebuilds the name indexes (after deserialising or bulk edits).
    pub fn index(&mut self) {
        self.by_name.clear();
        self.homonyms.clear();
        for i in 0..self.decls.len() {
            self.index_decl(i as DeclId);
        }
        self.mod_by_name = self
            .modules
            .iter()
            .enumerate()
            .map(|(i, m)| (m.name.clone(), i as ModId))
            .collect();
    }

    fn index_decl(&mut self, i: DeclId) {
        let name = &self.decls[i as usize].name;
        match self.by_name.get(name) {
            None => {
                self.by_name.insert(name.clone(), i);
            }
            Some(&first) => self
                .homonyms
                .entry(name.clone())
                .or_insert_with(|| vec![first])
                .push(i),
        }
    }

    /// The declaration with this [key](Graph::key): a name, or
    /// `name@Module` for one of several declarations of a name. A bare
    /// name that several modules define gives the first.
    pub fn decl(&self, key: &str) -> Option<DeclId> {
        if let Some(&d) = self.by_name.get(key) {
            return Some(d);
        }
        let (name, module) = key.rsplit_once('@')?;
        let m = self.module(module)?;
        self.homonyms
            .get(name)?
            .iter()
            .copied()
            .find(|&d| self.decls[d as usize].module == Some(m))
    }

    /// Every declaration of a name.
    pub fn decls_named(&self, name: &str) -> Vec<DeclId> {
        match self.homonyms.get(name) {
            Some(v) => v.clone(),
            None => self.by_name.get(name).copied().into_iter().collect(),
        }
    }

    /// Names defined by more than one module, with their declarations.
    pub fn homonyms(&self) -> impl Iterator<Item = (&str, &[DeclId])> {
        self.homonyms
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_slice()))
    }

    /// A unique, stable key: the name, or `name@Module` when several
    /// modules define the name.
    pub fn key(&self, d: DeclId) -> std::borrow::Cow<'_, str> {
        let decl = &self.decls[d as usize];
        if self.homonyms.contains_key(&decl.name) {
            std::borrow::Cow::Owned(format!("{}@{}", decl.name, self.module_name(d)))
        } else {
            std::borrow::Cow::Borrowed(&decl.name)
        }
    }

    #[doc = "The owning module."]
    pub fn module(&self, name: &str) -> Option<ModId> {
        self.mod_by_name.get(name).copied()
    }

    /// Adds a declaration. Several declarations may share a name if their
    /// modules differ.
    pub fn add_decl(&mut self, d: Decl) -> DeclId {
        let i = self.decls.len() as DeclId;
        self.decls.push(d);
        self.index_decl(i);
        i
    }

    #[doc = "Return or compute add module from the supplied inputs."]
    pub fn add_module(&mut self, m: Module) -> ModId {
        if let Some(&i) = self.mod_by_name.get(&m.name) {
            return i;
        }
        let i = self.modules.len() as ModId;
        self.mod_by_name.insert(m.name.clone(), i);
        self.modules.push(m);
        i
    }

    /// Module name of a declaration, or `""` for externals.
    pub fn module_name(&self, d: DeclId) -> &str {
        self.decls[d as usize]
            .module
            .map_or("", |m| self.modules[m as usize].name.as_str())
    }

    /// Fills in `aux` and `parent` for every declaration ([`aux`]).
    pub fn classify_aux(&mut self) {
        aux::classify_all(self);
    }
}

/// The name with a `_private.<Module>.0.` prefix removed (Lean's
/// `privateToUserName`).
pub fn user_name(name: &str) -> &str {
    if let Some(rest) = name.strip_prefix("_private.")
        && let Some(i) = rest.find(".0.")
    {
        return &rest[i + 3..];
    }
    name
}

/// The first `depth` dot-separated components of a (user) name.
pub fn prefix(name: &str, depth: usize) -> &str {
    let mut end = 0;
    for (n, (i, _)) in name.match_indices('.').enumerate() {
        if n + 1 == depth {
            return &name[..i];
        }
        end = i;
    }
    let _ = end;
    name
}

//! The per-module extraction product: what the graph needs from a module,
//! independent of the Lean version and of the heap. This is what the cache
//! stores (`postcard`-encoded, keyed by content hash; see the README).

use crate::schema::{
    Error, Module,
    expr::Walker,
    layout::{ConstKind, Hints, Info, NameId},
};
use serde::{Deserialize, Serialize};

/// Declaration flags (bit set).
pub mod flag {
    #[doc = "Flag marking an unsafe declaration."]
    pub const UNSAFE: u16 = 1;
    #[doc = "Flag marking a partial definition."]
    pub const PARTIAL: u16 = 2;
    /// Registered with `@[instance]` (from the `instanceExt` entries).
    pub const INSTANCE: u16 = 4;
    /// `noncomputable` (from the `noncomputableExt` entries).
    pub const NONCOMPUTABLE: u16 = 8;
    /// A structure (from the `structureExt` entries).
    pub const STRUCTURE: u16 = 16;
    /// A class (from the `classExtension` entries).
    pub const CLASS: u16 = 32;
    /// An auxiliary recursor (`casesOn`, `recOn`, `brecOn`, `below`, …) or
    /// `noConfusion` construction (`auxRecExt`, `noConfusionExt`).
    pub const AUX_RECURSOR: u16 = 64;
    /// A matcher (`match_N`, from the match extension).
    pub const MATCHER: u16 = 128;
    /// A structure projection (`projectionFnInfoExt`).
    pub const PROJECTION: u16 = 256;
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[doc = "The import facts representation."]
pub struct ImportFacts {
    #[doc = "The owning module."]
    pub module: String,
    #[doc = "The import all recorded for this value."]
    pub import_all: bool,
    #[doc = "The is exported recorded for this value."]
    pub is_exported: bool,
    #[doc = "The is meta recorded for this value."]
    pub is_meta: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[doc = "The decl facts representation."]
pub struct DeclFacts {
    /// Index into [`ModuleFacts::names`].
    pub name: u32,
    #[doc = "The declaration or dependency kind."]
    pub kind: ConstKind,
    #[doc = "Declaration classification flags."]
    pub flags: u16,
    #[doc = "The level params recorded for this value."]
    pub level_params: u8,
    /// Constants mentioned in the type, sorted, as indices into `names`.
    pub type_refs: Vec<u32>,
    /// Constants mentioned in the value (definitions, theorems, opaques) or
    /// in the recursor rules' right-hand sides (recursors).
    pub value_refs: Vec<u32>,
    /// `lcm1` shape hashes (see [`crate::schema::expr`]); a recursor's value hash
    /// covers its rules' right-hand sides in order.
    pub type_hash: [u8; 32],
    /// The head constant of the type's conclusion (an instance's class).
    pub type_head: Option<u32>,
    #[doc = "The shape digest of the declaration value."]
    pub value_hash: Option<[u8; 32]>,
    /// Distinct expression nodes (DAG size) in the type and in the value.
    pub type_size: u32,
    #[doc = "Distinct expression nodes in the value."]
    pub value_size: u32,
    /// Tree sizes: nodes counted at every occurrence (saturating).
    pub type_tree: u64,
    #[doc = "Expression-tree size of the value, counting shared nodes repeatedly."]
    pub value_tree: u64,
    /// Depths, in nodes (0 when there is no value).
    pub type_depth: u32,
    #[doc = "Maximum expression depth of the value."]
    pub value_depth: u32,
    /// Constructors of an inductive; the inductive of a constructor or a
    /// recursor (the first of `all`).
    pub related: Vec<u32>,
    /// `ReducibilityHints`: -2 opaque, -1 abbrev, else the regular height.
    pub hints: Option<i64>,
}

/// A declaration's source range: lines are 1-based, columns are 0-based
/// codepoint offsets (Lean's `Position`), the end is exclusive.
#[derive(Copy, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Range {
    #[doc = "The decl recorded for this value."]
    pub decl: u32,
    #[doc = "The line recorded for this value."]
    pub line: u32,
    #[doc = "The col recorded for this value."]
    pub col: u32,
    #[doc = "The end line recorded for this value."]
    pub end_line: u32,
    #[doc = "The end col recorded for this value."]
    pub end_col: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[doc = "The module facts representation."]
pub struct ModuleFacts {
    #[doc = "The owning module."]
    pub module: String,
    #[doc = "The lean version recorded for this value."]
    pub lean_version: String,
    #[doc = "The is module recorded for this value."]
    pub is_module: bool,
    #[doc = "Direct module imports."]
    pub imports: Vec<ImportFacts>,
    #[doc = "The interned declaration and referenced names."]
    pub names: Vec<String>,
    #[doc = "Declarations in dense index order."]
    pub decls: Vec<DeclFacts>,
    /// Auxiliary code-generator names (`extraConstNames`).
    pub extra_const_names: Vec<u32>,
    /// Number of entries per environment extension.
    pub ext_entries: Vec<(String, u32)>,
    /// Structure parents: `(structure, [parent structures])`.
    pub parents: Vec<(u32, Vec<u32>)>,
    /// Modules used other than through declarations (`extraModUses`):
    /// notation, tactics, attributes.
    pub extra_mod_uses: Vec<String>,
    /// Source ranges (`declRangeExt`), see [`Range`].
    pub ranges: Vec<Range>,
    /// Distinct expression nodes over the whole module.
    pub expr_nodes: u64,
    /// Bytes over all parts.
    pub bytes: u64,
}

impl ModuleFacts {
    #[doc = "The Lean name."]
    pub fn name(&self, i: u32) -> &str {
        &self.names[i as usize]
    }
}

impl Module {
    /// Extracts the module's facts. `module` is its name (an `.olean` does
    /// not record its own name; it is the path below the search-path root).
    pub fn facts(&mut self, module: &str) -> Result<ModuleFacts, Error> {
        let Module { heap, names, data } = self;
        let heap = &*heap;
        let data = &*data;
        let mut walker = Walker::new();
        let mut expr_nodes = 0u64;
        let ext = crate::schema::entries::decode_known(heap, names, &data.entries)?;
        let mut decls = Vec::with_capacity(data.constants.len());
        for c in &data.constants {
            let d = decl_facts(heap, names, &mut walker, &ext, c, &mut expr_nodes).map_err(
                |e| match e {
                    Error::Layout { addr, why } => Error::Layout {
                        addr,
                        why: format!("in {}: {why}", names.get(c.name)),
                    },
                    e => e,
                },
            )?;
            decls.push(d);
        }
        Ok(ModuleFacts {
            module: module.to_owned(),
            lean_version: heap.parts[0].header.lean_version.clone(),
            is_module: data.is_module,
            imports: data
                .imports
                .iter()
                .map(|i| ImportFacts {
                    module: names.get(i.module).to_owned(),
                    import_all: i.import_all,
                    is_exported: i.is_exported,
                    is_meta: i.is_meta,
                })
                .collect(),
            extra_const_names: data.extra_const_names.iter().map(|n| n.0).collect(),
            ext_entries: data
                .entries
                .iter()
                .map(|(n, a)| {
                    let len = heap.array(*a).map(|it| it.len()).unwrap_or(0);
                    (names.get(*n).to_owned(), len as u32)
                })
                .collect(),
            parents: ext
                .parents
                .iter()
                .map(|(s, ps)| (s.0, ps.iter().map(|p| p.0).collect()))
                .collect(),
            extra_mod_uses: ext
                .extra_mod_uses
                .iter()
                .map(|n| names.get(*n).to_owned())
                .collect(),
            ranges: ext
                .ranges
                .iter()
                .map(|&(n, line, col, end_line, end_col)| Range {
                    decl: n.0,
                    line,
                    col,
                    end_line,
                    end_col,
                })
                .collect(),
            names: names.text.clone(),
            decls,
            expr_nodes,
            bytes: heap.size() as u64,
        })
    }
}

fn decl_facts(
    heap: &crate::schema::format::Heap,
    names: &mut crate::schema::layout::Names,
    walker: &mut Walker,
    ext: &crate::schema::entries::Known,
    c: &crate::schema::layout::Constant,
    expr_nodes: &mut u64,
) -> Result<DeclFacts, Error> {
    walker.begin(heap, &c.level_param_vals)?;
    let t = walker.walk(heap, names, c.ty)?;
    let type_head = walker.conclusion_head(heap, names, c.ty)?;
    let root =
        |d: &crate::schema::expr::Digest| crate::schema::expr::root_digest(c.level_params.len(), d);
    *expr_nodes += t.nodes as u64;
    let mut value_refs: Vec<NameId> = Vec::new();
    let mut value_hash = None;
    let mut value_size = 0u32;
    let (mut value_tree, mut value_depth) = (0u64, 0u32);
    if let Some(v) = c.value {
        let f = walker.walk(heap, names, v)?;
        *expr_nodes += f.nodes as u64;
        value_refs = f.consts;
        value_hash = Some(root(&f.hash));
        value_size = f.nodes as u32;
        value_tree = f.tree;
        value_depth = f.depth;
    }
    let mut related = Vec::new();
    let mut hints = None;
    match &c.info {
        Info::Recursor { rules, .. } => {
            let mut h = blake3::Hasher::new();
            for (_, _, rhs) in rules {
                let f = walker.walk(heap, names, *rhs)?;
                *expr_nodes += f.nodes as u64;
                value_refs.extend(f.consts);
                value_size += f.nodes as u32;
                value_tree = value_tree.saturating_add(f.tree);
                value_depth = value_depth.max(f.depth);
                h.update(&f.hash);
            }
            value_refs.sort();
            value_refs.dedup();
            if !rules.is_empty() {
                value_hash = Some(root(h.finalize().as_bytes()));
            }
            related.extend(c.all.first().copied());
        }
        Info::Inductive { ctors, .. } => related.extend(ctors.iter().copied()),
        Info::Constructor { induct, .. } => related.push(*induct),
        Info::Definition { hints: hh, .. } => {
            hints = Some(match hh {
                Hints::Opaque => -2,
                Hints::Abbrev => -1,
                Hints::Regular(n) => *n as i64,
            })
        }
        _ => {}
    }
    let mut flags = 0u16;
    if c.is_unsafe {
        flags |= flag::UNSAFE;
    }
    if c.is_partial() {
        flags |= flag::PARTIAL;
    }
    flags |= ext.flags_of(c.name);
    Ok(DeclFacts {
        name: c.name.0,
        kind: c.kind,
        flags,
        level_params: c.level_params.len().min(255) as u8,
        type_refs: t.consts.iter().map(|n| n.0).collect(),
        value_refs: value_refs.iter().map(|n| n.0).collect(),
        type_hash: root(&t.hash),
        type_head: type_head.map(|n| n.0),
        value_hash,
        type_size: t.nodes as u32,
        value_size,
        type_tree: t.tree,
        value_tree,
        type_depth: t.depth,
        value_depth,
        related: related.iter().map(|n| n.0).collect(),
        hints,
    })
}

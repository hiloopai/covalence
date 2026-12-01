//! Version-specific layouts of the Lean data types stored in `.olean` files:
//! `Name`, `Level`, `Expr`, `ConstantInfo`, `Import` and `ModuleData`.
//!
//! Everything that depends on the Lean version lives here. The layouts follow
//! Lean's data representation: object fields first, in declaration order,
//! then scalar fields by decreasing size (`u64`, `u32`, `u16`, `u8`), each
//! group in declaration order; enumerations without fields are boxed scalars
//! when they stand alone and `u8` scalars inside a constructor; `extends`
//! stores the parent as the first object field (`toConstantVal`). Sources, at
//! tag `v4.35.0-rc4`: `src/Lean/Environment.lean` (`ModuleData`),
//! `src/Lean/Setup.lean` (`Import`), `src/Lean/Declaration.lean`,
//! `src/Lean/Expr.lean`, `src/Lean/Level.lean`, `src/Init/Prelude.lean`
//! (`Name`).
//!
//! To support another Lean version: check those definitions at its tag, add
//! the version to [`SUPPORTED_LEAN_VERSIONS`] (or a sibling module when a
//! layout changed), and run the cross-check test (`tests/crosscheck.rs`).

use crate::schema::{
    Error,
    format::{Header, Heap},
    object::{Nat, Val},
};
use rustc_hash::FxHashMap as HashMap;
use std::path::Path;

/// Lean versions whose layouts this decoder supports. Other versions are rejected.
pub const SUPPORTED_LEAN_VERSIONS: &[&str] = &["4.35.0-rc4"];

#[doc = "Reject producer versions outside the configured layout profile."]
pub fn check_lean_version(header: &Header, path: &Path) -> Result<(), Error> {
    if SUPPORTED_LEAN_VERSIONS.contains(&header.lean_version.as_str()) {
        return Ok(());
    }
    Err(Error::UnsupportedVersion {
        path: path.to_path_buf(),
        found: format!("Lean {} ({})", header.lean_version, header.githash),
        supported: SUPPORTED_LEAN_VERSIONS.join(", "),
    })
}

/// An interned name: an index into [`Names`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NameId(pub u32);

/// The names of one module, interned by object address and by text.
#[derive(Default)]
pub struct Names {
    #[doc = "Interned name strings in index order."]
    pub text: Vec<String>,
    by_text: HashMap<String, NameId>,
    by_addr: HashMap<u64, NameId>,
}

impl Names {
    #[doc = "Look up an entry by its dense index."]
    pub fn get(&self, id: NameId) -> &str {
        &self.text[id.0 as usize]
    }

    #[doc = "Return the number of entries."]
    pub fn len(&self) -> usize {
        self.text.len()
    }

    #[doc = "Whether there are no entries."]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    #[doc = "Intern a name and return its dense index."]
    pub fn intern(&mut self, s: &str) -> NameId {
        if let Some(&id) = self.by_text.get(s) {
            return id;
        }
        let id = NameId(self.text.len() as u32);
        self.text.push(s.to_owned());
        self.by_text.insert(s.to_owned(), id);
        id
    }

    /// Decodes a `Name` (`anonymous` = box 0, `str p s` = ctor 1 [p, s] + hash,
    /// `num p n` = ctor 2 [p, n] + hash), rendered with `.` separators and no
    /// escaping (Lean's `Name.toString (escape := false)`).
    pub fn decode(&mut self, heap: &Heap, v: Val) -> Result<NameId, Error> {
        if let Some(&id) = self.by_addr.get(&v.0) {
            return Ok(id);
        }
        let text = self.render(heap, v)?;
        let id = self.intern(&text);
        if !v.is_scalar() {
            self.by_addr.insert(v.0, id);
        }
        Ok(id)
    }

    fn render(&mut self, heap: &Heap, v: Val) -> Result<String, Error> {
        if v.unbox() == Some(0) {
            return Ok("[anonymous]".into());
        }
        // Collect components iteratively (names can be long).
        let mut comps: Vec<String> = Vec::new();
        let mut cur = v;
        let mut prefix: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        while !cur.is_scalar() {
            if !seen.insert(cur.0) {
                return Err(Error::layout(cur.0, "cyclic Name"));
            }
            if let Some(&id) = self.by_addr.get(&cur.0) {
                prefix = Some(self.get(id).to_owned());
                break;
            }
            let o = heap.ctor(cur, "Name")?;
            match (o.tag(), o.num_objs()) {
                (1, 2) => comps.push(heap.string(o.field(1)?)?.to_owned()),
                (2, 2) => comps.push(heap.nat(o.field(1)?)?.to_string()),
                _ => return Err(Error::layout(cur.0, "expected Name.str or Name.num")),
            }
            cur = o.field(0)?;
        }
        if prefix.is_none() && cur.unbox() != Some(0) {
            return Err(Error::layout(cur.0, "expected Name.anonymous"));
        }
        let mut s = prefix.unwrap_or_default();
        for c in comps.iter().rev() {
            if !s.is_empty() {
                s.push('.');
            }
            s.push_str(c);
        }
        Ok(s)
    }
}

/// `Expr` constructor tags.
pub mod expr_tag {
    #[doc = "The bvar tag or flag."]
    pub const BVAR: u8 = 0;
    #[doc = "The fvar tag or flag."]
    pub const FVAR: u8 = 1;
    #[doc = "The mvar tag or flag."]
    pub const MVAR: u8 = 2;
    #[doc = "The sort tag or flag."]
    pub const SORT: u8 = 3;
    #[doc = "The const tag or flag."]
    pub const CONST: u8 = 4;
    #[doc = "The app tag or flag."]
    pub const APP: u8 = 5;
    #[doc = "The lam tag or flag."]
    pub const LAM: u8 = 6;
    #[doc = "The forall tag or flag."]
    pub const FORALL: u8 = 7;
    #[doc = "The let tag or flag."]
    pub const LET: u8 = 8;
    #[doc = "The lit tag or flag."]
    pub const LIT: u8 = 9;
    #[doc = "The mdata tag or flag."]
    pub const MDATA: u8 = 10;
    #[doc = "The proj tag or flag."]
    pub const PROJ: u8 = 11;
}

/// `Level` constructor tags.
pub mod level_tag {
    #[doc = "The zero tag or flag."]
    pub const ZERO: u8 = 0;
    #[doc = "The succ tag or flag."]
    pub const SUCC: u8 = 1;
    #[doc = "The max tag or flag."]
    pub const MAX: u8 = 2;
    #[doc = "The imax tag or flag."]
    pub const IMAX: u8 = 3;
    #[doc = "The param tag or flag."]
    pub const PARAM: u8 = 4;
    #[doc = "The mvar tag or flag."]
    pub const MVAR: u8 = 5;
}

/// The object fields of each `Expr` constructor that are themselves `Expr`s.
#[inline]
pub fn expr_children(tag: u8) -> &'static [usize] {
    match tag {
        expr_tag::APP => &[0, 1],
        expr_tag::LAM | expr_tag::FORALL => &[1, 2],
        expr_tag::LET => &[1, 2, 3],
        expr_tag::MDATA => &[1],
        expr_tag::PROJ => &[2],
        _ => &[],
    }
}

/// Number of object fields of each `Expr` constructor (each also has a
/// `u64` `Expr.Data` cache, and binders a `u8` `BinderInfo`).
#[inline]
pub fn expr_num_objs(tag: u8) -> Option<usize> {
    Some(match tag {
        expr_tag::BVAR | expr_tag::FVAR | expr_tag::MVAR | expr_tag::SORT | expr_tag::LIT => 1,
        expr_tag::CONST | expr_tag::APP | expr_tag::MDATA => 2,
        expr_tag::LAM | expr_tag::FORALL | expr_tag::PROJ => 3,
        expr_tag::LET => 4,
        _ => return None,
    })
}

/// The kind of a constant (`ConstantInfo` constructor).
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum ConstKind {
    #[doc = "An axiom declaration."]
    Axiom,
    #[doc = "The definition case."]
    Definition,
    #[doc = "A theorem declaration."]
    Theorem,
    #[doc = "An opaque declaration."]
    Opaque,
    #[doc = "A quotient primitive declaration."]
    Quot,
    #[doc = "An inductive type declaration."]
    Inductive,
    #[doc = "The constructor case."]
    Constructor,
    #[doc = "An inductive recursor declaration."]
    Recursor,
}

impl ConstKind {
    #[doc = "Return the stable textual name."]
    pub fn as_str(self) -> &'static str {
        match self {
            ConstKind::Axiom => "axiom",
            ConstKind::Definition => "def",
            ConstKind::Theorem => "theorem",
            ConstKind::Opaque => "opaque",
            ConstKind::Quot => "quot",
            ConstKind::Inductive => "inductive",
            ConstKind::Constructor => "ctor",
            ConstKind::Recursor => "recursor",
        }
    }

    #[doc = "Return or compute from tag from the supplied inputs."]
    pub fn from_tag(tag: u8) -> Option<ConstKind> {
        Some(match tag {
            0 => ConstKind::Axiom,
            1 => ConstKind::Definition,
            2 => ConstKind::Theorem,
            3 => ConstKind::Opaque,
            4 => ConstKind::Quot,
            5 => ConstKind::Inductive,
            6 => ConstKind::Constructor,
            7 => ConstKind::Recursor,
            _ => return None,
        })
    }
}

/// `DefinitionSafety`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Safety {
    #[doc = "The unsafe case."]
    Unsafe,
    #[doc = "The safe case."]
    Safe,
    #[doc = "The partial case."]
    Partial,
}

/// `ReducibilityHints`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Hints {
    #[doc = "An opaque declaration."]
    Opaque,
    #[doc = "The abbrev case."]
    Abbrev,
    #[doc = "The regular case."]
    Regular(u32),
}

/// Kind-specific data of a constant.
#[derive(Clone, Debug)]
pub enum Info {
    #[doc = "An axiom declaration."]
    Axiom,
    #[doc = "The definition case."]
    Definition {
        #[doc = "The hints recorded for this value."]
        hints: Hints,
        #[doc = "The safety recorded for this value."]
        safety: Safety,
    },
    #[doc = "A theorem declaration."]
    Theorem,
    #[doc = "An opaque declaration."]
    Opaque,
    #[doc = "A quotient primitive declaration."]
    Quot {
        #[doc = "The declaration or dependency kind."]
        kind: u8,
    },
    #[doc = "An inductive type declaration."]
    Inductive {
        #[doc = "The num params recorded for this value."]
        num_params: u64,
        #[doc = "The num indices recorded for this value."]
        num_indices: u64,
        #[doc = "The ctors recorded for this value."]
        ctors: Vec<NameId>,
        #[doc = "The num nested recorded for this value."]
        num_nested: u64,
        #[doc = "The is rec recorded for this value."]
        is_rec: bool,
        #[doc = "The is reflexive recorded for this value."]
        is_reflexive: bool,
    },
    #[doc = "The constructor case."]
    Constructor {
        #[doc = "The induct recorded for this value."]
        induct: NameId,
        #[doc = "The cidx recorded for this value."]
        cidx: u64,
        #[doc = "The num params recorded for this value."]
        num_params: u64,
        #[doc = "The num fields recorded for this value."]
        num_fields: u64,
    },
    #[doc = "An inductive recursor declaration."]
    Recursor {
        #[doc = "The num params recorded for this value."]
        num_params: u64,
        #[doc = "The num indices recorded for this value."]
        num_indices: u64,
        #[doc = "The num motives recorded for this value."]
        num_motives: u64,
        #[doc = "The num minors recorded for this value."]
        num_minors: u64,
        /// `(ctor, nfields, rhs)` per rule.
        rules: Vec<(NameId, u64, Val)>,
        #[doc = "The k recorded for this value."]
        k: bool,
    },
}

/// One `ConstantInfo`, with its expressions left in the heap.
#[derive(Clone, Debug)]
pub struct Constant {
    #[doc = "The Lean name."]
    pub name: NameId,
    #[doc = "The declaration or dependency kind."]
    pub kind: ConstKind,
    #[doc = "The level params recorded for this value."]
    pub level_params: Vec<NameId>,
    /// The `levelParams` name objects (for hashing).
    pub level_param_vals: Vec<Val>,
    #[doc = "The ty recorded for this value."]
    pub ty: Val,
    /// The body of a definition, theorem or opaque constant.
    pub value: Option<Val>,
    #[doc = "The is unsafe recorded for this value."]
    pub is_unsafe: bool,
    /// The mutual block (`all`), where the kind has one.
    pub all: Vec<NameId>,
    #[doc = "The info recorded for this value."]
    pub info: Info,
}

impl Constant {
    #[doc = "Return or compute is partial from the supplied inputs."]
    pub fn is_partial(&self) -> bool {
        matches!(
            self.info,
            Info::Definition {
                safety: Safety::Partial,
                ..
            }
        )
    }
}

/// `Import`: a module name and three flags. Imports are by name only; the
/// file is found on the search path at load time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Import {
    #[doc = "The owning module."]
    pub module: NameId,
    /// `import all`.
    pub import_all: bool,
    /// `public import` (re-exported).
    pub is_exported: bool,
    /// `meta import`.
    pub is_meta: bool,
}

/// `ModuleData`, the root object of every `.olean` part.
pub struct ModuleData {
    #[doc = "The is module recorded for this value."]
    pub is_module: bool,
    #[doc = "Direct module imports."]
    pub imports: Vec<Import>,
    #[doc = "The constants recorded for this value."]
    pub constants: Vec<Constant>,
    #[doc = "The extra const names recorded for this value."]
    pub extra_const_names: Vec<NameId>,
    /// Environment-extension entries: extension name and the `Array` of entries.
    pub entries: Vec<(NameId, Val)>,
}

/// `ModuleData`: ctor 0, objects [imports, constNames, constants,
/// extraConstNames, entries], scalar u8 isModule.
pub fn decode_module(heap: &Heap, names: &mut Names, root: Val) -> Result<ModuleData, Error> {
    let o = heap.ctor(root, "ModuleData")?;
    o.expect(0, 5, "ModuleData")?;
    let is_module = o.scalar_u8(0)? != 0;
    let mut imports = Vec::new();
    for v in heap.array(o.field(0)?)? {
        let i = heap.ctor(v, "Import")?;
        i.expect(0, 1, "Import")?;
        imports.push(Import {
            module: names.decode(heap, i.field(0)?)?,
            import_all: i.scalar_u8(0)? != 0,
            is_exported: i.scalar_u8(1)? != 0,
            is_meta: i.scalar_u8(2)? != 0,
        });
    }
    let mut constants = Vec::new();
    for v in heap.array(o.field(2)?)? {
        constants.push(decode_constant(heap, names, v)?);
    }
    let mut extra_const_names = Vec::new();
    for v in heap.array(o.field(3)?)? {
        extra_const_names.push(names.decode(heap, v)?);
    }
    let mut entries = Vec::new();
    for v in heap.array(o.field(4)?)? {
        let p = heap.ctor(v, "Prod")?;
        p.expect(0, 2, "Name × Array EnvExtensionEntry")?;
        entries.push((names.decode(heap, p.field(0)?)?, p.field(1)?));
    }
    Ok(ModuleData {
        is_module,
        imports,
        constants,
        extra_const_names,
        entries,
    })
}

fn names_list(heap: &Heap, names: &mut Names, v: Val) -> Result<Vec<NameId>, Error> {
    heap.list(v)?
        .into_iter()
        .map(|n| names.decode(heap, n))
        .collect()
}

fn small(heap: &Heap, v: Val) -> Result<u64, Error> {
    match heap.nat(v)? {
        Nat::Small(n) => Ok(n),
        Nat::Big(_) => Err(Error::layout(v.0, "unexpectedly large Nat")),
    }
}

/// `ConstantInfo`: `ctor k [val]`; each `*Val` has `toConstantVal`
/// (ctor 0 [name, levelParams, type]) as its first object field.
pub fn decode_constant(heap: &Heap, names: &mut Names, v: Val) -> Result<Constant, Error> {
    let ci = heap.ctor(v, "ConstantInfo")?;
    let kind = ConstKind::from_tag(ci.tag())
        .ok_or_else(|| Error::layout(v.0, format!("ConstantInfo tag {}", ci.tag())))?;
    ci.expect(ci.tag(), 1, "ConstantInfo")?;
    let val = heap.ctor(ci.field(0)?, "ConstantInfo value")?;
    let cv = heap.ctor(val.field(0)?, "ConstantVal")?;
    cv.expect(0, 3, "ConstantVal")?;
    let name = names.decode(heap, cv.field(0)?)?;
    let level_param_vals = heap.list(cv.field(1)?)?;
    let level_params = level_param_vals
        .iter()
        .map(|n| names.decode(heap, *n))
        .collect::<Result<_, _>>()?;
    let ty = cv.field(2)?;
    let mut c = Constant {
        name,
        kind,
        level_params,
        level_param_vals,
        ty,
        value: None,
        is_unsafe: false,
        all: Vec::new(),
        info: Info::Axiom,
    };
    let what = kind.as_str();
    match kind {
        ConstKind::Axiom => {
            val.expect(0, 1, what)?;
            c.is_unsafe = val.scalar_u8(0)? != 0;
        }
        ConstKind::Definition => {
            // [cv, value, hints, all] + u8 safety
            val.expect(0, 4, what)?;
            c.value = Some(val.field(1)?);
            let h = val.field(2)?;
            let hints = match h.unbox() {
                Some(0) => Hints::Opaque,
                Some(1) => Hints::Abbrev,
                Some(n) => return Err(Error::layout(h.0, format!("ReducibilityHints box {n}"))),
                None => {
                    let r = heap.ctor(h, "ReducibilityHints.regular")?;
                    r.expect(2, 0, "ReducibilityHints.regular")?;
                    Hints::Regular(r.scalar_u32(0)?)
                }
            };
            c.all = names_list(heap, names, val.field(3)?)?;
            let safety = match val.scalar_u8(0)? {
                0 => Safety::Unsafe,
                1 => Safety::Safe,
                2 => Safety::Partial,
                n => return Err(Error::layout(v.0, format!("DefinitionSafety {n}"))),
            };
            c.is_unsafe = safety == Safety::Unsafe;
            c.info = Info::Definition { hints, safety };
        }
        ConstKind::Theorem => {
            val.expect(0, 3, what)?;
            c.value = Some(val.field(1)?);
            c.all = names_list(heap, names, val.field(2)?)?;
            c.info = Info::Theorem;
        }
        ConstKind::Opaque => {
            val.expect(0, 3, what)?;
            c.value = Some(val.field(1)?);
            c.all = names_list(heap, names, val.field(2)?)?;
            c.is_unsafe = val.scalar_u8(0)? != 0;
            c.info = Info::Opaque;
        }
        ConstKind::Quot => {
            val.expect(0, 1, what)?;
            c.info = Info::Quot {
                kind: val.scalar_u8(0)?,
            };
        }
        ConstKind::Inductive => {
            // [cv, numParams, numIndices, all, ctors, numNested] + u8 isRec, isUnsafe, isReflexive
            val.expect(0, 6, what)?;
            c.all = names_list(heap, names, val.field(3)?)?;
            c.is_unsafe = val.scalar_u8(1)? != 0;
            c.info = Info::Inductive {
                num_params: small(heap, val.field(1)?)?,
                num_indices: small(heap, val.field(2)?)?,
                ctors: names_list(heap, names, val.field(4)?)?,
                num_nested: small(heap, val.field(5)?)?,
                is_rec: val.scalar_u8(0)? != 0,
                is_reflexive: val.scalar_u8(2)? != 0,
            };
        }
        ConstKind::Constructor => {
            // [cv, induct, cidx, numParams, numFields] + u8 isUnsafe
            val.expect(0, 5, what)?;
            c.is_unsafe = val.scalar_u8(0)? != 0;
            c.info = Info::Constructor {
                induct: names.decode(heap, val.field(1)?)?,
                cidx: small(heap, val.field(2)?)?,
                num_params: small(heap, val.field(3)?)?,
                num_fields: small(heap, val.field(4)?)?,
            };
        }
        ConstKind::Recursor => {
            // [cv, all, numParams, numIndices, numMotives, numMinors, rules] + u8 k, isUnsafe
            val.expect(0, 7, what)?;
            c.all = names_list(heap, names, val.field(1)?)?;
            let mut rules = Vec::new();
            for r in heap.list(val.field(6)?)? {
                let r = heap.ctor(r, "RecursorRule")?;
                r.expect(0, 3, "RecursorRule")?;
                rules.push((
                    names.decode(heap, r.field(0)?)?,
                    small(heap, r.field(1)?)?,
                    r.field(2)?,
                ));
            }
            c.is_unsafe = val.scalar_u8(1)? != 0;
            c.info = Info::Recursor {
                num_params: small(heap, val.field(2)?)?,
                num_indices: small(heap, val.field(3)?)?,
                num_motives: small(heap, val.field(4)?)?,
                num_minors: small(heap, val.field(5)?)?,
                rules,
                k: val.scalar_u8(0)? != 0,
            };
        }
    }
    Ok(c)
}

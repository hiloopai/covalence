//! Name mangling (lane c owns changes; the module-path scheme below is fixed by the design).
//!
//! * **Module paths.** `ontologies/<seg>/…/<file>.clif` becomes
//!   `Silmaril.Ontology.Colore.Generated.<Emitter>.<Seg'>.….<File'>` (file
//!   `Silmaril/Ontology/Colore/Generated/<Emitter>/…`), where each segment is converted to
//!   UpperCamelCase on `_`, `-`, `.`, and space boundaries (`allen_hayes` → `AllenHayes`,
//!   `standard-units` → `StandardUnits`), a leading digit gets the prefix `X`
//!   (`20180911 archive` → `X20180911Archive`), and a segment that collides with a Lean keyword
//!   or a sibling after conversion gets a numeric suffix (reported, never silent).
//! * **Symbols** (shallow emitter): a CL name becomes a Lean identifier in «guillemets» when it
//!   is not already a valid identifier or is a keyword; a name used at several roles or arities
//!   gets the suffix `_<arity>` for every non-unique use (`leq` at arities 2 and 3 →
//!   `leq_2`, `leq_3`). See `symbols.rs`.
//! * **Axioms**: `ax<n>` in text order (1-based), with the CLIF source line in the docstring.

/// The root of the generated modules: part of the main library (`Silmaril.*` glob in
/// `lakefile.toml`), next to the handwritten proofs in `Silmaril/Ontology/Colore/`
/// (docs/CommonLogic.md, "Build cost").
pub const LIB_ROOT: &str = "Silmaril.Ontology.Colore.Generated";

/// The Lean module name for a COLORE path and an emitter subtree (`"Deep"` or `"Shallow"`).
pub fn module_name(path: &str, emitter: &str) -> Option<String> {
    let rest = path.strip_prefix("ontologies/")?.strip_suffix(".clif")?;
    let mut parts = vec![LIB_ROOT.to_string(), emitter.into()];
    for seg in rest.split('/') {
        parts.push(segment(seg)?);
    }
    Some(parts.join("."))
}

/// Module names for a set of paths, with collisions resolved: when two paths map to the same
/// module name up to ASCII case (`owltime_instants.clif` and `owltime_instant_s.clif` both give
/// `…OwltimeInstants`, which clash on case-insensitive file systems), the later path (in sorted
/// order) gets a numeric suffix on its last segment (`OwltimeInstantS2`). Paths without a module
/// name are omitted.
pub fn module_names<'a>(
    paths: impl Iterator<Item = &'a String>,
    emitter: &str,
) -> std::collections::BTreeMap<String, String> {
    let mut taken = std::collections::BTreeSet::new();
    let mut out = std::collections::BTreeMap::new();
    for p in paths {
        let Some(base) = module_name(p, emitter) else {
            continue;
        };
        let mut m = base.clone();
        let mut k = 1;
        while !taken.insert(m.to_lowercase()) {
            k += 1;
            m = format!("{base}{k}");
        }
        out.insert(p.clone(), m);
    }
    out
}

/// The repository path of a generated Lean module (the main library's `srcDir` is the
/// repository root).
pub fn module_path(module: &str) -> String {
    format!("{}.lean", module.replace('.', "/"))
}

/// UpperCamelCase conversion of one path segment.
pub fn segment(seg: &str) -> Option<String> {
    let mut out = String::new();
    for word in seg.split(['_', '-', '.', ' ']).filter(|w| !w.is_empty()) {
        let mut chars = word.chars();
        let first = chars.next()?;
        if !first.is_ascii_alphanumeric() {
            return None;
        }
        out.extend(first.to_uppercase());
        for c in chars {
            if !c.is_ascii_alphanumeric() {
                return None;
            }
            out.push(c);
        }
    }
    if out.is_empty() {
        return None;
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, 'X');
    }
    Some(out)
}

/// Lean keywords and reserved tokens that cannot be plain identifiers (a generous list: putting
/// a non-keyword in guillemets is harmless).
const KEYWORDS: &[&str] = &[
    "abbrev",
    "at",
    "attribute",
    "axiom",
    "break",
    "by",
    "calc",
    "catch",
    "class",
    "continue",
    "decreasing_by",
    "def",
    "deriving",
    "do",
    "else",
    "end",
    "example",
    "exists",
    "export",
    "extends",
    "finally",
    "for",
    "forall",
    "from",
    "fun",
    "have",
    "if",
    "import",
    "in",
    "include",
    "inductive",
    "infix",
    "infixl",
    "infixr",
    "instance",
    "let",
    "local",
    "macro",
    "match",
    "meta",
    "module",
    "mut",
    "mutual",
    "namespace",
    "noncomputable",
    "nomatch",
    "nofun",
    "notation",
    "omit",
    "opaque",
    "open",
    "partial",
    "postfix",
    "prefix",
    "private",
    "protected",
    "public",
    "rec",
    "return",
    "scoped",
    "section",
    "set_option",
    "show",
    "sorry",
    "structure",
    "suffices",
    "syntax",
    "termination_by",
    "then",
    "theorem",
    "this",
    "try",
    "universe",
    "unless",
    "unsafe",
    "variable",
    "where",
    "with",
    "Prop",
    "Sort",
    "Type",
    "λ",
    "Π",
    "Σ",
    "∀",
    "∃",
    "_",
];

/// Whether `s` is a plain (ASCII) Lean identifier component that is not a keyword.
pub fn is_plain_ident(s: &str) -> bool {
    let mut cs = s.chars();
    let Some(first) = cs.next() else { return false };
    (first.is_ascii_alphabetic() || first == '_')
        && cs.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '\'')
        && !KEYWORDS.contains(&s)
}

/// A Lean identifier for a CL name: as is when valid, otherwise in guillemets. Characters that
/// cannot occur inside guillemets (`«`, `»`, control characters, newlines) are replaced by
/// `_u<hex>_`; the result is injective on names that do not themselves contain `_u`.
pub fn ident(name: &str) -> String {
    if is_plain_ident(name) {
        return name.to_string();
    }
    let mut inner = String::new();
    for c in name.chars() {
        if c == '«' || c == '»' || c.is_control() {
            inner.push_str(&format!("_u{:x}_", c as u32));
        } else {
            inner.push(c);
        }
    }
    if inner.is_empty() {
        inner.push_str("_empty_");
    }
    format!("«{inner}»")
}

/// The axiom and parent-projection tag of a COLORE path:
/// `ontologies/orderings/linear_ordering.clif` → `orderings_linear_ordering`.
pub fn path_tag(path: &str) -> String {
    let rest = path.strip_prefix("ontologies/").unwrap_or(path);
    let rest = rest.strip_suffix(".clif").unwrap_or(rest);
    let mut out = String::new();
    for c in rest.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, 'x');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_names() {
        assert_eq!(
            module_name("ontologies/interval_meeting/allen_hayes.clif", "Shallow").as_deref(),
            Some("Silmaril.Ontology.Colore.Generated.Shallow.IntervalMeeting.AllenHayes")
        );
        assert_eq!(
            module_name("ontologies/most/archive/20180911 archive/x.clif", "Deep").as_deref(),
            Some("Silmaril.Ontology.Colore.Generated.Deep.Most.Archive.X20180911Archive.X")
        );
        assert_eq!(
            module_path("Silmaril.Ontology.Colore.Generated.Shallow.Between.Sholander"),
            "Silmaril/Ontology/Colore/Generated/Shallow/Between/Sholander.lean"
        );
    }

    #[test]
    fn idents() {
        assert_eq!(ident("leq"), "leq");
        assert_eq!(ident("Leq_2'"), "Leq_2'");
        assert_eq!(ident("in"), "«in»");
        assert_eq!(ident("part-of"), "«part-of»");
        assert_eq!(ident("time interval"), "«time interval»");
        assert_eq!(ident("1"), "«1»");
        assert_eq!(ident("a»b"), "«a_ubb_b»");
        assert_eq!(
            path_tag("ontologies/orderings/linear_ordering.clif"),
            "orderings_linear_ordering"
        );
        assert_eq!(
            path_tag("ontologies/most/archive/20180911 archive/x.clif"),
            "most_archive_20180911_archive_x"
        );
    }
}

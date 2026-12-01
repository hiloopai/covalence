//! A declaration outline of one Lean file, from its text alone.
//!
//! Top-level commands start in column 0. Each declaration is qualified by the
//! enclosing `namespace` stack and measured: signature lines (up to the first
//! `:=`, `where` or match arm) and body lines. A theorem is *movable* when no
//! later non-theorem declaration in the same file mentions its name: then it
//! can leave the file for a `Thms` or `Proofs` module without breaking the
//! definitions it sits between. This is an estimate (a `simp` set used by a
//! `decreasing_by` is invisible to it); building the split file is the check.

use regex::Regex;
use std::{collections::HashSet, sync::LazyLock};

#[derive(Clone, Copy, PartialEq, Eq)]
#[doc = "The kind representation."]
pub enum Kind {
    #[doc = "A theorem declaration."]
    Theorem,
    #[doc = "A definition declaration."]
    Def,
    #[doc = "The type case."]
    Type,
    #[doc = "The instance case."]
    Instance,
    #[doc = "An axiom declaration."]
    Axiom,
    #[doc = "The example case."]
    Example,
}

impl Kind {
    #[doc = "The Lean name."]
    pub fn name(self) -> &'static str {
        match self {
            Self::Theorem => "theorem",
            Self::Def => "def",
            Self::Type => "type",
            Self::Instance => "instance",
            Self::Axiom => "axiom",
            Self::Example => "example",
        }
    }
}

#[doc = "The decl representation."]
pub struct Decl {
    #[doc = "The declaration or dependency kind."]
    pub kind: Kind,
    /// Qualified by the namespace stack; empty for anonymous instances.
    pub name: String,
    /// 1-based first line, including attributes and modifiers.
    pub line: usize,
    #[doc = "The lines recorded for this value."]
    pub lines: usize,
    #[doc = "The signature lines recorded for this value."]
    pub signature_lines: usize,
    #[doc = "The private recorded for this value."]
    pub private: bool,
    #[doc = "The tactic recorded for this value."]
    pub tactic: bool,
    #[doc = "The doc recorded for this value."]
    pub doc: bool,
    /// For theorems: no later non-theorem declaration in the file mentions it.
    pub movable: bool,
    /// For theorems: no non-theorem declaration in any file mentions it (set by the caller).
    pub free: bool,
}

#[doc = "The outline representation."]
pub struct Outline {
    #[doc = "Declarations in dense index order."]
    pub decls: Vec<Decl>,
    /// Identifiers mentioned by the file's definitions, instances and types.
    pub def_idents: HashSet<String>,
}

const MODIFIERS: &[&str] = &[
    "private",
    "protected",
    "noncomputable",
    "partial",
    "unsafe",
    "public",
    "nonrec",
    "scoped",
    "local",
    "meta",
];

/// First tokens that start a new top-level command in column 0.
const COMMANDS: &[&str] = &[
    "theorem",
    "lemma",
    "def",
    "abbrev",
    "opaque",
    "structure",
    "inductive",
    "class",
    "instance",
    "axiom",
    "example",
    "namespace",
    "section",
    "end",
    "open",
    "variable",
    "universe",
    "set_option",
    "attribute",
    "macro",
    "macro_rules",
    "syntax",
    "elab",
    "elab_rules",
    "notation",
    "infix",
    "infixl",
    "infixr",
    "prefix",
    "postfix",
    "mutual",
    "export",
    "initialize",
    "builtin_initialize",
    "declare_syntax_cat",
    "add_decl_doc",
    "omit",
    "include",
    "deriving",
    "module",
    "import",
    "private",
    "protected",
    "noncomputable",
    "partial",
    "unsafe",
    "public",
    "nonrec",
    "scoped",
    "local",
    "meta",
    "run_cmd",
    "assert_not_exists",
    "irreducible_def",
    "register_simp_attr",
];

static ARM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n[ \t]*\|").expect("valid regex"));
static IDENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}_][\p{L}\p{N}_'!?₀-₉]*").expect("valid regex"));

fn starts_command(line: &str) -> bool {
    let Some(first) = line.chars().next() else {
        return false;
    };
    if first.is_whitespace() {
        return false;
    }
    if line.starts_with("@[") || line.starts_with('#') {
        return true;
    }
    let token = line
        .split(|c: char| c.is_whitespace() || c == '(' || c == '[')
        .next()
        .unwrap_or("");
    COMMANDS.contains(&token)
}

/// Parses the stripped source (comments and strings blanked, newlines kept);
/// `original` is the unstripped text, for docstrings.
pub fn outline(code: &str, original: &str) -> Outline {
    let lines: Vec<&str> = code.lines().collect();
    let raw: Vec<&str> = original.lines().collect();
    // A command starts in column 0; attribute-only lines join the command below.
    let mut starts: Vec<usize> = Vec::new();
    let mut attributes_only = false;
    for (i, line) in lines.iter().enumerate() {
        if !starts_command(line) {
            continue;
        }
        if !attributes_only {
            starts.push(i);
        }
        let trimmed = line.trim_end();
        attributes_only = trimmed.starts_with("@[") && trimmed.ends_with(']');
    }
    let mut namespaces: Vec<usize> = Vec::new();
    let mut path: Vec<String> = Vec::new();
    let mut decls = Vec::new();
    let mut idents: Vec<HashSet<String>> = Vec::new();
    for (k, &start) in starts.iter().enumerate() {
        let end = starts.get(k + 1).copied().unwrap_or(lines.len());
        let text = lines[start..end].join("\n");
        let mut tokens = text.split_whitespace().peekable();
        // Attributes may span several tokens: skip balanced `@[ … ]` groups.
        let mut private = false;
        let mut head = None;
        while let Some(token) = tokens.next() {
            if token.starts_with("@[") {
                let mut depth: i32 = 0;
                let mut t = token;
                loop {
                    depth += t.matches('[').count() as i32 - t.matches(']').count() as i32;
                    if depth <= 0 {
                        break;
                    }
                    match tokens.next() {
                        Some(next) => t = next,
                        None => break,
                    }
                }
                continue;
            }
            if MODIFIERS.contains(&token) {
                private |= token == "private";
                continue;
            }
            head = Some(token);
            break;
        }
        let Some(head) = head else { continue };
        match head {
            "namespace" => {
                let parts: Vec<String> = tokens
                    .next()
                    .unwrap_or("")
                    .split('.')
                    .map(str::to_owned)
                    .collect();
                namespaces.push(parts.len());
                path.extend(parts);
                continue;
            }
            "section" | "mutual" => {
                namespaces.push(0);
                continue;
            }
            "end" => {
                if let Some(n) = namespaces.pop() {
                    path.truncate(path.len().saturating_sub(n));
                }
                continue;
            }
            _ => {}
        }
        let kind = match head {
            "theorem" | "lemma" => Kind::Theorem,
            "def" | "abbrev" | "opaque" | "irreducible_def" => Kind::Def,
            "structure" | "inductive" | "class" => Kind::Type,
            "instance" => Kind::Instance,
            "axiom" => Kind::Axiom,
            "example" => Kind::Example,
            _ => continue,
        };
        // `class inductive` / `class abbrev`: the next token is the name either way.
        let mut name_token = tokens.next().unwrap_or("");
        if kind == Kind::Type && ["inductive", "abbrev"].contains(&name_token) {
            name_token = tokens.next().unwrap_or("");
        }
        let anonymous = matches!(kind, Kind::Example)
            || (kind == Kind::Instance
                && (name_token.is_empty()
                    || name_token.starts_with([':', '(', '{', '[', '⦃'])
                    || name_token.starts_with("priority")));
        let name = if anonymous {
            String::new()
        } else {
            let bare = name_token.trim_end_matches([':', '(', '{', '[']);
            match bare.strip_prefix("_root_.") {
                Some(rooted) => rooted.to_owned(),
                None if path.is_empty() => bare.to_owned(),
                None => format!("{}.{bare}", path.join(".")),
            }
        };
        let body_start = [
            text.find(":="),
            text.find(" where"),
            ARM.find(&text).map(|m| m.start()),
        ]
        .into_iter()
        .flatten()
        .min();
        let signature_lines =
            body_start.map_or(end - start, |at| text[..at].lines().count().max(1));
        let tactic = body_start.is_some_and(|at| {
            text[at..]
                .trim_start_matches(":=")
                .trim_start()
                .starts_with("by")
        });
        let doc = start > 0
            && raw[..start.min(raw.len())]
                .iter()
                .rev()
                .take_while(|l| !starts_command(l))
                .any(|l| l.contains("/--"));
        let lines_used = text.trim_end().lines().count();
        idents.push(
            IDENT
                .find_iter(&text)
                .map(|m| m.as_str().to_owned())
                .collect(),
        );
        decls.push(Decl {
            kind,
            name,
            line: start + 1,
            lines: lines_used,
            signature_lines,
            private,
            tactic,
            doc,
            movable: false,
            free: false,
        });
    }
    // A theorem stays with the definitions when a later non-theorem mentions it.
    for i in 0..decls.len() {
        if decls[i].kind != Kind::Theorem {
            continue;
        }
        let short = short(&decls[i].name).to_owned();
        decls[i].movable = !decls[i + 1..].iter().zip(&idents[i + 1..]).any(|(d, ids)| {
            d.kind != Kind::Theorem && d.kind != Kind::Example && ids.contains(&short)
        });
    }
    let def_idents = decls
        .iter()
        .zip(idents)
        .filter(|(d, _)| !matches!(d.kind, Kind::Theorem | Kind::Example))
        .flat_map(|(_, ids)| ids)
        .collect();
    Outline { decls, def_idents }
}

/// The last component of a declaration name, as it is usually mentioned.
pub fn short(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespaces_and_movability() {
        let src = "namespace A\n\n/-- doc -/\ndef f : Nat → Nat\n  | 0 => 0\n  | n+1 => n\n\ntheorem f_zero : f 0 = 0 := rfl\n\n@[simp]\nprivate theorem helper : True := by\n  trivial\n\ninstance : Inhabited Nat := ⟨helper.elim⟩\n\nend A\n\ntheorem _root_.B.c : True := trivial\n";
        let code = crate::lexer::strip_comments(src);
        let decls = outline(&code, src).decls;
        let got: Vec<_> = decls
            .iter()
            .map(|d| {
                (
                    d.kind.name(),
                    d.name.as_str(),
                    d.movable,
                    d.private,
                    d.tactic,
                    d.doc,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("def", "A.f", false, false, false, true),
                ("theorem", "A.f_zero", true, false, false, false),
                ("theorem", "A.helper", false, true, true, false),
                ("instance", "", false, false, false, false),
                ("theorem", "B.c", true, false, false, false),
            ]
        );
        assert_eq!(decls[0].signature_lines, 1);
        assert_eq!(decls[2].line, 10);
    }
}

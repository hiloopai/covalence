//! Trusted bases and libraries.
//!
//! A **trusted base** is a set of declarations whose meaning is taken for
//! granted: "`Real` and Mathlib's analysis mean what we think". A cone *cut*
//! at the base includes the trusted declarations it reaches (the
//! *frontier*) but does not enter them, so what remains is what one still
//! has to read and believe. Compare the *subjects* of a statement cone
//! ([`crate::view::Cut`]): their types are read but their bodies are not,
//! because they are what is being proved about, not part of the
//! specification. A trusted declaration contributes neither.
//!
//! Declarations are matched by [`Pattern`]s, and a [`Profile`] (TOML) names
//! the base and, optionally, the *libraries* that surfaces are broken down
//! by (by default, a declaration's library is its module's package):
//!
//! ```toml
//! trust = ["Mathlib.**", "Real", "package:lean4"]
//! [libraries]
//! core = ["package:lean4"]
//! ```

use crate::{DeclId, Graph, filter::under};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What a pattern is matched against.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The declaration's name or its module's name.
    Any,
    #[doc = "The name case."]
    Name,
    #[doc = "The module case."]
    Module,
    #[doc = "The package case."]
    Package,
}

/// A declaration pattern:
///
/// - `A.B` matches the name `A.B` (or the module `A.B`);
/// - `A.*` matches one more component, `A.**` matches `A` and everything
///   below it (component-wise: `A.**` does not match `AB`);
/// - a `name:`, `module:` or `package:` prefix restricts what is matched;
///   bare patterns match the declaration's (user-facing) name or its module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pattern {
    #[doc = "The scope recorded for this value."]
    pub scope: Scope,
    #[doc = "The glob recorded for this value."]
    pub glob: String,
}

impl Pattern {
    #[doc = "Parse the supplied textual representation."]
    pub fn parse(s: &str) -> Pattern {
        let s = s.trim();
        for (p, scope) in [
            ("name:", Scope::Name),
            ("module:", Scope::Module),
            ("package:", Scope::Package),
        ] {
            if let Some(rest) = s.strip_prefix(p) {
                return Pattern {
                    scope,
                    glob: rest.to_owned(),
                };
            }
        }
        Pattern {
            scope: Scope::Any,
            glob: s.to_owned(),
        }
    }

    /// Whether a dotted name matches the glob.
    pub fn matches_str(&self, s: &str) -> bool {
        if self.scope == Scope::Package {
            return self.glob == "*" || self.glob == s;
        }
        if let Some(prefix) = self.glob.strip_suffix(".**") {
            if !prefix.contains('*') {
                return under(s, prefix);
            }
        } else if !self.glob.contains('*') {
            return s == self.glob;
        }
        let pat: Vec<&str> = self.glob.split('.').collect();
        let parts: Vec<&str> = s.split('.').collect();
        glob(&pat, &parts)
    }

    /// Whether the pattern matches a declaration.
    pub fn matches(&self, g: &Graph, d: DeclId) -> bool {
        let decl = &g.decls[d as usize];
        let module = decl.module.map(|m| &g.modules[m as usize]);
        match self.scope {
            Scope::Name => self.matches_str(crate::user_name(&decl.name)),
            Scope::Module => module.is_some_and(|m| self.matches_str(&m.name)),
            Scope::Package => module
                .and_then(|m| m.package.as_deref())
                .is_some_and(|p| self.matches_str(p)),
            Scope::Any => {
                self.matches_str(crate::user_name(&decl.name))
                    || module.is_some_and(|m| self.matches_str(&m.name))
            }
        }
    }
}

fn glob(pat: &[&str], parts: &[&str]) -> bool {
    match pat.split_first() {
        None => parts.is_empty(),
        Some((&"**", rest)) => (0..=parts.len()).any(|i| glob(rest, &parts[i..])),
        Some((p, rest)) => parts
            .split_first()
            .is_some_and(|(x, xs)| (*p == "*" || p == x) && glob(rest, xs)),
    }
}

/// Matches any of several patterns.
#[derive(Clone, Debug, Default)]
pub struct Patterns(pub Vec<Pattern>);

impl Patterns {
    #[doc = "Parse the supplied textual representation."]
    pub fn parse<S: AsRef<str>>(ps: &[S]) -> Patterns {
        Patterns(ps.iter().map(|p| Pattern::parse(p.as_ref())).collect())
    }

    #[doc = "Whether there are no entries."]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[doc = "Return or compute matches from the supplied inputs."]
    pub fn matches(&self, g: &Graph, d: DeclId) -> bool {
        self.0.iter().any(|p| p.matches(g, d))
    }

    /// A membership mask over the graph's declarations.
    pub fn mask(&self, g: &Graph) -> Vec<bool> {
        if self.is_empty() {
            return vec![false; g.decls.len()];
        }
        (0..g.decls.len() as DeclId)
            .map(|d| self.matches(g, d))
            .collect()
    }
}

/// A trust profile: the base and the libraries surfaces are broken down by.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    /// A label for reports.
    pub name: String,
    /// Patterns of trusted declarations.
    pub trust: Vec<String>,
    /// Library → patterns. Declarations that no library matches belong to
    /// their module's package (or `external`).
    pub libraries: BTreeMap<String, Vec<String>>,
}

impl Profile {
    #[doc = "Return or compute from toml from the supplied inputs."]
    pub fn from_toml(s: &str) -> Result<Profile, toml::de::Error> {
        toml::from_str(s)
    }

    #[doc = "Whether there are no entries."]
    pub fn is_empty(&self) -> bool {
        self.trust.is_empty()
    }

    #[doc = "Return or compute trusted from the supplied inputs."]
    pub fn trusted(&self) -> Patterns {
        Patterns::parse(&self.trust)
    }

    /// The library of every declaration.
    pub fn libraries(&self, g: &Graph) -> Libraries {
        let libs: Vec<(String, Patterns)> = self
            .libraries
            .iter()
            .map(|(k, v)| (k.clone(), Patterns::parse(v)))
            .collect();
        let mut names: Vec<String> = Vec::new();
        let index = |n: &str, names: &mut Vec<String>| -> u16 {
            match names.iter().position(|x| x == n) {
                Some(i) => i as u16,
                None => {
                    names.push(n.to_owned());
                    (names.len() - 1) as u16
                }
            }
        };
        // Per-module cache: library patterns may look at names, so only the
        // package fallback is cached.
        let of = (0..g.decls.len() as DeclId)
            .map(|d| {
                if let Some((n, _)) = libs.iter().find(|(_, p)| p.matches(g, d)) {
                    return index(n, &mut names);
                }
                let pkg = g.decls[d as usize]
                    .module
                    .and_then(|m| g.modules[m as usize].package.as_deref())
                    .unwrap_or("external");
                index(pkg, &mut names)
            })
            .collect();
        Libraries { names, of }
    }
}

/// The library of each declaration.
#[derive(Clone, Debug)]
pub struct Libraries {
    #[doc = "The interned declaration and referenced names."]
    pub names: Vec<String>,
    /// Declaration → index into `names`.
    pub of: Vec<u16>,
}

impl Libraries {
    #[doc = "The Lean name."]
    pub fn name(&self, d: DeclId) -> &str {
        &self.names[self.of[d as usize] as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        let p = Pattern::parse("Mathlib.**");
        assert!(p.matches_str("Mathlib") && p.matches_str("Mathlib.Analysis.X"));
        assert!(!p.matches_str("MathlibX.Y"));
        let p = Pattern::parse("Real");
        assert!(p.matches_str("Real") && !p.matches_str("Real.pi"));
        let p = Pattern::parse("A.*.c");
        assert!(p.matches_str("A.b.c") && !p.matches_str("A.b.d.c"));
        let p = Pattern::parse("A.**.c");
        assert!(p.matches_str("A.c") && p.matches_str("A.b.d.c"));
        assert_eq!(Pattern::parse("package:lean4").scope, Scope::Package);
    }

    #[test]
    fn profiles_parse() {
        let p = Profile::from_toml(
            "trust = [\"Mathlib.**\"]\n[libraries]\ncore = [\"package:lean4\"]\n",
        )
        .unwrap();
        assert_eq!(p.trust, vec!["Mathlib.**"]);
        assert!(Profile::from_toml("trusted = []").is_err());
    }
}

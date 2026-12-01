//! Name mangling: Haskell names to Lean identifiers.
//!
//! Haskell operator and primed names (`++`, `foldr'`, `:`) are not Lean identifiers, and
//! some Haskell names are Lean keywords. Alphanumeric names are kept (with `'` allowed,
//! as Lean allows it); anything else is spelled out and the result is wrapped in
//! `«…»` guillemets when it is still not a plain identifier.

/// Lean 4 keywords that cannot be used as plain identifiers.
const KEYWORDS: &[&str] = &[
    "at",
    "by",
    "def",
    "do",
    "else",
    "end",
    "fun",
    "have",
    "if",
    "import",
    "in",
    "inductive",
    "instance",
    "let",
    "match",
    "namespace",
    "open",
    "section",
    "show",
    "structure",
    "then",
    "theorem",
    "where",
    "with",
    "from",
    "mut",
    "return",
    "for",
    "unless",
    "try",
    "catch",
    "finally",
    "variable",
    "universe",
    "abbrev",
    "class",
];

/// Spell out an operator character.
fn op_name(c: char) -> Option<&'static str> {
    Some(match c {
        '+' => "plus",
        '-' => "minus",
        '*' => "times",
        '/' => "slash",
        '=' => "eq",
        '<' => "lt",
        '>' => "gt",
        '.' => "dot",
        ':' => "colon",
        '!' => "bang",
        '&' => "amp",
        '|' => "bar",
        '$' => "dollar",
        '#' => "hash",
        '^' => "caret",
        '%' => "percent",
        '@' => "at",
        '~' => "tilde",
        '?' => "qmark",
        _ => return None,
    })
}

/// A Lean identifier for a Haskell name.
pub fn ident(name: &str) -> String {
    let plain = !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '\'');
    if plain {
        if KEYWORDS.contains(&name) {
            format!("«{name}»")
        } else {
            name.to_string()
        }
    } else {
        let parts: Vec<String> = name
            .chars()
            .map(|c| match op_name(c) {
                Some(s) => s.to_string(),
                None if c.is_alphanumeric() || c == '_' => c.to_string(),
                None => format!("u{:x}", c as u32),
            })
            .collect();
        format!("op_{}", parts.join("_"))
    }
}

#[cfg(test)]
mod tests {
    use super::ident;

    #[test]
    fn plain_names_are_kept() {
        assert_eq!(ident("map"), "map");
        assert_eq!(ident("foldr'"), "foldr'");
    }

    #[test]
    fn keywords_are_quoted() {
        assert_eq!(ident("at"), "«at»");
    }

    #[test]
    fn operators_are_spelled() {
        assert_eq!(ident("++"), "op_plus_plus");
        assert_eq!(ident(":"), "op_colon");
    }
}

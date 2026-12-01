//! Lean module headers: `module`, `prelude` and
//! `[public] [meta] import [all] M` commands, read from comment-free text
//! (see [`super::lexer::strip_comments`]).

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[doc = "The import kind representation."]
pub enum ImportKind {
    #[doc = "The plain case."]
    Plain,
    #[doc = "The public case."]
    Public,
    #[doc = "The meta case."]
    Meta,
    #[doc = "The public meta case."]
    PublicMeta,
}

impl ImportKind {
    #[doc = "The Lean name."]
    pub fn name(self) -> &'static str {
        match self {
            Self::Plain => "import",
            Self::Public => "public",
            Self::Meta => "meta",
            Self::PublicMeta => "public meta",
        }
    }
}

#[doc = "The import representation."]
pub struct Import {
    #[doc = "The owning module."]
    pub module: String,
    #[doc = "The declaration or dependency kind."]
    pub kind: ImportKind,
    #[doc = "The all recorded for this value."]
    pub all: bool,
}

/// Parses `module`, `prelude` and `[public] [meta] import [all] M` commands up
/// to the first other token.
pub fn parse_header(code: &str) -> (bool, Vec<Import>) {
    let mut is_module = false;
    let mut imports = Vec::new();
    let mut tokens = code.split_whitespace().peekable();
    while let Some(&token) = tokens.peek() {
        match token {
            "module" => {
                is_module = true;
                tokens.next();
            }
            "prelude" => {
                tokens.next();
            }
            "public" | "meta" | "import" => {
                let mut public = false;
                let mut meta = false;
                loop {
                    match tokens.next() {
                        Some("public") => public = true,
                        Some("meta") => meta = true,
                        Some("import") => break,
                        _ => return (is_module, imports),
                    }
                }
                let all = tokens.next_if_eq(&"all").is_some();
                let Some(name) = tokens.next() else { break };
                let kind = match (public, meta) {
                    (false, false) => ImportKind::Plain,
                    (true, false) => ImportKind::Public,
                    (false, true) => ImportKind::Meta,
                    (true, true) => ImportKind::PublicMeta,
                };
                imports.push(Import {
                    module: name.replace(['«', '»'], ""),
                    kind,
                    all,
                });
            }
            _ => break,
        }
    }
    (is_module, imports)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::strip_comments;

    #[test]
    fn header_kinds() {
        let code = strip_comments(
            "/- c -/\nmodule\n-- x\npublic import A.B\nmeta import C\npublic meta import D\nimport all E\nimport «f-g».H\n\n/-! doc -/\ndef x := 1\n",
        );
        let (is_module, imports) = parse_header(&code);
        assert!(is_module);
        let got: Vec<_> = imports
            .iter()
            .map(|i| (i.module.as_str(), i.kind.name(), i.all))
            .collect();
        assert_eq!(
            got,
            [
                ("A.B", "public", false),
                ("C", "meta", false),
                ("D", "public meta", false),
                ("E", "import", true),
                ("f-g.H", "import", false),
            ]
        );
    }
}

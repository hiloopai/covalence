//! Tolerant CLIF parser (lane b).
//!
//! Parses the CLIF constructs COLORE uses (surveyed at the pinned commit, docs/CommonLogic.md):
//! `cl-text` (also nested), `cl-imports`, `cl-comment` (standalone and attached), `cl-module`,
//! COLORE's `cl-domain`, `cl:outdiscourse`, `forall`/`exists` with name, sequence-marker and
//! restricted `(x T)` bindings, `and`/`or`/`not`/`if`/`iff`/`=`, atoms and function terms with
//! sequence markers. Deviations seen in COLORE are recovered and recorded as
//! `ast::Diagnostic`s rather than rejected: items after an early-closed `cl-text`, misspelt
//! keywords (`cl-commennt`, and the `cl:` spellings `cl:text`, `cl:comment`), typographic
//! quotes, free bare `...` markers, unbalanced parentheses, and malformed items (dropped, with
//! a diagnostic naming them).
//!
//! The parser works in two passes: tokens are first grouped into S-expressions (closing any
//! parentheses left open at end of file and skipping stray closing ones, each with an
//! `UnbalancedParens` diagnostic), then the S-expressions are read as CLIF. Only a lexical
//! error (an unterminated string or block comment) makes `parse_document` fail.
//!
//! The parser is untrusted: nothing it produces is believed by Lean except through the
//! generated terms, which the Lean kernel checks.

use sha2::{Digest, Sha256};

use crate::ast::{
    Arg, Binding, Diagnostic, DiagnosticKind, Document, Item, ModuleKeyword, Sentence, Span, Term,
    Text,
};
use crate::lexer::{self, Token, TokenKind};

#[derive(Debug, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    pub span: Span,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}: {}", self.span.line, self.message)
    }
}

impl From<lexer::LexError> for ParseError {
    fn from(e: lexer::LexError) -> Self {
        ParseError {
            message: e.message,
            span: e.span,
        }
    }
}

/// Lowercase hex SHA-256 of some bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest.iter() {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// An S-expression over tokens.
#[derive(Clone, Debug)]
enum SExpr {
    Atom(Token),
    List(Vec<SExpr>, Span),
}

impl SExpr {
    fn span(&self) -> Span {
        match self {
            SExpr::Atom(t) => t.span,
            SExpr::List(_, s) => *s,
        }
    }

    fn head_name(&self) -> Option<&str> {
        match self {
            SExpr::List(items, _) => match items.first() {
                Some(SExpr::Atom(Token {
                    kind: TokenKind::Name(n),
                    ..
                })) => Some(n),
                _ => None,
            },
            SExpr::Atom(_) => None,
        }
    }
}

fn err<T>(message: impl Into<String>, span: Span) -> Result<T, ParseError> {
    Err(ParseError {
        message: message.into(),
        span,
    })
}

/// Group tokens into S-expressions, recovering from unbalanced parentheses.
fn sexprs(tokens: Vec<Token>, diags: &mut Vec<Diagnostic>) -> Vec<SExpr> {
    let mut stack: Vec<(Vec<SExpr>, Span)> = vec![(Vec::new(), Span::default())];
    let mut last_end = 0;
    for tok in tokens {
        last_end = tok.span.end;
        match tok.kind {
            TokenKind::LParen => stack.push((Vec::new(), tok.span)),
            TokenKind::RParen => {
                if stack.len() == 1 {
                    diags.push(Diagnostic {
                        kind: DiagnosticKind::UnbalancedParens,
                        span: tok.span,
                    });
                    continue;
                }
                let (items, open) = stack.pop().expect("non-empty stack");
                let span = Span {
                    start: open.start,
                    end: tok.span.end,
                    line: open.line,
                };
                stack
                    .last_mut()
                    .expect("non-empty stack")
                    .0
                    .push(SExpr::List(items, span));
            }
            _ => stack
                .last_mut()
                .expect("non-empty stack")
                .0
                .push(SExpr::Atom(tok)),
        }
    }
    while stack.len() > 1 {
        let (items, open) = stack.pop().expect("non-empty stack");
        diags.push(Diagnostic {
            kind: DiagnosticKind::UnbalancedParens,
            span: open,
        });
        let span = Span {
            start: open.start,
            end: last_end,
            line: open.line,
        };
        stack
            .last_mut()
            .expect("non-empty stack")
            .0
            .push(SExpr::List(items, span));
    }
    stack.pop().expect("root").0
}

/// Recognised keywords, after alias resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kw {
    Text,
    Imports,
    Comment,
    Module(ModuleKeyword),
    Excludes,
    OutDiscourse,
}

/// Resolve a head name to a keyword: `(keyword, canonical spelling if it was not canonical)`.
fn keyword(name: &str) -> Option<(Kw, Option<&'static str>)> {
    Some(match name {
        "cl-text" => (Kw::Text, None),
        "cl:text" => (Kw::Text, Some("cl-text")),
        "cl-imports" => (Kw::Imports, None),
        "cl:imports" => (Kw::Imports, Some("cl-imports")),
        "cl-comment" => (Kw::Comment, None),
        "cl:comment" => (Kw::Comment, Some("cl-comment")),
        "cl-commennt" => (Kw::Comment, Some("cl-comment")),
        "cl-module" => (Kw::Module(ModuleKeyword::ClModule), None),
        "cl:module" => (Kw::Module(ModuleKeyword::ClModule), Some("cl-module")),
        "cl-domain" => (Kw::Module(ModuleKeyword::ClDomain), None),
        "cl-excludes" => (Kw::Excludes, None),
        "cl:excludes" => (Kw::Excludes, Some("cl-excludes")),
        "cl:outdiscourse" => (Kw::OutDiscourse, None),
        "cl-outdiscourse" => (Kw::OutDiscourse, Some("cl:outdiscourse")),
        _ => return None,
    })
}

struct Reader {
    /// The source text (for the excerpt of a dropped item); empty for single sentences.
    src: String,
    diags: Vec<Diagnostic>,
    /// Sequence markers bound by enclosing quantifiers.
    bound: Vec<String>,
}

impl Reader {
    fn diag(&mut self, kind: DiagnosticKind, span: Span) {
        self.diags.push(Diagnostic { kind, span });
    }

    /// The keyword at the head of a list, recording a diagnostic for a non-canonical spelling.
    fn kw(&mut self, e: &SExpr) -> Option<Kw> {
        let name = e.head_name()?;
        let (kw, canonical) = keyword(name)?;
        if let Some(read_as) = canonical {
            let found = name.to_string();
            self.diag(
                DiagnosticKind::MisspeltKeyword {
                    found,
                    read_as: read_as.to_string(),
                },
                e.span(),
            );
        }
        Some(kw)
    }

    /// The text of an atom used as a name (a name, a quoted string or a numeral).
    fn name_of(&mut self, e: &SExpr) -> Option<String> {
        match e {
            SExpr::Atom(Token { kind, span }) => match kind {
                TokenKind::Name(n) | TokenKind::Numeral(n) => Some(n.clone()),
                TokenKind::Quoted { text, typographic } => {
                    if *typographic {
                        self.diag(DiagnosticKind::TypographicQuotes, *span);
                    }
                    Some(text.clone())
                }
                _ => None,
            },
            SExpr::List(..) => None,
        }
    }

    /// Read a `(cl-text …)` list (the keyword already checked).
    fn text(&mut self, items: &[SExpr], span: Span) -> Text {
        let mut rest = &items[1..];
        let mut name = None;
        if let Some(first @ SExpr::Atom(_)) = rest.first()
            && let Some(n) = self.name_of(first)
        {
            name = Some(n);
            rest = &rest[1..];
        }
        let items = self.items(rest);
        Text { name, items, span }
    }

    /// Read a sequence of items, dropping malformed ones with a diagnostic. The diagnostic's
    /// span is the whole dropped item, and its detail (`ast::DROPPED_ITEM`) names the defect
    /// and quotes the item's source (whitespace collapsed, at most 300 characters), so that
    /// generated modules can list what they lack (`Document::dropped_items`).
    fn items(&mut self, es: &[SExpr]) -> Vec<Item> {
        let mut out = Vec::new();
        for e in es {
            match self.item(e) {
                Ok(items) => out.extend(items),
                Err(err) => {
                    let span = e.span();
                    let excerpt = self
                        .src
                        .get(span.start..span.end)
                        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                        .unwrap_or_default();
                    let excerpt = if excerpt.chars().count() > 300 {
                        let cut: String = excerpt.chars().take(300).collect();
                        format!("{cut}…")
                    } else {
                        excerpt
                    };
                    // A bare token at item level cannot be a sentence (CLIF sentences are
                    // parenthesized), so ignoring it loses nothing; a malformed list may be one.
                    let detail = if matches!(e, SExpr::Atom(_)) {
                        format!("{}`{excerpt}`", crate::ast::STRAY_TOKEN)
                    } else {
                        format!(
                            "{}{} (line {}) in `{excerpt}`",
                            crate::ast::DROPPED_ITEM,
                            err.message,
                            err.span.line
                        )
                    };
                    self.diag(DiagnosticKind::Other(detail), span)
                }
            }
        }
        out
    }

    /// Read one item (a `cl-imports` with several IRIs yields several items).
    fn item(&mut self, e: &SExpr) -> Result<Vec<Item>, ParseError> {
        let span = e.span();
        let SExpr::List(items, _) = e else {
            // A bare token at item level is stray prose or punctuation (`%Disconnected`, a
            // backtick, a misplaced string); it is dropped with a diagnostic.
            return err("a stray token where a text item was expected", span);
        };
        match self.kw(e) {
            Some(Kw::Text) => Ok(vec![Item::Text(self.text(items, span))]),
            Some(Kw::Imports) => {
                if items.len() < 2 {
                    return err("cl-imports without an IRI", span);
                }
                let mut out = Vec::new();
                for i in &items[1..] {
                    let Some(iri) = self.name_of(i) else {
                        return err("cl-imports with a non-name argument", i.span());
                    };
                    out.push(Item::Imports { iri, span });
                }
                if out.len() > 1 {
                    self.diag(
                        DiagnosticKind::Other("cl-imports with several IRIs".into()),
                        span,
                    );
                }
                Ok(out)
            }
            Some(Kw::Comment) => match items.len() {
                2 => {
                    let Some(text) = self.name_of(&items[1]) else {
                        return err("cl-comment without a comment string", span);
                    };
                    Ok(vec![Item::Comment { text, span }])
                }
                _ => Ok(vec![Item::Sentence(self.commented(items, span)?)]),
            },
            Some(Kw::Module(keyword)) => {
                let Some(name) = items.get(1).and_then(|n| self.name_of(n)) else {
                    return err("module without a name", span);
                };
                let mut rest = &items[2..];
                let mut excludes = Vec::new();
                if let Some(first) = rest.first()
                    && first.head_name().and_then(keyword_kw) == Some(Kw::Excludes)
                {
                    self.kw(first);
                    let SExpr::List(ex, _) = first else {
                        unreachable!()
                    };
                    for x in &ex[1..] {
                        let Some(n) = self.name_of(x) else {
                            return err("cl-excludes with a non-name argument", x.span());
                        };
                        excludes.push(n);
                    }
                    rest = &rest[1..];
                }
                let items = self.items(rest);
                Ok(vec![Item::Module {
                    keyword,
                    name,
                    excludes,
                    items,
                    span,
                }])
            }
            Some(Kw::OutDiscourse) => {
                let mut names = Vec::new();
                for x in &items[1..] {
                    let Some(n) = self.name_of(x) else {
                        return err("cl:outdiscourse with a non-name argument", x.span());
                    };
                    names.push(n);
                }
                Ok(vec![Item::OutDiscourse { names, span }])
            }
            Some(Kw::Excludes) => err("cl-excludes outside a module header", span),
            None => Ok(vec![Item::Sentence(self.sentence(e)?)]),
        }
    }

    fn binding(&mut self, e: &SExpr) -> Result<Binding, ParseError> {
        match e {
            SExpr::Atom(Token {
                kind: TokenKind::Name(n),
                ..
            }) => Ok(Binding::Name(n.clone())),
            SExpr::Atom(Token {
                kind: TokenKind::SeqMarker(m),
                ..
            }) => Ok(Binding::SeqMarker(m.clone())),
            SExpr::Atom(Token {
                kind: TokenKind::Quoted { text, .. },
                span,
            }) => {
                self.diag(
                    DiagnosticKind::Other("quoted string bound as a name".into()),
                    *span,
                );
                Ok(Binding::Name(text.clone()))
            }
            SExpr::List(items, span) => match items.as_slice() {
                [
                    n @ SExpr::Atom(Token {
                        kind: TokenKind::Name(_) | TokenKind::Quoted { .. },
                        ..
                    }),
                    sort,
                ] => {
                    if matches!(
                        n,
                        SExpr::Atom(Token {
                            kind: TokenKind::Quoted { .. },
                            ..
                        })
                    ) {
                        self.diag(
                            DiagnosticKind::Other("quoted string bound as a name".into()),
                            *span,
                        );
                    }
                    let name = self.name_of(n).expect("a name or a quoted string");
                    Ok(Binding::Restricted {
                        name,
                        sort: self.term(sort)?,
                    })
                }
                _ => err("malformed restricted binding", *span),
            },
            _ => err("malformed binding", e.span()),
        }
    }

    fn sentence(&mut self, e: &SExpr) -> Result<Sentence, ParseError> {
        let span = e.span();
        let items = match e {
            SExpr::List(items, _) => items,
            SExpr::Atom(Token {
                kind: TokenKind::Name(n),
                ..
            }) if keyword(n).is_none() => {
                self.diag(
                    DiagnosticKind::Other(format!("bare name `{n}` read as an atom")),
                    span,
                );
                return Ok(Sentence::Atom {
                    head: Term::Name(n.clone()),
                    args: vec![],
                    span,
                });
            }
            SExpr::Atom(_) => return err("a token where a sentence was expected", span),
        };
        let Some((head, rest)) = items.split_first() else {
            return err("empty sentence `()`", span);
        };
        let head_name = match head {
            SExpr::Atom(Token {
                kind: TokenKind::Name(n),
                ..
            }) => Some(n.as_str()),
            _ => None,
        };
        match head_name {
            Some("and") => Ok(Sentence::And {
                conjuncts: self.sentences(rest)?,
                span,
            }),
            Some("or") => Ok(Sentence::Or {
                disjuncts: self.sentences(rest)?,
                span,
            }),
            Some("not") => {
                let [b] = rest else {
                    return err("`not` takes one sentence", span);
                };
                Ok(Sentence::Not {
                    body: Box::new(self.sentence(b)?),
                    span,
                })
            }
            Some("if") => {
                let [a, c] = rest else {
                    return err("`if` takes two sentences", span);
                };
                Ok(Sentence::If {
                    antecedent: Box::new(self.sentence(a)?),
                    consequent: Box::new(self.sentence(c)?),
                    span,
                })
            }
            Some("iff") => {
                let [a, c] = rest else {
                    return err("`iff` takes two sentences", span);
                };
                Ok(Sentence::Iff {
                    lhs: Box::new(self.sentence(a)?),
                    rhs: Box::new(self.sentence(c)?),
                    span,
                })
            }
            Some("=") => {
                let [l, r] = rest else {
                    return err("`=` takes two terms", span);
                };
                Ok(Sentence::Eq {
                    lhs: self.term(l)?,
                    rhs: self.term(r)?,
                    span,
                })
            }
            Some(q @ ("forall" | "exists")) => {
                let bindings = match rest.first() {
                    Some(SExpr::List(bs, _)) => bs
                        .iter()
                        .map(|b| self.binding(b))
                        .collect::<Result<Vec<_>, _>>()?,
                    // `(exists x φ)`: a single unparenthesized binding.
                    Some(
                        b @ SExpr::Atom(Token {
                            kind: TokenKind::Name(_) | TokenKind::SeqMarker(_),
                            ..
                        }),
                    ) => {
                        self.diag(
                            DiagnosticKind::Other(format!(
                                "`{q}` with an unparenthesized binding, read as a binding list"
                            )),
                            span,
                        );
                        vec![self.binding(b)?]
                    }
                    _ => return err(format!("`{q}` without a binding list"), span),
                };
                let body = &rest[1..];
                let n_bound = self.bound.len();
                for b in &bindings {
                    if let Binding::SeqMarker(m) = b {
                        self.bound.push(m.clone());
                    }
                }
                let body = match body {
                    [] => Err(ParseError {
                        message: format!("`{q}` without a body"),
                        span,
                    }),
                    [b] => self.sentence(b),
                    bs => {
                        self.diag(
                            DiagnosticKind::Other(format!(
                                "`{q}` with {} body sentences, read as their conjunction",
                                bs.len()
                            )),
                            span,
                        );
                        self.sentences(bs)
                            .map(|conjuncts| Sentence::And { conjuncts, span })
                    }
                };
                self.bound.truncate(n_bound);
                let body = Box::new(body?);
                Ok(if q == "forall" {
                    Sentence::Forall {
                        bindings,
                        body,
                        span,
                    }
                } else {
                    Sentence::Exists {
                        bindings,
                        body,
                        span,
                    }
                })
            }
            _ if head_name.and_then(keyword_kw) == Some(Kw::Comment) => {
                self.kw(e);
                self.commented(items, span)
            }
            _ => {
                let head = self.term(head)?;
                let args = self.args(rest)?;
                Ok(Sentence::Atom { head, args, span })
            }
        }
    }

    /// `(cl-comment 'text' φ)` (the keyword already checked).
    fn commented(&mut self, items: &[SExpr], span: Span) -> Result<Sentence, ParseError> {
        let [_, c, b] = items else {
            return err(
                "cl-comment in sentence position needs a comment and a sentence",
                span,
            );
        };
        let Some(comment) = self.name_of(c) else {
            return err("cl-comment without a comment string", c.span());
        };
        Ok(Sentence::Commented {
            comment,
            body: Box::new(self.sentence(b)?),
            span,
        })
    }

    fn sentences(&mut self, es: &[SExpr]) -> Result<Vec<Sentence>, ParseError> {
        es.iter().map(|e| self.sentence(e)).collect()
    }

    fn args(&mut self, es: &[SExpr]) -> Result<Vec<Arg>, ParseError> {
        let mut out = Vec::new();
        for e in es {
            if let SExpr::Atom(Token {
                kind: TokenKind::SeqMarker(m),
                span,
            }) = e
            {
                if !self.bound.contains(m) {
                    self.diag(DiagnosticKind::FreeSeqMarker { marker: m.clone() }, *span);
                }
                out.push(Arg::SeqMarker(m.clone()));
            } else {
                out.push(Arg::Term(self.term(e)?));
            }
        }
        Ok(out)
    }

    fn term(&mut self, e: &SExpr) -> Result<Term, ParseError> {
        match e {
            SExpr::Atom(Token { kind, span }) => match kind {
                TokenKind::Name(n) => Ok(Term::Name(n.clone())),
                TokenKind::Numeral(n) => Ok(Term::Numeral(n.clone())),
                TokenKind::Quoted { text, typographic } => {
                    if *typographic {
                        self.diag(DiagnosticKind::TypographicQuotes, *span);
                    }
                    Ok(Term::Quoted(text.clone()))
                }
                TokenKind::SeqMarker(_) => {
                    err("a sequence marker where a term was expected", *span)
                }
                TokenKind::LParen | TokenKind::RParen => unreachable!("parentheses are grouped"),
            },
            SExpr::List(items, span) => {
                let Some((head, rest)) = items.split_first() else {
                    return err("empty term `()`", *span);
                };
                Ok(Term::App {
                    head: Box::new(self.term(head)?),
                    args: self.args(rest)?,
                })
            }
        }
    }
}

fn keyword_kw(name: &str) -> Option<Kw> {
    keyword(name).map(|(k, _)| k)
}

/// Parse a whole file. `path` is recorded in the document (relative to the COLORE root);
/// the SHA-256 is computed from `src`.
pub fn parse_document(path: &str, src: &str) -> Result<Document, ParseError> {
    let lexed = lexer::lex(src)?;
    let mut diagnostics: Vec<Diagnostic> = lexed
        .notes
        .into_iter()
        .map(|(note, span)| Diagnostic {
            kind: DiagnosticKind::Other(note),
            span,
        })
        .collect();
    let top = sexprs(lexed.tokens, &mut diagnostics);
    let mut r = Reader {
        src: src.to_string(),
        diags: diagnostics,
        bound: Vec::new(),
    };
    let mut texts: Vec<Text> = Vec::new();
    // Items before the first `cl-text` form an anonymous text.
    let mut anon: Option<Text> = None;
    for e in &top {
        if let SExpr::List(items, span) = e
            && e.head_name().and_then(keyword_kw) == Some(Kw::Text)
        {
            r.kw(e);
            if let Some(a) = anon.take() {
                texts.push(a);
            }
            let t = r.text(items, *span);
            texts.push(t);
            continue;
        }
        let new = r.items(std::slice::from_ref(e));
        if new.is_empty() {
            continue;
        }
        if let Some(last) = texts.last_mut() {
            r.diag(DiagnosticKind::ItemsAfterText, e.span());
            last.items.extend(new);
        } else {
            let span = e.span();
            anon.get_or_insert_with(|| Text {
                name: None,
                items: Vec::new(),
                span,
            })
            .items
            .extend(new);
        }
    }
    if let Some(a) = anon {
        texts.push(a);
    }
    Ok(Document {
        path: path.to_string(),
        sha256: sha256_hex(src.as_bytes()),
        header: lexed.header,
        texts,
        diagnostics: r.diags,
    })
}

/// Read exactly one S-expression from `src`.
fn single(src: &str) -> Result<SExpr, ParseError> {
    let lexed = lexer::lex(src)?;
    let mut diags = Vec::new();
    let mut top = sexprs(lexed.tokens, &mut diags);
    if let Some(d) = diags.first() {
        return err("unbalanced parentheses", d.span);
    }
    match top.len() {
        1 => Ok(top.pop().expect("one expression")),
        0 => err("empty input", Span::default()),
        _ => err("more than one expression", top[1].span()),
    }
}

/// Parse a single sentence (for tests and the REPL-style `parse --sentence`).
pub fn parse_sentence(src: &str) -> Result<Sentence, ParseError> {
    let e = single(src)?;
    Reader {
        src: String::new(),
        diags: Vec::new(),
        bound: Vec::new(),
    }
    .sentence(&e)
}

/// Parse a single term.
pub fn parse_term(src: &str) -> Result<Term, ParseError> {
    let e = single(src)?;
    Reader {
        src: String::new(),
        diags: Vec::new(),
        bound: Vec::new(),
    }
    .term(&e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentence_forms() {
        let s = parse_sentence("(forall (x ...s (y T)) (iff (p x ...s) (= (f x) y)))").unwrap();
        let Sentence::Forall { bindings, body, .. } = s else {
            panic!()
        };
        assert_eq!(bindings.len(), 3);
        assert!(matches!(bindings[2], Binding::Restricted { .. }));
        assert!(matches!(*body, Sentence::Iff { .. }));
        assert!(parse_sentence("(not a b)").is_err());
        assert_eq!(
            parse_term("(f 1 'a')").unwrap(),
            Term::App {
                head: Box::new(Term::Name("f".into())),
                args: vec![
                    Arg::Term(Term::Numeral("1".into())),
                    Arg::Term(Term::Quoted("a".into()))
                ],
            }
        );
    }

    #[test]
    fn recoveries() {
        let src = "/* h */\n(cl-text t (p a))\n(q b)\n(cl-commennt 'x')\n(r ...)) (s";
        let d = parse_document("ontologies/x/y.clif", src).unwrap();
        assert_eq!(d.texts.len(), 1);
        assert_eq!(d.texts[0].items.len(), 5);
        let kinds: Vec<_> = d.diagnostics.iter().map(|d| &d.kind).collect();
        assert!(
            kinds
                .iter()
                .any(|k| matches!(k, DiagnosticKind::ItemsAfterText))
        );
        assert!(
            kinds
                .iter()
                .any(|k| matches!(k, DiagnosticKind::UnbalancedParens))
        );
        assert!(
            kinds
                .iter()
                .any(|k| matches!(k, DiagnosticKind::MisspeltKeyword { .. }))
        );
        assert!(
            kinds
                .iter()
                .any(|k| matches!(k, DiagnosticKind::FreeSeqMarker { .. }))
        );
        assert_eq!(d.header.as_deref(), Some("/* h */"));
    }

    #[test]
    fn modules_and_nesting() {
        let src = "(cl-text a (cl-domain r (cl-excludes z) (cl-imports b)) (cl:outdiscourse r) (cl-text c (p)))";
        let d = parse_document("p", src).unwrap();
        assert!(d.diagnostics.is_empty(), "{:?}", d.diagnostics);
        let items = &d.texts[0].items;
        assert!(
            matches!(&items[0], Item::Module { keyword: ModuleKeyword::ClDomain, excludes, items, .. }
            if excludes == &["z".to_string()] && items.len() == 1)
        );
        assert!(matches!(&items[1], Item::OutDiscourse { .. }));
        assert!(matches!(&items[2], Item::Text(Text { name: Some(n), .. }) if n == "c"));
        assert_eq!(d.imports(), vec!["b"]);
    }

    #[test]
    fn dropped_items_are_listed() {
        let src =
            "(cl-text t\n(forall (x) (q x))\n(not (= (l1 l2)))\n(forall (x)\n  (if (p x)))\n)";
        let d = parse_document("t.clif", src).unwrap();
        let items = &d.texts[0].items;
        assert_eq!(items.len(), 1, "only the well-formed sentence is kept");
        let dropped = d.dropped_items();
        assert_eq!(dropped.len(), 2);
        assert_eq!(dropped[0].line, 3);
        assert!(
            dropped[0].detail.ends_with("in `(not (= (l1 l2)))`"),
            "{:?}",
            dropped[0]
        );
        assert_eq!(dropped[1].line, 4);
        assert!(
            dropped[1].detail.contains("`(forall (x) (if (p x)))`"),
            "{:?}",
            dropped[1]
        );
    }

    #[test]
    fn stray_tokens_are_not_dropped_items() {
        let d = parse_document("t.clif", "(cl-text t\n`\ncl-comment 'A1'\n(p a))").unwrap();
        assert_eq!(d.texts[0].items.len(), 1);
        assert!(d.dropped_items().is_empty());
        assert_eq!(d.diagnostics.len(), 3, "{:?}", d.diagnostics);
    }
}

//! CLIF lexer (lane b).
//!
//! Tokens: parentheses, names (any run of characters other than whitespace, parentheses and
//! quotes), quoted strings (`'…'`, `"…"`, and COLORE's typographic `‘…’`), numerals, and
//! sequence markers (names starting with `...`). Comments are `/* … */` (the licence header) and
//! `//` to end of line; they are skipped, except that the first block comment of the file is
//! returned as the header.
//!
//! Comment openers are recognised only at the start of a token, so the `//` inside a name such
//! as `http://colore.oor.net/…` is part of the name.
//!
//! Quoted strings follow ISO CLIF (`\'` and `\\` escape inside `'…'`, `\"` and `\\` inside
//! `"…"`; any other backslash is literal), with one tolerance for COLORE's prose comments: a
//! closing quote immediately followed by a name character is read as an apostrophe (`INT'th`)
//! when a proper closing quote (one followed by whitespace, `)` or end of input) occurs later on
//! the same line. Each such apostrophe is reported in `Lexed::notes`.

use crate::ast::Span;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenKind {
    LParen,
    RParen,
    /// A name, possibly a keyword such as `forall` or `cl-text`.
    Name(String),
    /// A sequence marker, including its leading `...`.
    SeqMarker(String),
    /// A quoted string, without its quotes; `typographic` for `‘…’`.
    Quoted {
        text: String,
        typographic: bool,
    },
    /// A numeral as written.
    Numeral(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

#[derive(Debug, PartialEq, Eq)]
pub struct LexError {
    pub message: String,
    pub span: Span,
}

/// The tokens of a file and its header comment (the first `/* … */` block, verbatim).
pub struct Lexed {
    pub header: Option<String>,
    pub tokens: Vec<Token>,
    /// Tolerated irregularities (apostrophes read inside quoted strings), with their spans.
    pub notes: Vec<(String, Span)>,
}

/// Whether `c` ends a name token.
pub fn is_delimiter(c: char) -> bool {
    c.is_whitespace() || matches!(c, '(' | ')' | '\'' | '"' | '‘' | '’')
}

/// Whether `s` is a numeral: digits, optionally with one decimal point between digits.
pub fn is_numeral(s: &str) -> bool {
    let mut parts = s.splitn(2, '.');
    let int = parts.next().unwrap_or("");
    let frac = parts.next();
    !int.is_empty()
        && int.bytes().all(|b| b.is_ascii_digit())
        && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `s` lexes back as a single `Name` token with text `s`.
pub fn is_bare_name(s: &str) -> bool {
    !s.is_empty()
        && !s.chars().any(is_delimiter)
        && !s.starts_with("...")
        && !s.starts_with("//")
        && !s.starts_with("/*")
        && !is_numeral(s)
}

/// Whether `rest` (the text after a quote) starts like an English contraction suffix: one or
/// two lowercase letters followed by whitespace or punctuation other than a parenthesis
/// (`it's probably`, `INT'th element`), as opposed to a name juxtaposed to a string
/// (`'time interval't3)`).
fn is_contraction(rest: &str) -> bool {
    let n = rest.chars().take_while(char::is_ascii_lowercase).count();
    (1..=2).contains(&n)
        && rest[n..]
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || matches!(c, '.' | ',' | ';' | ':'))
}

struct Lexer<'a> {
    src: &'a str,
    pos: usize,
    line: u32,
}

impl Lexer<'_> {
    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        if c == '\n' {
            self.line += 1;
        }
        Some(c)
    }

    fn rest(&self) -> &str {
        &self.src[self.pos..]
    }

    /// Whether the closing quote at byte `close` (of length `qlen`) is a proper close: followed
    /// by a delimiter or end of input.
    fn proper_close(&self, close: usize, qlen: usize) -> bool {
        self.src[close + qlen..]
            .chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || c == ')' || c == '(')
    }

    /// The byte position of the last proper closing quote `q` later on the current line, after
    /// byte `from`.
    fn last_proper_close_on_line(&self, from: usize, q: char) -> Option<usize> {
        let line_end = self.src[from..]
            .find('\n')
            .map_or(self.src.len(), |i| from + i);
        let seg = &self.src[from..line_end];
        let mut escaped = false;
        let mut last = None;
        for (i, c) in seg.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if c == '\\' && q != '’' {
                escaped = true;
                continue;
            }
            if c == q && self.proper_close(from + i, q.len_utf8()) {
                last = Some(from + i);
            }
        }
        last
    }

    fn quoted(&mut self, open: char, notes: &mut Vec<(String, Span)>) -> Result<Token, LexError> {
        let start = self.pos;
        let line = self.line;
        self.bump();
        let close = if open == '‘' { '’' } else { open };
        let typographic = matches!(open, '‘' | '’');
        let mut text = String::new();
        // Once one apostrophe has been read inside the string, the string closes at the last
        // proper closing quote of the line, and every quote before it is part of the text.
        let mut tolerant_end: Option<usize> = None;
        loop {
            let Some(c) = self.peek() else {
                return Err(LexError {
                    message: format!("unterminated quoted string opened with {open}"),
                    span: Span {
                        start,
                        end: self.pos,
                        line,
                    },
                });
            };
            if c == '\\' && !typographic {
                self.bump();
                match self.peek() {
                    Some(n) if n == close || n == '\\' => {
                        self.bump();
                        text.push(n);
                    }
                    _ => text.push('\\'),
                }
                continue;
            }
            if c == close {
                let at = self.pos;
                self.bump();
                let internal = match tolerant_end {
                    Some(end) => at < end,
                    None if !self.proper_close(at, c.len_utf8()) => {
                        tolerant_end = self.last_proper_close_on_line(self.pos, close);
                        tolerant_end.is_some() || is_contraction(&self.src[self.pos..])
                    }
                    None => false,
                };
                if internal {
                    notes.push((
                        "apostrophe inside a quoted string".to_string(),
                        Span {
                            start: at,
                            end: self.pos,
                            line: self.line,
                        },
                    ));
                    text.push(c);
                    continue;
                }
                break;
            }
            self.bump();
            text.push(c);
        }
        Ok(Token {
            kind: TokenKind::Quoted { text, typographic },
            span: Span {
                start,
                end: self.pos,
                line,
            },
        })
    }
}

/// Tokenize CLIF source.
pub fn lex(src: &str) -> Result<Lexed, LexError> {
    let mut lx = Lexer {
        src,
        pos: 0,
        line: 1,
    };
    let mut header = None;
    let mut tokens = Vec::new();
    let mut notes = Vec::new();
    while let Some(c) = lx.peek() {
        let start = lx.pos;
        let line = lx.line;
        if c.is_whitespace() || c == '\u{feff}' {
            // Whitespace, or a byte-order mark.
            lx.bump();
        } else if lx.rest().starts_with("/*") {
            let Some(len) = lx.rest()[2..].find("*/") else {
                return Err(LexError {
                    message: "unterminated block comment".into(),
                    span: Span {
                        start,
                        end: src.len(),
                        line,
                    },
                });
            };
            let end = start + 2 + len + 2;
            while lx.pos < end {
                lx.bump();
            }
            if header.is_none() {
                header = Some(src[start..end].to_string());
            }
        } else if lx.rest().starts_with("//") {
            while lx.peek().is_some_and(|c| c != '\n') {
                lx.bump();
            }
        } else if c == '(' || c == ')' {
            lx.bump();
            let kind = if c == '(' {
                TokenKind::LParen
            } else {
                TokenKind::RParen
            };
            tokens.push(Token {
                kind,
                span: Span {
                    start,
                    end: lx.pos,
                    line,
                },
            });
        } else if matches!(c, '\'' | '"' | '‘' | '’') {
            // A right quote `’` opening a string (COLORE has `’…’`) is read as typographic.
            tokens.push(lx.quoted(c, &mut notes)?);
        } else {
            while lx.peek().is_some_and(|c| !is_delimiter(c)) {
                lx.bump();
            }
            let s = src[start..lx.pos].to_string();
            let kind = if s.starts_with("...") {
                TokenKind::SeqMarker(s)
            } else if is_numeral(&s) {
                TokenKind::Numeral(s)
            } else {
                TokenKind::Name(s)
            };
            tokens.push(Token {
                kind,
                span: Span {
                    start,
                    end: lx.pos,
                    line,
                },
            });
        }
    }
    Ok(Lexed {
        header,
        tokens,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(src: &str) -> Vec<TokenKind> {
        lex(src)
            .unwrap()
            .tokens
            .into_iter()
            .map(|t| t.kind)
            .collect()
    }

    #[test]
    fn basic_tokens() {
        use TokenKind::*;
        assert_eq!(
            kinds("/* h */ (cl-imports http://colore.oor.net/a.clif) // c\n(p ...x 12 'a b')"),
            vec![
                LParen,
                Name("cl-imports".into()),
                Name("http://colore.oor.net/a.clif".into()),
                RParen,
                LParen,
                Name("p".into()),
                SeqMarker("...x".into()),
                Numeral("12".into()),
                Quoted {
                    text: "a b".into(),
                    typographic: false
                },
                RParen,
            ]
        );
        assert_eq!(
            lex("/* h */ /* g */ x").unwrap().header.as_deref(),
            Some("/* h */")
        );
    }

    #[test]
    fn quotes() {
        use TokenKind::*;
        assert_eq!(
            kinds("‘it’s’ 'a\\'b' \"q\""),
            vec![
                Quoted {
                    text: "it’s".into(),
                    typographic: true
                },
                Quoted {
                    text: "a'b".into(),
                    typographic: false
                },
                Quoted {
                    text: "q".into(),
                    typographic: false
                },
            ]
        );
        // ISO reading when no later close on the line: a string followed by a name.
        assert_eq!(
            kinds("('time interval't3)\n'x'"),
            vec![
                LParen,
                Quoted {
                    text: "time interval".into(),
                    typographic: false
                },
                Name("t3".into()),
                RParen,
                Quoted {
                    text: "x".into(),
                    typographic: false
                },
            ]
        );
        let l = lex("'the INT'th element'").unwrap();
        assert_eq!(l.notes.len(), 1);
        assert_eq!(
            l.tokens[0].kind,
            Quoted {
                text: "the INT'th element".into(),
                typographic: false
            }
        );
    }

    #[test]
    fn lines() {
        let l = lex("a\n\nb").unwrap();
        assert_eq!(l.tokens[1].span.line, 3);
    }
}

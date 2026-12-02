//! A reader for the S-expression subset of Milawa exports, building dense
//! DAG nodes directly, with Common Lisp `#n=` / `#n#` sharing.

use std::collections::HashMap;

use crate::{Error, NodeId, SyntaxArena};

enum Frame<'a> {
    List(Vec<NodeId>, Tail),
    Quote,
    Label(&'a str),
}

enum Tail {
    Proper,
    Awaiting,
    Dotted(NodeId),
}

/// Read S-expressions from UTF-8 Lisp text into a [`SyntaxArena`].
///
/// The reader follows the E3 corpus normalization, so equal text yields equal
/// arena records:
///
/// - line comments and nested `#| ... |#` block comments;
/// - `'x` as `(QUOTE x)`, dotted pairs, strings with `\` escapes;
/// - symbols folded to upper case, except within `|...|` or after `\`;
/// - unescaped signed decimal integers of any size, in canonical spelling;
/// - `NIL` (escaped or not) and `()` as the empty list;
/// - `#n=` labels a form and `#n#` refers back to it within one top-level
///   expression. A label must be complete before use, so no cycles.
///
/// ```
/// use covalence_proof_milawa::{Reader, SyntaxArena};
/// let mut arena = SyntaxArena::default();
/// let a = Reader::new("'(abc |MiX| +007 . nil)").read(&mut arena)?.unwrap();
/// let b = Reader::new("(QUOTE (ABC |MiX| 7))").read(&mut arena)?.unwrap();
/// assert_eq!(a, b);
/// assert!(Reader::new("#1=(A . #1#)").read(&mut arena).is_err());
/// # Ok::<(), covalence_proof_milawa::Error>(())
/// ```
pub struct Reader<'a> {
    rest: &'a str,
    len: usize,
}

impl<'a> Reader<'a> {
    /// Start a reader over one or more top-level expressions.
    pub fn new(input: &'a str) -> Self {
        Self {
            rest: input,
            len: input.len(),
        }
    }

    fn error(&self, reason: &'static str) -> Error {
        Error::Syntax {
            offset: self.len - self.rest.len(),
            reason,
        }
    }

    fn peek(&self) -> Option<char> {
        self.rest.chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.rest = &self.rest[c.len_utf8()..];
        Some(c)
    }

    fn skip(&mut self) -> Result<(), Error> {
        loop {
            self.rest = self.rest.trim_start();
            if self.rest.starts_with(';') {
                self.rest = self.rest.find('\n').map_or("", |end| &self.rest[end + 1..]);
            } else if let Some(rest) = self.rest.strip_prefix("#|") {
                self.rest = rest;
                let mut depth = 1;
                while depth != 0 {
                    if let Some(rest) = self.rest.strip_prefix("#|") {
                        self.rest = rest;
                        depth += 1;
                    } else if let Some(rest) = self.rest.strip_prefix("|#") {
                        self.rest = rest;
                        depth -= 1;
                    } else if self.bump().is_none() {
                        return Err(self.error("unterminated block comment"));
                    }
                }
            } else {
                return Ok(());
            }
        }
    }

    /// Read the next top-level expression into `arena`, or `None` at the end.
    pub fn read(&mut self, arena: &mut SyntaxArena) -> Result<Option<NodeId>, Error> {
        self.skip()?;
        if self.rest.is_empty() {
            return Ok(None);
        }
        let mut frames: Vec<Frame<'a>> = Vec::new();
        let mut labels: HashMap<&'a str, Option<NodeId>> = HashMap::new();
        loop {
            self.skip()?;
            let mut id = match self.peek() {
                None => return Err(self.error("incomplete expression")),
                Some('(') => {
                    self.bump();
                    frames.push(Frame::List(Vec::new(), Tail::Proper));
                    continue;
                }
                Some(')') => {
                    self.bump();
                    let Some(Frame::List(items, tail)) = frames.pop() else {
                        return Err(self.error("unexpected close parenthesis"));
                    };
                    let tail = match tail {
                        Tail::Proper => None,
                        Tail::Dotted(node) => Some(node),
                        Tail::Awaiting => return Err(self.error("missing dotted tail")),
                    };
                    arena.intern_list(&items, tail)?
                }
                Some('\'') => {
                    self.bump();
                    frames.push(Frame::Quote);
                    continue;
                }
                Some('#') => {
                    self.bump();
                    let digits = self.rest.trim_start_matches(|c: char| c.is_ascii_digit());
                    let label = &self.rest[..self.rest.len() - digits.len()];
                    if label.is_empty() {
                        return Err(self.error("unsupported reader macro"));
                    }
                    let label = label.trim_start_matches('0');
                    self.rest = digits;
                    match self.bump() {
                        Some('=') => {
                            if labels.insert(label, None).is_some() {
                                return Err(self.error("duplicate reader label"));
                            }
                            frames.push(Frame::Label(label));
                            continue;
                        }
                        Some('#') => labels
                            .get(label)
                            .copied()
                            .flatten()
                            .ok_or_else(|| self.error("undefined or cyclic reader label"))?,
                        _ => return Err(self.error("invalid reader label")),
                    }
                }
                Some('"') => {
                    self.bump();
                    let text = self.escaped_until('"')?;
                    arena.intern_str(&text)?
                }
                Some(_) => {
                    let (text, escaped) = self.token()?;
                    if !escaped && text == "." {
                        match frames.last_mut() {
                            Some(Frame::List(items, tail @ Tail::Proper)) if !items.is_empty() => {
                                *tail = Tail::Awaiting;
                                continue;
                            }
                            _ => return Err(self.error("misplaced dot")),
                        }
                    }
                    if text == "NIL" {
                        arena.intern_nil()?
                    } else if let Some(number) = (!escaped).then(|| integer(&text)).flatten() {
                        arena.intern_int(&number)?
                    } else {
                        arena.intern_sym(&text)?
                    }
                }
            };
            loop {
                match frames.last_mut() {
                    None => return Ok(Some(id)),
                    Some(Frame::List(items, tail)) => {
                        match tail {
                            Tail::Proper => items.push(id),
                            Tail::Awaiting => *tail = Tail::Dotted(id),
                            Tail::Dotted(_) => {
                                return Err(self.error("extra form after dotted tail"));
                            }
                        }
                        break;
                    }
                    Some(Frame::Quote) => {
                        frames.pop();
                        let quote = arena.intern_sym("QUOTE")?;
                        id = arena.intern_list(&[quote, id], None)?;
                    }
                    Some(Frame::Label(_)) => {
                        let Some(Frame::Label(label)) = frames.pop() else {
                            unreachable!("the last frame is a label")
                        };
                        labels.insert(label, Some(id));
                    }
                }
            }
        }
    }

    fn escaped_until(&mut self, end: char) -> Result<String, Error> {
        let mut text = String::new();
        loop {
            match self.bump() {
                Some(c) if c == end => return Ok(text),
                Some('\\') => {
                    text.push(self.bump().ok_or_else(|| self.error("incomplete escape"))?)
                }
                Some(c) => text.push(c),
                None => return Err(self.error("unterminated escaped text")),
            }
        }
    }

    fn token(&mut self) -> Result<(String, bool), Error> {
        let mut text = String::new();
        let mut escaped = false;
        while let Some(c) = self.peek().filter(|c| !delimiter(*c)) {
            self.bump();
            match c {
                '|' => {
                    text.push_str(&self.escaped_until('|')?);
                    escaped = true;
                }
                '\\' => {
                    text.push(
                        self.bump()
                            .ok_or_else(|| self.error("incomplete symbol escape"))?,
                    );
                    escaped = true;
                }
                _ => text.extend(c.to_uppercase()),
            }
        }
        if text.is_empty() && !escaped {
            return Err(self.error("unsupported reader character"));
        }
        Ok((text, escaped))
    }
}

fn delimiter(c: char) -> bool {
    c.is_whitespace() || matches!(c, '(' | ')' | '\'' | '"' | ';' | '#' | '`' | ',')
}

/// The canonical spelling of a signed decimal integer token, if it is one.
pub(crate) fn integer(text: &str) -> Option<String> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let significant = digits.trim_start_matches('0');
    Some(if significant.is_empty() {
        "0".into()
    } else if text.starts_with('-') {
        format!("-{significant}")
    } else {
        significant.into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Option<NodeId>, Error> {
        Reader::new(text).read(&mut SyntaxArena::default())
    }

    #[test]
    fn labels_must_be_complete_unique_and_scoped() {
        for (input, expected) in [
            ("(#7# #7=A)", "undefined or cyclic reader label"),
            ("(#7=A #007=B)", "duplicate reader label"),
            ("#7=(A . #7#)", "undefined or cyclic reader label"),
        ] {
            assert!(
                matches!(read(input), Err(Error::Syntax { reason, .. }) if reason == expected),
                "{input}"
            );
        }
        let mut arena = SyntaxArena::default();
        let mut reader = Reader::new("(#7=A) #7#");
        assert!(reader.read(&mut arena).unwrap().is_some());
        assert!(reader.read(&mut arena).is_err());
    }

    #[test]
    fn malformed_syntax_is_rejected() {
        for input in [
            ")",
            "(",
            "(A .)",
            "(A . B C)",
            "(. A)",
            "#| open",
            "|open",
            "',",
            "#.",
            "#=X",
            "\"x\\",
        ] {
            assert!(matches!(read(input), Err(Error::Syntax { .. })), "{input}");
        }
    }

    #[test]
    fn normalization_matches_the_corpus_reader() {
        let mut arena = SyntaxArena::default();
        let a =
            Reader::new("; c\n#| a #| b |# c |# '(abc |MiX| |4| +0003 -000 \"a\\\"b\" t . nil)")
                .read(&mut arena)
                .unwrap()
                .unwrap();
        let b = Reader::new("(QUOTE (ABC |MiX| |4| 3 0 \"a\\\"b\" T))")
            .read(&mut arena)
            .unwrap()
            .unwrap();
        assert_eq!(a, b);
        let nil = Reader::new("()").read(&mut arena).unwrap();
        assert_eq!(nil, Reader::new("|NIL|").read(&mut arena).unwrap());
        assert_ne!(
            Reader::new("MIX").read(&mut arena).unwrap(),
            Reader::new("|MiX|").read(&mut arena).unwrap()
        );
    }
}

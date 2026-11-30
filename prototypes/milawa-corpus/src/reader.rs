use std::{collections::HashMap, sync::Arc};

use crate::{Arena, Error, Node, NodeId, invalid};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Raw {
    Nil,
    Sym(u32),
    Int(u32),
    Str(u32),
    Cons(NodeId, NodeId),
}

#[derive(Default)]
pub(crate) struct Graph {
    pub(crate) nodes: Vec<Raw>,
    pub(crate) atoms: Vec<Arc<str>>,
    atom_index: HashMap<Arc<str>, u32>,
}

impl Graph {
    fn push(&mut self, node: Raw) -> Result<NodeId, Error> {
        let id =
            NodeId(u32::try_from(self.nodes.len()).map_err(|_| invalid("syntax exceeds u32"))?);
        self.nodes.push(node);
        Ok(id)
    }

    fn intern(&mut self, text: String) -> Result<u32, Error> {
        if let Some(&id) = self.atom_index.get(text.as_str()) {
            return Ok(id);
        }
        let id = u32::try_from(self.atoms.len()).map_err(|_| invalid("atoms exceed u32"))?;
        let text: Arc<str> = text.into();
        self.atoms.push(text.clone());
        self.atom_index.insert(text, id);
        Ok(id)
    }
}

enum Frame<'a> {
    List(Vec<NodeId>, Tail),
    Quote,
    Label(&'a str),
}

#[derive(Default)]
enum Tail {
    #[default]
    Proper,
    Awaiting,
    Dotted(NodeId),
}

/// Read S-expressions from a UTF-8 Milawa export.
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

    /// Read one expression, resolving labels in its own scope.
    pub fn read_arena(&mut self) -> Result<Option<Arena>, Error> {
        self.expression()?
            .map(|(graph, root)| Arena::lower(&graph, root))
            .transpose()
    }

    /// Visit events in a sequence of forms or a single exported list.
    ///
    /// Label definitions in an exported list can be shared across its events.
    pub fn events(
        &mut self,
        mut visit: impl FnMut(Event) -> Result<(), Error>,
    ) -> Result<(), Error> {
        while let Some((graph, root)) = self.expression()? {
            match &graph.nodes[root.0 as usize] {
                Raw::Nil => {}
                Raw::Cons(head, _) if matches!(graph.nodes[head.0 as usize], Raw::Sym(_)) => {
                    visit(Event::from_arena(Arena::lower(&graph, root)?)?)?;
                }
                Raw::Cons(..) => {
                    let mut cursor = root;
                    loop {
                        match graph.nodes[cursor.0 as usize] {
                            Raw::Nil => break,
                            Raw::Cons(head, next) => {
                                visit(Event::from_arena(Arena::lower(&graph, head)?)?)?;
                                cursor = next;
                            }
                            _ => return Err(self.error("expected a proper event list")),
                        }
                    }
                }
                _ => return Err(self.error("expected an event or event list")),
            }
        }
        Ok(())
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

    fn expression(&mut self) -> Result<Option<(Graph, NodeId)>, Error> {
        self.skip()?;
        if self.rest.is_empty() {
            return Ok(None);
        }
        let mut graph = Graph::default();
        let nil = graph.push(Raw::Nil)?;
        let mut frames = Vec::new();
        let mut labels = HashMap::new();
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
                    let mut cdr = match tail {
                        Tail::Proper => nil,
                        Tail::Dotted(node) => node,
                        Tail::Awaiting => return Err(self.error("missing dotted tail")),
                    };
                    for car in items.into_iter().rev() {
                        cdr = graph.push(Raw::Cons(car, cdr))?;
                    }
                    cdr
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
                    let atom = graph.intern(self.escaped_until('"')?)?;
                    graph.push(Raw::Str(atom))?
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
                        nil
                    } else if let Some(number) = (!escaped).then(|| integer(&text)).flatten() {
                        let atom = graph.intern(number)?;
                        graph.push(Raw::Int(atom))?
                    } else {
                        let atom = graph.intern(text)?;
                        graph.push(Raw::Sym(atom))?
                    }
                }
            };
            loop {
                match frames.last_mut() {
                    None => {
                        graph.atom_index = HashMap::new();
                        return Ok(Some((graph, id)));
                    }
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
                        let atom = graph.intern("QUOTE".into())?;
                        let quote = graph.push(Raw::Sym(atom))?;
                        let arg = graph.push(Raw::Cons(id, nil))?;
                        id = graph.push(Raw::Cons(quote, arg))?;
                    }
                    Some(Frame::Label(_)) => {
                        let Some(Frame::Label(label)) = frames.pop() else {
                            unreachable!()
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

/// The recognized shape of a Milawa event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    /// A function declaration. Remaining arguments hold hints or proofs.
    Define,
    /// A theorem declaration. Any proof remains syntax until a checker accepts it.
    Verify,
    /// A witness declaration.
    Skolem,
    /// A builder switch, optionally carrying an explicit epoch target.
    Switch,
    /// A finalization marker.
    Finish,
    /// An additional event tag whose original arguments are retained.
    Custom {
        /// The event symbol.
        tag: String,
    },
}

/// The interpreted arguments of an event, pointing into its arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventFields<'a> {
    /// A function's syntax and optional termination data.
    Definition {
        /// Formal parameters.
        formals: NodeId,
        /// Function body.
        body: NodeId,
        /// Optional termination measure.
        measure: Option<NodeId>,
        /// Hints or proof data following the measure.
        proofs: &'a [NodeId],
    },
    /// A theorem's syntax and proof data.
    Theorem {
        /// The theorem formula.
        formula: NodeId,
        /// Proof witnesses or source references.
        proof: &'a [NodeId],
    },
    /// A Skolem introduction's witness syntax.
    Skolem {
        /// Bound variable.
        bound: NodeId,
        /// Free variables.
        free: NodeId,
        /// Body and any auxiliary witness arguments.
        witness: &'a [NodeId],
    },
    /// A checker switch.
    Switch {
        /// Explicit destination level if supplied.
        target: Option<u32>,
        /// Candidate checker symbol.
        builder: NodeId,
        /// Inline certificate and any auxiliary arguments.
        certificate: &'a [NodeId],
    },
    /// An event whose payload is available through the original arena.
    Other,
}

/// A decoded event and its canonical syntax.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    kind: EventKind,
    tag: String,
    arguments: Vec<NodeId>,
    tail: NodeId,
    target: Option<u32>,
    arena: Arena,
}

impl Event {
    /// Decode a proper event list with a symbol tag.
    pub fn from_arena(arena: Arena) -> Result<Self, Error> {
        let (tag_id, mut cursor) = arena
            .cons(arena.root())
            .ok_or_else(|| invalid("expected event list"))?;
        let tag = arena
            .symbol(tag_id)
            .ok_or_else(|| invalid("expected event tag"))?
            .to_owned();
        let mut arguments = Vec::new();
        while let Some((head, next)) = arena.cons(cursor) {
            arguments.push(head);
            cursor = next;
        }
        let (kind, minimum) = match tag.as_str() {
            "DEFINE" | "DEFUN" => (EventKind::Define, 3),
            "VERIFY" => (EventKind::Verify, 3),
            "THEOREM" => (EventKind::Verify, 2),
            "SKOLEM" => (EventKind::Skolem, 4),
            "SWITCH" => (EventKind::Switch, 1),
            "FINISH" => (EventKind::Finish, 0),
            _ => (EventKind::Custom { tag: tag.clone() }, 0),
        };
        if arguments.len() < minimum {
            return Err(invalid("too few event arguments"));
        }
        if !matches!(kind, EventKind::Custom { .. }) && arena.node(cursor) != Some(Node::Nil) {
            return Err(invalid("expected proper event arguments"));
        }
        let target = if kind == EventKind::Switch {
            arena
                .integer(arguments[0])
                .map(|n| n.parse().map_err(|_| invalid("invalid epoch target")))
                .transpose()?
        } else {
            None
        };
        let event = Self {
            kind,
            tag,
            arguments,
            tail: cursor,
            target,
            arena,
        };
        if matches!(
            event.kind,
            EventKind::Define | EventKind::Verify | EventKind::Skolem
        ) && event.name().is_none()
        {
            return Err(invalid("expected declaration name"));
        }
        if event.kind == EventKind::Switch {
            let builder = usize::from(target.is_some());
            if (target.is_some() && event.arguments.len() < 3)
                || event.arena.symbol(event.arguments[builder]).is_none()
            {
                return Err(invalid(
                    "expected switch builder and any required certificate",
                ));
            }
        }
        Ok(event)
    }

    /// Return the recognized event kind.
    pub fn kind(&self) -> &EventKind {
        &self.kind
    }

    /// Return the original normalized event tag.
    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// Return the arguments in source order, as arena node IDs.
    pub fn arguments(&self) -> &[NodeId] {
        &self.arguments
    }

    /// Return the declared name for definition, theorem and Skolem events.
    pub fn name(&self) -> Option<&str> {
        match self.kind {
            EventKind::Define | EventKind::Verify | EventKind::Skolem => {
                self.arena.symbol(self.arguments[0])
            }
            _ => None,
        }
    }

    /// Return the event syntax, including all auxiliary arguments.
    pub fn arena(&self) -> &Arena {
        &self.arena
    }

    /// Return the numeric destination when a switch carries an epoch target.
    pub fn epoch_target(&self) -> Option<u32> {
        self.target
    }

    /// Return the argument list tail, which can be dotted for custom events.
    pub fn tail(&self) -> NodeId {
        self.tail
    }

    /// Return the recognized fields as arena node IDs.
    pub fn fields(&self) -> EventFields<'_> {
        let args = self.arguments.as_slice();
        match self.kind {
            EventKind::Define => EventFields::Definition {
                formals: args[1],
                body: args[2],
                measure: args.get(3).copied(),
                proofs: args.get(4..).unwrap_or_default(),
            },
            EventKind::Verify => EventFields::Theorem {
                formula: args[1],
                proof: &args[2..],
            },
            EventKind::Skolem => EventFields::Skolem {
                bound: args[1],
                free: args[2],
                witness: &args[3..],
            },
            EventKind::Switch => {
                let offset = usize::from(self.target.is_some());
                EventFields::Switch {
                    target: self.target,
                    builder: args[offset],
                    certificate: &args[offset + 1..],
                }
            }
            _ => EventFields::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arena(input: &str) -> Arena {
        Reader::new(input).read_arena().unwrap().unwrap()
    }

    #[test]
    fn reader_normalizes_numbers_symbols_lists_and_quotes() {
        let a = arena(
            "; line\n#| Outer #| nested |# done |# '(abc |MiX| |4| +0003 -000 -000123456789012345678901234567890 \"a\\\"b\" t . nil)",
        );
        let b = arena("(QUOTE (ABC |MiX| |4| 3 0 -123456789012345678901234567890 \"a\\\"b\" T))");
        assert_eq!(a, b);
        assert_eq!(arena(&a.to_sexpr().unwrap()), a);
        assert_ne!(arena("MIX"), arena("|MiX|"));
        assert_ne!(arena("\"MIX\""), arena("MIX"));
        assert_eq!(arena("()"), arena("|NIL|"));
    }

    #[test]
    fn reader_rejects_duplicate_undefined_and_cyclic_labels() {
        for (input, expected) in [
            ("(#7# #7=A)", "undefined or cyclic reader label"),
            ("(#7=A #007=B)", "duplicate reader label"),
            ("#7=(A . #7#)", "undefined or cyclic reader label"),
            ("(#7=A) #7#", "undefined or cyclic reader label"),
        ] {
            let mut reader = Reader::new(input);
            if input == "(#7=A) #7#" {
                assert!(reader.read_arena().unwrap().is_some());
            }
            assert!(
                matches!(reader.read_arena(), Err(Error::Syntax { reason, .. }) if reason == expected)
            );
        }
    }

    #[test]
    fn reader_rejects_malformed_syntax() {
        for input in [
            ")",
            "(",
            "(A .)",
            "(A . B C)",
            "(. A)",
            "#| unclosed",
            "|open",
            "',",
            "#.",
            "#=X",
            "\"x\\",
        ] {
            assert!(
                matches!(Reader::new(input).read_arena(), Err(Error::Syntax { .. })),
                "{input}"
            );
        }
    }

    #[test]
    fn event_fields_preserve_native_and_custom_arguments() {
        let mut events = Vec::new();
        Reader::new("((DEFUN F (X) X 1) (THEOREM L T X) (SKOLEM W Y (X) (F X)) (SWITCH |checker.next|) (VENDOR A . B) (FINISH))").events(|event| {
            events.push(event);
            Ok(())
        }).unwrap();
        assert!(matches!(
            events[0].fields(),
            EventFields::Definition {
                measure: Some(_),
                proofs: [],
                ..
            }
        ));
        assert!(matches!(
            events[1].fields(),
            EventFields::Theorem { proof: [_], .. }
        ));
        assert!(matches!(
            events[2].fields(),
            EventFields::Skolem { witness: [_], .. }
        ));
        let EventFields::Switch {
            target: None,
            builder,
            certificate: [],
        } = events[3].fields()
        else {
            panic!("expected native switch")
        };
        assert_eq!(events[3].arena().symbol(builder), Some("checker.next"));
        assert_eq!(events[4].arena().symbol(events[4].tail()), Some("B"));
        assert_eq!(events[5].kind(), &EventKind::Finish);
    }
}

//! Extensible syntax trees supplied by a parser with its own Lean environment.
//!
//! This module models parser output; it does not implement Lean's parser or
//! infer declarations from syntax-kind labels. Original text remains available
//! even when a consumer does not understand a custom node.

use std::ops::Range;

/// An index into one syntax tree's bottom-up node arena.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeId(pub usize);

/// A parser-produced syntax payload, without executable source interpolation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Payload {
    /// A token, whose exact spelling is available through its source span.
    Atom,
    /// An identifier's parser-reported spelling, before elaboration resolves it.
    Identifier(String),
    /// A syntax-kind label and ordered children, including custom syntax kinds.
    Node {
        /// The parser's fully qualified kind label; consumers may not recognize it.
        kind: String,
        /// Child arena indices, each smaller than the parent index.
        children: Vec<NodeId>,
    },
    /// A missing token inserted during error recovery.
    Missing,
}

/// One parser node and its optional original-source location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// UTF-8 byte range in the original source; absent for synthetic nodes.
    pub span: Option<Range<usize>>,
    /// The syntax information supplied by the parser.
    pub payload: Payload,
}

/// A validated, acyclic syntax arena retaining the complete original source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tree {
    source: String,
    nodes: Vec<Node>,
    roots: Vec<NodeId>,
}

/// An invalid arena index, cycle-producing child, or UTF-8 source range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, covalence_lib_error::snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    /// A root or child index does not identify an allowed arena node.
    #[snafu(display("invalid syntax arena index"))]
    Index,
    /// A source range is reversed, out of bounds, or splits a UTF-8 code point.
    #[snafu(display("invalid syntax source span"))]
    Span,
}
impl Tree {
    /// Validate parser output, requiring every child to precede its parent.
    ///
    /// Unknown syntax-kind labels and synthetic nodes are preserved. This checks
    /// structural integrity only, not whether the text is valid Lean.
    pub fn new(source: String, nodes: Vec<Node>, roots: Vec<NodeId>) -> Result<Self, Error> {
        for (index, node) in nodes.iter().enumerate() {
            if node
                .span
                .as_ref()
                .is_some_and(|span| source.get(span.clone()).is_none())
            {
                return Err(Error::Span);
            }
            if let Payload::Node { children, .. } = &node.payload
                && children.iter().any(|child| child.0 >= index)
            {
                return Err(Error::Index);
            }
        }
        if roots.iter().any(|root| root.0 >= nodes.len()) {
            return Err(Error::Index);
        }
        Ok(Self {
            source,
            nodes,
            roots,
        })
    }
    /// Return the exact input, including comments and whitespace.
    pub fn source(&self) -> &str {
        &self.source
    }
    /// Return the arena in bottom-up order.
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }
    /// Return the ordered top-level syntax nodes.
    pub fn roots(&self) -> &[NodeId] {
        &self.roots
    }
    /// Look up a node without assuming an index belongs to this tree.
    pub fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id.0)
    }
    /// Return a node's original spelling, if it has a source location.
    pub fn text(&self, id: NodeId) -> Option<&str> {
        self.node(id)?
            .span
            .as_ref()
            .map(|span| &self.source[span.clone()])
    }
}

/// A syntax parser configured with its language version and imported environment.
///
/// Implementations own parser extensions, resource limits, diagnostics and
/// environment identity. A regex outline is not an implementation of this trait.
/// No Lean parser bridge is shipped yet.
pub trait Parser {
    /// Parser-specific failure and diagnostic information.
    type Error;
    /// Parse source using this backend's configured environment.
    fn parse(&self, source: &str) -> Result<Tree, Self::Error>;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_custom_syntax_and_trivia_survive() {
        let source = "-- custom\n★";
        let tree = Tree::new(
            source.into(),
            vec![
                Node {
                    span: Some(10..13),
                    payload: Payload::Atom,
                },
                Node {
                    span: Some(10..13),
                    payload: Payload::Node {
                        kind: "Extension.myCommand".into(),
                        children: vec![NodeId(0)],
                    },
                },
                Node {
                    span: None,
                    payload: Payload::Missing,
                },
            ],
            vec![NodeId(1)],
        )
        .unwrap();
        assert_eq!(tree.source(), source);
        assert_eq!(tree.text(NodeId(0)), Some("★"));
        assert_eq!(tree.text(NodeId(2)), None);
        assert_eq!(tree.node(NodeId(99)), None);
    }
    #[test]
    fn rejects_invalid_utf8_spans_and_cycles() {
        assert_eq!(
            Tree::new(
                "★".into(),
                vec![Node {
                    span: Some(0..1),
                    payload: Payload::Atom
                }],
                vec![]
            ),
            Err(Error::Span)
        );
        assert_eq!(
            Tree::new(
                String::new(),
                vec![Node {
                    span: None,
                    payload: Payload::Node {
                        kind: "cycle".into(),
                        children: vec![NodeId(0)]
                    }
                }],
                vec![]
            ),
            Err(Error::Index)
        );
        assert_eq!(
            Tree::new(String::new(), vec![], vec![NodeId(0)]),
            Err(Error::Index)
        );
    }
}

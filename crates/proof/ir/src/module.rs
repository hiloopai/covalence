use crate::{Name, Term};

/// An explicitly typed declaration parameter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parameter {
    /// The binder name, validated or escaped by the selected backend.
    pub name: String,
    /// The parameter's type.
    pub ty: Term,
}
/// The declaration forms supported by the construction IR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeclarationKind {
    /// A transparent definition with a value.
    Definition,
    /// A theorem with an explicit proof term, rather than a target-specific tactic.
    Theorem,
}
/// A typed definition or theorem and its explicitly supplied body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declaration {
    /// Whether the declaration is a definition or theorem.
    pub kind: DeclarationKind,
    /// The declared name, relative to the enclosing namespace.
    pub name: Name,
    /// Explicit binders in source order.
    pub parameters: Vec<Parameter>,
    /// The result type after binding the parameters.
    pub ty: Term,
    /// A definition value or theorem proof term.
    pub value: Term,
}
/// A source file assembled independently of formatting and filesystem writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Module {
    /// Logical module identity; backends need not emit it as a namespace.
    pub name: Name,
    /// Logical library imports in source order.
    pub imports: Vec<Name>,
    /// Namespaces made available without qualification.
    pub opens: Vec<Name>,
    /// An optional namespace containing the declarations.
    pub namespace: Option<Name>,
    /// Definitions and theorems in dependency order.
    pub declarations: Vec<Declaration>,
}
impl Module {
    /// Construct an empty source module with the supplied logical identity.
    pub fn new(name: Name) -> Self {
        Self {
            name,
            imports: Vec::new(),
            opens: Vec::new(),
            namespace: None,
            declarations: Vec::new(),
        }
    }
}

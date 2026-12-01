#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

/// Whether an observation is a source estimate or an elaborated fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evidence {
    /// Textual discovery without name resolution or macro expansion.
    SourceEstimate,
    /// Read from an elaborated environment, without asserting it was checked.
    Elaborated,
}
/// How completely a provider enumerated the requested facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    /// Some constructs or dependencies may be missing.
    Partial,
    /// All facts in the explicitly requested scope were enumerated.
    Complete,
}
/// A discoverable compilation unit, independent of its storage location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit<K> {
    /// Provider-owned identity, not a display name or filesystem convention.
    pub key: K,
    /// Human-readable module or file label.
    pub label: String,
}
/// Broad symbol classes useful across prover frontends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A named proposition with a proof.
    Theorem,
    /// A named definition, including opaque definitions.
    Definition,
    /// An assumed proposition or primitive declaration.
    Axiom,
    /// A type declaration or family of types.
    Type,
    /// A parser, notation, macro or elaborator extension.
    Syntax,
    /// A declaration not classified by this adapter.
    Other,
}
/// One declaration or syntax extension reported by a provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Symbol<K> {
    /// Provider-owned identity, including the unit context where needed.
    pub key: K,
    /// Human-readable name; anonymous declarations may have no name.
    pub label: Option<String>,
    /// The broad declaration class.
    pub kind: Kind,
    /// A 1-based source line, when known.
    pub line: Option<usize>,
}
/// A reference to a unit or declaration without conflating their identities.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entity<U, S> {
    /// A compilation unit.
    Unit(U),
    /// A declaration or syntax extension.
    Symbol(S),
}
/// Why one entity depends on another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// An explicit module import.
    Import,
    /// A reference in a declaration's type.
    Type,
    /// A reference in a definition body or proof.
    Body,
    /// A dependency on parsing, macro expansion or elaboration support.
    Syntax,
}
/// A directed dependency; source depends on target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dependency<U, S> {
    /// The dependent entity.
    pub source: Entity<U, S>,
    /// The required entity, possibly outside the inspected unit.
    pub target: Entity<U, S>,
    /// The observed dependency role.
    pub role: Role,
}
/// Observations from a single compilation unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inspection<U, S> {
    /// The inspected unit.
    pub unit: Unit<U>,
    /// How facts were obtained; elaborated does not mean kernel-verified.
    pub evidence: Evidence,
    /// Whether all declarations in the unit were enumerated.
    pub symbols_coverage: Coverage,
    /// Whether all dependency roles were enumerated.
    pub dependencies_coverage: Coverage,
    /// Discovered declarations, including syntax if the provider reports it.
    pub symbols: Vec<Symbol<S>>,
    /// Directed dependencies with their roles preserved.
    pub dependencies: Vec<Dependency<U, S>>,
}
/// A replaceable discovery and inspection backend bound to one project snapshot.
///
/// Implementations own source lookup, language versions and imported environments.
/// Enumeration errors must not silently become an empty successful project.
pub trait Provider {
    /// Identity of a unit within this provider snapshot.
    type UnitKey: Clone + Eq;
    /// Identity of a declaration within this provider snapshot.
    type SymbolKey: Clone + Eq;
    /// Lookup, decoding or language-specific inspection failure.
    type Error;
    /// Enumerate the compilation units visible in this snapshot.
    fn units(&self) -> Result<Vec<Unit<Self::UnitKey>>, Self::Error>;
    /// Inspect one unit without assuming its key is a filesystem path.
    fn inspect(
        &self,
        key: &Self::UnitKey,
    ) -> Result<Inspection<Self::UnitKey, Self::SymbolKey>, Self::Error>;
}

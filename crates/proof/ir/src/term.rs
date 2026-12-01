use crate::Error;

/// A structured global name whose components remain distinct.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Name(Vec<String>);
impl Name {
    /// Construct a name without assuming a target language's identifier syntax.
    pub fn new(parts: impl IntoIterator<Item = impl Into<String>>) -> Result<Self, Error> {
        let parts: Vec<String> = parts.into_iter().map(Into::into).collect();
        if parts.is_empty() || parts.iter().any(String::is_empty) {
            return Err(Error::EmptyName);
        }
        Ok(Self(parts))
    }
    /// Return components in outermost-to-innermost order.
    pub fn parts(&self) -> &[String] {
        &self.0
    }
}
/// A canonical, arbitrary-precision natural literal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Natural(String);
impl Natural {
    /// Validate decimal digits, rejecting signs, whitespace and leading zeros.
    pub fn new(value: impl Into<String>) -> Result<Self, Error> {
        let value = value.into();
        if value.is_empty()
            || !value.bytes().all(|b| b.is_ascii_digit())
            || (value.len() > 1 && value.starts_with('0'))
        {
            return Err(Error::InvalidNatural);
        }
        Ok(Self(value))
    }
    /// Return canonical decimal digits without narrowing to a machine integer.
    pub fn digits(&self) -> &str {
        &self.0
    }
}
impl From<u64> for Natural {
    fn from(value: u64) -> Self {
        Self(value.to_string())
    }
}
/// The two sorts supported by this deliberately limited construction IR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sort {
    /// The sort of propositions.
    Prop,
    /// The first universe of types; higher universes are not represented yet.
    Type,
}
/// A structured source term, independent of any target language's punctuation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Term {
    /// A reference to a global symbol, such as a library constant.
    Global(Name),
    /// A reference to a locally bound variable.
    Local(String),
    /// An unsigned decimal literal; its type is supplied by context.
    Natural(Natural),
    /// A string value, never executable source text.
    String(String),
    /// A proposition or type sort.
    Sort(Sort),
    /// Function application in left-to-right argument order.
    Apply {
        /// The function being applied.
        function: Box<Term>,
        /// Explicit arguments in application order.
        arguments: Vec<Term>,
    },
    /// An algebraic constructor application with its full logical symbol name.
    Constructor {
        /// The constructor's logical symbol.
        name: Name,
        /// Constructor fields in declaration order.
        arguments: Vec<Term>,
    },
    /// A nondependent function type.
    Arrow {
        /// The argument type.
        domain: Box<Term>,
        /// The result type.
        codomain: Box<Term>,
    },
}
impl Term {
    /// Construct an application without encoding it as target source text.
    pub fn apply(function: Term, arguments: impl IntoIterator<Item = Term>) -> Self {
        Self::Apply {
            function: Box::new(function),
            arguments: arguments.into_iter().collect(),
        }
    }
}

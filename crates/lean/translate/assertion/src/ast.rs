use covalence_proof_ir::Natural;
/// Supported mathematical-integer arithmetic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arithmetic {
    /// Integer addition.
    Add,
    /// Integer subtraction.
    Subtract,
    /// Integer multiplication.
    Multiply,
}
/// Supported comparisons over mathematical integers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comparison {
    /// Equality.
    Equal,
    /// Negated equality.
    NotEqual,
    /// Strictly less than.
    Less,
    /// Less than or equal.
    LessEqual,
    /// Strictly greater than.
    Greater,
    /// Greater than or equal.
    GreaterEqual,
}
/// Supported propositional connectives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Logic {
    /// Conjunction.
    And,
    /// Disjunction.
    Or,
    /// Material implication.
    Implies,
}
/// A mathematical-integer expression, before target-library lowering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expr {
    /// An unsigned literal, without a machine-integer bound.
    Lit(Natural),
    /// A named environment entry, not a target-language identifier.
    Var(String),
    /// Integer negation.
    Neg(Box<Expr>),
    /// A binary arithmetic operation.
    Bin(Arithmetic, Box<Expr>, Box<Expr>),
}
/// A proposition over the mathematical-integer assertion fragment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Formula {
    /// A proposition constant.
    Bool(bool),
    /// A comparison of integer expressions.
    Cmp(Comparison, Expr, Expr),
    /// Propositional negation.
    Not(Box<Formula>),
    /// A binary propositional operation.
    Bin(Logic, Box<Formula>, Box<Formula>),
}
/// Parsed preconditions and postconditions in source order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contract {
    /// Preconditions, empty for a standalone assertion.
    pub pre: Vec<Formula>,
    /// Postconditions, exactly one for a standalone assertion.
    pub post: Vec<Formula>,
}

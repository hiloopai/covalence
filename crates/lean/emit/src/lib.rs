#![doc = include_str!("../README.md")]
#![deny(missing_docs)]
mod render;
pub use render::Lean;

/// A target-specific emission error; no partial source is returned.
#[derive(Debug, PartialEq, Eq, covalence_lib_error::snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    /// A component cannot be represented as a Lean identifier.
    #[snafu(display("cannot represent Lean identifier {name:?}"))]
    Identifier {
        /// The offending name component.
        name: String,
    },
    /// A configured traversal or output budget was exceeded.
    #[snafu(display("Lean emission exceeded its {budget} budget"))]
    Limit {
        /// The exhausted budget: depth, nodes or bytes.
        budget: &'static str,
    },
}
/// Budgets for a single module or standalone-term rendering operation.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum nested term depth.
    pub depth: usize,
    /// Maximum visited terms, including parameter types.
    pub nodes: usize,
    /// Maximum UTF-8 source length in bytes.
    pub bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            depth: 256,
            nodes: 1_000_000,
            bytes: 64 * 1024 * 1024,
        }
    }
}

/// Quote a Lean string value without treating it as source syntax.
///
/// This standalone helper does not impose a length budget. Render a module or
/// term through [`Lean`] when budgets are required.
pub fn string_literal(value: &str) -> String {
    let mut out = String::new();
    let _: Result<(), std::convert::Infallible> = quoted_with(value, |piece| {
        out.push_str(piece);
        Ok(())
    });
    out
}
pub(crate) fn quoted_with<E>(
    value: &str,
    mut put: impl FnMut(&str) -> Result<(), E>,
) -> Result<(), E> {
    put("\"")?;
    for c in value.chars() {
        match c {
            '"' => put("\\\"")?,
            '\\' => put("\\\\")?,
            '\n' => put("\\n")?,
            '\r' => put("\\r")?,
            '\t' => put("\\t")?,
            c if c.is_control() => put(&format!("\\u{:04x}", c as u32))?,
            c => {
                let mut buf = [0u8; 4];
                put(c.encode_utf8(&mut buf))?;
            }
        }
    }
    put("\"")
}

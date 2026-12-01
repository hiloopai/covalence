#![deny(missing_docs)]
//! Reading Lean source text without Lean: comments and strings
//! ([`lexer`]), module headers ([`header`]) and a column-0 declaration
//! outline ([`outline`]). Fast and deliberately approximate; exact facts need
//! the elaborated environment.

pub mod header;
pub mod lexer;
pub mod outline;

/// Extensible parser-output trees retaining source and unknown syntax kinds.
pub mod syntax;

/// Storage-independent source catalogs implementing approximate project discovery.
pub mod discover;

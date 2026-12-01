#![deny(missing_docs)]
//! An upstream CASL importer skeleton with data models and database schema.
//!
//! Lexer, parser, printer, analysis and emitter placeholders panic when called.
//! The intended output uses Silmaril's formal CASL encodings; it is not produced
//! by a complete translator in this snapshot. See the port inventory for scope.

pub mod analysis;
pub mod ast;
pub mod coverage;
pub mod db;
pub mod emit;
pub mod lexer;
pub mod parser;
pub mod printer;
pub mod vendor;

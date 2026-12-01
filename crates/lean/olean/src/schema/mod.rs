//! A reader for Lean 4 `.olean` files.
//!
//! Layers, from format to meaning:
//! - [`mod@crate::schema::format`]: the file header and the address space of a module's parts;
//! - [`crate::schema::object`]: typed views of runtime objects (`lean.h` layouts);
//! - [`layout`]: the Lean data types stored in modules (version-specific);
//! - [`expr`]: memoised expression walks (used constants, canonical hashes);
//! - [`facts`]: the per-module extraction product (declarations, their
//!   type/value dependencies, hashes), serialisable and version-independent;
//! - [`entries`]: decoders for selected environment-extension entries.
//!
//! ```no_run
//! let mut m = covalence_lean_olean::Module::open(std::path::Path::new("Foo.olean")).unwrap();
//! let facts = m.facts("Foo").unwrap();
//! for d in &facts.decls { println!("{} {:?}", facts.name(d.name), d.kind); }
//! ```

pub mod entries;
pub mod expr;
pub mod facts;
pub mod format;
pub mod layout;
pub mod object;

pub use facts::{DeclFacts, ModuleFacts, Range};
pub use layout::{ConstKind, NameId, Names};

use std::path::{Path, PathBuf};

/// Reader version: bump when [`facts`] output changes, to invalidate caches.
pub const READER_VERSION: u32 = 2;

#[derive(Debug, covalence_lib_error::snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[doc = "The error representation."]
pub enum Error {
    #[snafu(display("could not read {path:?}: {source}"))]
    #[doc = "An input or output operation failed."]
    Io {
        #[doc = "The path of the input or output file."]
        path: PathBuf,
        #[doc = "The underlying error."]
        source: std::io::Error,
    },
    #[snafu(display("{path:?}: not a valid .olean file: {why}"))]
    #[doc = "An object-file envelope or part chain was rejected."]
    Format {
        #[doc = "The path of the input or output file."]
        path: PathBuf,
        #[doc = "The reason this value was rejected."]
        why: String,
    },
    #[snafu(display(
        "{path:?}: unsupported .olean version: {found}. This reader supports Lean {supported}; \
         set OLEAN_ALLOW_ANY_VERSION=1 to try anyway (the decoders check every layout)"
    ))]
    #[doc = "The producer version is not supported by this decoder."]
    UnsupportedVersion {
        #[doc = "The path of the input or output file."]
        path: PathBuf,
        #[doc = "The producer version found in the file."]
        found: String,
        #[doc = "The supported producer versions."]
        supported: String,
    },
    #[snafu(display("unexpected object layout at {addr:#x}: {why}"))]
    #[doc = "A runtime object did not match the expected layout."]
    Layout {
        #[doc = "The logical runtime address."]
        addr: u64,
        #[doc = "The reason this value was rejected."]
        why: String,
    },
}

impl Error {
    #[doc = "Return or compute layout from the supplied inputs."]
    pub fn layout(addr: u64, why: impl Into<String>) -> Error {
        Error::Layout {
            addr,
            why: why.into(),
        }
    }
}

/// The files of one module: `X.olean`, plus `X.olean.server` and
/// `X.olean.private` when the module uses the module system.
pub fn module_parts(olean: &Path) -> Vec<PathBuf> {
    let mut parts = vec![olean.to_path_buf()];
    for ext in ["server", "private"] {
        let p = PathBuf::from(format!("{}.{ext}", olean.display()));
        if p.exists() {
            parts.push(p);
        }
    }
    parts
}

/// A loaded module: its heap, its names and its decoded `ModuleData` (the
/// fullest level available: `.olean.private` when present).
pub struct Module {
    #[doc = "The loaded address space of the module parts."]
    pub heap: format::Heap,
    #[doc = "The interned declaration and referenced names."]
    pub names: Names,
    #[doc = "The decoded module data."]
    pub data: layout::ModuleData,
}

impl Module {
    /// Opens `X.olean` and its sibling parts.
    pub fn open(olean: &Path) -> Result<Module, Error> {
        Module::from_heap(format::Heap::read(&module_parts(olean))?)
    }

    #[doc = "Decode a module from a loaded address space."]
    pub fn from_heap(heap: format::Heap) -> Result<Module, Error> {
        let mut names = Names::default();
        let root = object::Val(heap.root());
        let data = layout::decode_module(&heap, &mut names, root)?;
        Ok(Module { heap, names, data })
    }

    /// Lean version and githash of the files.
    pub fn header(&self) -> &format::Header {
        &self.heap.parts[0].header
    }
}

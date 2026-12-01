//! The on-disk format of an `.olean` file and the address space it lives in.
//!
//! An `.olean` is a *compacted region*: an 88-byte header followed by Lean
//! objects laid out exactly as the runtime has them in memory (`lean.h`), with
//! every pointer written as an absolute address relative to the header's
//! `base_addr` (the address at which Lean tries to `mmap` the file). Reading
//! is therefore pointer translation: address `a` lives at file offset
//! `a - base_addr`. Source: `src/library/module.cpp` (`olean_header`,
//! `lean_compacted_region_save/read`) and `src/runtime/compact.cpp`.
//!
//! Modules that use the module system (`module` keyword) are saved as three
//! *chained* parts, `.olean`, `.olean.server`, `.olean.private`, by one
//! compactor (`saveModuleDataParts`): a later part may point into an earlier
//! one, never the other way round, and the parts' address ranges are disjoint
//! and contiguous. [`Heap`] holds such a chain. No part ever points into
//! another module's file: the dependency regions passed when saving modules
//! are empty, so an `.olean` refers to its imports by name only.

use crate::schema::Error;
use std::path::{Path, PathBuf};

/// Size of `olean_header`: marker(5) version(1) flags(1) lean_version(33) githash(40) base_addr(8).
pub const HEADER_SIZE: usize = 88;

/// Header versions this reader understands (`olean_header::version`).
pub const SUPPORTED_FORMAT_VERSIONS: &[u8] = &[2];

/// The parsed `olean_header`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    /// Structural version of the header: 2 is the ordinary format, 3 the
    /// closure-carrying variant (not produced for modules).
    pub format_version: u8,
    /// Bit 0: bignums are GMP-encoded.
    pub flags: u8,
    /// Lean version string, e.g. `4.35.0-rc4`.
    pub lean_version: String,
    /// Lean build githash (40 hex digits).
    pub githash: String,
    /// The address the file's first byte is mapped at.
    pub base_addr: u64,
}

impl Header {
    /// Parses and checks the header of `bytes`.
    pub fn parse(bytes: &[u8], path: &Path) -> Result<Header, Error> {
        let bad = |why: String| Error::Format {
            path: path.to_path_buf(),
            why,
        };
        if bytes.len() < HEADER_SIZE + 8 {
            return Err(bad(format!("file too short ({} bytes)", bytes.len())));
        }
        if &bytes[0..5] != b"olean" {
            return Err(bad("missing `olean` marker".into()));
        }
        let format_version = bytes[5];
        let flags = bytes[6];
        let cstr = |b: &[u8]| {
            let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
            String::from_utf8_lossy(&b[..end]).into_owned()
        };
        let lean_version = cstr(&bytes[7..40]);
        let githash = cstr(&bytes[40..80]);
        let base_addr = u64::from_le_bytes(bytes[80..88].try_into().unwrap());
        let header = Header {
            format_version,
            flags,
            lean_version,
            githash,
            base_addr,
        };
        if !SUPPORTED_FORMAT_VERSIONS.contains(&format_version) {
            return Err(Error::UnsupportedVersion {
                path: path.to_path_buf(),
                found: format!(
                    "header format v{format_version} (Lean {})",
                    header.lean_version
                ),
                supported: crate::schema::layout::SUPPORTED_LEAN_VERSIONS.join(", "),
            });
        }
        Ok(header)
    }
}

/// Reads and parses only the header of an `.olean` file (no version gate
/// beyond the header format).
pub fn read_header(path: &Path) -> Result<Header, Error> {
    use std::io::Read;
    let mut buf = vec![0u8; HEADER_SIZE + 8];
    let io = |e| Error::Io {
        path: path.to_path_buf(),
        source: e,
    };
    let mut f = std::fs::File::open(path).map_err(io)?;
    let mut n = 0;
    while n < buf.len() {
        let k = f.read(&mut buf[n..]).map_err(io)?;
        if k == 0 {
            break;
        }
        n += k;
    }
    buf.truncate(n);
    Header::parse(&buf, path)
}

/// The Lean version recorded in an `.olean` header.
pub fn read_lean_version(path: &Path) -> Result<String, Error> {
    Ok(read_header(path)?.lean_version)
}

/// Whether this reader supports `.olean` files written by Lean `version`.
pub fn supports_lean_version(version: &str) -> bool {
    crate::schema::layout::SUPPORTED_LEAN_VERSIONS.contains(&version)
}

/// One part of a module: a file mapped at `base`.
pub struct Part {
    #[doc = "The path of the input or output file."]
    pub path: PathBuf,
    #[doc = "The parsed producer header."]
    pub header: Header,
    #[doc = "The original bytes of this part."]
    pub bytes: Vec<u8>,
}

impl Part {
    #[doc = "The preferred mapping address."]
    pub fn base(&self) -> u64 {
        self.header.base_addr
    }

    #[doc = "Return the saturating exclusive end of the mapped address range."]
    pub fn end(&self) -> u64 {
        self.header
            .base_addr
            .saturating_add(self.bytes.len() as u64)
    }

    /// The root object pointer, stored right after the header (v2).
    pub fn root(&self) -> u64 {
        u64::from_le_bytes(self.bytes[HEADER_SIZE..HEADER_SIZE + 8].try_into().unwrap())
    }
}

/// The address space of one module: one or more chained [`Part`]s.
pub struct Heap {
    #[doc = "The ordered parts of the compacted module."]
    pub parts: Vec<Part>,
}

impl Heap {
    /// Reads the parts of a module, in chain order (`.olean`, `.olean.server`,
    /// `.olean.private`); later parts may refer to earlier ones.
    pub fn read(paths: &[PathBuf]) -> Result<Heap, Error> {
        let mut parts = Vec::with_capacity(paths.len());
        for path in paths {
            let bytes = std::fs::read(path).map_err(|e| Error::Io {
                path: path.clone(),
                source: e,
            })?;
            parts.push(Part::from_bytes(path.clone(), bytes)?);
        }
        Heap::from_parts(parts)
    }

    #[doc = "Validate and combine the supplied module parts."]
    pub fn from_parts(parts: Vec<Part>) -> Result<Heap, Error> {
        if parts.is_empty() {
            return Err(Error::Format {
                path: PathBuf::new(),
                why: "a module heap must contain a part".into(),
            });
        }
        for p in &parts {
            if p.bytes.len() < HEADER_SIZE + 8
                || p.base().checked_add(p.bytes.len() as u64).is_none()
            {
                return Err(Error::Format {
                    path: p.path.clone(),
                    why: "truncated or overflowing module part".into(),
                });
            }
        }
        for w in parts.windows(2) {
            if w[0].header.githash != w[1].header.githash
                || w[0].header.flags != w[1].header.flags
                || w[0].header.lean_version != w[1].header.lean_version
                || w[0].header.format_version != w[1].header.format_version
            {
                return Err(Error::Format {
                    path: w[1].path.clone(),
                    why: "parts were written by different Lean builds".into(),
                });
            }
            if w[0].end() > w[1].base() {
                return Err(Error::Format {
                    path: w[1].path.clone(),
                    why: format!(
                        "part does not follow {} in the address space; are these parts of one save?",
                        w[0].path.display()
                    ),
                });
            }
        }
        Ok(Heap { parts })
    }

    /// The part holding `addr` and the offset of `addr` in it.
    #[inline]
    pub fn locate(&self, addr: u64) -> Option<(&Part, usize)> {
        // Most lookups hit the last (largest, most recent) part; there are at most three.
        for p in self.parts.iter().rev() {
            if addr >= p.base() && addr < p.end() {
                return Some((p, (addr - p.base()) as usize));
            }
        }
        None
    }

    /// The last part's root (the full module data for chained saves).
    pub fn root(&self) -> u64 {
        self.parts.last().expect("a heap has a part").root()
    }

    /// Total bytes over all parts.
    pub fn size(&self) -> usize {
        self.parts.iter().map(|p| p.bytes.len()).sum()
    }
}

impl Part {
    #[doc = "Parse an owned object-file part."]
    pub fn from_bytes(path: PathBuf, bytes: Vec<u8>) -> Result<Part, Error> {
        let header = Header::parse(&bytes, &path)?;
        crate::schema::layout::check_lean_version(&header, &path)?;
        if header.base_addr % 8 != 0 {
            return Err(Error::Format {
                path,
                why: "base address is not 8-byte aligned".into(),
            });
        }
        Ok(Part {
            path,
            header,
            bytes,
        })
    }
}

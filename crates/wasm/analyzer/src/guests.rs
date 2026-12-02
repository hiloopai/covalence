//! Compile and install the example analyzers.

use crate::*;

/// An example guest built on demand from checked-in WAT.
#[derive(Clone, Copy, Debug)]
pub enum Guest {
    /// Emit the first input byte, or zero for empty inputs.
    MicroTag,
    /// Count tokens and depth and check the rule header and parenthesis balance.
    SexpProofChecker,
    /// Emit a checksum of the blob named by the input CID.
    MultiBlobHasher,
    /// Exhaust the instruction fuel.
    InfiniteLoop,
    /// Grow memory beyond a micro-analyzer budget.
    OomGrow,
    /// Trap on integer division by zero.
    TrapDivZero,
    /// Emit the canonical f32 NaN bit pattern.
    NanCanonical,
}

impl Guest {
    /// Compile this guest to a core WebAssembly binary.
    pub fn wasm(self) -> Result<Vec<u8>, wat::Error> {
        wat::parse_str(match self {
            Self::MicroTag => include_str!("../guests/micro_tag.wat"),
            Self::SexpProofChecker => include_str!("../guests/sexp_proof_checker.wat"),
            Self::MultiBlobHasher => include_str!("../guests/multi_blob_hasher.wat"),
            Self::InfiniteLoop => "(module (func (export \"run\") (loop br 0)))",
            Self::OomGrow => {
                "(module (memory (export \"memory\") 1)
                (func (export \"run\") i32.const 1 memory.grow drop))"
            }
            Self::TrapDivZero => {
                "(module (func (export \"run\")
                i32.const 1 i32.const 0 i32.div_s drop))"
            }
            Self::NanCanonical => {
                "(module
                (import \"covalence_cas\" \"emit_output\" (func $emit (param i32 i32) (result i32)))
                (memory (export \"memory\") 1)
                (data (i32.const 0) \"\\45\\23\\81\\7f\")
                (func (export \"run\")
                    i32.const 0 i32.const 0 f32.load f32.const 2 f32.add f32.store
                    i32.const 0 i32.const 4 call $emit drop))"
            }
        })
    }

    /// Compile this guest and store its raw BLAKE3 block.
    pub fn install(self, cas: &dyn Cas) -> Result<BlockId, ExecOutcome> {
        store(cas, Codec::Raw, self.wasm().map_err(trapped)?.into())
    }
}

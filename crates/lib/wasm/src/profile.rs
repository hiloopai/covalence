use crate::Error;
use wasmparser::{
    ValType::{I32, I64},
    Validator, WasmFeatures,
    types::EntityType,
};

/// Admission and transfer ceilings for one module and each invocation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Limits {
    /// Maximum binary length before validation or compilation.
    pub module_bytes: usize,
    /// Maximum size of the single linear memory in bytes.
    pub memory_bytes: usize,
    /// Maximum number of table entries.
    pub table_elements: u32,
    /// Maximum input length before calling the guest.
    pub input_bytes: u32,
    /// Maximum answer length before copying any bytes.
    pub output_bytes: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            module_bytes: 8 << 20,
            memory_bytes: 64 << 20,
            table_elements: 65536,
            input_bytes: 1 << 20,
            output_bytes: 1 << 20,
        }
    }
}

/// Import-free WebAssembly 1.0 with the v1 byte exchange ABI.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Profile {
    /// Resource ceilings shared by validation and execution.
    pub limits: Limits,
}

impl Profile {
    /// Check the binary, feature set, imports, initial sizes and exact ABI types.
    ///
    /// Engines must also enforce the ceilings on growth at run time.
    pub fn validate(&self, bytes: &[u8]) -> Result<(), Error> {
        if bytes.len() > self.limits.module_bytes {
            return Err(Error::CompileLimit);
        }
        if !bytes.starts_with(b"\0asm\x01\0\0\0") {
            return Err(Error::InvalidModule);
        }
        let types = Validator::new_with_features(WasmFeatures::WASM1)
            .validate_all(bytes)
            .map_err(|_| {
                // A second pass can distinguish valid extensions from broken binaries.
                // It can never admit a module.
                if Validator::new_with_features(WasmFeatures::all())
                    .validate_all(bytes)
                    .is_ok()
                {
                    Error::Unsupported
                } else {
                    Error::InvalidModule
                }
            })?;
        let types = types.as_ref();
        if types
            .core_imports()
            .ok_or(Error::InvalidModule)?
            .next()
            .is_some()
        {
            return Err(Error::ForbiddenImport);
        }
        if types.table_count() > 0
            && types.table_at(0).initial > u64::from(self.limits.table_elements)
        {
            return Err(Error::MemoryLimit);
        }
        let export = |name: &str| {
            types
                .core_exports()?
                .find(|(n, _)| *n == name)
                .map(|(_, ty)| ty)
        };
        let Some(EntityType::Memory(memory)) = export("memory") else {
            return Err(Error::InvalidAbi);
        };
        if memory.initial * 65536 > self.limits.memory_bytes as u64 {
            return Err(Error::MemoryLimit);
        }
        let signature = |name: &str, params: &[_], results: &[_]| {
            let Some(EntityType::Func(id)) = export(name) else {
                return Err(Error::InvalidAbi);
            };
            let ty = types[id].unwrap_func();
            if ty.params() != params || ty.results() != results {
                return Err(Error::InvalidAbi);
            }
            Ok(())
        };
        if export("_initialize").is_some() {
            signature("_initialize", &[], &[])?;
        }
        signature("alloc", &[I32], &[I32])?;
        signature("evaluate", &[I32, I32], &[I64])
    }
}

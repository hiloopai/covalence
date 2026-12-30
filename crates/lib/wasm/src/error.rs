use covalence_lib_error::snafu::Snafu;

/// A stable failure category without guest data or engine diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The binary is malformed or does not match the expected raw content identifier.
    InvalidModule,
    /// The module requests an import.
    ForbiddenImport,
    /// A required export is missing or an ABI export has the wrong type.
    InvalidAbi,
    /// Linear memory or a table exceeds its configured ceiling.
    MemoryLimit,
    /// The answer exceeds the output byte ceiling.
    OutputLimit,
    /// A buffer range is unrepresentable or outside linear memory.
    OutOfBounds,
    /// Wasmtime exhausted instruction fuel.
    OutOfFuel,
    /// The executing thread used its CPU allowance.
    CpuLimit,
    /// The wall clock deadline passed.
    DeadlineExceeded,
    /// The caller requested cancellation.
    Cancelled,
    /// Guest execution trapped.
    Trap,
    /// A feature, artifact or clock is unavailable under this profile.
    Unsupported,
    /// The module exceeds a compilation limit.
    CompileLimit,
    /// The host failed to prepare or execute the call.
    Host,
}

impl Error {
    /// Return the stable name used in telemetry and conformance vectors.
    pub const fn kind(self) -> &'static str {
        match self {
            Self::InvalidModule => "InvalidModule",
            Self::ForbiddenImport => "ForbiddenImport",
            Self::InvalidAbi => "InvalidAbi",
            Self::MemoryLimit => "MemoryLimit",
            Self::OutputLimit => "OutputLimit",
            Self::OutOfBounds => "OutOfBounds",
            Self::OutOfFuel => "OutOfFuel",
            Self::CpuLimit => "CpuLimit",
            Self::DeadlineExceeded => "DeadlineExceeded",
            Self::Cancelled => "Cancelled",
            Self::Trap => "Trap",
            Self::Unsupported => "Unsupported",
            Self::CompileLimit => "CompileLimit",
            Self::Host => "Host",
        }
    }
}

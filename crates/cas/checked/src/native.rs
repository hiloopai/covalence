use covalence_lib_cid::{Codec, Fact};
use covalence_lib_dasl::Value;

use crate::{Error, walk::Work};

/// Selects supported DRISL profiles and validates their schemas.
///
/// The allowlist receives `None` for untagged values. Raw BLAKE3 blocks
/// are leaves and bypass both callbacks. The schema runs only after the
/// profile is allowed.
pub struct NativeLinkDispatch<'a> {
    allow: &'a dyn Fn(Option<&str>) -> bool,
    validate: &'a dyn Fn(&Value) -> bool,
}

impl<'a> NativeLinkDispatch<'a> {
    /// Bind a profile allowlist and a schema validator.
    pub fn new(
        allow: &'a dyn Fn(Option<&str>) -> bool,
        validate: &'a dyn Fn(&Value) -> bool,
    ) -> Self {
        Self { allow, validate }
    }

    pub(crate) fn decode(&self, fact: &Fact, work: &Work) -> Result<Value, Error> {
        match Codec::from_code(fact.claim().codec()) {
            Some(Codec::Raw) if fact.claim().raw_blake3().is_some() => {
                return Ok(Value::Bytes(fact.bytes().clone()));
            }
            Some(Codec::Drisl) => {}
            _ => return Err(Error::Unsupported),
        }
        let value = Value::from_fact(fact).map_err(|_| Error::MalformedRecord)?;
        let tag = match &value {
            Value::Map(fields) => match fields.get("$type") {
                Some(Value::String(tag)) if !tag.is_empty() => Some(tag.as_str()),
                Some(_) => return Err(Error::MalformedRecord),
                None => None,
            },
            _ => None,
        };
        work.charge()?;
        if !(self.allow)(tag) {
            return match tag {
                Some(profile) => Err(Error::UnsupportedProfile {
                    profile: profile.into(),
                }),
                None => Err(Error::MalformedRecord),
            };
        }
        work.charge()?;
        if !(self.validate)(&value) {
            return Err(Error::MalformedRecord);
        }
        Ok(value)
    }
}

/// A public response category with fixed wire code and message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalError {
    /// The selected object is unavailable to the caller.
    Unavailable,
    /// An authorized record names an unsupported profile.
    UnsupportedProfile,
    /// Verified bytes or evidence disagree with their claim.
    Corrupt,
    /// Part of the authorized closure is missing.
    Incomplete,
    /// A graph or storage budget was exceeded.
    BudgetExceeded,
    /// The authorized traversal contains a cycle.
    Cycle,
    /// An authorized record or selector is invalid.
    Invalid,
    /// The operation could not complete.
    Failed,
}

impl ExternalError {
    /// The stable public wire code.
    pub fn code(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::UnsupportedProfile => "unsupported_profile",
            Self::Corrupt => "corrupt",
            Self::Incomplete => "incomplete",
            Self::BudgetExceeded => "budget_exceeded",
            Self::Cycle => "cycle",
            Self::Invalid => "invalid",
            Self::Failed => "failed",
        }
    }

    /// The fixed public message, without backend details or identifiers.
    pub fn message(self) -> &'static str {
        match self {
            Self::Unavailable => "object unavailable",
            Self::UnsupportedProfile => "unsupported record profile",
            Self::Corrupt => "invalid block or evidence",
            Self::Incomplete => "incomplete closure",
            Self::BudgetExceeded => "budget exceeded",
            Self::Cycle => "cycle in traversal",
            Self::Invalid => "invalid record or selector",
            Self::Failed => "operation failed",
        }
    }
}

/// Map an internal result to a public failure without access or backend details.
pub fn conceal_external(error: &Error) -> ExternalError {
    match error {
        Error::Denied | Error::Absent | Error::MissingDependency => ExternalError::Unavailable,
        Error::UnsupportedProfile { .. } => ExternalError::UnsupportedProfile,
        Error::Corrupt => ExternalError::Corrupt,
        Error::Incomplete => ExternalError::Incomplete,
        Error::Budget | Error::BudgetExceeded { .. } => ExternalError::BudgetExceeded,
        Error::Cycle => ExternalError::Cycle,
        Error::MalformedRecord | Error::InvalidStep | Error::WrongCut => ExternalError::Invalid,
        _ => ExternalError::Failed,
    }
}

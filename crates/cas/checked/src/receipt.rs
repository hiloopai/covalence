use std::collections::BTreeMap;

use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value;

use crate::Error;

const RECEIPT: &str = "vc.cov.cas.checked.export-receipt.v1";

/// Where the exported data is retained.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetentionBoundary {
    /// A local database on one host.
    LocalSingleHost {
        /// The database journal mode.
        journal_mode: String,
        /// The database synchronous setting.
        synchronous: String,
    },
    /// A standalone archive.
    IsolatedArchive,
    /// An independently restored copy.
    RestoredDurability {
        /// The restore evidence descriptor.
        descriptor: String,
    },
}

/// Identifies the evidence required for a completeness claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletenessEvidence {
    /// The attestation or proof CID.
    pub proof: Cid<Bdasl>,
    /// The model under which the evidence is interpreted.
    pub model: String,
}

/// Claims made by a receipt about the selected records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExportClaimSet {
    /// Claims limited to the selected records.
    SelectedRecordsOnly {
        /// Whether internal integrity was checked.
        internal_integrity: bool,
        /// Whether selection bindings were checked.
        binding_checked: bool,
    },
    /// A claim that the selection covers the whole visible set.
    CompleteVisibleSet {
        /// Evidence to validate independently of the receipt.
        evidence: CompletenessEvidence,
    },
}

impl Default for ExportClaimSet {
    fn default() -> Self {
        Self::SelectedRecordsOnly {
            internal_integrity: true,
            binding_checked: true,
        }
    }
}

/// A content-addressed description of an exported projection and its inventory.
///
/// Verify the receipt against a trusted CID. A receipt records claims and
/// evidence identifiers. Applications verify the evidence itself under their
/// own model and policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportReceipt {
    /// The exported projection root.
    pub projection_root: Cid<Bdasl>,
    /// The caller's policy identifier.
    pub policy_id: String,
    /// The caller's policy version.
    pub policy_version: String,
    /// The issuer-approved public scope label.
    pub scope_id: String,
    /// An optional public opaque cut identifier supplied by the issuer.
    ///
    /// A CID string is refused.
    pub safe_cut_id: Option<String>,
    /// The record schema version.
    pub schema_version: String,
    /// The selection algorithm version.
    pub selection_version: String,
    /// The boundary that retains this copy.
    pub retention_boundary: RetentionBoundary,
    /// The claims made for this projection.
    pub claims: ExportClaimSet,
    /// The exact archive payload inventory in strict CID order.
    pub declared_blocks: Vec<Cid<Bdasl>>,
}

pub(crate) fn map<const N: usize>(entries: [(&str, Value); N]) -> Value {
    Value::Map(entries.map(|(key, value)| (key.into(), value)).into())
}

pub(crate) fn string(s: &str) -> Value {
    Value::String(s.into())
}

fn fields(value: &Value) -> Result<&BTreeMap<String, Value>, Error> {
    match value {
        Value::Map(fields) => Ok(fields),
        _ => Err(Error::MalformedRecord),
    }
}

fn text(fields: &BTreeMap<String, Value>, key: &str) -> Result<String, Error> {
    match fields.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        _ => Err(Error::MalformedRecord),
    }
}

fn link(value: &Value) -> Result<Cid<Bdasl>, Error> {
    match value {
        Value::Link(cid) => Ok(*cid),
        _ => Err(Error::MalformedRecord),
    }
}

fn present<'a>(fields: &'a BTreeMap<String, Value>, key: &str) -> Result<&'a Value, Error> {
    fields.get(key).ok_or(Error::MalformedRecord)
}

fn flag(fields: &BTreeMap<String, Value>, key: &str) -> Result<bool, Error> {
    match fields.get(key) {
        Some(Value::Bool(v)) => Ok(*v),
        _ => Err(Error::MalformedRecord),
    }
}

impl ExportReceipt {
    fn value(&self) -> Result<Value, Error> {
        if self.scope_id.is_empty()
            || self
                .declared_blocks
                .windows(2)
                .any(|pair| pair[0] >= pair[1])
            || self
                .declared_blocks
                .binary_search(&self.projection_root)
                .is_err()
        {
            return Err(Error::MalformedRecord);
        }
        if self
            .safe_cut_id
            .as_deref()
            .is_some_and(|label| label.parse::<Cid>().is_ok())
        {
            return Err(Error::MalformedRecord);
        }
        let claims = match &self.claims {
            ExportClaimSet::SelectedRecordsOnly {
                internal_integrity,
                binding_checked,
            } => map([
                ("kind", string("selected-records-only")),
                ("internal_integrity", Value::Bool(*internal_integrity)),
                ("binding_checked", Value::Bool(*binding_checked)),
            ]),
            ExportClaimSet::CompleteVisibleSet { evidence } if !evidence.model.is_empty() => map([
                ("kind", string("complete-visible-set")),
                ("proof", Value::Link(evidence.proof)),
                ("model", string(&evidence.model)),
            ]),
            ExportClaimSet::CompleteVisibleSet { .. } => return Err(Error::MalformedRecord),
        };
        let boundary = match &self.retention_boundary {
            RetentionBoundary::LocalSingleHost {
                journal_mode,
                synchronous,
            } => map([
                ("kind", string("local-single-host")),
                ("journal_mode", string(journal_mode)),
                ("synchronous", string(synchronous)),
            ]),
            RetentionBoundary::IsolatedArchive => map([("kind", string("isolated-archive"))]),
            RetentionBoundary::RestoredDurability { descriptor } => map([
                ("kind", string("restored-durability")),
                ("descriptor", string(descriptor)),
            ]),
        };
        Ok(map([
            ("$type", string(RECEIPT)),
            ("projection_root", Value::Link(self.projection_root)),
            ("policy_id", string(&self.policy_id)),
            ("policy_version", string(&self.policy_version)),
            ("scope_id", string(&self.scope_id)),
            (
                "safe_cut_id",
                self.safe_cut_id.as_deref().map_or(Value::Null, string),
            ),
            ("schema_version", string(&self.schema_version)),
            ("selection_version", string(&self.selection_version)),
            ("retention_boundary", boundary),
            ("claims", claims),
            (
                "declared_blocks",
                Value::List(
                    self.declared_blocks
                        .iter()
                        .copied()
                        .map(Value::Link)
                        .collect(),
                ),
            ),
        ]))
    }

    /// Encode the validated receipt as canonical DRISL.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.value()?.encode().map_err(|_| Error::MalformedRecord)
    }

    /// Decode a canonical receipt and check its inventory and claim structure.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let value = Value::decode(bytes).map_err(|_| Error::MalformedRecord)?;
        let record = fields(&value)?;
        if text(record, "$type")? != RECEIPT {
            return Err(Error::MalformedRecord);
        }
        let claims = fields(present(record, "claims")?)?;
        let claims = match text(claims, "kind")?.as_str() {
            "selected-records-only" => ExportClaimSet::SelectedRecordsOnly {
                internal_integrity: flag(claims, "internal_integrity")?,
                binding_checked: flag(claims, "binding_checked")?,
            },
            "complete-visible-set" => ExportClaimSet::CompleteVisibleSet {
                evidence: CompletenessEvidence {
                    proof: link(present(claims, "proof")?)?,
                    model: text(claims, "model")?,
                },
            },
            _ => return Err(Error::MalformedRecord),
        };
        let boundary = fields(present(record, "retention_boundary")?)?;
        let retention_boundary = match text(boundary, "kind")?.as_str() {
            "local-single-host" => RetentionBoundary::LocalSingleHost {
                journal_mode: text(boundary, "journal_mode")?,
                synchronous: text(boundary, "synchronous")?,
            },
            "isolated-archive" => RetentionBoundary::IsolatedArchive,
            "restored-durability" => RetentionBoundary::RestoredDurability {
                descriptor: text(boundary, "descriptor")?,
            },
            _ => return Err(Error::MalformedRecord),
        };
        let safe_cut_id = match present(record, "safe_cut_id")? {
            Value::String(s) => Some(s.clone()),
            Value::Null => None,
            _ => return Err(Error::MalformedRecord),
        };
        let Value::List(blocks) = present(record, "declared_blocks")? else {
            return Err(Error::MalformedRecord);
        };
        let receipt = Self {
            projection_root: link(present(record, "projection_root")?)?,
            policy_id: text(record, "policy_id")?,
            policy_version: text(record, "policy_version")?,
            scope_id: text(record, "scope_id")?,
            safe_cut_id,
            schema_version: text(record, "schema_version")?,
            selection_version: text(record, "selection_version")?,
            retention_boundary,
            claims,
            declared_blocks: blocks.iter().map(link).collect::<Result<_, _>>()?,
        };
        if receipt.encode()? != bytes {
            return Err(Error::MalformedRecord);
        }
        Ok(receipt)
    }

    /// Compute the receipt's DRISL/BLAKE3 CID.
    pub fn cid(&self) -> Result<Cid<Bdasl>, Error> {
        self.value()?.cid().map_err(|_| Error::MalformedRecord)
    }

    /// Check the receipt against the caller's trusted CID.
    pub fn verify(&self, expected: Cid<Bdasl>) -> Result<(), Error> {
        if self.cid()? != expected {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}

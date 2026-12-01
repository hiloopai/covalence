//! Portable object citations and checked binding lookups.

use std::collections::BTreeMap;
use std::sync::Mutex;

use covalence_cas_trait::{AsyncGet, AsyncPut, CasFuture, Get, Op, Put, ready};
use covalence_lib_cid::Multicodec;

use super::*;

const ENTITY: &str = "vc.cov.citation.entity_ref.v1";
const AT_CUT: &str = "vc.cov.citation.at_cut.v1";

/// A reference to a mutable global object identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntityRef {
    /// The global identity, encoded as 32 bytes.
    pub object: ObjectId,
    /// The expected payload profile, if specified.
    pub expected_profile: Option<String>,
}

/// An assertion about an object's binding at one immutable cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtCutCitation {
    /// The commit containing the asserted binding.
    pub commit: Cid<Bdasl>,
    /// The global object identity.
    pub object: ObjectId,
    /// The full CID of the asserted payload.
    pub value: Cid<Bdasl>,
    /// The expected payload profile, if specified.
    pub profile: Option<String>,
}

/// A number scoped to a domain at a particular cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AliasCitation {
    /// The commit in which the alias is interpreted.
    pub commit: Cid<Bdasl>,
    /// The domain that allocated the number.
    pub domain: DomainId,
    /// The positive domain-local number.
    pub number: NonZeroU64,
}

impl AliasCitation {
    /// Resolve the alias to its global identity at the cited cut.
    pub fn resolve(&self, cas: Arc<dyn Cas>) -> Result<Option<ObjectId>, Error> {
        let commit = Commit::open(&*cas, self.commit)?;
        ObjectIndex::open(cas, commit.state)?.identify(self.domain, self.number)
    }
}

pub(super) fn record(value: Value, tag: &str) -> Result<BTreeMap<String, Value>, Error> {
    let Value::Map(mut fields) = value else {
        return Err(Error::InvalidRecord);
    };
    if fields.remove("$type") != Some(Value::String(tag.into())) {
        return Err(Error::InvalidRecord);
    }
    Ok(fields)
}

fn take_object(fields: &mut BTreeMap<String, Value>) -> Result<ObjectId, Error> {
    let Some(Value::Bytes(bytes)) = fields.remove("object") else {
        return Err(Error::InvalidRecord);
    };
    Ok(ObjectId(O256::from_array(history::array(&bytes)?)))
}

fn profile_field(fields: &mut BTreeMap<String, Value>, key: &str) -> Result<Option<String>, Error> {
    match fields.remove(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        _ => Err(Error::InvalidRecord),
    }
}

fn base_fields(
    tag: &str,
    object: ObjectId,
    key: &str,
    profile: &Option<String>,
) -> BTreeMap<String, Value> {
    let mut fields = BTreeMap::from([
        ("$type".into(), Value::String(tag.into())),
        (
            "object".into(),
            Value::Bytes(Bytes::copy_from_slice(object.0.as_bytes())),
        ),
    ]);
    if let Some(profile) = profile {
        fields.insert(key.into(), Value::String(profile.clone()));
    }
    fields
}

impl EntityRef {
    /// Encode a typed global identity record.
    pub fn to_value(&self) -> Value {
        Value::Map(base_fields(
            ENTITY,
            self.object,
            "expected_profile",
            &self.expected_profile,
        ))
    }

    /// Decode a typed global identity record.
    pub fn from_value(value: Value) -> Result<Self, Error> {
        let mut fields = record(value, ENTITY)?;
        let object = take_object(&mut fields)?;
        let expected_profile = profile_field(&mut fields, "expected_profile")?;
        if !fields.is_empty() {
            return Err(Error::InvalidRecord);
        }
        Ok(Self {
            object,
            expected_profile,
        })
    }
}

impl AtCutCitation {
    /// Encode a typed cut binding.
    pub fn to_value(&self) -> Value {
        let mut fields = base_fields(AT_CUT, self.object, "profile", &self.profile);
        fields.insert("commit".into(), Value::Link(self.commit));
        fields.insert("value".into(), Value::Link(self.value));
        Value::Map(fields)
    }

    /// Decode a typed cut binding.
    pub fn from_value(value: Value) -> Result<Self, Error> {
        let mut fields = record(value, AT_CUT)?;
        let object = take_object(&mut fields)?;
        let profile = profile_field(&mut fields, "profile")?;
        let commit = link(fields.remove("commit").ok_or(Error::InvalidRecord)?)?;
        let value = content_link(fields.remove("value").ok_or(Error::InvalidRecord)?)?;
        if !fields.is_empty() {
            return Err(Error::InvalidRecord);
        }
        Ok(Self {
            commit,
            object,
            value,
            profile,
        })
    }
}

/// A conflict reported by the authority observing the cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    /// The observed generation advanced.
    StaleGeneration,
    /// The request ID already names different parameters.
    ChangedRequest,
    /// The candidate contains unresolved merge rows.
    UnresolvedMerge,
}

/// The outcome of a checked binding lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindingOutcome {
    /// The binding and any requested payload checks passed.
    Verified,
    /// The object has no binding in the index.
    Unbound,
    /// The payload is an explicit DRISL null.
    PresentNull,
    /// The actual full CID differs from the asserted CID.
    Mismatch {
        /// The asserted CID.
        expected: Cid<Bdasl>,
        /// The observed CID.
        actual: Cid<Bdasl>,
    },
    /// A required block was unavailable.
    MissingBlock {
        /// The unavailable address.
        cid: Cid<Bdasl>,
    },
    /// A block failed a digest, decoding or structure check.
    CorruptBlock {
        /// The affected address.
        cid: Cid<Bdasl>,
    },
    /// The payload codec differs from the required codec.
    CodecMismatch {
        /// The required codec.
        expected: Multicodec,
        /// The observed codec.
        actual: Multicodec,
    },
    /// The payload names an unsupported profile.
    UnsupportedProfile {
        /// The unsupported tag.
        profile: String,
    },
    /// A supported or required profile's record is malformed.
    MalformedRecord {
        /// The tag whose record was rejected.
        profile: String,
    },
    /// A conflict supplied by the publication authority.
    Conflict(ConflictKind),
}

/// A locally supported DRISL payload profile.
#[derive(Debug)]
pub struct PayloadProfile<'a> {
    /// The exact versioned tag.
    pub tag: &'a str,
    /// The schema check for records with this tag.
    pub validate: fn(&Value) -> bool,
}

// The core store error does not carry its CID. A private wrapper records
// the most recent synchronous read for error attribution.
struct Traced {
    backing: Arc<dyn Cas>,
    last: Mutex<Cid<Bdasl>>,
}

impl Get for Traced {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        if let Ok(cid) = key.cast() {
            *self.last.lock().unwrap() = cid;
        }
        self.backing.get_unchecked(key)
    }
}

impl AsyncGet for Traced {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Traced {
    fn put(&self, _: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        Err(Op::Put.unsupported())
    }
}

impl AsyncPut for Traced {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for Traced {}

fn classify(error: Error, last: Cid<Bdasl>) -> Result<BindingOutcome, Error> {
    use covalence_cas_prolly::Error as MapError;
    use covalence_cas_trait::Error as StoreError;
    match error {
        Error::MissingBlock { cid }
        | Error::Map {
            source: MapError::Missing { cid },
        } => Ok(BindingOutcome::MissingBlock { cid }),
        Error::Map {
            source: MapError::Malformed { cid },
        } => Ok(BindingOutcome::CorruptBlock { cid }),
        Error::Codec { .. }
        | Error::InvalidRecord
        | Error::InvalidCommit
        | Error::Store {
            source: StoreError::Check { .. } | StoreError::Mismatch,
        }
        | Error::Map {
            source:
                MapError::Cas {
                    source: StoreError::Check { .. } | StoreError::Mismatch,
                },
        } => Ok(BindingOutcome::CorruptBlock { cid: last }),
        other => Err(other),
    }
}

/// Verify the full CID binding at the cited commit.
pub fn verify_binding(
    cas: Arc<dyn Cas>,
    citation: &AtCutCitation,
) -> Result<BindingOutcome, Error> {
    // The CAS trait uses Arc on all targets and permits local stores on WASM.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    let traced = Arc::new(Traced {
        backing: cas,
        last: Mutex::new(citation.commit),
    });
    let lookup = || {
        let commit = Commit::open(&*traced, citation.commit)?;
        ObjectIndex::open(traced.clone(), commit.state)?.content_cid(citation.object)
    };
    match lookup() {
        Ok(None) => Ok(BindingOutcome::Unbound),
        Ok(Some(actual)) if actual != citation.value => Ok(BindingOutcome::Mismatch {
            expected: citation.value,
            actual,
        }),
        Ok(Some(_)) => Ok(BindingOutcome::Verified),
        Err(error) => classify(error, *traced.last.lock().unwrap()),
    }
}

/// Verify a binding, payload bytes and any declared profile.
///
/// A typed DRISL record dispatches by tag before any schema is evaluated.
pub fn verify_binding_with_value(
    cas: Arc<dyn Cas>,
    citation: &AtCutCitation,
    expected_codec: Codec,
    profiles: &[PayloadProfile<'_>],
) -> Result<BindingOutcome, Error> {
    let outcome = verify_binding(cas.clone(), citation)?;
    if outcome != BindingOutcome::Verified {
        return Ok(outcome);
    }
    let cid = citation.value;
    let expected = expected_codec.code();
    if cid.codec() != expected {
        return Ok(BindingOutcome::CodecMismatch {
            expected,
            actual: cid.codec(),
        });
    }
    let fact = match cas.get_fact(&cid.into()) {
        Ok(Some(fact)) => fact,
        Ok(None) => return Ok(BindingOutcome::MissingBlock { cid }),
        Err(source) => return classify(Error::Store { source }, cid),
    };
    let value = match Value::from_fact(&fact) {
        Ok(value) => value,
        Err(_) => return Ok(BindingOutcome::CorruptBlock { cid }),
    };
    let tag = match &value {
        Value::Map(fields) => match fields.get("$type") {
            Some(Value::String(tag)) => Some(tag),
            Some(_) => {
                return Ok(BindingOutcome::MalformedRecord {
                    profile: citation.profile.clone().unwrap_or_else(|| "$type".into()),
                });
            }
            None => None,
        },
        _ => None,
    };
    if let Some(tag) = tag {
        let Some(profile) = profiles.iter().find(|profile| profile.tag == tag) else {
            return Ok(BindingOutcome::UnsupportedProfile {
                profile: tag.clone(),
            });
        };
        if let Some(required) = &citation.profile
            && required != tag
        {
            return Ok(BindingOutcome::MalformedRecord {
                profile: required.clone(),
            });
        }
        if !(profile.validate)(&value) {
            return Ok(BindingOutcome::MalformedRecord {
                profile: tag.clone(),
            });
        }
    } else if let Some(required) = &citation.profile {
        return Ok(BindingOutcome::MalformedRecord {
            profile: required.clone(),
        });
    }
    Ok(if value == Value::Null {
        BindingOutcome::PresentNull
    } else {
        BindingOutcome::Verified
    })
}

use std::collections::BTreeMap;

use super::*;

const PROFILE: &str = "vc.cov.merge-policy.v1";

/// The rule to apply when both sides changed a binding differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeRule {
    /// Keep the first parent's binding and record the inputs for a human to resolve.
    Manual,
    /// Merge top-level fields of DASL maps with the same three-way rule per field.
    /// Non-map operands and overlapping incompatible edits become manual conflicts.
    Fields,
}

impl MergeRule {
    fn encode(self) -> Value {
        Value::String(
            match self {
                Self::Manual => "manual",
                Self::Fields => "fields",
            }
            .into(),
        )
    }

    fn decode(value: Value) -> Result<Self, Error> {
        match value {
            Value::String(s) if s == "manual" => Ok(Self::Manual),
            Value::String(s) if s == "fields" => Ok(Self::Fields),
            _ => Err(Error::InvalidPolicy),
        }
    }
}

/// A pinned policy descriptor with a Prolly map of per-object rule overrides.
/// Relations share a separate default rule.
pub struct PolicyMap {
    objects: Map,
    object_default: MergeRule,
    relation_default: MergeRule,
}

impl PolicyMap {
    /// Store a version 1 policy and return its descriptor CID.
    pub fn store(
        cas: Arc<dyn Cas>,
        object_default: MergeRule,
        relation_default: MergeRule,
        overrides: BTreeMap<ObjectId, MergeRule>,
    ) -> Result<Cid<Bdasl>, Error> {
        let objects = Map::build(
            cas.clone(),
            overrides
                .into_iter()
                .map(|(id, rule)| (Bytes::copy_from_slice(id.0.as_bytes()), rule.encode())),
        )?;
        store(
            &*cas,
            &map([
                ("$type", Value::String(PROFILE.into())),
                ("objects", Value::Link(objects.root())),
                ("object_default", object_default.encode()),
                ("relation_default", relation_default.encode()),
            ]),
        )
    }

    pub(crate) fn open(cas: Arc<dyn Cas>, root: Cid<Bdasl>) -> Result<Self, Error> {
        let Value::Map(mut record) = load(&*cas, root)? else {
            return Err(Error::InvalidPolicy);
        };
        if record.len() != 4 || record.remove("$type") != Some(Value::String(PROFILE.into())) {
            return Err(Error::InvalidPolicy);
        }
        let required = |entry: Option<Value>| entry.ok_or(Error::InvalidPolicy);
        let objects =
            link(required(record.remove("objects"))?).map_err(|_| Error::InvalidPolicy)?;
        Ok(Self {
            objects: Map::open_read_through(cas, objects),
            object_default: MergeRule::decode(required(record.remove("object_default"))?)?,
            relation_default: MergeRule::decode(required(record.remove("relation_default"))?)?,
        })
    }

    pub(crate) fn rule(&self, key: MergeKey) -> Result<MergeRule, Error> {
        match key {
            MergeKey::Object(id) => Ok(self
                .objects
                .get(id.0.as_bytes())?
                .map(MergeRule::decode)
                .transpose()?
                .unwrap_or(self.object_default)),
            MergeKey::Relation(..) => Ok(self.relation_default),
        }
    }
}

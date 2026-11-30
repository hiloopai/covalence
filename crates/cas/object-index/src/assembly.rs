//! Assembly profiles and checked evidence.

use std::collections::{BTreeMap, BTreeSet};

use covalence_lib_cid::Fact;

use super::*;
use crate::citation::{PayloadProfile, record};

const CLAIM: &str = "vc.cov.assembly.claim.v1";

/// The representation of a role's links.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MembershipMode {
    /// A positional list of links.
    Ordered,
    /// A list of pairs containing a byte-string key and a link, sorted by key.
    Keyed,
    /// Strictly increasing full CID bytes.
    Set,
    /// Explicit repeated occurrences.
    Repeated(RepeatedMode),
}

/// The representation of repeated occurrences.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatedMode {
    /// A link for each occurrence, in sequence order.
    Sequence,
    /// A list of pairs containing a link and a positive count, sorted by CID bytes.
    Multiset,
}

/// Inclusive bounds on the number of occurrences in a role.
#[derive(Clone, Copy, Debug)]
pub struct Cardinality {
    /// Minimum occurrences.
    pub min: u64,
    /// Maximum occurrences.
    pub max: u64,
}

/// One allowed local schema for a child.
#[derive(Debug)]
pub enum ChildProfileRule<'a> {
    /// Verified raw bytes.
    Raw,
    /// A typed DRISL record accepted by its schema.
    Record(PayloadProfile<'a>),
    /// A structurally valid assembly under the given profile.
    Assembly(&'a AssemblyProfile<'a>),
}

/// The schema of one named role.
#[derive(Debug)]
pub struct RoleSpec<'a> {
    /// The field holding the role.
    pub name: &'a str,
    /// The local profiles accepted for each child.
    pub allowed_child_profiles: &'a [ChildProfileRule<'a>],
    /// Bounds on the number of occurrences.
    pub cardinality: Cardinality,
    /// The canonical membership representation.
    pub membership: MembershipMode,
}

/// The schema of a versioned assembly record.
#[derive(Debug)]
pub struct AssemblyProfile<'a> {
    /// The exact versioned type tag.
    pub profile_id: &'a str,
    /// Required identity-bearing fields alongside the role fields.
    pub identity_metadata_keys: &'a [&'a str],
    /// The declared roles.
    pub roles: &'a [RoleSpec<'a>],
}

/// A failed assembly or evidence check.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum AssemblyError {
    /// The profile or record violates its structural contract.
    Structure,
    /// The child does not satisfy any allowed profile for its role.
    ChildProfile {
        /// The rejected child address.
        cid: Cid<Bdasl>,
    },
    /// The claim names a different assembly.
    RootMismatch,
    /// The claim names a different assembly profile.
    ProfileMismatch,
    /// The claim names a different rule.
    RuleMismatch,
    /// The claim names a different version of the rule.
    RuleVersionMismatch,
    /// The claim names a different context cut.
    ContextMismatch,
    /// A required child claim is absent or bound elsewhere.
    ChildClaimMismatch,
    /// The bound parent rule rejected the evidence or conclusion.
    RuleRejected,
    /// The observation law rejected the two assemblies.
    ObservationRejected,
    /// A checked block read or encoding failed.
    #[snafu(context(false))]
    Index {
        /// The underlying failure.
        source: Error,
    },
}

#[derive(Clone, Copy)]
struct Entry<'a> {
    key: Option<&'a [u8]>,
    cid: Cid<Bdasl>,
    count: u64,
}

fn tag(value: &Value) -> Option<&str> {
    let Value::Map(fields) = value else {
        return None;
    };
    match fields.get("$type")? {
        Value::String(tag) => Some(tag),
        _ => None,
    }
}

fn as_link(value: &Value) -> Result<Cid<Bdasl>, AssemblyError> {
    match value {
        Value::Link(cid) if is_content_format(cid.format()) => Ok(*cid),
        _ => Err(AssemblyError::Structure),
    }
}

fn membership<'a>(role: &RoleSpec<'_>, value: &'a Value) -> Result<Vec<Entry<'a>>, AssemblyError> {
    let Value::List(items) = value else {
        return Err(AssemblyError::Structure);
    };
    let mut entries = Vec::with_capacity(items.len());
    let mut previous_key = None;
    let mut previous_cid = None;
    let mut total = 0u64;
    for item in items {
        let mut entry = Entry {
            key: None,
            cid: match (role.membership, item) {
                (
                    MembershipMode::Keyed | MembershipMode::Repeated(RepeatedMode::Multiset),
                    Value::List(pair),
                ) if pair.len() == 2 => {
                    if role.membership == MembershipMode::Keyed {
                        as_link(&pair[1])?
                    } else {
                        as_link(&pair[0])?
                    }
                }
                _ => as_link(item)?,
            },
            count: 1,
        };
        match role.membership {
            MembershipMode::Keyed => {
                let Value::List(pair) = item else {
                    return Err(AssemblyError::Structure);
                };
                let Value::Bytes(key) = &pair[0] else {
                    return Err(AssemblyError::Structure);
                };
                let key = key.as_ref();
                if previous_key.is_some_and(|prev| prev >= key) {
                    return Err(AssemblyError::Structure);
                }
                previous_key = Some(key);
                entry.key = Some(key);
            }
            MembershipMode::Repeated(RepeatedMode::Multiset) => {
                let Value::List(pair) = item else {
                    return Err(AssemblyError::Structure);
                };
                let Value::Integer(count) = pair[1] else {
                    return Err(AssemblyError::Structure);
                };
                entry.count = u64::try_from(count)
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or(AssemblyError::Structure)?;
            }
            _ => {}
        }
        if matches!(
            role.membership,
            MembershipMode::Set | MembershipMode::Repeated(RepeatedMode::Multiset)
        ) {
            let cid = entry.cid.to_bytes();
            if previous_cid.as_ref().is_some_and(|prev| prev >= &cid) {
                return Err(AssemblyError::Structure);
            }
            previous_cid = Some(cid);
        }
        total = total
            .checked_add(entry.count)
            .ok_or(AssemblyError::Structure)?;
        entries.push(entry);
    }
    if !(role.cardinality.min..=role.cardinality.max).contains(&total) {
        return Err(AssemblyError::Structure);
    }
    Ok(entries)
}

fn roles<'a>(
    profile: &AssemblyProfile<'_>,
    value: &'a Value,
) -> Result<Vec<Vec<Entry<'a>>>, AssemblyError> {
    let Value::Map(fields) = value else {
        return Err(AssemblyError::Structure);
    };
    if profile.profile_id.is_empty() || tag(value) != Some(profile.profile_id) {
        return Err(AssemblyError::Structure);
    }
    let mut keys = BTreeSet::from(["$type"]);
    for &key in profile.identity_metadata_keys {
        if !keys.insert(key) || !fields.contains_key(key) {
            return Err(AssemblyError::Structure);
        }
    }
    let entries = profile
        .roles
        .iter()
        .map(|role| {
            if !keys.insert(role.name) {
                return Err(AssemblyError::Structure);
            }
            membership(role, fields.get(role.name).ok_or(AssemblyError::Structure)?)
        })
        .collect::<Result<_, _>>()?;
    if keys.len() != fields.len() {
        return Err(AssemblyError::Structure);
    }
    Ok(entries)
}

/// Build an assembly record from its metadata and role fields.
pub fn encode_assembly(
    profile: &AssemblyProfile<'_>,
    mut fields: BTreeMap<String, Value>,
) -> Result<Value, AssemblyError> {
    if fields
        .insert("$type".into(), Value::String(profile.profile_id.into()))
        .is_some()
    {
        return Err(AssemblyError::Structure);
    }
    let value = Value::Map(fields);
    validate_assembly(profile, &value)?;
    Ok(value)
}

/// Check an assembly's type, fields, cardinalities and canonical memberships.
pub fn validate_assembly(
    profile: &AssemblyProfile<'_>,
    value: &Value,
) -> Result<(), AssemblyError> {
    roles(profile, value)?;
    Ok(())
}

/// A selector interpreted within a named role.
#[derive(Clone, Copy, Debug)]
pub enum ChildSelector<'a> {
    /// A zero-based position in an ordered role or repeated sequence.
    Position(usize),
    /// A byte-string key in a keyed role.
    Key(&'a [u8]),
    /// A full member CID in a set or multiset role.
    Member(Cid<Bdasl>),
}

/// Find a child using the selection scheme declared by its role.
pub fn select_child(
    profile: &AssemblyProfile<'_>,
    value: &Value,
    role: &str,
    selector: ChildSelector<'_>,
) -> Result<Option<Cid<Bdasl>>, AssemblyError> {
    let memberships = roles(profile, value)?;
    let i = profile
        .roles
        .iter()
        .position(|r| r.name == role)
        .ok_or(AssemblyError::Structure)?;
    let entries = &memberships[i];
    let entry = match (profile.roles[i].membership, selector) {
        (
            MembershipMode::Ordered | MembershipMode::Repeated(RepeatedMode::Sequence),
            ChildSelector::Position(pos),
        ) => entries.get(pos),
        (MembershipMode::Keyed, ChildSelector::Key(key)) => {
            entries.iter().find(|entry| entry.key == Some(key))
        }
        (
            MembershipMode::Set | MembershipMode::Repeated(RepeatedMode::Multiset),
            ChildSelector::Member(cid),
        ) => entries.iter().find(|entry| entry.cid == cid),
        _ => return Err(AssemblyError::Structure),
    };
    Ok(entry.map(|entry| entry.cid))
}

/// An immutable block checked for digest and DRISL encoding.
#[derive(Debug)]
pub struct ByteVerified {
    cid: Cid<Bdasl>,
    value: Value,
}

impl ByteVerified {
    /// Read and check a DRISL block.
    pub fn open(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Self, AssemblyError> {
        Ok(Self {
            cid,
            value: load(cas, cid)?,
        })
    }

    /// The verified address.
    pub fn cid(&self) -> Cid<Bdasl> {
        self.cid
    }

    /// The decoded value.
    pub fn value(&self) -> &Value {
        &self.value
    }
}

/// An assembly whose direct children satisfy their allowed local profiles.
#[derive(Debug)]
pub struct ChildrenVerified<'a> {
    assembly: ByteVerified,
    profile: &'a AssemblyProfile<'a>,
    children: BTreeMap<Cid<Bdasl>, Fact>,
}

impl ChildrenVerified<'_> {
    /// The checked assembly record.
    pub fn assembly(&self) -> &ByteVerified {
        &self.assembly
    }

    /// The exact assembly profile checked.
    pub fn profile(&self) -> &str {
        self.profile.profile_id
    }

    /// Verified bytes of a direct member.
    pub fn child(&self, cid: Cid<Bdasl>) -> Option<&Fact> {
        self.children.get(&cid)
    }
}

/// Check the assembly and the local validity of each directly linked child.
pub fn verify_children<'a>(
    cas: &dyn Cas,
    profile: &'a AssemblyProfile<'a>,
    assembly: ByteVerified,
) -> Result<ChildrenVerified<'a>, AssemblyError> {
    let mut children = BTreeMap::new();
    for (role, entries) in profile.roles.iter().zip(roles(profile, &assembly.value)?) {
        for entry in entries {
            let cid = entry.cid;
            let fact = match children.entry(cid) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                    cas.get_fact(&cid.into())
                        .map_err(Error::from)?
                        .ok_or(Error::MissingBlock { cid })?,
                ),
            };
            let decoded = if cid.codec() == Codec::Drisl.code() {
                Some(Value::from_fact(fact).map_err(Error::from)?)
            } else {
                None
            };
            let valid = role
                .allowed_child_profiles
                .iter()
                .any(|rule| match (rule, &decoded) {
                    (ChildProfileRule::Raw, None) => true,
                    (ChildProfileRule::Record(profile), Some(value)) => {
                        tag(value) == Some(profile.tag) && (profile.validate)(value)
                    }
                    (ChildProfileRule::Assembly(profile), Some(value)) => {
                        validate_assembly(profile, value).is_ok()
                    }
                    _ => false,
                });
            if !valid {
                return Err(AssemblyError::ChildProfile { cid });
            }
        }
    }
    Ok(ChildrenVerified {
        assembly,
        profile,
        children,
    })
}

/// Evidence and a conclusion bound to an assembly, rule and cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssemblyClaim {
    /// The assembly the claim describes.
    pub assembly_root: Cid<Bdasl>,
    /// The exact assembly profile tag.
    pub profile_version: String,
    /// The predicate's stable identity.
    pub rule_id: String,
    /// The predicate's exact version.
    pub rule_version: String,
    /// The commit against which the predicate is evaluated.
    pub context_cut: Cid<Bdasl>,
    /// The asserted result.
    pub conclusion: Value,
    /// Ordered immutable evidence blocks.
    pub evidence: Vec<Cid<Bdasl>>,
    /// Ordered claims proving facts about direct children.
    pub child_claims: Vec<Cid<Bdasl>>,
}

fn links(cids: &[Cid<Bdasl>]) -> Value {
    Value::List(cids.iter().copied().map(Value::Link).collect())
}

impl AssemblyClaim {
    /// Encode the evidence carrier as a typed DASL record.
    pub fn to_value(&self) -> Value {
        map([
            ("$type", Value::String(CLAIM.into())),
            ("assembly_root", Value::Link(self.assembly_root)),
            (
                "profile_version",
                Value::String(self.profile_version.clone()),
            ),
            ("rule_id", Value::String(self.rule_id.clone())),
            ("rule_version", Value::String(self.rule_version.clone())),
            ("context_cut", Value::Link(self.context_cut)),
            ("conclusion", self.conclusion.clone()),
            ("evidence", links(&self.evidence)),
            ("child_claims", links(&self.child_claims)),
        ])
    }

    /// Decode the evidence carrier and check its declared field types.
    pub fn from_value(value: Value) -> Result<Self, AssemblyError> {
        let mut f = record(value, CLAIM)?;
        let mut take = |key| f.remove(key).ok_or(AssemblyError::Structure);
        let text = |value| match value {
            Value::String(text) if !text.is_empty() => Ok(text),
            _ => Err(AssemblyError::Structure),
        };
        let list = |value| match value {
            Value::List(items) => items.iter().map(as_link).collect(),
            _ => Err(AssemblyError::Structure),
        };
        let claim = Self {
            assembly_root: link(take("assembly_root")?)?,
            profile_version: text(take("profile_version")?)?,
            rule_id: text(take("rule_id")?)?,
            rule_version: text(take("rule_version")?)?,
            context_cut: link(take("context_cut")?)?,
            conclusion: take("conclusion")?,
            evidence: list(take("evidence")?)?,
            child_claims: list(take("child_claims")?)?,
        };
        if !f.is_empty()
            || claim
                .child_claims
                .iter()
                .any(|cid| cid.format() != Format::DRISL_BLAKE3)
        {
            return Err(AssemblyError::Structure);
        }
        Ok(claim)
    }
}

/// Verified arguments supplied to a rule predicate.
pub struct RuleInput<'a> {
    /// The assembly and its checked direct children.
    pub children: &'a ChildrenVerified<'a>,
    /// The exact claim, including its asserted conclusion and cut CID.
    pub claim: &'a AssemblyClaim,
    /// The checked header of the context cut.
    pub context: &'a Commit,
    /// Verified evidence bytes in claim order, with their full typed CIDs.
    pub evidence: &'a [Fact],
    /// Verified child claims in claim order.
    pub child_claims: &'a [&'a ParentClaimVerified<'a>],
}

/// The versioned parent predicate an application elects to trust.
#[derive(Debug)]
pub struct AssemblyRule<'a> {
    /// The assembly profile accepted by this rule.
    pub profile: &'a AssemblyProfile<'a>,
    /// The stable rule identity.
    pub rule_id: &'a str,
    /// The exact rule version.
    pub rule_version: &'a str,
    /// The trusted rules eligible to supply a verified direct child claim.
    pub child_rules: &'a [&'a AssemblyRule<'a>],
    /// The predicate over the verified arguments and claimed conclusion.
    pub evaluate: fn(&RuleInput<'_>) -> bool,
}

/// A claim accepted by its bound parent rule.
#[derive(Debug)]
pub struct ParentClaimVerified<'a> {
    cid: Cid<Bdasl>,
    claim: AssemblyClaim,
    rule: &'a AssemblyRule<'a>,
    evidence: Vec<Fact>,
}

impl ParentClaimVerified<'_> {
    /// The CID of the canonical verified claim record.
    pub fn cid(&self) -> Cid<Bdasl> {
        self.cid
    }

    /// The verified claim and its original bindings.
    pub fn claim(&self) -> &AssemblyClaim {
        &self.claim
    }

    /// The evidence facts checked when the rule was evaluated.
    pub fn evidence(&self) -> &[Fact] {
        &self.evidence
    }
}

/// Verify a parent's bound claim, evidence and lifted child claims.
pub fn verify_parent_claim<'a>(
    cas: &dyn Cas,
    children: &ChildrenVerified<'a>,
    rule: &'a AssemblyRule<'a>,
    context_cut: Cid<Bdasl>,
    claim: AssemblyClaim,
    child_claims: &[&ParentClaimVerified<'_>],
) -> Result<ParentClaimVerified<'a>, AssemblyError> {
    if claim.assembly_root != children.assembly.cid {
        return Err(AssemblyError::RootMismatch);
    }
    if claim.profile_version != children.profile() || !std::ptr::eq(children.profile, rule.profile)
    {
        return Err(AssemblyError::ProfileMismatch);
    }
    if claim.rule_id != rule.rule_id {
        return Err(AssemblyError::RuleMismatch);
    }
    if claim.rule_version != rule.rule_version {
        return Err(AssemblyError::RuleVersionMismatch);
    }
    if claim.context_cut != context_cut {
        return Err(AssemblyError::ContextMismatch);
    }
    if !claim
        .child_claims
        .iter()
        .copied()
        .eq(child_claims.iter().map(|proof| proof.cid))
        || child_claims.iter().any(|proof| {
            proof.claim.context_cut != context_cut
                || children.child(proof.claim.assembly_root).is_none()
                || !rule
                    .child_rules
                    .iter()
                    .any(|allowed| std::ptr::eq(*allowed, proof.rule))
        })
    {
        return Err(AssemblyError::ChildClaimMismatch);
    }
    let context = Commit::open(cas, context_cut)?;
    let mut evidence = Vec::new();
    for &cid in &claim.evidence {
        as_link(&Value::Link(cid))?;
        let fact = cas
            .get_fact(&cid.into())
            .map_err(Error::from)?
            .ok_or(Error::MissingBlock { cid })?;
        if cid.codec() == Codec::Drisl.code() {
            Value::from_fact(&fact).map_err(Error::from)?;
        }
        evidence.push(fact);
    }
    if !(rule.evaluate)(&RuleInput {
        children,
        claim: &claim,
        context: &context,
        evidence: &evidence,
        child_claims,
    }) {
        return Err(AssemblyError::RuleRejected);
    }
    let value = claim.to_value();
    AssemblyClaim::from_value(value.clone())?;
    let bytes = value.encode().map_err(Error::from)?;
    let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
    Ok(ParentClaimVerified {
        cid,
        claim,
        rule,
        evidence,
    })
}

/// An explicit law for comparing two layouts under a stated observation.
pub struct ObservationLaw<'a> {
    /// The named, versioned observation.
    pub observation: &'a str,
    /// A predicate checking composition under that observation.
    pub evaluate: fn(&ChildrenVerified<'_>, &ChildrenVerified<'_>) -> bool,
}

/// Two layout addresses accepted by one observation law.
#[derive(Debug)]
pub struct ObservationEquivalence {
    observation: String,
    layouts: [Cid<Bdasl>; 2],
}

impl ObservationEquivalence {
    /// Check the law on the two verified layouts.
    pub fn check(
        law: &ObservationLaw<'_>,
        left: &ChildrenVerified<'_>,
        right: &ChildrenVerified<'_>,
    ) -> Result<Self, AssemblyError> {
        if law.observation.is_empty() || !(law.evaluate)(left, right) {
            return Err(AssemblyError::ObservationRejected);
        }
        Ok(Self {
            observation: law.observation.into(),
            layouts: [left.assembly.cid, right.assembly.cid],
        })
    }

    /// The observation for which the law passed.
    pub fn observation(&self) -> &str {
        &self.observation
    }

    /// The two original layout addresses.
    pub fn layouts(&self) -> [Cid<Bdasl>; 2] {
        self.layouts
    }
}

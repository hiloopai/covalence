use std::{
    fmt,
    sync::{Arc, mpsc},
    thread,
};

use covalence_cas_object_index::{
    Commit, ObjectIndex,
    assembly::{
        AssemblyClaim, AssemblyError, AssemblyProfile, AssemblyRule, ByteVerified,
        ChildProfileRule, ChildSelector, ChildrenVerified, ObservationEquivalence, ObservationLaw,
        ParentClaimVerified, select_child, validate_assembly, verify_children, verify_parent_claim,
    },
};
use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasFuture, Error as StoreError, Get, GetExt, Op, Put, ready,
};
use covalence_lib_cid::{Bdasl, Cid, Codec, Fact, HashFn};
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;
use serde::Serialize;

use crate::{Object, Selector, Step, Tag, TagError, tag::digest_text};

type Block = Cid<Bdasl>;

/// Definitions trusted by the calling application.
#[derive(Default)]
pub struct Registry<'a> {
    /// Profiles available to the primary and peer layouts.
    pub profiles: &'a [&'a AssemblyProfile<'a>],
    /// Laws available for comparison.
    pub laws: &'a [&'a ObservationLaw<'a>],
}

/// Trusted inputs for verifying an optional parent claim.
pub struct ParentEvidence<'a> {
    /// The application-selected rule.
    pub rule: &'a AssemblyRule<'a>,
    /// The expected context commit.
    pub context: Block,
    /// The asserted conclusion and evidence links to check.
    pub claim: ClaimSource<'a>,
    /// Previously verified child claims in claim order.
    pub child_claims: &'a [&'a ParentClaimVerified<'a>],
}

/// Where the parent claim is supplied from.
pub enum ClaimSource<'a> {
    /// The caller supplies the claim record directly.
    Inline(&'a AssemblyClaim),
    /// Load the checked DRISL claim record at this CID.
    Block(Block),
}

/// A failure while inspecting a tag.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum ResolveError {
    /// The tag is invalid.
    #[snafu(context(false), display("{source}"))]
    Tag {
        /// The tag validation failure.
        source: TagError,
    },
    /// A backing store read failed.
    #[snafu(context(false), display("{source}"))]
    Store {
        /// The store failure.
        #[snafu(source(from(StoreError, Box::new)))]
        source: Box<StoreError>,
    },
    /// A required block was absent.
    #[snafu(display("missing block {cid}"))]
    Missing {
        /// The missing CID.
        cid: Block,
    },
    /// The object index could not be read or checked.
    #[snafu(context(false), display("{source}"))]
    Index {
        /// The index failure.
        #[snafu(source(from(covalence_cas_object_index::Error, Box::new)))]
        source: Box<covalence_cas_object_index::Error>,
    },
    /// The snapshot does not bind the object or its asserted alias.
    #[snafu(display("object identity or domain slot is not bound at the requested root"))]
    Binding,
    /// A profile or law was missing or ambiguous in the trusted definitions.
    #[snafu(display("expected exactly one trusted definition for {name}"))]
    Definition {
        /// The requested profile or law name.
        name: String,
    },
    /// Assembly or observation verification failed.
    #[snafu(context(false), display("{source}"))]
    Assembly {
        /// The assembly failure.
        #[snafu(source(from(AssemblyError, Box::new)))]
        source: Box<AssemblyError>,
    },
    /// A selector did not lead through the declared roles to a verified child.
    #[snafu(display("no admissible child for role {role}"))]
    Child {
        /// The role whose selection failed.
        role: String,
    },
    /// Parent evidence requires a profile and the cited commit as context when present.
    #[snafu(display("parent evidence requires a selected profile and matching commit context"))]
    ParentContext,
}

/// The checked binding and any verified slot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ObjectInspection {
    /// The global ID in lowercase hexadecimal.
    pub id: String,
    /// The checked snapshot CID.
    pub snapshot: String,
    /// The numbering domain ID in lowercase hexadecimal, if checked.
    pub domain: Option<String>,
    /// The verified domain-local slot, if checked.
    pub slot: Option<u64>,
}

/// The checked profile, children and optional parent claim.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AssemblyInspection {
    /// The exact profile version used to check the root and its children.
    pub profile: String,
    /// Selected child CIDs in the order visited.
    pub children: Vec<String>,
    /// The verified parent claim CID, if supplied.
    pub parent_claim: Option<String>,
}

/// The observation lookup and optional verified equivalence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ObservationInspection {
    /// The exact registered law name.
    pub law: String,
    /// The verified equivalent peer CID, if a peer was supplied.
    pub equivalent_peer: Option<String>,
}

/// A deterministic report of the checks performed for a canonical tag.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Inspection {
    /// The CID encoded by the tag, before resolving an object binding.
    pub root: String,
    /// The URL for the resolved payload.
    pub url: String,
    /// The lowercase, unpadded base32 BLAKE3 digest.
    pub blake3: String,
    /// The full resolved payload CID, including codec.
    pub cid: String,
    /// The resolved payload codec, `raw` or `drisl`.
    pub codec: &'static str,
    /// The checked payload length in bytes.
    pub bytes: usize,
    /// Present when an object binding was verified.
    pub object: Option<ObjectInspection>,
    /// Present when an assembly and its direct children were checked.
    pub assembly: Option<AssemblyInspection>,
    /// Present when an observation law was requested and found.
    pub observation: Option<ObservationInspection>,
}

impl fmt::Display for Inspection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Root: {}", self.root)?;
        writeln!(f, "URL: {}", self.url)?;
        writeln!(f, "BLAKE3: {}", self.blake3)?;
        writeln!(f, "CID: {}", self.cid)?;
        writeln!(f, "Codec: {}", self.codec)?;
        writeln!(f, "Bytes: {}", self.bytes)?;
        if let Some(object) = &self.object {
            writeln!(
                f,
                "Object binding verified: {} at {}",
                object.id, object.snapshot
            )?;
            if let (Some(domain), Some(slot)) = (&object.domain, object.slot) {
                writeln!(f, "Domain slot verified: {domain}/{slot}")?;
            }
        }
        if let Some(assembly) = &self.assembly {
            writeln!(
                f,
                "Assembly and direct children verified: {}",
                assembly.profile
            )?;
            for child in &assembly.children {
                writeln!(f, "Selected child: {child}")?;
            }
            if let Some(claim) = &assembly.parent_claim {
                writeln!(f, "Parent claim verified: {claim}")?;
            }
        }
        if let Some(observation) = &self.observation {
            if let Some(peer) = &observation.equivalent_peer {
                writeln!(f, "Observation {} verified against {peer}", observation.law)?;
            } else {
                writeln!(
                    f,
                    "Observation {} registered, no peer supplied",
                    observation.law
                )?;
            }
        }
        Ok(())
    }
}

/// Parse canonical tag text and resolve it against the supplied store.
pub fn resolve_text(
    text: &str,
    cas: &dyn Cas,
    registry: &Registry<'_>,
    parent: Option<ParentEvidence<'_>>,
) -> Result<Inspection, ResolveError> {
    resolve(&Tag::decode(text)?, cas, registry, parent)
}

/// Resolve a tag and verify the requested checks against the supplied store.
///
/// The report describes the binding's payload or the direct root. A child path
/// adds checked addresses to the report. It does not replace the payload.
pub fn resolve<'a>(
    tag: &Tag,
    cas: &dyn Cas,
    registry: &Registry<'a>,
    parent: Option<ParentEvidence<'a>>,
) -> Result<Inspection, ResolveError> {
    tag.encode()?;
    if parent.as_ref().is_some_and(|evidence| {
        tag.assembly.is_none()
            || (tag.object.is_some() && !tag.snapshot && tag.root != evidence.context)
    }) {
        return Err(ResolveError::ParentContext);
    }
    let cas = Checked(cas);
    let (cid, object) = if let Some(object) = &tag.object {
        let snapshot = if tag.snapshot {
            tag.root
        } else {
            Commit::open(&cas, tag.root)?.state
        };
        let (cid, inspection) = object_binding(&cas, snapshot, object)?;
        (cid, Some(inspection))
    } else {
        (tag.root, None)
    };
    let fact = cas
        .get_fact(&cid.into())?
        .ok_or(ResolveError::Missing { cid })?;
    let mut inspection = Inspection {
        root: tag.root.to_string(),
        url: tag.origin.bytes_url(cid)?,
        blake3: digest_text(cid)?,
        cid: cid.to_string(),
        codec: if cid.codec() == Codec::Raw.code() {
            "raw"
        } else {
            "drisl"
        },
        bytes: fact.bytes().len(),
        object,
        assembly: None,
        observation: None,
    };
    if tag.assembly.is_some() || tag.observation.is_some() {
        let layout = ByteVerified::open(&cas, cid)?;
        let (profile, steps) = match &tag.assembly {
            Some(selected) => (
                profile_for(registry, &selected.profile)?,
                selected.path.as_slice(),
            ),
            None => (layout_profile(registry, &layout)?, &[][..]),
        };
        let children = verify_children(&cas, profile, layout)?;
        let path = checked_path(&cas, profile, &children, steps)?;
        let parent_claim = parent
            .map(|evidence| {
                let claim = match evidence.claim {
                    ClaimSource::Inline(claim) => claim.clone(),
                    ClaimSource::Block(cid) => {
                        AssemblyClaim::from_value(ByteVerified::open(&cas, cid)?.value().clone())?
                    }
                };
                verify_parent_claim(
                    &cas,
                    &children,
                    evidence.rule,
                    evidence.context,
                    claim,
                    evidence.child_claims,
                )
                .map(|proof| proof.cid().to_string())
            })
            .transpose()?;
        inspection.assembly = Some(AssemblyInspection {
            profile: profile.profile_id.into(),
            children: path,
            parent_claim,
        });
        if let Some(observation) = &tag.observation {
            let law = unique(
                &observation.law,
                registry
                    .laws
                    .iter()
                    .copied()
                    .filter(|law| law.observation == observation.law),
            )?;
            let equivalent_peer = observation
                .peer
                .map(|peer| {
                    let layout = ByteVerified::open(&cas, peer)?;
                    let peer_profile = layout_profile(registry, &layout)?;
                    let peer_children = verify_children(&cas, peer_profile, layout)?;
                    ObservationEquivalence::check(law, &children, &peer_children)?;
                    Ok::<_, ResolveError>(peer.to_string())
                })
                .transpose()?;
            inspection.observation = Some(ObservationInspection {
                law: observation.law.clone(),
                equivalent_peer,
            });
        }
    }
    Ok(inspection)
}

fn layout_profile<'a>(
    registry: &Registry<'a>,
    layout: &ByteVerified,
) -> Result<&'a AssemblyProfile<'a>, ResolveError> {
    if let Value::Map(fields) = layout.value()
        && let Some(Value::String(name)) = fields.get("$type")
    {
        profile_for(registry, name)
    } else {
        Err(AssemblyError::Structure.into())
    }
}

fn profile_for<'a>(
    registry: &Registry<'a>,
    name: &str,
) -> Result<&'a AssemblyProfile<'a>, ResolveError> {
    unique(
        name,
        registry
            .profiles
            .iter()
            .copied()
            .filter(|profile| profile.profile_id == name),
    )
}

fn unique<T>(name: &str, mut matches: impl Iterator<Item = T>) -> Result<T, ResolveError> {
    if let (Some(item), None) = (matches.next(), matches.next()) {
        Ok(item)
    } else {
        Err(ResolveError::Definition { name: name.into() })
    }
}

fn checked_path<'a>(
    cas: &dyn Cas,
    mut profile: &'a AssemblyProfile<'a>,
    root: &ChildrenVerified<'a>,
    path: &[Step],
) -> Result<Vec<String>, ResolveError> {
    let mut result = Vec::new();
    let mut nested = None;
    for (i, step) in path.iter().enumerate() {
        let failure = || ResolveError::Child {
            role: step.role.clone(),
        };
        let parent = nested.as_ref().unwrap_or(root);
        let selector = match &step.selector {
            Selector::Position(pos) => {
                ChildSelector::Position(usize::try_from(*pos).map_err(|_| failure())?)
            }
            Selector::Key(key) => ChildSelector::Key(key),
            Selector::Member(cid) => ChildSelector::Member(*cid),
        };
        let cid = select_child(profile, parent.assembly().value(), &step.role, selector)?
            .ok_or_else(failure)?;
        result.push(cid.to_string());
        if i + 1 < path.len() {
            let role = profile
                .roles
                .iter()
                .find(|role| role.name == step.role)
                .ok_or_else(failure)?;
            let layout = ByteVerified::open(cas, cid)?;
            let mut profiles = role
                .allowed_child_profiles
                .iter()
                .filter_map(|rule| match rule {
                    ChildProfileRule::Assembly(profile)
                        if validate_assembly(profile, layout.value()).is_ok() =>
                    {
                        Some(*profile)
                    }
                    _ => None,
                });
            profile = profiles.next().ok_or_else(failure)?;
            if profiles.next().is_some() {
                return Err(failure());
            }
            nested = Some(verify_children(cas, profile, layout)?);
        }
    }
    Ok(result)
}

// ObjectIndex owns a 'static store because its maps are lazy. Scope the
// lookup and relay reads to the borrowed store without cloning or prewalking it.
fn object_binding(
    cas: &Checked<'_>,
    snapshot: Block,
    object: &Object,
) -> Result<(Block, ObjectInspection), ResolveError> {
    thread::scope(|scope| {
        let (send, requests) = mpsc::channel();
        let task = scope.spawn(move || {
            let index = ObjectIndex::open(Arc::new(IndexReads(send)), snapshot)?;
            let cid = index.content_cid(object.id)?.ok_or(ResolveError::Binding)?;
            let (domain, slot) = if let Some(alias) = &object.alias {
                let slot = index
                    .slot_for(alias.domain, object.id)?
                    .ok_or(ResolveError::Binding)?;
                if alias.slot.is_some_and(|expected| expected != slot) {
                    return Err(ResolveError::Binding);
                }
                (Some(alias.domain.0.to_string()), Some(slot.get()))
            } else {
                (None, None)
            };
            Ok((
                cid,
                ObjectInspection {
                    id: object.id.0.to_string(),
                    snapshot: snapshot.to_string(),
                    domain,
                    slot,
                },
            ))
        });
        for (key, response) in requests {
            let _ = response.send(cas.get_fact(&key));
        }
        task.join().unwrap()
    })
}

struct Checked<'a>(&'a dyn Cas);
type ReadRequest = (Cid, mpsc::Sender<Result<Option<Fact>, StoreError>>);
struct IndexReads(mpsc::Sender<ReadRequest>);

impl Get for Checked<'_> {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, StoreError> {
        Ok(self
            .get_fact_unchecked(key)?
            .map(|fact| fact.bytes().clone()))
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, StoreError> {
        if key.hash() != HashFn::Blake3.code() || key.cast::<Bdasl>().is_err() {
            return Err(StoreError::Backend {
                source: Box::new(TagError::UnsupportedCid),
            });
        }
        let Some(fact) = self.0.get_fact(key)? else {
            return Ok(None);
        };
        if key.codec() == Codec::Drisl.code() {
            Value::from_fact_with_profile(&fact, DecodeProfile::Bdasl).map_err(|source| {
                StoreError::InvalidDrisl {
                    source: Box::new(source),
                }
            })?;
        }
        Ok(Some(fact))
    }
}

impl Get for IndexReads {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, StoreError> {
        Ok(self
            .get_fact_unchecked(key)?
            .map(|fact| fact.bytes().clone()))
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, StoreError> {
        let (send, response) = mpsc::channel();
        self.0
            .send((*key, send))
            .map_err(|_| Op::Get.unsupported())?;
        response.recv().map_err(|_| Op::Get.unsupported())?
    }
}

macro_rules! read_only_cas {
    ($adapter:ty) => {
        impl AsyncGet for $adapter {
            fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
                ready(self.get_unchecked(key))
            }
        }
        impl Put for $adapter {
            fn put(&self, _: Bytes) -> Result<Cid, StoreError> {
                Err(Op::Put.unsupported())
            }
        }
        impl AsyncPut for $adapter {
            fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
                ready(self.put(bytes))
            }
        }
        impl Cas for $adapter {}
    };
}

read_only_cas!(Checked<'_>);
read_only_cas!(IndexReads);

use covalence_cas_trait::{Cas, map};
use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_dasl::Value;

use crate::{Arena, Error, Event, Node, NodeId, invalid, put};

type Id = Cid<Bdasl>;

/// Read content-addressed inputs for reflective proof checking.
pub trait CorpusReader {
    /// Read an epoch descriptor by one-based level number.
    fn epoch(&self, corpus: Id, level: u32) -> Result<LevelEpoch, Error>;

    /// Read an event and its dense syntax.
    fn event(&self, cid: Id) -> Result<Event, Error>;

    /// Read a validated dense arena.
    fn arena(&self, cid: Id) -> Result<Arena, Error>;

    /// Resolve a canonical UTF-8 symbol name in the pinned world.
    fn declaration(&self, world: &WorldCheckpoint, name: &[u8]) -> Result<Option<Id>, Error>;
}

/// The three Prolly roots of a closed world.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorldCheckpoint {
    /// Cumulative declarations keyed by symbol name.
    pub declarations: Id,
    /// Cumulative events keyed by level, CID and occurrence.
    pub events: Id,
    /// Cumulative slice descriptors keyed by level.
    pub slices: Id,
}

/// The syntax and checkpoint references that delimit one level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelEpoch {
    /// One-based level number.
    pub level: u32,
    /// CID of the closed checkpoint.
    pub checkpoint: Id,
    /// Checkpoint with current declarations and events and preceding slices.
    pub snapshot: Id,
    /// CID of the structured slice descriptor.
    pub slice: Id,
    /// Raw BLAKE3 CID of the slice rows.
    pub blob: Id,
    /// Event occurrences in this slice.
    pub event_count: u32,
    /// World at the end of this slice.
    pub world: WorldCheckpoint,
    /// Candidate promotion event at entry, if this is a successor level.
    pub promotion: Option<Id>,
}

/// Read dense syntax without expanding shared subterms.
pub trait DenseArenaView {
    /// Return the root index.
    fn root(&self) -> NodeId;
    /// Read a node by index.
    fn node(&self, id: NodeId) -> Option<Node>;
    /// Read a normalized symbol.
    fn symbol(&self, id: NodeId) -> Option<&str>;
    /// Read a canonical decimal integer.
    fn integer(&self, id: NodeId) -> Option<&str>;
    /// Read a string.
    fn string(&self, id: NodeId) -> Option<&str>;
    /// Return foreign root arenas in table order.
    fn imports(&self) -> &[Id];
}

impl DenseArenaView for Arena {
    fn root(&self) -> NodeId {
        self.root()
    }
    fn node(&self, id: NodeId) -> Option<Node> {
        self.node(id)
    }
    fn symbol(&self, id: NodeId) -> Option<&str> {
        self.symbol(id)
    }
    fn integer(&self, id: NodeId) -> Option<&str> {
        self.integer(id)
    }
    fn string(&self, id: NodeId) -> Option<&str> {
        self.string(id)
    }
    fn imports(&self) -> &[Id] {
        self.imports()
    }
}

/// One object resolution in a prover dependencies record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// Canonical object ID bytes in the prover's object namespace.
    pub object: [u8; 32],
    /// Record naming this resolution.
    pub record: Id,
    /// Raw text consumed for the object.
    pub text: Id,
}

/// Reproducibility inputs aligned with the prover dependency schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyManifest {
    /// Commit pinning the requested world.
    pub commit: Id,
    /// Pinned state descriptor.
    pub state: Id,
    /// Resolved objects in proof, grammar and library order.
    pub resolved: Vec<Resolution>,
    /// Raw source CIDs in checker consumption order.
    pub sources: Vec<Id>,
    /// Every block read, sorted by CID and deduplicated.
    pub blocks: Vec<Id>,
}

impl DependencyManifest {
    /// Store a prover-compatible DRISL dependency record.
    pub fn store(&self, cas: &dyn Cas) -> Result<Id, Error> {
        let drisl = |cid: Id| cid.format() == Format::DRISL_BLAKE3;
        let raw = |cid: Id| cid.format() == Format::BLAKE3;
        if !drisl(self.commit)
            || !drisl(self.state)
            || self
                .resolved
                .iter()
                .any(|r| !drisl(r.record) || !raw(r.text))
            || !self.sources.iter().copied().all(raw)
            || self.blocks.windows(2).any(|p| p[0] >= p[1])
        {
            return Err(invalid("invalid prover dependency manifest"));
        }
        let links = |ids: &[Id]| Value::List(ids.iter().copied().map(Value::Link).collect());
        put(
            cas,
            map([
                (
                    "$type",
                    Value::String("vc.cov.prover.dependencies.v1".into()),
                ),
                ("commit", Value::Link(self.commit)),
                ("state", Value::Link(self.state)),
                (
                    "resolved",
                    Value::List(
                        self.resolved
                            .iter()
                            .map(|r| {
                                map([
                                    ("object", Value::Bytes(r.object.to_vec().into())),
                                    ("record", Value::Link(r.record)),
                                    ("text", Value::Link(r.text)),
                                ])
                            })
                            .collect(),
                    ),
                ),
                ("sources", links(&self.sources)),
                ("blocks", links(&self.blocks)),
            ]),
        )
    }
}

/// The result of an E4 proof action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProofActionOutcome {
    /// The pinned checker accepted the action with these dependencies.
    Accepted(DependencyManifest),
    /// The pinned checker rejected the action.
    Rejected,
    /// Required blocks were unavailable.
    Missing(Vec<Id>),
    /// Required blocks failed hash or schema checks.
    Corrupt(Vec<Id>),
    /// The action ran out of its allotted gas; no transition was accepted.
    GasExhausted,
}

/// A proposed transition that must be certified by the preceding checker.
///
/// The outgoing checker must accept the pinned certificate for this exact
/// transition before the incoming checker can become active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpochPromotionClaim {
    /// The corpus containing the adjacent epochs.
    pub corpus: Id,
    /// Closed checkpoint at the previous level.
    pub previous: Id,
    /// Closed checkpoint at the next level.
    pub next: Id,
    /// Candidate switch event in the destination slice.
    pub switch: Id,
    /// Identity of the current checker.
    pub outgoing_checker: Id,
    /// Identity of the proposed checker.
    pub incoming_checker: Id,
    /// Arena containing the promotion witness.
    pub certificate_arena: Id,
    /// Root of the promotion witness within its arena.
    pub certificate: NodeId,
}

#[cfg(test)]
mod tests {
    use covalence_cas_memory::MemoryCas;
    use covalence_lib_cid::{Codec, HashFn};

    use super::*;

    #[test]
    fn dependencies_use_the_prover_wire_schema() {
        let cas = MemoryCas::default();
        let state = Value::Null.cid().unwrap();
        let source = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"proof");
        let manifest = DependencyManifest {
            commit: state,
            state,
            resolved: vec![Resolution {
                object: [42; 32],
                record: state,
                text: source,
            }],
            sources: vec![source],
            blocks: vec![state],
        };
        let cid = manifest.store(&cas).unwrap();
        let value = crate::load(&cas, cid).unwrap();
        let [commit, decoded_state, resolved, sources, blocks] = crate::record(
            value,
            "vc.cov.prover.dependencies.v1",
            ["commit", "state", "resolved", "sources", "blocks"],
        )
        .unwrap();
        assert_eq!(commit, Value::Link(state));
        assert_eq!(decoded_state, Value::Link(state));
        assert_eq!(sources, Value::List(vec![Value::Link(source)]));
        assert_eq!(blocks, Value::List(vec![Value::Link(state)]));
        assert_eq!(
            resolved,
            Value::List(vec![map([
                ("object", Value::Bytes(vec![42; 32].into())),
                ("record", Value::Link(state)),
                ("text", Value::Link(source)),
            ])])
        );
        assert!(
            DependencyManifest {
                blocks: vec![state, state],
                ..manifest
            }
            .store(&cas)
            .is_err()
        );
    }
}

//! E3's `vc.cov.milawa.{event,world,slice,checkpoint,corpus}.v1` records and
//! the `milawa.{event,theorem,switch}.v1` typed sets, built and read with
//! the same bytes as the E3 corpus prototype.

use std::collections::BTreeMap;
use std::sync::Arc;

use covalence_cas_prolly::{Edit, Map};
use covalence_cas_set::TypedSet;
use covalence_cas_trait::{Cas, map};
use covalence_lib_cid::Format;
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

use crate::{
    Error, Id, NodeId, Reader, SyntaxArena, SyntaxNode, get, invalid, link, list, load, nat, num,
    optional_link, put, put_bytes, record,
};

const CORPUS: &str = "vc.cov.milawa.corpus.v1";
pub(crate) const EVENT: &str = "vc.cov.milawa.event.v1";
const SLICE: &str = "vc.cov.milawa.slice.v1";
const WORLD: &str = "vc.cov.milawa.world.v1";
const CHECKPOINT: &str = "vc.cov.milawa.checkpoint.v1";
const NAMING: &str = "1=kernel;2..11=level2..level11";
/// The typed set kinds of all events, theorems and switches.
const SETS: [&str; 3] = ["milawa.event.v1", "milawa.theorem.v1", "milawa.switch.v1"];

/// The recognized shape of a Milawa event, by its head symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    /// `DEFINE` or `DEFUN`: a named function with formals and a body.
    Define,
    /// `VERIFY` or `THEOREM`: a named theorem and its proof syntax.
    Verify,
    /// `SKOLEM`: a named witness function.
    Skolem,
    /// `SWITCH`: a checker promotion, optionally with a numeric target level.
    Switch,
    /// `FINISH`: a finalization marker.
    Finish,
    /// Any other head symbol, such as the kernel's `AXIOM`; arguments are kept.
    Custom(String),
}

/// One decoded event: its syntax and the positions of its arguments.
#[derive(Debug, Clone)]
pub struct Event {
    kind: EventKind,
    tag: String,
    arguments: Vec<NodeId>,
    target: Option<u32>,
    arena: SyntaxArena,
    root: NodeId,
}

impl Event {
    /// Decode the event list at `root`, copying it into its own arena.
    ///
    /// Applies E3's rules: a symbol head; at least 3 arguments for `DEFINE`,
    /// `DEFUN` and `VERIFY`, 2 for `THEOREM`, 4 for `SKOLEM` and 1 for
    /// `SWITCH`; proper argument lists except for custom events; a symbol
    /// name for declarations; and a builder symbol for a switch, after its
    /// `u32` target and before a required certificate when the target is
    /// present.
    pub fn new(source: &SyntaxArena, root: NodeId) -> Result<Self, Error> {
        let mut arena = SyntaxArena::default();
        let root = arena.copy_from(source, root)?;
        let (head, mut cursor) = arena
            .cons(root)
            .ok_or_else(|| invalid("expected event list"))?;
        let tag = arena
            .symbol(head)
            .ok_or_else(|| invalid("expected event tag"))?
            .to_owned();
        let mut arguments = Vec::new();
        while let Some((car, cdr)) = arena.cons(cursor) {
            arguments.push(car);
            cursor = cdr;
        }
        let (kind, minimum) = match tag.as_str() {
            "DEFINE" | "DEFUN" => (EventKind::Define, 3),
            "VERIFY" => (EventKind::Verify, 3),
            "THEOREM" => (EventKind::Verify, 2),
            "SKOLEM" => (EventKind::Skolem, 4),
            "SWITCH" => (EventKind::Switch, 1),
            "FINISH" => (EventKind::Finish, 0),
            _ => (EventKind::Custom(tag.clone()), 0),
        };
        if arguments.len() < minimum {
            return Err(invalid("too few event arguments"));
        }
        if !matches!(kind, EventKind::Custom(_)) && arena.node(cursor) != Some(SyntaxNode::Nil) {
            return Err(invalid("expected proper event arguments"));
        }
        let target = if kind == EventKind::Switch {
            arena
                .integer(arguments[0])
                .map(|n| n.parse().map_err(|_| invalid("invalid epoch target")))
                .transpose()?
        } else {
            None
        };
        let event = Self {
            kind,
            tag,
            arguments,
            target,
            arena,
            root,
        };
        if matches!(
            event.kind,
            EventKind::Define | EventKind::Verify | EventKind::Skolem
        ) && event.name().is_none()
        {
            return Err(invalid("expected declaration name"));
        }
        if event.kind == EventKind::Switch {
            let builder = usize::from(target.is_some());
            if (target.is_some() && event.arguments.len() < 3)
                || event.arena.symbol(event.arguments[builder]).is_none()
            {
                return Err(invalid(
                    "expected switch builder and any required certificate",
                ));
            }
        }
        Ok(event)
    }

    /// The recognized kind.
    pub fn kind(&self) -> &EventKind {
        &self.kind
    }

    /// The head symbol.
    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// The arguments in source order, as node IDs in [`Event::arena`].
    pub fn arguments(&self) -> &[NodeId] {
        &self.arguments
    }

    /// The declared name of a `DEFINE`, `VERIFY` or `SKOLEM` event.
    pub fn name(&self) -> Option<&str> {
        match self.kind {
            EventKind::Define | EventKind::Verify | EventKind::Skolem => {
                self.arena.symbol(self.arguments[0])
            }
            _ => None,
        }
    }

    /// The event's own arena.
    pub fn arena(&self) -> &SyntaxArena {
        &self.arena
    }

    /// The event list's node in [`Event::arena`].
    pub fn root(&self) -> NodeId {
        self.root
    }

    /// The numeric destination level of a `SWITCH`, if it has one.
    pub fn epoch_target(&self) -> Option<u32> {
        self.target
    }

    /// For a `SWITCH`: the builder symbol and the certificate arguments.
    pub fn switch(&self) -> Option<(&str, &[NodeId])> {
        if self.kind != EventKind::Switch {
            return None;
        }
        let at = usize::from(self.target.is_some());
        Some((
            self.arena.symbol(self.arguments[at])?,
            &self.arguments[at + 1..],
        ))
    }

    fn value(&self, arena: Id) -> Value {
        map([
            ("$type", Value::String(EVENT.into())),
            ("arena", Value::Link(arena)),
            ("tag", Value::String(self.tag.clone())),
            (
                "name",
                self.name()
                    .map_or(Value::Null, |name| Value::String(name.into())),
            ),
        ])
    }

    /// The `vc.cov.milawa.event.v1` record's CID, computed without storing.
    pub fn cid(&self) -> Result<Id, Error> {
        Ok(self.value(self.arena.cid(self.root)?).cid()?)
    }

    /// Store the arena and the event record; return the record's CID.
    pub fn store(&self, cas: &dyn Cas) -> Result<Id, Error> {
        let arena = self.arena.store(cas, self.root)?;
        put(cas, &self.value(arena))
    }

    /// Decode a stored event and check that its record matches its arena.
    pub fn load(cas: &dyn Cas, cid: Id) -> Result<Self, Error> {
        let value = load(cas, cid)?;
        let (arena, root) = Self::arena_of(cas, &value)?;
        Self::from_record(value, &arena, root)
    }

    /// The arena link of an event record and its decoded arena.
    pub(crate) fn arena_of(cas: &dyn Cas, value: &Value) -> Result<(SyntaxArena, NodeId), Error> {
        let [arena, _, _] = record(value.clone(), EVENT, ["arena", "tag", "name"])?;
        SyntaxArena::load(cas, link(arena)?)
    }

    /// The event for a record whose arena is already decoded.
    pub(crate) fn from_record(
        value: Value,
        arena: &SyntaxArena,
        root: NodeId,
    ) -> Result<Self, Error> {
        let [link_value, _, _] = record(value.clone(), EVENT, ["arena", "tag", "name"])?;
        let event = Self::new(arena, root)?;
        if event.value(link(link_value)?) != value {
            return Err(invalid("event metadata does not match its arena"));
        }
        Ok(event)
    }
}

/// One level's descriptors in a stored corpus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelEpoch {
    /// One-based level number.
    pub level: u32,
    /// The closed `vc.cov.milawa.checkpoint.v1` record.
    pub checkpoint: Id,
    /// The `vc.cov.milawa.world.v1` snapshot the slice links.
    pub snapshot: Id,
    /// The `vc.cov.milawa.slice.v1` record.
    pub slice: Id,
    /// The raw BLAKE3 slice rows.
    pub blob: Id,
    /// Event occurrences in this level.
    pub event_count: u32,
    /// Cumulative declarations Prolly root, keyed by UTF-8 name.
    pub declarations: Id,
    /// Cumulative events Prolly root, keyed by level, CID and occurrence.
    pub events: Id,
    /// Cumulative slices Prolly root, keyed by big-endian level.
    pub slices: Id,
    /// The `SWITCH` event that opens this level; `None` for level 1.
    pub promotion: Option<Id>,
}

/// The roots and levels of a stored E3 corpus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusManifest {
    /// The `vc.cov.milawa.corpus.v1` record.
    pub root: Id,
    /// Final declarations Prolly root.
    pub declarations: Id,
    /// Final events Prolly root.
    pub events: Id,
    /// Final slices Prolly root.
    pub slices: Id,
    /// Typed set of every event key (`milawa.event.v1`).
    pub event_set: Id,
    /// Typed set of theorem event keys (`milawa.theorem.v1`).
    pub theorem_set: Id,
    /// Typed set of switch event keys (`milawa.switch.v1`).
    pub switch_set: Id,
    /// Levels in order, from 1.
    pub levels: Vec<LevelEpoch>,
    /// Event occurrences, including repeats.
    pub event_count: u32,
}

impl CorpusManifest {
    /// Read a corpus record and its checkpoint and slice records.
    ///
    /// Fails with [`Error::Invalid`] unless the naming is E3's, there are 1
    /// to 11 levels numbered from 1, and each checkpoint agrees with its
    /// slice on level and promotion.
    pub fn load(cas: &dyn Cas, root: Id) -> Result<Self, Error> {
        let [
            naming,
            declarations,
            events,
            slices,
            event_set,
            theorem_set,
            switch_set,
            levels,
            event_count,
        ] = record(
            load(cas, root)?,
            CORPUS,
            [
                "naming",
                "declarations",
                "events",
                "slices",
                "event_set",
                "theorem_set",
                "switch_set",
                "levels",
                "event_count",
            ],
        )?;
        if naming != Value::String(NAMING.into()) {
            return Err(invalid("unsupported level naming"));
        }
        let levels = list(levels)?
            .into_iter()
            .map(|value| read_epoch(cas, link(value)?))
            .collect::<Result<Vec<_>, _>>()?;
        if levels.is_empty()
            || levels.len() > 11
            || levels.iter().zip(1..).any(|(epoch, n)| epoch.level != n)
        {
            return Err(invalid("invalid level sequence"));
        }
        Ok(Self {
            root,
            declarations: link(declarations)?,
            events: link(events)?,
            slices: link(slices)?,
            event_set: link(event_set)?,
            theorem_set: link(theorem_set)?,
            switch_set: link(switch_set)?,
            levels,
            event_count: nat(event_count)?,
        })
    }

    /// The events of one level in slice order (by CID), with repeats.
    pub fn level_events(&self, cas: &dyn Cas, level: u32) -> Result<Vec<Id>, Error> {
        let epoch = self
            .levels
            .iter()
            .find(|epoch| epoch.level == level)
            .ok_or_else(|| invalid("level is absent"))?;
        let raw = get(cas, epoch.blob, Format::BLAKE3)?;
        list(Value::decode(&raw)?)?
            .into_iter()
            .map(|row| {
                let [_, event]: [Value; 2] = list(row)?
                    .try_into()
                    .map_err(|_| invalid("invalid slice row"))?;
                link(event)
            })
            .collect()
    }
}

/// The key of one event occurrence: big-endian level, binary CID, and
/// big-endian zero-based occurrence.
pub(crate) fn event_key(level: u32, cid: Id, occurrence: u32) -> Bytes {
    let mut bytes = level.to_be_bytes().to_vec();
    bytes.extend(cid.to_bytes());
    bytes.extend(occurrence.to_be_bytes());
    bytes.into()
}

fn read_epoch(cas: &dyn Cas, cid: Id) -> Result<LevelEpoch, Error> {
    let [level, slice, declarations, events, slices, promotion] = record(
        load(cas, cid)?,
        CHECKPOINT,
        [
            "level",
            "slice",
            "declarations",
            "events",
            "slices",
            "promotion",
        ],
    )?;
    let level = nat(level)?;
    let slice = link(slice)?;
    let promotion = optional_link(promotion)?;
    let [slice_level, raw, event_count, snapshot, slice_promotion] = record(
        load(cas, slice)?,
        SLICE,
        ["level", "raw", "event_count", "checkpoint", "promotion"],
    )?;
    if nat(slice_level)? != level || optional_link(slice_promotion)? != promotion {
        return Err(invalid("checkpoint and slice epoch disagree"));
    }
    Ok(LevelEpoch {
        level,
        checkpoint: cid,
        snapshot: link(snapshot)?,
        slice,
        blob: link(raw)?,
        event_count: nat(event_count)?,
        declarations: link(declarations)?,
        events: link(events)?,
        slices: link(slices)?,
        promotion,
    })
}

#[derive(PartialEq, Eq)]
struct EventInfo {
    name: Option<String>,
    kind: EventKind,
    target: Option<u32>,
}

#[derive(Default)]
struct Slice {
    rows: BTreeMap<Id, (EventInfo, u32)>,
    promotion: Option<Id>,
}

/// Build an E3 corpus from events in source order.
///
/// Level 1 is the kernel. A `SWITCH` with a numeric target, or a native
/// `(SWITCH builder)`, opens the next level and belongs to it. Ten switches
/// give eleven levels.
///
/// ```
/// use covalence_cas_memory::MemoryCas;
/// use covalence_cas_trait::Cas;
/// use covalence_proof_milawa::ingest;
/// let cas = MemoryCas::default().into_dyn();
/// let corpus = ingest(cas, "(DEFUN F (X) X) (SWITCH 2 B2 (CERT)) (DEFUN G (X) (F X))")?;
/// assert_eq!(corpus.levels.len(), 2);
/// assert_eq!(corpus.event_count, 3);
/// # Ok::<(), covalence_proof_milawa::Error>(())
/// ```
pub struct CorpusBuilder {
    cas: Arc<dyn Cas>,
    slices: Vec<Slice>,
}

impl CorpusBuilder {
    /// Start a corpus whose blocks go to `cas`.
    pub fn new(cas: Arc<dyn Cas>) -> Self {
        Self {
            cas,
            slices: vec![Slice::default()],
        }
    }

    /// Store `event` and add it to the current level, opening a new level
    /// first if it is a switch. Returns the event's CID.
    pub fn push(&mut self, event: &Event) -> Result<Id, Error> {
        let cid = event.store(self.cas.as_ref())?;
        let native = event.kind == EventKind::Switch
            && event.arguments.len() == 1
            && event.arena.symbol(event.arguments[0]).is_some();
        if event.target.is_some() || native {
            self.slices.push(Slice {
                promotion: Some(cid),
                ..Slice::default()
            });
        }
        let info = EventInfo {
            name: event.name().map(str::to_owned),
            kind: event.kind.clone(),
            target: event.target,
        };
        let slice = self.slices.last_mut().expect("there is always a level");
        let (_, occurrences) = slice.rows.entry(cid).or_insert((info, 0));
        *occurrences = occurrences
            .checked_add(1)
            .ok_or_else(|| invalid("event count exceeds u32"))?;
        Ok(cid)
    }

    /// Store the slices, checkpoints, typed sets and corpus record.
    ///
    /// Fails with [`Error::Invalid`] if there are more than 11 levels, a
    /// level declares one name twice, or a switch's target is not its level.
    pub fn finish(self) -> Result<CorpusManifest, Error> {
        build(self.cas, self.slices)
    }
}

/// Read Lisp text and build its corpus; see [`CorpusBuilder`].
///
/// Each top-level form is an event, or a proper list of events that shares
/// its `#n=` labels.
pub fn ingest(cas: Arc<dyn Cas>, text: &str) -> Result<CorpusManifest, Error> {
    let mut builder = CorpusBuilder::new(cas);
    let mut reader = Reader::new(text);
    let mut arena = SyntaxArena::default();
    while let Some(root) = reader.read(&mut arena)? {
        match arena.node(root) {
            Some(SyntaxNode::Nil) => {}
            Some(SyntaxNode::Cons { car, .. }) if arena.symbol(car).is_some() => {
                builder.push(&Event::new(&arena, root)?)?;
            }
            _ => {
                for event in arena
                    .list(root)
                    .ok_or_else(|| invalid("expected an event or a proper event list"))?
                {
                    builder.push(&Event::new(&arena, event)?)?;
                }
            }
        }
    }
    builder.finish()
}

fn count(n: usize) -> Result<u32, Error> {
    u32::try_from(n).map_err(|_| invalid("count exceeds u32"))
}

fn apply(map: Map, rows: impl IntoIterator<Item = (Bytes, Value)>) -> Result<Map, Error> {
    Ok(map.apply(rows.into_iter().map(|(k, v)| Edit::Insert(k, v)))?)
}

fn build(cas: Arc<dyn Cas>, slices: Vec<Slice>) -> Result<CorpusManifest, Error> {
    if slices.len() > 11 {
        return Err(invalid("expected 1 to 11 levels"));
    }
    let mut declarations = Map::empty(cas.clone())?;
    let mut events = declarations.clone();
    let mut slice_map = declarations.clone();
    let mut indexes: [Vec<Bytes>; 3] = Default::default();
    let mut epochs = Vec::new();
    for (slice, level) in slices.into_iter().zip(1u32..) {
        let mut named = BTreeMap::new();
        let mut raw_rows = Vec::new();
        let mut event_edits = Vec::new();
        let mut found = false;
        for (cid, (info, occurrences)) in slice.rows {
            let is_promotion = slice.promotion == Some(cid);
            if (is_promotion && (info.kind != EventKind::Switch || occurrences != 1))
                || info.target.is_some_and(|t| !is_promotion || t != level)
            {
                return Err(invalid("invalid promotion event for epoch"));
            }
            found |= is_promotion;
            if let Some(name) = info.name
                && named
                    .insert(Bytes::from(name.into_bytes()), Value::Link(cid))
                    .is_some()
            {
                return Err(invalid("conflicting declarations within a level"));
            }
            for occurrence in 0..occurrences {
                let key = event_key(level, cid, occurrence);
                raw_rows.push(Value::List(vec![
                    Value::Bytes(key.clone()),
                    Value::Link(cid),
                ]));
                event_edits.push((key.clone(), Value::Link(cid)));
                indexes[0].push(key.clone());
                match info.kind {
                    EventKind::Verify => indexes[1].push(key),
                    EventKind::Switch => indexes[2].push(key),
                    _ => {}
                }
            }
        }
        if (level > 1) != found || slice.promotion.is_some() != found {
            return Err(invalid("missing or unexpected promotion"));
        }
        declarations = apply(declarations, named)?;
        let event_count = count(raw_rows.len())?;
        events = apply(events, event_edits)?;
        let blob = put_bytes(
            cas.as_ref(),
            Format::BLAKE3,
            Value::List(raw_rows).encode()?,
        )?;
        let snapshot = put(
            cas.as_ref(),
            &map([
                ("$type", Value::String(WORLD.into())),
                ("declarations", Value::Link(declarations.root())),
                ("events", Value::Link(events.root())),
                ("slices", Value::Link(slice_map.root())),
            ]),
        )?;
        let promotion = slice.promotion.map_or(Value::Null, Value::Link);
        let slice_cid = put(
            cas.as_ref(),
            &map([
                ("$type", Value::String(SLICE.into())),
                ("level", num(level)),
                ("raw", Value::Link(blob)),
                ("event_count", num(event_count)),
                ("checkpoint", Value::Link(snapshot)),
                ("promotion", promotion.clone()),
            ]),
        )?;
        slice_map =
            slice_map.insert(level.to_be_bytes().to_vec().into(), Value::Link(slice_cid))?;
        let checkpoint = put(
            cas.as_ref(),
            &map([
                ("$type", Value::String(CHECKPOINT.into())),
                ("level", num(level)),
                ("slice", Value::Link(slice_cid)),
                ("declarations", Value::Link(declarations.root())),
                ("events", Value::Link(events.root())),
                ("slices", Value::Link(slice_map.root())),
                ("promotion", promotion),
            ]),
        )?;
        epochs.push(LevelEpoch {
            level,
            checkpoint,
            snapshot,
            slice: slice_cid,
            blob,
            event_count,
            declarations: declarations.root(),
            events: events.root(),
            slices: slice_map.root(),
            promotion: slice.promotion,
        });
    }
    let event_count = count(indexes[0].len())?;
    let [all, theorems, switches] = indexes;
    let event_set = TypedSet::build(cas.clone(), SETS[0], all)?.cid();
    let theorem_set = TypedSet::build(cas.clone(), SETS[1], theorems)?.cid();
    let switch_set = TypedSet::build(cas.clone(), SETS[2], switches)?.cid();
    let last = *epochs.last().expect("there is always a level");
    let root = put(
        cas.as_ref(),
        &map([
            ("$type", Value::String(CORPUS.into())),
            ("naming", Value::String(NAMING.into())),
            ("declarations", Value::Link(last.declarations)),
            ("events", Value::Link(last.events)),
            ("slices", Value::Link(last.slices)),
            ("event_set", Value::Link(event_set)),
            ("theorem_set", Value::Link(theorem_set)),
            ("switch_set", Value::Link(switch_set)),
            (
                "levels",
                Value::List(epochs.iter().map(|e| Value::Link(e.checkpoint)).collect()),
            ),
            ("event_count", num(event_count)),
        ]),
    )?;
    Ok(CorpusManifest {
        root,
        declarations: last.declarations,
        events: last.events,
        slices: last.slices,
        event_set,
        theorem_set,
        switch_set,
        levels: epochs,
        event_count,
    })
}

#[cfg(test)]
mod tests {
    use covalence_cas_memory::MemoryCas;

    use super::*;

    #[test]
    fn corpus_round_trips_and_rejects_bad_promotions() {
        let cas = MemoryCas::default().into_dyn();
        let text = "(DEFUN F (X) X) (VERIFY L (EQUAL X X) P) (SWITCH 2 B (C)) (DEFUN F (X) (G X))";
        let corpus = ingest(cas.clone(), text).unwrap();
        assert_eq!(
            CorpusManifest::load(cas.as_ref(), corpus.root).unwrap(),
            corpus
        );
        let level2 = corpus.level_events(cas.as_ref(), 2).unwrap();
        assert_eq!(level2.len(), 2);
        assert!(level2.contains(&corpus.levels[1].promotion.unwrap()));
        let event = Event::load(cas.as_ref(), level2[0]).unwrap();
        assert_eq!(event.cid().unwrap(), level2[0]);
        for bad in [
            "(SWITCH 3 B (C))",
            "(DEFUN F (X) X) (DEFUN F (Y) Y)",
            "(SWITCH 2 B)",
            "(DEFUN F)",
        ] {
            assert!(ingest(cas.clone(), bad).is_err(), "{bad}");
        }
    }
}

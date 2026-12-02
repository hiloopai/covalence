use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_set::TypedSet;
use covalence_cas_trait::{Cas, map};
use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

use crate::e4_iface::{CorpusReader, LevelEpoch, WorldCheckpoint};
use crate::{
    Arena, Error, Event, EventKind, Reader, get, invalid, link, list, load, nat, num, put,
    put_bytes, record,
};

type Id = Cid<Bdasl>;
type Rows = BTreeMap<Bytes, Value>;

const CORPUS: &str = "vc.cov.milawa.corpus.v1";
const EVENT: &str = "vc.cov.milawa.event.v1";
const SLICE: &str = "vc.cov.milawa.slice.v1";
const WORLD: &str = "vc.cov.milawa.world.v1";
const CHECKPOINT: &str = "vc.cov.milawa.checkpoint.v1";
const NAMING: &str = "1=kernel;2..11=level2..level11";
const SETS: [&str; 3] = ["milawa.event.v1", "milawa.theorem.v1", "milawa.switch.v1"];

/// The roots and counts of a stored corpus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusManifest {
    /// The corpus record's CID.
    pub root: Id,
    /// Cumulative maps at the end of the corpus.
    pub world: WorldCheckpoint,
    /// Typed set of all event keys.
    pub events: Id,
    /// Typed set of theorem event keys.
    pub theorems: Id,
    /// Typed set of switch event keys.
    pub switches: Id,
    /// Checkpoints in numeric level order.
    pub levels: Vec<LevelEpoch>,
    /// Total event occurrences, including duplicates.
    pub event_count: u32,
}

impl CorpusManifest {
    /// Open the manifest and the linked checkpoint and slice descriptors.
    pub fn load(cas: &dyn Cas, root: Id) -> Result<Self, Error> {
        let [
            names,
            d,
            e,
            s,
            events,
            theorems,
            switches,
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
        if names != Value::String(NAMING.into()) {
            return Err(invalid("unsupported level naming"));
        }
        let levels = list(levels)?
            .into_iter()
            .map(|value| read_epoch(cas, link(value)?))
            .collect::<Result<Vec<_>, _>>()?;
        if levels.is_empty()
            || levels.len() > 11
            || levels
                .iter()
                .zip(1..)
                .any(|(epoch, level)| epoch.level != level)
        {
            return Err(invalid("invalid level sequence"));
        }
        Ok(Self {
            root,
            world: world([d, e, s])?,
            events: link(events)?,
            theorems: link(theorems)?,
            switches: link(switches)?,
            levels,
            event_count: nat(event_count)?,
        })
    }
}

impl CorpusReader for Arc<dyn Cas> {
    fn epoch(&self, corpus: Id, level: u32) -> Result<LevelEpoch, Error> {
        CorpusManifest::load(self.as_ref(), corpus)?
            .levels
            .into_iter()
            .find(|epoch| epoch.level == level)
            .ok_or_else(|| invalid("level is absent"))
    }

    fn event(&self, cid: Id) -> Result<Event, Error> {
        read_event(self.as_ref(), cid)
    }

    fn arena(&self, cid: Id) -> Result<Arena, Error> {
        Arena::load(self.as_ref(), cid)
    }

    fn declaration(&self, world: &WorldCheckpoint, name: &[u8]) -> Result<Option<Id>, Error> {
        Map::open(self.clone(), world.declarations)
            .get(name)?
            .map(link)
            .transpose()
    }
}

#[derive(Default)]
struct Slice {
    rows: BTreeMap<Id, (EventInfo, u32)>,
    promotion: Option<Id>,
}

#[derive(PartialEq, Eq)]
struct EventInfo {
    name: Option<String>,
    kind: EventKind,
    target: Option<u32>,
}

impl EventInfo {
    fn new(event: &Event) -> Self {
        Self {
            name: event.name().map(str::to_owned),
            kind: event.kind().clone(),
            target: event.epoch_target(),
        }
    }
}

impl Slice {
    fn add(&mut self, cid: Id, info: EventInfo, count: u32) -> Result<(), Error> {
        let (_, occurrences) = self.rows.entry(cid).or_insert((info, 0));
        *occurrences = occurrences
            .checked_add(count)
            .ok_or_else(|| invalid("event count exceeds u32"))?;
        Ok(())
    }
}

/// Ingest an export, slicing at native and numeric epoch switches.
///
/// The first slice is the kernel. A promotion event belongs to its destination slice.
pub fn ingest(cas: Arc<dyn Cas>, input: &str) -> Result<CorpusManifest, Error> {
    ingest_with_switches(cas, input, &[])
}

/// Ingest an export with optional zero-based source ordinals for epoch switches.
///
/// An ordinal must identify a SWITCH. When ordinals are supplied, they select the
/// symbolic switches used as boundaries. Numeric targets always mark boundaries.
pub fn ingest_with_switches(
    cas: Arc<dyn Cas>,
    input: &str,
    switches: &[usize],
) -> Result<CorpusManifest, Error> {
    let mut ingest = Ingest::new(cas, switches)?;
    ingest.input(input)?;
    ingest.finish()
}

/// Incremental ingestion over one or more consecutive inputs.
///
/// Feeding inputs in order is equivalent to ingesting their concatenation.
pub(crate) struct Ingest<'a> {
    cas: Arc<dyn Cas>,
    switches: &'a [usize],
    next: usize,
    ordinal: usize,
    slices: Vec<Slice>,
}

impl<'a> Ingest<'a> {
    pub(crate) fn new(cas: Arc<dyn Cas>, switches: &'a [usize]) -> Result<Self, Error> {
        if switches.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(invalid("switch ordinals must strictly increase"));
        }
        Ok(Self {
            cas,
            switches,
            next: 0,
            ordinal: 0,
            slices: vec![Slice::default()],
        })
    }

    /// Return the number of levels opened so far.
    pub(crate) fn levels(&self) -> usize {
        self.slices.len()
    }

    /// Read every event of one input.
    pub(crate) fn input(&mut self, input: &str) -> Result<(), Error> {
        Reader::new(input).events(|event| self.event(event))
    }

    fn event(&mut self, event: Event) -> Result<(), Error> {
        let info = EventInfo::new(&event);
        let marked = self.switches.get(self.next) == Some(&self.ordinal);
        if marked {
            self.next += 1;
        }
        self.ordinal += 1;
        if marked && info.kind != EventKind::Switch {
            return Err(invalid("epoch ordinal must name a SWITCH"));
        }
        let cid = store_event(self.cas.as_ref(), &event)?;
        let native = info.kind == EventKind::Switch
            && event.arguments().len() == 1
            && event.arena().symbol(event.arguments()[0]).is_some();
        if marked || info.target.is_some() || (self.switches.is_empty() && native) {
            self.slices.push(Slice {
                promotion: Some(cid),
                ..Slice::default()
            });
        }
        self.slices.last_mut().unwrap().add(cid, info, 1)
    }

    /// Check that every ordinal was used and build the corpus.
    pub(crate) fn finish(self) -> Result<CorpusManifest, Error> {
        if self.next != self.switches.len() {
            return Err(invalid("epoch ordinal is outside the export"));
        }
        build(self.cas, self.slices)
    }
}

fn event_value(event: &Event, arena: Id) -> Value {
    map([
        ("$type", Value::String(EVENT.into())),
        ("arena", Value::Link(arena)),
        ("tag", Value::String(event.tag().into())),
        (
            "name",
            event
                .name()
                .map_or(Value::Null, |name| Value::String(name.into())),
        ),
    ])
}

fn store_event(cas: &dyn Cas, event: &Event) -> Result<Id, Error> {
    let arena = event.arena().store(cas)?;
    put(cas, event_value(event, arena))
}

fn read_event(cas: &dyn Cas, cid: Id) -> Result<Event, Error> {
    let value = load(cas, cid)?;
    let [arena, _, _] = record(value.clone(), EVENT, ["arena", "tag", "name"])?;
    let arena = link(arena)?;
    let event = Event::from_arena(Arena::load(cas, arena)?)?;
    if event_value(&event, arena) != value {
        return Err(invalid("event metadata does not match its arena"));
    }
    Ok(event)
}

fn world([d, e, s]: [Value; 3]) -> Result<WorldCheckpoint, Error> {
    Ok(WorldCheckpoint {
        declarations: link(d)?,
        events: link(e)?,
        slices: link(s)?,
    })
}

fn count(n: usize) -> Result<u32, Error> {
    u32::try_from(n).map_err(|_| invalid("count exceeds u32"))
}

fn key(level: u32, cid: Id, occurrence: u32) -> Bytes {
    let mut bytes = level.to_be_bytes().to_vec();
    bytes.extend(cid.to_bytes());
    bytes.extend(occurrence.to_be_bytes());
    bytes.into()
}

fn optional_link(cid: Option<Id>) -> Value {
    cid.map_or(Value::Null, Value::Link)
}

fn read_optional(value: Value) -> Result<Option<Id>, Error> {
    if value == Value::Null {
        Ok(None)
    } else {
        Ok(Some(link(value)?))
    }
}

fn read_epoch(cas: &dyn Cas, cid: Id) -> Result<LevelEpoch, Error> {
    let [level, slice, d, e, s, promotion] = record(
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
    let promotion = read_optional(promotion)?;
    let [slice_level, raw, event_count, snapshot, slice_promotion] = record(
        load(cas, slice)?,
        SLICE,
        ["level", "raw", "event_count", "checkpoint", "promotion"],
    )?;
    if nat(slice_level)? != level || read_optional(slice_promotion)? != promotion {
        return Err(invalid("checkpoint and slice epoch disagree"));
    }
    Ok(LevelEpoch {
        level,
        checkpoint: cid,
        snapshot: link(snapshot)?,
        slice,
        blob: link(raw)?,
        event_count: nat(event_count)?,
        world: world([d, e, s])?,
        promotion,
    })
}

fn build(cas: Arc<dyn Cas>, slices: Vec<Slice>) -> Result<CorpusManifest, Error> {
    if slices.is_empty() || slices.len() > 11 {
        return Err(invalid("expected 1 to 11 levels"));
    }
    let mut declarations = Map::empty(cas.clone())?;
    let mut events = declarations.clone();
    let mut slice_map = declarations.clone();
    let mut indexes: [Vec<Bytes>; 3] = Default::default();
    let mut epochs = Vec::new();
    for (slice, level) in slices.into_iter().zip(1u32..) {
        let mut named = Rows::new();
        let mut raw_rows = Vec::new();
        let mut event_edits = Vec::new();
        let mut found_promotion = false;
        for (cid, (info, occurrences)) in slice.rows {
            let is_promotion = slice.promotion == Some(cid);
            if (is_promotion && (info.kind != EventKind::Switch || occurrences != 1))
                || info
                    .target
                    .is_some_and(|target| !is_promotion || target != level)
            {
                return Err(invalid("invalid promotion event for epoch"));
            }
            found_promotion |= is_promotion;
            if let Some(name) = info.name
                && named
                    .insert(name.into_bytes().into(), Value::Link(cid))
                    .is_some()
            {
                return Err(invalid("conflicting declarations within a level"));
            }
            for ordinal in 0..occurrences {
                let key = key(level, cid, ordinal);
                let value = Value::Link(cid);
                raw_rows.push(Value::List(vec![Value::Bytes(key.clone()), value.clone()]));
                event_edits.push((key.clone(), value));
                indexes[0].push(key.clone());
                match info.kind {
                    EventKind::Verify => indexes[1].push(key),
                    EventKind::Switch => indexes[2].push(key),
                    _ => {}
                }
            }
        }
        if (level > 1) != found_promotion || slice.promotion.is_some() != found_promotion {
            return Err(invalid("missing or unexpected promotion"));
        }

        declarations = apply(declarations, named)?;
        let event_count = count(raw_rows.len())?;
        events = apply(events, event_edits)?;
        let bytes = Value::List(raw_rows).encode()?;
        let blob = put_bytes(cas.as_ref(), Format::BLAKE3, bytes)?;
        let snapshot = put(
            cas.as_ref(),
            map([
                ("$type", Value::String(WORLD.into())),
                ("declarations", Value::Link(declarations.root())),
                ("events", Value::Link(events.root())),
                ("slices", Value::Link(slice_map.root())),
            ]),
        )?;
        let slice_cid = put(
            cas.as_ref(),
            map([
                ("$type", Value::String(SLICE.into())),
                ("level", num(level)),
                ("raw", Value::Link(blob)),
                ("event_count", num(event_count)),
                ("checkpoint", Value::Link(snapshot)),
                ("promotion", optional_link(slice.promotion)),
            ]),
        )?;
        slice_map =
            slice_map.insert(level.to_be_bytes().to_vec().into(), Value::Link(slice_cid))?;
        let world = WorldCheckpoint {
            declarations: declarations.root(),
            events: events.root(),
            slices: slice_map.root(),
        };
        let checkpoint = put(
            cas.as_ref(),
            map([
                ("$type", Value::String(CHECKPOINT.into())),
                ("level", num(level)),
                ("slice", Value::Link(slice_cid)),
                ("declarations", Value::Link(world.declarations)),
                ("events", Value::Link(world.events)),
                ("slices", Value::Link(world.slices)),
                ("promotion", optional_link(slice.promotion)),
            ]),
        )?;
        epochs.push(LevelEpoch {
            level,
            checkpoint,
            snapshot,
            slice: slice_cid,
            blob,
            event_count,
            world,
            promotion: slice.promotion,
        });
    }

    let event_count = count(indexes[0].len())?;
    let [all, theorems, switches] = indexes;
    let events = TypedSet::build(cas.clone(), SETS[0], all)?.cid();
    let theorems = TypedSet::build(cas.clone(), SETS[1], theorems)?.cid();
    let switches = TypedSet::build(cas.clone(), SETS[2], switches)?.cid();
    let world = epochs.last().unwrap().world;
    let root = put(
        cas.as_ref(),
        map([
            ("$type", Value::String(CORPUS.into())),
            ("naming", Value::String(NAMING.into())),
            ("declarations", Value::Link(world.declarations)),
            ("events", Value::Link(world.events)),
            ("slices", Value::Link(world.slices)),
            ("event_set", Value::Link(events)),
            ("theorem_set", Value::Link(theorems)),
            ("switch_set", Value::Link(switches)),
            (
                "levels",
                Value::List(
                    epochs
                        .iter()
                        .map(|epoch| Value::Link(epoch.checkpoint))
                        .collect(),
                ),
            ),
            ("event_count", num(event_count)),
        ]),
    )?;
    Ok(CorpusManifest {
        root,
        world,
        events,
        theorems,
        switches,
        levels: epochs,
        event_count,
    })
}

fn apply(map: Map, rows: impl IntoIterator<Item = (Bytes, Value)>) -> Result<Map, Error> {
    use covalence_cas_prolly::Edit;
    Ok(map.apply(
        rows.into_iter()
            .map(|(key, value)| Edit::Insert(key, value)),
    )?)
}

/// Verify every reachable block and reconstruct the canonical corpus roots.
///
/// The store is read-only during verification.
pub fn verify_corpus(cas: Arc<dyn Cas>, root: Id) -> Result<CorpusManifest, Error> {
    let manifest = CorpusManifest::load(cas.as_ref(), root)?;
    let mut checked_maps = BTreeSet::new();
    let mut checked_imports = BTreeSet::new();
    let mut slices = Vec::new();
    // Rebuild into an isolated CAS and compare the root so all derived links,
    // counts, keys and indexes must describe exactly the verified source events.
    for epoch in &manifest.levels {
        let mut slice = Slice {
            promotion: epoch.promotion,
            ..Slice::default()
        };
        let raw = get(cas.as_ref(), epoch.blob, Format::BLAKE3)?;
        for row in list(Value::decode(&raw)?)? {
            let [Value::Bytes(_), event]: [Value; 2] = list(row)?
                .try_into()
                .map_err(|_| invalid("invalid slice row"))?
            else {
                return Err(invalid("invalid slice key"));
            };
            let cid = link(event)?;
            if let Some((_, occurrences)) = slice.rows.get_mut(&cid) {
                *occurrences = occurrences
                    .checked_add(1)
                    .ok_or_else(|| invalid("event count exceeds u32"))?;
            } else {
                let event = read_event(cas.as_ref(), cid)?;
                let mut pending = event.arena().imports().to_vec();
                while let Some(import) = pending.pop() {
                    if checked_imports.insert(import) {
                        pending.extend_from_slice(Arena::load(cas.as_ref(), import)?.imports());
                    }
                }
                slice.add(cid, EventInfo::new(&event), 1)?;
            }
        }
        let [declarations, events, previous_slices] = record(
            load(cas.as_ref(), epoch.snapshot)?,
            WORLD,
            ["declarations", "events", "slices"],
        )?;
        for cid in [
            epoch.world.declarations,
            epoch.world.events,
            epoch.world.slices,
            link(declarations)?,
            link(events)?,
            link(previous_slices)?,
        ] {
            if checked_maps.insert(cid) {
                Map::open(cas.clone(), cid).verify()?;
            }
        }
        slices.push(slice);
    }
    for cid in [
        manifest.world.declarations,
        manifest.world.events,
        manifest.world.slices,
    ] {
        if checked_maps.insert(cid) {
            Map::open(cas.clone(), cid).verify()?;
        }
    }
    for (cid, kind) in [manifest.events, manifest.theorems, manifest.switches]
        .into_iter()
        .zip(SETS)
    {
        if TypedSet::open(cas.clone(), cid)?.kind() != kind {
            return Err(invalid("wrong typed set kind"));
        }
    }
    if build(MemoryCas::default().into_dyn(), slices)?.root != root {
        return Err(invalid("derived corpus differs from verified events"));
    }
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_foreign_syntax_imports_in_event_payloads() {
        fn arena(input: &str) -> Arena {
            Reader::new(input).read_arena().unwrap().unwrap()
        }
        let cas = Arc::new(MemoryCas::default());
        let foreign = arena("(CHECK . |data|)");
        let foreign_cid = foreign.cid().unwrap();
        let args = Arena::pair(&Arena::import(foreign_cid).unwrap(), &arena("NIL")).unwrap();
        let event = Event::from_arena(Arena::pair(&arena("VENDOR"), &args).unwrap()).unwrap();
        let event_cid = store_event(cas.as_ref(), &event).unwrap();
        let mut slice = Slice::default();
        slice.add(event_cid, EventInfo::new(&event), 1).unwrap();
        let corpus = build(cas.clone(), vec![slice]).unwrap();
        assert!(
            matches!(verify_corpus(cas.clone(), corpus.root), Err(Error::Missing { cid }) if cid == foreign_cid)
        );
        assert_eq!(foreign.store(cas.as_ref()).unwrap(), foreign_cid);
        assert_eq!(verify_corpus(cas, corpus.root).unwrap(), corpus);
    }
}

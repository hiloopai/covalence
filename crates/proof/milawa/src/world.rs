//! Cumulative world checkpoints over a corpus, one per checker level, and
//! dependency cones between them.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use covalence_cas_prolly::{Edit, Map};
use covalence_cas_trait::{Cas, map};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

use crate::{
    CheckerEpoch, CorpusManifest, Declaration, Error, Event, EventKind, Id, SyntaxArena,
    declaration, invalid, link, list, load, nat, num, optional_link, put, record,
};

const WORLD: &str = "vc.cov.milawa.epoch.v1";

/// The closed world of one checker level, as a `vc.cov.milawa.epoch.v1`
/// record.
///
/// `declarations` is a Prolly map from UTF-8 declaration names to links to
/// alpha-canonical [`Declaration`] records, cumulative through this level:
///
/// - a later level's declaration replaces an earlier one of the same name;
/// - when a level rebinds a function, the theorems and axioms of earlier
///   levels that call it, directly or through other functions, are removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldCheckpoint {
    /// The level, from 1 to 11.
    pub level: u8,
    /// The E3 corpus record this world was built from.
    pub corpus: Id,
    /// Prolly root of `name -> declaration CID` through this level.
    pub declarations: Id,
    /// E3's cumulative events Prolly root through this level.
    pub events: Id,
    /// E3 slice records of levels 1 through this one.
    pub slices: Vec<Id>,
    /// The [`CheckerEpoch`] record of this level.
    pub checker_cid: Id,
    /// The world of the previous level; `None` at level 1.
    pub previous: Option<Id>,
    /// The `SWITCH` event that opened this level; `None` at level 1.
    pub promotion: Option<Id>,
}

impl WorldCheckpoint {
    fn value(&self) -> Value {
        map([
            ("$type", Value::String(WORLD.into())),
            ("level", num(self.level.into())),
            ("corpus", Value::Link(self.corpus)),
            ("declarations", Value::Link(self.declarations)),
            ("events", Value::Link(self.events)),
            (
                "slices",
                Value::List(self.slices.iter().copied().map(Value::Link).collect()),
            ),
            ("checker", Value::Link(self.checker_cid)),
            ("previous", self.previous.map_or(Value::Null, Value::Link)),
            ("promotion", self.promotion.map_or(Value::Null, Value::Link)),
        ])
    }

    /// The record's CID, computed without storing it.
    pub fn cid(&self) -> Result<Id, Error> {
        Ok(self.value().cid()?)
    }

    /// Store the record.
    pub fn store(&self, cas: &dyn Cas) -> Result<Id, Error> {
        put(cas, &self.value())
    }

    pub(crate) fn from_value(value: Value) -> Result<Self, Error> {
        let [
            level,
            corpus,
            declarations,
            events,
            slices,
            checker,
            previous,
            promotion,
        ] = record(
            value,
            WORLD,
            [
                "level",
                "corpus",
                "declarations",
                "events",
                "slices",
                "checker",
                "previous",
                "promotion",
            ],
        )?;
        let world = Self {
            level: u8::try_from(nat(level)?).map_err(|_| invalid("world level"))?,
            corpus: link(corpus)?,
            declarations: link(declarations)?,
            events: link(events)?,
            slices: list(slices)?
                .into_iter()
                .map(link)
                .collect::<Result<_, _>>()?,
            checker_cid: link(checker)?,
            previous: optional_link(previous)?,
            promotion: optional_link(promotion)?,
        };
        if !(1..=11).contains(&world.level)
            || world.slices.len() != usize::from(world.level)
            || (world.level == 1) != world.previous.is_none()
            || (world.level == 1) != world.promotion.is_none()
        {
            return Err(invalid("inconsistent world checkpoint"));
        }
        Ok(world)
    }

    /// Read a stored record.
    pub fn load(cas: &dyn Cas, cid: Id) -> Result<Self, Error> {
        Self::from_value(load(cas, cid)?)
    }
}

/// Read an event and inline its imports, reading through `cas`.
pub(crate) fn load_event(cas: &dyn Cas, cid: Id) -> Result<Event, Error> {
    let value = load(cas, cid)?;
    let (mut arena, root) = Event::arena_of(cas, &value)?;
    let event = Event::from_record(value, &arena, root)?;
    if !arena
        .nodes()
        .iter()
        .any(|n| matches!(n, crate::SyntaxNode::ImportRef(_)))
    {
        return Ok(event);
    }
    let root = arena.inline_imports(root, &mut |cid| SyntaxArena::load(cas, cid))?;
    Event::new(&arena, root)
}

/// The name a declaring event binds: its declared name, or an axiom's first
/// argument.
pub(crate) fn declared_name(event: &Event) -> Option<&str> {
    event.name().or_else(|| match event.kind() {
        EventKind::Custom(tag) if tag == "AXIOM" => event.arena().symbol(event.arguments()[0]),
        _ => None,
    })
}

/// Store the canonical declarations of one corpus level and return the
/// `name -> declaration` edits they make.
pub(crate) fn level_declarations(
    cas: &dyn Cas,
    corpus: &CorpusManifest,
    level: u32,
) -> Result<BTreeMap<Bytes, Value>, Error> {
    let mut edits = BTreeMap::new();
    for cid in corpus
        .level_events(cas, level)?
        .into_iter()
        .collect::<BTreeSet<_>>()
    {
        let event = load_event(cas, cid)?;
        let Some(decl) = declaration(&event)? else {
            continue;
        };
        if matches!(decl.kind, crate::DeclarationKind::Axiom) && level != 1 {
            return Err(invalid("axioms belong to the kernel level"));
        }
        let name = declared_name(&event).ok_or_else(|| invalid("declaration name"))?;
        let decl_cid = decl.store(cas)?;
        if edits
            .insert(Bytes::from(name.as_bytes().to_vec()), Value::Link(decl_cid))
            .is_some()
        {
            return Err(invalid("conflicting declarations within a level"));
        }
    }
    Ok(edits)
}

/// Whether `next` is exactly the world `build_worlds` derives from `world`'s
/// corpus for the following level: the same events, slices, switch and
/// declarations. Its checker's gas is a policy and is not compared.
pub(crate) fn derives(
    cas: Arc<dyn Cas>,
    world: &WorldCheckpoint,
    next: &WorldCheckpoint,
) -> Result<bool, Error> {
    let corpus = CorpusManifest::load(cas.as_ref(), world.corpus)?;
    let Some(epoch) = corpus.levels.get(usize::from(world.level)) else {
        return Ok(false);
    };
    let slices: Vec<Id> = corpus.levels[..=usize::from(world.level)]
        .iter()
        .map(|e| e.slice)
        .collect();
    if next.events != epoch.events || next.promotion != epoch.promotion || next.slices != slices {
        return Ok(false);
    }
    let edits = level_declarations(cas.as_ref(), &corpus, epoch.level)?;
    let rebuilt = advance(cas.clone(), Map::open(cas, world.declarations), edits)?;
    Ok(rebuilt.root() == next.declarations)
}

/// Apply one level's declarations to the previous level's map.
///
/// When the level rebinds a function, the theorems and axioms of earlier
/// levels that call it, directly or through other functions, no longer hold
/// of the new binding, so they are removed.
fn advance(cas: Arc<dyn Cas>, previous: Map, edits: BTreeMap<Bytes, Value>) -> Result<Map, Error> {
    use crate::DeclarationKind::{Axiom, Theorem};
    let mut rebound = BTreeSet::new();
    for (name, value) in &edits {
        if let Some(old) = previous.get(name)?
            && old != *value
            && !matches!(
                Declaration::load(cas.as_ref(), link(old)?)?.kind,
                Axiom | Theorem
            )
        {
            rebound.insert(name.clone());
        }
    }
    let next = previous.apply(
        edits
            .iter()
            .map(|(k, v)| Edit::Insert(k.clone(), v.clone())),
    )?;
    if rebound.is_empty() {
        return Ok(next);
    }
    let mut decls = BTreeMap::new();
    for entry in next.range(..)? {
        let (name, value) = entry?;
        decls.insert(name, Declaration::load(cas.as_ref(), link(value)?)?);
    }
    // Every name whose meaning may depend on a rebound function.
    let mut stale: BTreeSet<Bytes> = rebound;
    loop {
        let before = stale.len();
        for (name, decl) in &decls {
            if !stale.contains(name)
                && decl
                    .references()
                    .iter()
                    .any(|callee| stale.contains(callee.as_bytes()))
            {
                stale.insert(name.clone());
            }
        }
        if stale.len() == before {
            break;
        }
    }
    let removals = stale.into_iter().filter(|name| {
        !edits.contains_key(name)
            && matches!(decls.get(name).map(|d| d.kind), Some(Axiom | Theorem))
    });
    Ok(next.apply(removals.map(Edit::Remove).collect::<Vec<_>>())?)
}

/// Build and store the world checkpoint of every level of `corpus`.
///
/// Level 1's checker uses `kernel_builder`; each later level's uses the
/// builder its `SWITCH` names. `gas` sets each level's budget. Returns
/// `(record CID, world)` pairs in level order.
///
/// Fails with [`Error::Invalid`] if an `AXIOM` appears after level 1, or an
/// event cannot be canonicalized.
pub fn build_worlds(
    cas: Arc<dyn Cas>,
    corpus: &CorpusManifest,
    kernel_builder: &str,
    gas: impl Fn(u8) -> u64,
) -> Result<Vec<(Id, WorldCheckpoint)>, Error> {
    let mut declarations = Map::empty(cas.clone())?;
    let mut worlds: Vec<(Id, WorldCheckpoint)> = Vec::new();
    for epoch in &corpus.levels {
        let level = u8::try_from(epoch.level).map_err(|_| invalid("level"))?;
        let edits = level_declarations(cas.as_ref(), corpus, epoch.level)?;
        declarations = advance(cas.clone(), declarations, edits)?;
        let builder = match epoch.promotion {
            None => kernel_builder.to_owned(),
            Some(switch) => load_event(cas.as_ref(), switch)?
                .switch()
                .map(|(builder, _)| builder.to_owned())
                .ok_or_else(|| invalid("a promotion is a SWITCH"))?,
        };
        let checker = CheckerEpoch::new(level, &builder, gas(level))?;
        let world = WorldCheckpoint {
            level,
            corpus: corpus.root,
            declarations: declarations.root(),
            events: epoch.events,
            slices: corpus.levels[..usize::from(level)]
                .iter()
                .map(|e| e.slice)
                .collect(),
            checker_cid: checker.store(cas.as_ref())?,
            previous: worlds.last().map(|(cid, _)| *cid),
            promotion: epoch.promotion,
        };
        worlds.push((world.store(cas.as_ref())?, world));
    }
    Ok(worlds)
}

/// One declaration name whose binding differs between two worlds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclarationChange {
    /// The declaration name.
    pub name: String,
    /// The declaration record in the first world, if bound there.
    pub old: Option<Id>,
    /// The declaration record in the second world, if bound there.
    pub new: Option<Id>,
}

/// What changed between two worlds and what the change reaches.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DependencyCone {
    /// Names bound only in the second world.
    pub added: Vec<DeclarationChange>,
    /// Names bound to different records.
    pub modified: Vec<DeclarationChange>,
    /// Names bound only in the first world.
    pub removed: Vec<DeclarationChange>,
    /// Every name in the second world whose declaration calls a changed or
    /// removed name, directly or transitively, and the changed names
    /// themselves.
    pub affected: BTreeSet<String>,
    /// Every name in the second world that an added or modified declaration
    /// calls, directly or transitively.
    pub requires: BTreeSet<String>,
}

/// Diff the declarations of two worlds with `Map::diff_iter` and compute the
/// dependency cone of the change in the second world.
///
/// The diff skips subtrees the worlds share unread. The cone reads every
/// declaration record of the second world.
pub fn diff_dependency_cone(
    cas: Arc<dyn Cas>,
    from: &WorldCheckpoint,
    to: &WorldCheckpoint,
) -> Result<DependencyCone, Error> {
    let old = Map::open(cas.clone(), from.declarations);
    let new = Map::open(cas.clone(), to.declarations);
    let mut cone = DependencyCone::default();
    for change in old.diff_iter(&new)? {
        let change = change?;
        let name = String::from_utf8(change.key.to_vec())
            .map_err(|_| invalid("declaration names are UTF-8"))?;
        let entry = DeclarationChange {
            name,
            old: change.old.map(link).transpose()?,
            new: change.new.map(link).transpose()?,
        };
        match (entry.old, entry.new) {
            (None, _) => cone.added.push(entry),
            (_, None) => cone.removed.push(entry),
            _ => cone.modified.push(entry),
        }
    }
    if cone.added.is_empty() && cone.modified.is_empty() && cone.removed.is_empty() {
        return Ok(cone);
    }
    let mut calls: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for entry in new.range(..)? {
        let (key, value) = entry?;
        let name =
            String::from_utf8(key.to_vec()).map_err(|_| invalid("declaration names are UTF-8"))?;
        calls.insert(
            name,
            Declaration::load(cas.as_ref(), link(value)?)?.references(),
        );
    }
    let mut callers: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, refs) in &calls {
        for callee in refs {
            callers.entry(callee).or_default().push(name);
        }
    }
    let changed: Vec<&str> = cone
        .added
        .iter()
        .chain(&cone.modified)
        .map(|c| c.name.as_str())
        .collect();
    let mut queue: VecDeque<&str> = changed
        .iter()
        .copied()
        .chain(cone.removed.iter().map(|c| c.name.as_str()))
        .collect();
    let mut affected = BTreeSet::new();
    while let Some(name) = queue.pop_front() {
        if calls.contains_key(name) && !affected.insert(name.to_owned()) {
            continue;
        }
        for &caller in callers.get(name).into_iter().flatten() {
            if !affected.contains(caller) {
                queue.push_back(caller);
            }
        }
    }
    let mut queue: VecDeque<&str> = changed.into_iter().collect();
    let mut requires = BTreeSet::new();
    while let Some(name) = queue.pop_front() {
        for callee in calls.get(name).into_iter().flatten() {
            if calls.contains_key(callee.as_str()) && requires.insert(callee.clone()) {
                queue.push_back(callee);
            }
        }
    }
    cone.affected = affected;
    cone.requires = requires;
    Ok(cone)
}

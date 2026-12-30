//! Small contributions against a large parent. Validate the entire parent
//! before surfacing mapping errors, keeping only requested rows and links.

use super::{ArtifactLinks, Mapping, RepositoryEntries, mapping, pool};
use crate::error::Result;
use crate::pool::InstallEntry;
use covalence_cas_prolly::LexiconTree;
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
};

#[derive(Debug)]
pub(super) struct Parent<'a> {
    tree: &'a LexiconTree,
    previous: BTreeMap<String, InstallEntry>,
    known: ArtifactLinks,
}

impl<'a> Parent<'a> {
    pub(super) fn scan<'r>(
        tree: &'a LexiconTree,
        rows: impl IntoIterator<Item = &'r BTreeMap<String, mapping::Row>>,
        mut visit: impl FnMut(String),
    ) -> Result<Self> {
        let rows: Vec<_> = rows.into_iter().collect();
        let wanted: HashSet<_> = rows
            .iter()
            .flat_map(|map| map.values())
            .flat_map(mapping::Row::files)
            .collect();
        let mut known = ArtifactLinks::default();
        let mut previous = BTreeMap::new();
        for row in pool::read_entries(tree.scan(), InstallEntry::from_value)? {
            let (input, entry) = row?;
            for (name, cid) in &entry.artifacts {
                if wanted.contains(name.as_str()) {
                    known.insert(name, *cid);
                }
            }
            // Only matching descriptors and full name lists can be unchanged.
            if rows.iter().filter_map(|map| map.get(&input)).any(|row| {
                row.output() == entry.output
                    && row
                        .files()
                        .eq(entry.artifacts.iter().map(|(name, _)| name.as_str()))
            }) {
                previous.insert(input.clone(), entry);
            }
            visit(input);
        }
        Ok(Self {
            tree,
            previous,
            known,
        })
    }

    // Repository publication removes every row outside the target. Only a
    // replaced or removed row can supply a CID under another name. Check
    // those aliases exactly in a streaming pass over local nodes, bounding
    // the extra memory by the target rather than the number of removals.
    pub(super) fn upload(self, target: &LexiconTree) -> Result<pool::UploadPlan> {
        let mut changed = pool::pin_entries(target)?;
        changed.retain(|input, row| self.previous.get(input) != Some(row));
        let mut needed: HashSet<_> = changed
            .values()
            .flat_map(|row| row.artifacts.iter().map(|(_, cid)| *cid))
            .collect();
        if !needed.is_empty() {
            for row in pool::read_entries(self.tree.scan(), InstallEntry::from_value)? {
                let (input, entry) = row?;
                if !self.previous.contains_key(&input) || changed.contains_key(&input) {
                    for (_, cid) in &entry.artifacts {
                        needed.remove(cid);
                    }
                }
                if needed.is_empty() {
                    break;
                }
            }
        }
        let count = changed.len();
        let artifacts: BTreeMap<_, _> = changed
            .into_values()
            .flat_map(|row| row.artifacts)
            .filter(|(_, cid)| needed.contains(cid))
            .collect();
        Ok(pool::UploadPlan {
            changed: count,
            artifacts: artifacts.into_iter().collect(),
        })
    }
}

pub(super) fn repository<'a>(
    path: &Path,
    directory: &Path,
    parent: &'a LexiconTree,
) -> Result<(RepositoryEntries, Parent<'a>)> {
    let recording = Mapping::recorded(path, directory);
    let mut scan = Parent::scan(parent, recording.iter().map(|m| &m.rows), |_| {})?;
    let links = std::mem::take(&mut scan.known);
    Ok((recording?.repository(links)?, scan))
}

pub(super) fn pin<'a>(
    parent: &LexiconTree,
    snapshot: Option<Mapping<'a>>,
    recording: Result<Mapping<'a>>,
) -> Result<(BTreeMap<String, ()>, Option<LexiconTree>)> {
    let mut inputs = BTreeMap::new();
    let rows = snapshot.iter().chain(recording.iter()).map(|m| &m.rows);
    let Parent {
        known, previous, ..
    } = Parent::scan(parent, rows, |input| {
        inputs.insert(input, ());
    })?;
    let changes = super::overlay(
        &previous,
        &known,
        snapshot.into_iter().map(Ok).chain([recording]),
    )?;
    inputs.extend(changes.keys().map(|key| (key.clone(), ())));
    let map = (!changes.is_empty())
        .then(|| pool::update_pin(parent, changes))
        .transpose()?;
    Ok((inputs, map))
}

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use covalence_cas_trait::Cas;
use covalence_git_object::{Absence, Commit, Kind, Lookup, Objects, Oid, parse_commit, parse_tree};
use covalence_lib_data::Bytes;

use crate::{
    Answer, Error, Gap, Limits, Occurrence, Reason, Scope,
    result::{self, RowKey},
};

type Children = Arc<[(Bytes, Oid)]>;

#[derive(Clone)]
enum Body {
    Commit(Arc<Commit>),
    Tree(Children),
    Absent(Absence),
}

pub(crate) enum Stop {
    Invalid(Error),
    Limit(Reason),
}

impl From<covalence_git_object::Error> for Stop {
    fn from(source: covalence_git_object::Error) -> Self {
        Self::Invalid(source.into())
    }
}

type Step<T> = Result<T, Stop>;

pub(crate) struct Walk<'a> {
    objects: &'a dyn Objects,
    left: Limits,
    bodies: BTreeMap<Oid, Body>,
    frontier: BTreeSet<Gap>,
}

impl<'a> Walk<'a> {
    pub(crate) fn new(objects: &'a dyn Objects, limits: Limits) -> Self {
        Self {
            objects,
            left: limits,
            bodies: BTreeMap::new(),
            frontier: BTreeSet::new(),
        }
    }

    pub(crate) fn evaluate<Row: RowKey>(
        mut self,
        cas: Arc<dyn Cas>,
        commits: &BTreeSet<Oid>,
        kind: &str,
        mut visit: impl FnMut(&mut Self, Oid, &mut BTreeSet<Row>) -> Step<()>,
    ) -> Result<Answer<Row>, Error> {
        let mut rows = BTreeSet::new();
        for &commit in commits {
            match self
                .step()
                .and_then(|()| visit(&mut self, commit, &mut rows))
            {
                Ok(()) => (),
                Err(Stop::Invalid(error)) => return Err(error),
                Err(Stop::Limit(reason)) => {
                    self.frontier.insert(Gap {
                        scope: Scope::InputsFrom(commit),
                        reason,
                    });
                    break;
                }
            }
        }
        result::store(cas, kind, rows, self.frontier)
    }

    fn step(&mut self) -> Step<()> {
        self.left.steps = self
            .left
            .steps
            .checked_sub(1)
            .ok_or(Stop::Limit(Reason::Steps))?;
        Ok(())
    }

    pub(crate) fn emit<Row: Ord>(&self, rows: &mut BTreeSet<Row>, row: Row) -> Step<bool> {
        if rows.len() == self.left.rows && !rows.contains(&row) {
            return Err(Stop::Limit(Reason::Rows));
        }
        Ok(rows.insert(row))
    }

    fn body(
        &mut self,
        id: Oid,
        expected: Kind,
        scope: impl FnOnce() -> Scope,
    ) -> Step<Option<Body>> {
        let format = self.objects.format();
        format.expect(&id)?;
        let body = if let Some(body) = self.bodies.get(&id) {
            body.clone()
        } else {
            self.left.reads = self
                .left
                .reads
                .checked_sub(1)
                .ok_or(Stop::Limit(Reason::Reads))?;
            let body = match self.objects.get(&id)? {
                Lookup::Absent(reason) => Body::Absent(reason),
                Lookup::Found(object) => {
                    if object.kind != expected {
                        return Err(Stop::Invalid(Error::Kind {
                            id,
                            expected,
                            actual: object.kind,
                        }));
                    }
                    self.left.body_bytes = self
                        .left
                        .body_bytes
                        .checked_sub(object.content.len())
                        .ok_or(Stop::Limit(Reason::BodyBytes))?;
                    match expected {
                        Kind::Commit => {
                            Body::Commit(Arc::new(parse_commit(format, &object.content)?))
                        }
                        Kind::Tree => {
                            let mut children: Vec<_> = parse_tree(format, &object.content)?
                                .into_iter()
                                .filter(|entry| entry.mode.is_tree())
                                .map(|entry| (Bytes::copy_from_slice(entry.name), entry.id))
                                .collect();
                            children.sort_unstable_by(|left, right| left.0.cmp(&right.0));
                            Body::Tree(children.into())
                        }
                        _ => unreachable!("only commits and directories are read"),
                    }
                }
            };
            self.bodies.insert(id, body.clone());
            body
        };
        match body {
            Body::Absent(absence) => {
                self.frontier.insert(Gap {
                    scope: scope(),
                    reason: Reason::Absent(absence),
                });
                Ok(None)
            }
            _ => Ok(Some(body)),
        }
    }

    pub(crate) fn commit(&mut self, id: Oid) -> Step<Option<Arc<Commit>>> {
        match self.body(id, Kind::Commit, || Scope::Commit(id))? {
            Some(Body::Commit(commit)) => Ok(Some(commit)),
            None => Ok(None),
            _ => Err(Stop::Invalid(Error::Kind {
                id,
                expected: Kind::Commit,
                actual: Kind::Tree,
            })),
        }
    }

    fn tree(&mut self, id: Oid, scope: impl FnOnce() -> Scope) -> Step<Option<Children>> {
        match self.body(id, Kind::Tree, scope)? {
            Some(Body::Tree(tree)) => Ok(Some(tree)),
            None => Ok(None),
            _ => Err(Stop::Invalid(Error::Kind {
                id,
                expected: Kind::Tree,
                actual: Kind::Commit,
            })),
        }
    }

    pub(crate) fn history(&mut self, commit: Oid, rows: &mut BTreeSet<Oid>) -> Step<()> {
        let mut pending = vec![commit];
        while let Some(id) = pending.pop() {
            self.step()?;
            if self.emit(rows, id)?
                && let Some(header) = self.commit(id)?
            {
                pending.extend(header.parents.iter().rev());
            }
        }
        Ok(())
    }

    pub(crate) fn dirs(&mut self, root: Oid, rows: &mut BTreeSet<Oid>) -> Step<()> {
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            self.step()?;
            if self.emit(rows, id)?
                && let Some(children) = self.tree(id, || Scope::Tree(id))?
            {
                pending.extend(children.iter().rev().map(|entry| entry.1));
            }
        }
        Ok(())
    }

    fn append(&self, path: &mut Vec<u8>, component: &[u8]) -> Step<()> {
        let separator = usize::from(!path.is_empty());
        if component
            .len()
            .checked_add(separator)
            .is_none_or(|added| added > self.left.path_bytes - path.len())
        {
            return Err(Stop::Limit(Reason::PathBytes));
        }
        if separator != 0 {
            path.push(b'/');
        }
        path.extend_from_slice(component);
        Ok(())
    }

    pub(crate) fn at(&mut self, commit: Oid, path: &[&[u8]], rows: &mut BTreeSet<Oid>) -> Step<()> {
        let Some(header) = self.commit(commit)? else {
            return Ok(());
        };
        let mut id = header.tree;
        let mut prefix = Vec::new();
        for &component in path {
            self.step()?;
            let Some(children) =
                self.tree(id, || Scope::Prefix(occurrence(commit, &prefix, id)))?
            else {
                return Ok(());
            };
            self.append(&mut prefix, component)?;
            let Ok(index) = children.binary_search_by(|entry| entry.0.as_ref().cmp(component))
            else {
                return Ok(());
            };
            id = children[index].1;
        }
        self.emit(rows, id)?;
        Ok(())
    }

    pub(crate) fn occurrences(
        &mut self,
        commit: Oid,
        root: Oid,
        rows: &mut BTreeSet<Occurrence>,
    ) -> Step<()> {
        let mut stack: Vec<(Children, usize, usize)> = Vec::new();
        let mut path = Vec::new();
        let mut id = root;
        loop {
            self.step()?;
            let row = occurrence(commit, &path, id);
            self.emit(rows, row.clone())?;
            if let Some(children) = self.tree(id, || Scope::Prefix(row))? {
                stack.push((children, 0, path.len()));
            }
            loop {
                let Some((siblings, next, prefix_len)) = stack.last_mut() else {
                    return Ok(());
                };
                if let Some((name, child)) = siblings.get(*next) {
                    *next += 1;
                    path.truncate(*prefix_len);
                    self.append(&mut path, name)?;
                    id = *child;
                    break;
                }
                stack.pop();
            }
        }
    }
}

fn occurrence(commit: Oid, path: &[u8], tree: Oid) -> Occurrence {
    Occurrence {
        commit,
        path: Bytes::copy_from_slice(path),
        tree,
    }
}

use std::collections::HashSet;

use covalence_lib_cid::{Bdasl, Cid, Codec};
use covalence_lib_dasl::Value;

use crate::walk::{Work, exceeded};
use crate::{
    BudgetLimit, Error, ExtractionReport, GraphLimits, NativeLinkDispatch, Operation, View,
};

/// A step in a profile-aware hierarchy selector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DescentStep {
    /// Select a role defined by the record profile.
    Role(String),
    /// Select an item in an inline list.
    Position(usize),
    /// Select a field in an inline map.
    Key(String),
    /// Resolve the selected entity ID at the pinned cut.
    EntityIdAtCut {
        /// The entity ID that must match the selected bytes.
        id: [u8; 32],
        /// The cut at which the resolver must interpret the ID.
        cut: Cid<Bdasl>,
    },
}

type RoleField<'a> = dyn for<'v> Fn(&'v Value, &str) -> Option<&'v str> + 'a;
type Resolver<'a> = dyn FnMut([u8; 32], Cid<Bdasl>) -> Result<Option<Cid<Bdasl>>, Error> + 'a;

/// The profile operations and pinned cut for a hierarchy traversal.
pub struct Hierarchy<'a> {
    /// The expected cut for every entity edge.
    pub cut: Cid<Bdasl>,
    /// Map a profile role to a field in the current verified record.
    pub role: &'a RoleField<'a>,
    /// The caller's cut-pinned entity resolver.
    pub resolve: &'a mut Resolver<'a>,
    /// The public selector description.
    pub selector: &'a str,
    /// The profile version.
    pub profile_version: &'a str,
}

/// Follow one bounded hierarchy path through verified blocks.
///
/// Inline map and list selections consume work. A selected link immediately
/// advances to its target. An entity step consumes an ID byte string and
/// resolves it at the pinned cut. Revisiting an active block or entity is
/// a cycle. All serialized links in each read block are counted and reported.
/// All enumerated targets are checked for access. Payloads are read only on
/// the selected path.
pub fn descend_hierarchy(
    view: &View,
    root: Cid<Bdasl>,
    steps: &[DescentStep],
    limits: GraphLimits,
    dispatch: &NativeLinkDispatch<'_>,
    hierarchy: Hierarchy<'_>,
) -> Result<(Value, ExtractionReport), Error> {
    let work = Work::new(limits.max_work);
    let mut report =
        ExtractionReport::new(view, root, hierarchy.selector, hierarchy.profile_version)?;
    let mut active = HashSet::new();
    let mut ids = HashSet::new();
    let Hierarchy {
        cut, role, resolve, ..
    } = hierarchy;
    let mut read = |key: Cid<Bdasl>, depth: usize, report: &mut ExtractionReport| {
        if !active.insert(key) {
            return Err(Error::Cycle);
        }
        if depth > limits.max_depth {
            return Err(exceeded(BudgetLimit::Depth));
        }
        if report.usage.blocks == limits.max_blocks {
            return Err(exceeded(BudgetLimit::Blocks));
        }
        let fact = view
            .get_metered(key.into(), limits.max_bytes - report.usage.bytes, &work)?
            .ok_or(if depth == 0 {
                Error::Absent
            } else {
                Error::MissingDependency
            })?;
        report.usage.blocks += 1;
        report.usage.bytes += fact.bytes().len();
        report.usage.max_path_depth = depth;
        report.declared_blocks.push(key);
        work.charge()?;
        let value = dispatch.decode(&fact, &work)?;
        if Codec::from_code(fact.claim().codec()) == Some(Codec::Drisl) {
            work.charge()?;
            for (position, target) in value.links().enumerate() {
                if position == limits.max_links_per_block {
                    return Err(exceeded(BudgetLimit::LinksPerBlock));
                }
                charge_reference(report, limits)?;
                view.read_query(
                    Operation::Read,
                    target.into(),
                    limits.max_bytes,
                    Some(&work),
                )?;
                report.enumerated_links.push((key, target));
            }
        }
        Ok(value)
    };
    let mut depth = 0usize;
    let mut value = read(root, depth, &mut report)?;
    let mut selection = &value;
    for step in steps {
        work.charge()?;
        let target = match step {
            DescentStep::EntityIdAtCut { id, cut: requested } => {
                if *requested != cut {
                    return Err(Error::WrongCut);
                }
                if !matches!(selection, Value::Bytes(bytes) if bytes.as_ref() == id) {
                    return Err(Error::InvalidStep);
                }
                if !ids.insert(*id) {
                    return Err(Error::Cycle);
                }
                charge_reference(&mut report, limits)?;
                work.charge()?;
                report.usage.id_resolutions += 1;
                Some(resolve(*id, cut)?.ok_or(Error::MissingDependency)?)
            }
            step => {
                selection = match (step, selection) {
                    (DescentStep::Role(name), Value::Map(fields)) => {
                        work.charge()?;
                        role(selection, name).and_then(|field| fields.get(field))
                    }
                    (DescentStep::Position(position), Value::List(items)) => items.get(*position),
                    (DescentStep::Key(key), Value::Map(fields)) => fields.get(key),
                    _ => None,
                }
                .ok_or(Error::InvalidStep)?;
                match selection {
                    Value::Link(target) => Some(*target),
                    _ => None,
                }
            }
        };
        if let Some(target) = target {
            depth = depth
                .checked_add(1)
                .ok_or_else(|| exceeded(BudgetLimit::Depth))?;
            value = read(target, depth, &mut report)?;
            selection = &value;
        }
    }
    for &key in &report.declared_blocks {
        view.read_query(Operation::Read, key.into(), limits.max_bytes, Some(&work))?;
    }
    report.usage.work = work.used();
    report.declared_blocks.sort_unstable();
    Ok((selection.clone(), report))
}

fn charge_reference(report: &mut ExtractionReport, limits: GraphLimits) -> Result<(), Error> {
    if report.usage.references == limits.max_references {
        return Err(exceeded(BudgetLimit::References));
    }
    report.usage.references += 1;
    Ok(())
}

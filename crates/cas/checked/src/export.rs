use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;

use covalence_lib_cid::{Bdasl, Cid, Codec, Fact};
use covalence_lib_dasl::Value;

use crate::disk::sqlite;
use crate::receipt::{map, string};
use crate::walk::{Work, exceeded};
use crate::{
    BudgetLimit, BudgetUsage, Error, ExportClaimSet, ExportReceipt, GraphLimits,
    NativeLinkDispatch, Operation, RetentionBoundary, View, offline,
};

/// A report of the verified blocks and links used by a selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractionReport {
    /// The root from which the selection starts.
    pub selected_root: Cid<Bdasl>,
    /// The selector description supplied by the caller.
    pub selector: String,
    /// The profile version supplied by the caller.
    pub profile_version: String,
    /// The issuer-approved public scope label.
    pub scope_id: String,
    /// The exact resources consumed by the selection.
    pub usage: BudgetUsage,
    /// Verified blocks in strict CID order.
    pub declared_blocks: Vec<Cid<Bdasl>>,
    /// Each enumerated serialized native link as a source and target pair.
    ///
    /// Links are in serialization order within each visited block.
    pub enumerated_links: Vec<(Cid<Bdasl>, Cid<Bdasl>)>,
}

impl ExtractionReport {
    pub(crate) fn new(
        view: &View,
        root: Cid<Bdasl>,
        selector: &str,
        version: &str,
    ) -> Result<Self, Error> {
        Ok(Self {
            selected_root: root,
            selector: selector.into(),
            profile_version: version.into(),
            scope_id: view.scope.public_id().ok_or(Error::Denied)?.into(),
            usage: BudgetUsage::default(),
            declared_blocks: Vec::new(),
            enumerated_links: Vec::new(),
        })
    }

    fn encode(&self) -> Result<Vec<u8>, Error> {
        let number = |n| {
            i64::try_from(n)
                .map(Value::Integer)
                .map_err(|_| Error::MalformedRecord)
        };
        map([
            ("selected_root", Value::Link(self.selected_root)),
            ("selector", string(&self.selector)),
            ("profile_version", string(&self.profile_version)),
            ("scope_id", string(&self.scope_id)),
            (
                "usage",
                map([
                    ("blocks", number(self.usage.blocks)?),
                    ("bytes", number(self.usage.bytes)?),
                    ("max_path_depth", number(self.usage.max_path_depth)?),
                    ("references", number(self.usage.references)?),
                    ("work", number(self.usage.work)?),
                    ("id_resolutions", number(self.usage.id_resolutions)?),
                ]),
            ),
            (
                "declared_blocks",
                Value::List(
                    self.declared_blocks
                        .iter()
                        .copied()
                        .map(Value::Link)
                        .collect(),
                ),
            ),
            (
                "enumerated_links",
                Value::List(
                    self.enumerated_links
                        .iter()
                        .map(|&(from, to)| Value::List(vec![Value::Link(from), Value::Link(to)]))
                        .collect(),
                ),
            ),
        ])
        .encode()
        .map_err(|_| Error::MalformedRecord)
    }
}

/// Issuer-approved metadata and extra roots for a checked export.
///
/// Metadata is public to archive readers. Supply only authorized labels;
/// the safe cut identifier is an opaque label for public use.
pub struct ExportOptions<'a> {
    /// Additional selected roots, such as a checker manifest.
    pub additional_roots: &'a [Cid<Bdasl>],
    /// The public description of the selector.
    pub selector: &'a str,
    /// The record profile and schema version.
    pub profile_version: &'a str,
    /// The policy identifier.
    pub policy_id: &'a str,
    /// The policy version.
    pub policy_version: &'a str,
    /// The selection algorithm version.
    pub selection_version: &'a str,
    /// An optional public opaque cut label.
    pub safe_cut_id: Option<&'a str>,
}

/// Atomically publish a verified archive, receipt and extraction report in one file.
///
/// The source selection is the native-link closure of the projection root
/// and any additional roots. The schema callback checks the selected
/// records. The receipt attests that the selected root and its native links
/// bind to verified blocks.
/// Source grants are checked on each read and again before the archive commits.
/// The destination must be private, support hard links and be unused.
/// The returned receipt CID can be pinned to verify the embedded receipt later.
pub fn checked_export(
    source: &View,
    root: Cid<Bdasl>,
    limits: GraphLimits,
    dispatch: &NativeLinkDispatch<'_>,
    options: ExportOptions<'_>,
    destination: impl AsRef<Path>,
) -> Result<(ExportReceipt, ExtractionReport), Error> {
    let work = Arc::new(Work::new(limits.max_work));
    // Each requested root entails at least one charged operation.
    if options.additional_roots.len() >= limits.max_work {
        return Err(exceeded(BudgetLimit::Work));
    }
    let roots: Vec<_> = std::iter::once(root)
        .chain(options.additional_roots.iter().copied())
        .map(Cid::from)
        .collect();
    let mut report =
        ExtractionReport::new(source, root, options.selector, options.profile_version)?;
    let edges = RefCell::new(Vec::new());
    let walk = source.graph_walk(
        &roots,
        limits,
        Some(work.clone()),
        |fact: &Fact, visit: &mut dyn FnMut(Cid) -> Result<(), Error>| {
            let from = Cid::<Bdasl>::try_from(*fact.claim())?;
            let value = dispatch.decode(fact, &work)?;
            if Codec::from_code(fact.claim().codec()) == Some(Codec::Drisl) {
                work.charge()?;
                for to in value.links() {
                    visit(to.into())?;
                    edges.borrow_mut().push((from, to));
                }
            }
            Ok(())
        },
    );
    let (_, result) = offline::write_copy(
        walk,
        None,
        |_| false,
        destination.as_ref(),
        Some(&work),
        |walk, tx| {
            let usage = walk.usage();
            let mut blocks = walk
                .keys()
                .map(Cid::<Bdasl>::try_from)
                .collect::<Result<Vec<_>, _>>()?;
            blocks.sort_unstable();
            for &key in &blocks {
                source.read_query(Operation::Read, key.into(), limits.max_bytes, Some(&work))?;
            }
            report.usage = BudgetUsage {
                work: work.used(),
                ..usage
            };
            report.declared_blocks = blocks;
            report.enumerated_links = std::mem::take(&mut *edges.borrow_mut());
            let receipt = ExportReceipt {
                projection_root: root,
                policy_id: options.policy_id.into(),
                policy_version: options.policy_version.into(),
                scope_id: report.scope_id.clone(),
                safe_cut_id: options.safe_cut_id.map(str::to_owned),
                schema_version: report.profile_version.clone(),
                selection_version: options.selection_version.into(),
                retention_boundary: RetentionBoundary::IsolatedArchive,
                claims: ExportClaimSet::default(),
                declared_blocks: report.declared_blocks.clone(),
            };
            tx.execute_batch(
            "CREATE TABLE checked_export(id INTEGER PRIMARY KEY CHECK (id=1), receipt BLOB NOT NULL, report BLOB NOT NULL);",
        ).map_err(sqlite)?;
            tx.execute(
                "INSERT INTO checked_export VALUES (1, ?, ?)",
                (receipt.encode()?, report.encode()?),
            )
            .map_err(sqlite)?;
            Ok((receipt, report))
        },
    )?;
    Ok(result)
}

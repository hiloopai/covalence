use std::{collections::BTreeMap, sync::Arc};

use covalence_cas_object_index::{
    ObjectId, ObjectIndex,
    assembly::{
        AssemblyClaim, AssemblyProfile, Cardinality, ChildProfileRule, MembershipMode, RoleSpec,
        encode_assembly,
    },
};
use covalence_cas_prolly::Map;
use covalence_lib_cid::O256;
use covalence_lib_dasl::Value;
use covalence_wasm_analyzer::{BlockId, CALL_GRAPH_SCHEMA, TASK_GRAPH_SCHEMA, TaskGraphStatus};

use crate::{
    elf::Artifact,
    pipeline::{Error, PipelineStore, SummaryCounts, integer, record},
    sqlite_db::PublishedDatabase,
    validate::Validation,
};

pub(crate) struct PublishedGraphs {
    pub status: TaskGraphStatus,
    pub index: BlockId,
    pub claim: BlockId,
}

fn identity(bytes: &[u8]) -> ObjectId {
    ObjectId(O256::from_array(*blake3::hash(bytes).as_bytes()))
}

pub(crate) fn publish(
    store: &PipelineStore,
    tree: BlockId,
    database: &PublishedDatabase,
    artifacts: &[Artifact],
    tasks: &[Vec<Arc<Validation>>],
    counts: SummaryCounts,
) -> Result<PublishedGraphs, Error> {
    let functions = Map::build(
        store.0.clone(),
        artifacts
            .iter()
            .flat_map(|art| &art.functions)
            .map(|function| (function.ir.to_bytes().into(), Value::Link(function.ir)))
            .collect::<BTreeMap<_, _>>(),
    )?;
    let tasks = Map::build(
        store.0.clone(),
        artifacts
            .iter()
            .zip(tasks)
            .flat_map(|(art, tasks)| art.functions.iter().zip(tasks))
            .map(|(function, task)| (function.ir.to_bytes().into(), Value::Link(task.verdict)))
            .collect::<BTreeMap<_, _>>(),
    )?;
    let profile = AssemblyProfile {
        profile_id: "vc.cov.sqlite.assembly.v1",
        identity_metadata_keys: &["tree", "chunks", "artifacts"],
        roles: &[RoleSpec {
            name: "database",
            allowed_child_profiles: &[ChildProfileRule::Raw],
            cardinality: Cardinality { min: 1, max: 1 },
            membership: MembershipMode::Ordered,
        }],
    };
    let assembly = encode_assembly(
        &profile,
        BTreeMap::from([
            ("tree".into(), Value::Link(tree)),
            (
                "artifacts".into(),
                Value::List(
                    artifacts
                        .iter()
                        .map(|artifact| Value::Link(artifact.metadata))
                        .collect(),
                ),
            ),
            ("chunks".into(), Value::Link(database.manifest_cid)),
            (
                "database".into(),
                Value::List(vec![Value::Link(database.cid)]),
            ),
        ]),
    )?;
    let assembly_root = store.value(&assembly)?;
    let call = record(
        CALL_GRAPH_SCHEMA,
        [
            ("tree", Value::Link(tree)),
            ("assembly", Value::Link(assembly_root)),
            ("sqlite", Value::Link(database.cid)),
            ("functions", Value::Link(functions.root())),
        ],
    );
    let call_graph = store.value(&call)?;
    let task = record(
        TASK_GRAPH_SCHEMA,
        [
            ("tree", Value::Link(tree)),
            ("assembly", Value::Link(assembly_root)),
            ("callgraph", Value::Link(call_graph)),
            ("tasks", Value::Link(tasks.root())),
        ],
    );
    let task_graph = store.value(&task)?;
    let source = identity(&tree.to_bytes());
    let call_id = identity(CALL_GRAPH_SCHEMA.as_bytes());
    let task_id = identity(TASK_GRAPH_SCHEMA.as_bytes());
    let index = ObjectIndex::empty(store.0.clone())?
        .put(call_id, &call)?
        .put(task_id, &task)?
        .put_relation(source, call_id, &call)?
        .put_relation(source, task_id, &task)?;
    let status = TaskGraphStatus {
        tree,
        call_graph,
        task_graph,
    };
    let claim = AssemblyClaim {
        assembly_root,
        profile_version: profile.profile_id.into(),
        rule_id: "vc.cov.sqlite.formalize".into(),
        rule_version: "1".into(),
        context_cut: tree,
        conclusion: record(
            "vc.cov.sqlite.summary.v1",
            [
                ("proved", integer(counts.proved as u64)),
                ("refuted", integer(counts.refuted as u64)),
                ("deferred", integer(counts.deferred as u64)),
            ],
        ),
        evidence: vec![
            status.call_graph,
            status.task_graph,
            database.manifest_cid,
            index.root(),
        ],
        child_claims: Vec::new(),
    };
    Ok(PublishedGraphs {
        status,
        index: index.root(),
        claim: store.value(&claim.to_value())?,
    })
}

use std::sync::Arc;

use covalence_lib_dasl::Value;
use covalence_lib_sqlite::{Connection, ToSql, Transaction};
use covalence_sqlite_cas::verify::Manifest;
use covalence_wasm_analyzer::BlockId;

use crate::{
    elf::Artifact,
    pipeline::{Error, PipelineStore, record},
    validate::Validation,
};

const CHUNK_SIZE: usize = 16 * 1024;

pub(crate) struct PublishedDatabase {
    pub cid: BlockId,
    pub manifest: Manifest,
    pub manifest_cid: BlockId,
}

pub(crate) fn build(
    store: &PipelineStore,
    tree: BlockId,
    artifacts: &[Artifact],
    tasks: &[Vec<Arc<Validation>>],
) -> Result<PublishedDatabase, Error> {
    let file = tempfile::NamedTempFile::new()?;
    let conn = Connection::open(file.path())?;
    conn.execute_batch(include_str!("schema.sql"))?;
    let tx = Transaction::immediate(&conn)?;
    tx.execute(
        "INSERT INTO meta VALUES ('schema', 'vc.cov.sqlite.formalize.v1'), ('tree', ?1)",
        (tree.to_string(),),
    )?;
    let mut fn_id = 0i64;
    let mut edge_id = 0i64;
    for (index, (artifact, rows)) in artifacts.iter().zip(tasks).enumerate() {
        let artifact_id = index as i64 + 1;
        tx.execute(
            "INSERT INTO artifacts VALUES (?1,?2,?3,?4,?5,?6)",
            &[
                (artifact_id).to_sql(),
                (artifact.path).to_sql(),
                (artifact.cid.to_string()).to_sql(),
                (artifact.arch).to_sql(),
                (sql_int(artifact.len)?).to_sql(),
                (sql_int(artifact.functions.len() as u64)?).to_sql(),
            ],
        )?;
        let locations = artifact.locations();
        let first_id = fn_id + 1;
        for (function, validation) in artifact.functions.iter().zip(rows) {
            fn_id += 1;
            tx.execute(
                "INSERT INTO functions VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                &[
                    (fn_id).to_sql(),
                    (artifact_id).to_sql(),
                    (function.symbol).to_sql(),
                    (function.section).to_sql(),
                    (sql_int(function.address)?).to_sql(),
                    (sql_int(function.offset)?).to_sql(),
                    (sql_int(function.size)?).to_sql(),
                    (function.ir.to_string()).to_sql(),
                    (function.text.to_string()).to_sql(),
                    (function.digest).to_sql(),
                ],
            )?;
            for edge in &function.edges {
                edge_id += 1;
                let target_id = edge
                    .target
                    .local(&locations)
                    .map(|index| first_id + index as i64);
                tx.execute(
                    "INSERT INTO call_edges VALUES (?1,?2,?3,?4,?5,?6)",
                    &[
                        (edge_id).to_sql(),
                        (fn_id).to_sql(),
                        edge.target.symbol.to_sql(),
                        (target_id).to_sql(),
                        (sql_int(edge.site)?).to_sql(),
                        (edge.kind).to_sql(),
                    ],
                )?;
            }
            tx.execute(
                "INSERT INTO tasks VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                &[
                    (fn_id).to_sql(),
                    (function.ir.to_string()).to_sql(),
                    (fn_id).to_sql(),
                    (validation.status.as_str()).to_sql(),
                    (validation.output.to_string()).to_sql(),
                    (validation.witness.to_string()).to_sql(),
                    (validation.obligation.to_string()).to_sql(),
                    (validation.verdict.to_string()).to_sql(),
                    (sql_int(validation.fuel)?).to_sql(),
                ],
            )?;
        }
    }
    tx.commit()?;
    drop(conn);
    let bytes = std::fs::read(file.path())?;
    let manifest = Manifest::blake3(CHUNK_SIZE as u64, &bytes)?;
    let chunks = bytes
        .chunks(CHUNK_SIZE)
        .map(|bytes| store.raw(bytes.to_vec().into()).map(Value::Link))
        .collect::<Result<Vec<_>, _>>()?;
    let cid = store.raw(bytes.into())?;
    let manifest_cid = store.value(&record(
        "vc.cov.sqlite.chunks.v1",
        [
            ("database", Value::Link(cid)),
            ("manifest", manifest.to_value()),
            ("chunks", Value::List(chunks)),
        ],
    ))?;
    Ok(PublishedDatabase {
        cid,
        manifest,
        manifest_cid,
    })
}

fn sql_int(value: u64) -> Result<i64, Error> {
    i64::try_from(value).map_err(|_| Error::IntegerOverflow)
}

/// Load a pinned database manifest and check its binding to the expected database.
pub fn load_chunk_manifest(
    cas: Arc<dyn covalence_cas_trait::Cas>,
    manifest_cid: BlockId,
    database: BlockId,
) -> Result<Manifest, Error> {
    use covalence_lib_cid::{Format, Multicodec};

    let bytes = PipelineStore(cas).read(manifest_cid)?;
    let invalid = || Error::InvalidManifest(manifest_cid);
    if manifest_cid.format() != Format::DRISL_BLAKE3 || database.format() != Format::BLAKE3 {
        return Err(invalid());
    }
    let value = Value::decode(&bytes)?;
    let Value::Map(fields) = &value else {
        return Err(invalid());
    };
    if fields.len() != 4
        || fields.get("$type") != Some(&Value::String("vc.cov.sqlite.chunks.v1".into()))
        || fields.get("database") != Some(&Value::Link(database))
        || value.encode()?.as_slice() != bytes.as_ref()
    {
        return Err(invalid());
    }
    let manifest = Manifest::from_value(fields.get("manifest").ok_or_else(invalid)?)?;
    let Some(Value::List(chunks)) = fields.get("chunks") else {
        return Err(invalid());
    };
    if manifest.hash() != Multicodec::BLAKE3
        || manifest.chunk_size() > crate::c3_http::MAX_IDENTITY_BLOCK_BYTES
        || manifest.chunks() != chunks.len() as u64
    {
        return Err(invalid());
    }
    for (index, chunk) in chunks.iter().enumerate() {
        let Value::Link(chunk) = chunk else {
            return Err(invalid());
        };
        if chunk.format() != Format::BLAKE3
            || manifest.digest(index as u64) != Some(chunk.digest().as_ref())
        {
            return Err(invalid());
        }
    }
    Ok(manifest)
}

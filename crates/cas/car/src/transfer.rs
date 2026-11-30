use std::{
    collections::HashSet,
    io::{Cursor, Read, Seek, Write},
};

use covalence_cas_trait::{Cas, GetExt};
use covalence_lib_cid::{Cid, Fact, Multicodec};
use covalence_lib_dasl::{DecodeProfile, Value};

use crate::{CarLimits, CarStreamReader, CarV2WriteOptions, CarV2Writer, Error, limit, wire::add};

/// The sections accepted by a successful import.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportReport {
    /// The archive version, either 1 or 2.
    pub version: u8,
    /// The archive roots in header order.
    pub roots: Vec<Cid>,
    /// The number of sections, including repeated CIDs.
    pub block_count: usize,
    /// The sum of block payload lengths, excluding CIDs and framing.
    pub total_bytes: u64,
    /// The original section CIDs, in archive order.
    pub cids: Vec<Cid>,
}

/// Verify and store every block in a CARv1 or CARv2 stream.
///
/// Previously verified writes can remain if a later section, index, or store
/// operation fails. The store chooses its own key for each verified fact.
pub fn import_car(
    store: &dyn Cas,
    reader: impl Read,
    limits: &CarLimits,
) -> Result<ImportReport, Error> {
    let reader = CarStreamReader::open(reader, limits)?;
    let mut report = ImportReport {
        version: reader.version(),
        roots: reader.roots().to_vec(),
        block_count: 0,
        total_bytes: 0,
        cids: Vec::new(),
    };
    for fact in reader {
        let fact = fact?;
        let cid = *fact.claim();
        let bytes = add(report.total_bytes, fact.bytes().len() as u64)?;
        store.put_fact(fact)?;
        report.total_bytes = bytes;
        report.cids.push(cid);
    }
    report.block_count = report.cids.len();
    Ok(report)
}

fn checked_block(store: &dyn Cas, cid: &Cid) -> Result<Fact, Error> {
    store.get_fact(cid)?.ok_or(Error::Missing { cid: *cid })
}

/// Export the listed blocks in order to an in-memory CARv2 archive.
pub fn export_blocks(
    store: &dyn Cas,
    roots: &[Cid],
    blocks: &[Cid],
    options: &CarV2WriteOptions,
) -> Result<Vec<u8>, Error> {
    Ok(export_blocks_to(store, roots, blocks, options, Cursor::new(Vec::new()))?.into_inner())
}

/// Export the listed blocks in order to a seekable CARv2 destination.
pub fn export_blocks_to<W: Write + Seek>(
    store: &dyn Cas,
    roots: &[Cid],
    blocks: &[Cid],
    options: &CarV2WriteOptions,
    output: W,
) -> Result<W, Error> {
    if blocks.len() > options.limits.max_blocks {
        return Err(limit("block count"));
    }
    let mut writer = CarV2Writer::new(output, roots, options)?;
    for cid in blocks {
        writer.write_fact(&checked_block(store, cid)?)?;
    }
    writer.finish()
}

/// Export the roots and their reachable DRISL blocks to an in-memory archive.
pub fn export_closure(
    store: &dyn Cas,
    roots: &[Cid],
    options: &CarV2WriteOptions,
) -> Result<Vec<u8>, Error> {
    Ok(export_closure_to(store, roots, options, Cursor::new(Vec::new()))?.into_inner())
}

/// Export the rooted closure to a seekable CARv2 destination.
///
/// Roots enter a queue in header order. Each DRISL block adds links in
/// encoding order. A CID enters the queue only once. Other codecs are leaves.
pub fn export_closure_to<W: Write + Seek>(
    store: &dyn Cas,
    roots: &[Cid],
    options: &CarV2WriteOptions,
    output: W,
) -> Result<W, Error> {
    let mut writer = CarV2Writer::new(output, roots, options)?;
    let mut queue = Vec::new();
    let mut seen = HashSet::new();
    let mut enqueue = |queue: &mut Vec<Cid>, cid| {
        if seen.insert(cid) {
            if queue.len() >= options.limits.max_blocks {
                return Err(limit("block count"));
            }
            queue.push(cid);
        }
        Ok(())
    };
    for &cid in roots {
        enqueue(&mut queue, cid)?;
    }
    let mut next = 0;
    while let Some(cid) = queue.get(next).copied() {
        let fact = checked_block(store, &cid)?;
        writer.write_fact(&fact)?;
        if cid.codec() == Multicodec::DAG_CBOR {
            let value = Value::decode_with_profile(fact.bytes(), DecodeProfile::Bdasl)?;
            for link in value.links() {
                enqueue(&mut queue, link.into())?;
            }
        }
        next += 1;
    }
    writer.finish()
}

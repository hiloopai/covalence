use std::{collections::BTreeSet, time::SystemTime};

use covalence_cas_trait::{Cas, GetExt, map};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Codec, HashFn};
use covalence_lib_dasl::{DecodeProfile, Value};

use super::{Closure, Error, SnapshotPin};

/// A destination that can make acknowledged CAS writes durable.
///
/// The destination must support raw and DRISL BLAKE3 CIDs. Keep the blocks
/// available throughout promotion, and arrange any required remote retention.
pub trait PromotionTarget {
    /// Return the CAS used both to write and independently read back blocks.
    fn cas(&self) -> &dyn Cas;

    /// Make all preceding writes through this target durable or return an error.
    ///
    /// A hosted CAS with durable write acknowledgements can return success
    /// once those acknowledgements arrive.
    fn persist(&self) -> Result<(), covalence_cas_trait::Error>;
}

/// A record stored and read back on the remote after verification of a closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotionReceipt {
    /// The verified snapshot's root.
    pub root: Cid<Bdasl>,
    /// The number of new closure blocks the destination acknowledged.
    pub uploaded_blocks: u64,
    /// The sum of the new closure blocks' canonical byte lengths.
    pub uploaded_bytes: u64,
    /// The number of closure blocks the destination already held.
    pub already_present: u64,
    /// The Unix time in milliseconds at which closure verification finished.
    pub verified_at_ms: u64,
    /// The BLAKE3 hash of the concatenated, sorted binary closure CIDs.
    pub closure_digest: Blake3,
    /// The CID of the durable BDASL receipt stored on the destination.
    pub receipt: Cid<Bdasl>,
}

pub(super) fn promote(
    pin: &SnapshotPin,
    target: &(impl PromotionTarget + ?Sized),
) -> Result<PromotionReceipt, Error> {
    let remote = target.cas();
    let root = pin.root();
    let mut walk = Closure::new(&*pin.lease.owner.reader, [root]);
    let mut logical = BTreeSet::new();
    let mut physical = BTreeSet::new();
    let (mut uploaded_blocks, mut uploaded_bytes, mut already_present) = (0, 0, 0);
    while let Some((cid, bytes)) = walk.next_block()? {
        logical.insert(cid);
        let raw = cid.raw_blake3().expect("byte map uses BLAKE3");
        if !physical.insert(raw) {
            continue;
        }
        if remote.has(&raw.into())? {
            already_present += 1;
        } else {
            uploaded_blocks += 1;
            uploaded_bytes += bytes.len() as u64;
            check_ack(remote.put(bytes)?, cid)?;
        }
    }

    target.persist()?;
    for cid in &logical {
        if remote.get_fact(cid)?.is_none() {
            return Err(Error::Missing { cid: *cid });
        }
    }

    let closure_digest = Blake3::of(
        &logical
            .into_iter()
            .flat_map(|cid| cid.to_bytes())
            .collect::<Vec<_>>(),
    );
    let verified_at_ms = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| Error::ReceiptLimit)?
        .as_millis();
    let integer = |value| {
        i64::try_from(value)
            .map(Value::Integer)
            .map_err(|_| Error::ReceiptLimit)
    };
    let verified_at_ms = u64::try_from(verified_at_ms).map_err(|_| Error::ReceiptLimit)?;
    let record = map([
        ("kind", Value::String("vc.cov.prolly.promotion.v1".into())),
        ("root", Value::Link(root)),
        ("uploadedBlocks", integer(uploaded_blocks)?),
        ("uploadedBytes", integer(uploaded_bytes)?),
        ("alreadyPresent", integer(already_present)?),
        ("verifiedAtMs", integer(verified_at_ms)?),
        (
            "closureDigest",
            Value::Bytes(closure_digest.digest().to_vec().into()),
        ),
    ])
    .encode()?;
    Value::decode_with_profile(&record, DecodeProfile::Bdasl)?;
    let receipt = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &record);
    check_ack(remote.put(record.into())?, receipt.into())?;
    target.persist()?;
    if remote.get_fact(&receipt.into())?.is_none() {
        return Err(Error::Missing {
            cid: receipt.into(),
        });
    }

    Ok(PromotionReceipt {
        root,
        uploaded_blocks,
        uploaded_bytes,
        already_present,
        verified_at_ms,
        closure_digest,
        receipt,
    })
}

fn check_ack(ack: Cid, cid: Cid) -> Result<(), Error> {
    if !ack.same_multihash(&cid) {
        return Err(Error::RemoteRekeyed { cid });
    }
    Ok(())
}

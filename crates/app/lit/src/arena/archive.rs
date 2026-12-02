use std::{collections::BTreeSet, io::Read, sync::Arc};

use covalence_cas_car::{CarLimits, CarStreamReader, CarV2WriteOptions, export_closure};
use covalence_cas_object_index::Limits;
use covalence_cas_trait::{Cas, GetExt};
use covalence_lib_cid::{Cid, Multicodec};

use super::Arena;
use crate::{Error, Operation, invalid, wire};

impl Arena {
    /// Export this cut and its linked blocks to CARv2.
    pub fn export_car(&self, options: &CarV2WriteOptions) -> Result<Vec<u8>, Error> {
        export_closure(&*self.cas, &[self.head.into()], options).context("export arena closure")
    }

    /// Import and verify a single arena cut from a CARv2 archive.
    ///
    /// A failed import may leave verified blocks in the destination.
    pub fn import_car(
        cas: Arc<dyn Cas>,
        input: impl Read,
        car_limits: &CarLimits,
        limits: Limits,
    ) -> Result<Self, Error> {
        let reader = CarStreamReader::open(input, car_limits).context("open arena archive")?;
        let [root] = reader.roots() else {
            return Err(invalid("expected one archive root"));
        };
        if reader.version() != 2 {
            return Err(invalid("expected CARv2"));
        }
        let head = Cid::try_from(*root).context("type archive root")?;
        let staging: Arc<dyn Cas> = Arc::new(covalence_cas_memory::MemoryCas::default());
        let mut supplied = BTreeSet::new();
        for fact in reader {
            let fact = fact.context("verify archive block")?;
            supplied.insert(*fact.claim());
            staging.put_fact(fact).context("stage archive block")?;
        }
        let report = Self::open(staging.clone(), head)?;
        report.verify(limits)?;
        // A hash-equivalent block under another codec does not supply its typed section.
        let mut pending = vec![Cid::from(head)];
        let mut seen = BTreeSet::new();
        while let Some(cid) = pending.pop() {
            if !seen.insert(cid) {
                continue;
            }
            if !supplied.contains(&cid) {
                return Err(invalid("incomplete typed archive closure"));
            }
            let fact = staging
                .get_fact(&cid)
                .context("read verified archive block")?
                .ok_or_else(|| invalid("missing verified archive block"))?;
            if cid.codec() == Multicodec::DAG_CBOR {
                let typed = Cid::try_from(cid).context("type archive block")?;
                pending.extend(wire::load(&*staging, typed)?.links().map(Cid::from));
            }
            cas.put_fact(fact).context("import verified block")?;
        }
        Self::open(cas, head)
    }
}

use std::collections::BTreeSet;

use covalence_cas_client::record::{self, Record, Reference};
use covalence_lib_cid::{Cid, Codec};
use covalence_lib_serde::{Deserialize, Serialize};

use crate::{Deleted, Error, Schema, bundle::Files};

/// The CID of a [`Manifest`]: one immutable state of an index.
pub type Root = Reference<Manifest>;

/// Everything that a state of an index consists of, as one DRISL block.
///
/// Its links are the segments, so anything that follows DRISL links, such as
/// [`Cas::pin`](covalence_cas_trait::Cas::pin), keeps a whole index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    crate = "covalence_lib_serde::serde",
    tag = "$type",
    rename = "vc.cov.search.index.v1"
)]
pub struct Manifest {
    /// The declared fields.
    pub schema: Schema,
    /// The segments. Their order does not affect answers.
    pub segments: Vec<Segment>,
}

/// One immutable set of documents, and which of them are deleted since.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
pub struct Segment {
    /// The raw block that holds the [bundle](crate::bundle).
    pub blob: Reference<Files, true>,
    /// The engine's name for the format of the files, [`Engine::FORMAT`](crate::Engine::FORMAT).
    pub format: String,
    /// The blob's length in bytes.
    pub size: u64,
    /// How many documents it holds, deleted ones included.
    pub docs: u32,
    /// The deleted ones. Absent from the block if there are none.
    #[serde(default, skip_serializing_if = "Deleted::is_empty")]
    pub deleted: Deleted,
}

impl Segment {
    /// The CID of its blob.
    pub fn cid(&self) -> Cid {
        self.blob.link().into()
    }

    /// How many documents are not deleted.
    pub fn live(&self) -> u32 {
        self.docs - self.deleted.len()
    }

    /// The part of the blob that live documents take, estimated by their number.
    pub fn live_bytes(&self) -> u64 {
        (u128::from(self.size) * u128::from(self.live()) / u128::from(self.docs.max(1))) as u64
    }
}

impl Manifest {
    /// An index with no documents.
    pub fn empty(schema: Schema) -> Self {
        Self {
            schema,
            segments: Vec::new(),
        }
    }

    /// The CID of every block that this state needs: its own and its segments'.
    ///
    /// After moving a name from one root to another, the first root's blocks
    /// that no kept root has can go once its readers finish.
    pub fn blocks(&self) -> Result<BTreeSet<Cid>, Error> {
        let own = self.link()?.link();
        Ok(self
            .segments
            .iter()
            .map(|segment| segment.blob.link())
            .chain([own])
            .map(Cid::from)
            .collect())
    }
}

impl Record for Manifest {
    type Ref = Root;
    const NAME: &'static str = "search index";

    fn validate(&self) -> Result<(), record::Error> {
        let invalid = |field, reason| Err(record::Error::Invalid { field, reason });
        if self.schema.check().is_err() {
            return invalid("schema", "invalid text fields");
        }
        for segment in &self.segments {
            if segment.blob.link().codec() != Codec::Raw.code() {
                return invalid("blob", "expected a raw link");
            }
            if segment.docs == 0 || segment.deleted.last() >= Some(segment.docs) {
                return invalid("deleted", "a number is outside the segment");
            }
        }
        Ok(())
    }
}

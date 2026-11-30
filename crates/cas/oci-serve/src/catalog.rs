use std::collections::BTreeSet;

use covalence_cas_oci::{Evidence, Rosetta};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_sqlite::rusqlite::Transaction;
use covalence_oci_spec::{Descriptor, Digest, Name};

use crate::{
    Error, Failure, MAX_BLOB, MAX_MANIFEST, RegistryServer, refs, routes::ManifestDetails,
};

impl RegistryServer {
    /// Admit a verified local import under a repository and its root digest.
    ///
    /// The trusted operator supplies a Rosetta root from the same CAS. All
    /// required bytes are rechecked before repository membership is committed.
    /// Subjects remain independent. The first recorded evidence for each
    /// digest is preserved when it already exists in the serving catalog.
    pub fn admit_imported(
        &self,
        repo: &Name,
        digest: &Digest,
        catalog: Cid<Bdasl>,
    ) -> Result<(), Error> {
        self.refs
            .transaction(true, |tx| {
                let (old, mut target) = self.refs.rosetta(tx)?;
                let source = self.refs.open_catalog(catalog);
                let mut admission = Admission {
                    tx,
                    repo: repo.as_str(),
                    source,
                    target: &mut target,
                    seen: BTreeSet::new(),
                    active: BTreeSet::new(),
                    remaining_visits: 16_384,
                    remaining_bytes: 4 << 30,
                };
                admission.visit(digest, None, true, 0)?;
                refs::advance(tx, old, &target)
            })
            .map_err(|failure| match failure {
                Failure::Internal(err) => err,
                Failure::Client(..) => Error::Catalog {
                    reason: "invalid manifest or index",
                },
            })
    }
}

struct Admission<'a, 'tx> {
    tx: &'a Transaction<'tx>,
    repo: &'a str,
    source: Rosetta,
    target: &'a mut Rosetta,
    active: BTreeSet<Digest>,
    seen: BTreeSet<(Digest, bool)>,
    remaining_visits: usize,
    remaining_bytes: u64,
}

impl Admission<'_, '_> {
    fn visit(
        &mut self,
        digest: &Digest,
        descriptor: Option<&Descriptor>,
        document: bool,
        depth: usize,
    ) -> Result<(), Failure> {
        self.remaining_visits = self
            .remaining_visits
            .checked_sub(1)
            .ok_or_else(|| invalid("descriptor count exceeds limit"))?;
        if depth > 8 || self.active.contains(digest) {
            return Err(invalid("index exceeds depth limit or contains a cycle"));
        }
        let entry = self
            .source
            .info(digest)?
            .ok_or_else(|| invalid("required member is absent"))?;
        if !matches!(entry.evidence, Evidence::Imported { .. }) {
            return Err(invalid("required member has no imported evidence"));
        }
        if let Some(descriptor) = descriptor
            && (descriptor.size != entry.size
                || document && base_media(&descriptor.media_type) != base_media(&entry.media_type))
        {
            return Err(invalid("descriptor disagrees with catalog"));
        }
        if self.seen.contains(&(digest.clone(), document)) {
            return Ok(());
        }
        if entry.size > if document { MAX_MANIFEST } else { MAX_BLOB } {
            return Err(invalid("object exceeds size limit"));
        }
        self.remaining_bytes = self
            .remaining_bytes
            .checked_sub(entry.size)
            .ok_or_else(|| invalid("closure bytes exceed limit"))?;
        let (_, bytes) = self.target.copy_verified(&self.source, digest)?;
        if document {
            let details = ManifestDetails::parse(base_media(&entry.media_type), &bytes)?;
            if hyper::header::HeaderValue::from_str(&entry.media_type).is_err() {
                return Err(invalid("catalog media type is invalid"));
            }
            self.active.insert(digest.clone());
            for child in &details.children {
                self.visit(
                    &child.digest,
                    Some(child),
                    details.index,
                    depth + usize::from(details.index),
                )?;
            }
            self.active.remove(digest);
            details.publish(self.tx, self.repo, digest, &entry.media_type, entry.size)?;
        } else {
            refs::add_blob(self.tx, self.repo, digest.as_str())?;
        }
        self.seen.insert((digest.clone(), document));
        Ok(())
    }
}

fn invalid(reason: &'static str) -> Failure {
    Error::Catalog { reason }.into()
}

fn base_media(media: &str) -> &str {
    media.split(';').next().unwrap_or_default().trim()
}

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use covalence_cas_oci::{Image, ImageError, Source};
use covalence_lib_data::Bytes;
use covalence_oci_spec::{Descriptor, Digest, Index, Manifest, media_type};

use crate::Error;

pub(crate) const MAX_DOCUMENT: u64 = 4 << 20;
pub(crate) const MAX_BLOB: u64 = 512 << 20;
const MAX_TOTAL: u64 = 4 << 30;
const MAX_VISITS: usize = 16_384;
const MAX_INDEX_LEVELS: usize = 8;

/// Choose the exact graph to send to another registry or layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushScope {
    /// Send the selected image manifest, config and layers.
    SelectedManifest,
    /// Send the original root and its complete reachable content.
    WholeIndex,
}

impl PushScope {
    pub(crate) fn root(self, image: &Image) -> Result<&Descriptor, Error> {
        match self {
            Self::SelectedManifest => Ok(image.manifest()),
            Self::WholeIndex if image.has_complete_closure() => Ok(image.index()),
            Self::WholeIndex => Err(Error::Layout {
                reason: "whole image closure was not verified",
            }),
        }
    }
}

/// An OCI image layout on disk.
pub struct Layout {
    path: PathBuf,
    roots: Vec<Descriptor>,
}

impl Layout {
    /// Read the image layout header and root descriptors.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let header: serde_json::Value =
            serde_json::from_slice(&read_file(path.join("oci-layout"), MAX_DOCUMENT)?).map_err(
                |_| Error::Layout {
                    reason: "invalid oci-layout header",
                },
            )?;
        if header["imageLayoutVersion"] != "1.0.0" {
            return Err(Error::Layout {
                reason: "unsupported image layout version",
            });
        }
        let index = Index::from_json(&read_file(path.join("index.json"), MAX_DOCUMENT)?)?;
        Ok(Self {
            path: path.into(),
            roots: index.manifests,
        })
    }

    /// The descriptors listed in the layout's `index.json`.
    pub fn roots(&self) -> &[Descriptor] {
        &self.roots
    }

    /// Read a blob and check its exact size and digest.
    pub fn read(&self, descriptor: &Descriptor) -> Result<Bytes, Error> {
        let file = File::open(blob_path(&self.path, &descriptor.digest)?)?;
        if descriptor.size > MAX_BLOB {
            return Err(Error::Layout {
                reason: "blob exceeds size limit",
            });
        }
        let mut bytes = Vec::new();
        crate::transfer::copy_verified(file, &mut bytes, descriptor)?;
        Ok(bytes.into())
    }

    /// Write an image's original bytes and an OCI layout index to a new directory.
    ///
    /// The requested closure must be complete. An I/O failure may leave a
    /// partial directory.
    pub fn write(path: impl AsRef<Path>, image: &Image, scope: PushScope) -> Result<(), Error> {
        let root = scope.root(image)?;
        let graph = graph(root, &mut |descriptor| Ok(image.blob(&descriptor.digest)?))?;
        let path = path.as_ref();
        fs::create_dir(path)?;
        for (descriptor, _) in graph {
            let dest = blob_path(path, &descriptor.digest)?;
            fs::create_dir_all(dest.parent().expect("blob path has an algorithm"))?;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dest)?;
            file.write_all(&image.blob(&descriptor.digest)?)?;
        }
        fs::write(
            path.join("oci-layout"),
            b"{\"imageLayoutVersion\":\"1.0.0\"}\n",
        )?;
        fs::write(
            path.join("index.json"),
            Index {
                schema_version: 2,
                media_type: Some(media_type::OCI_INDEX.into()),
                manifests: vec![root.clone()],
                annotations: Default::default(),
                extra: Default::default(),
            }
            .to_json(),
        )?;
        Ok(())
    }
}

impl Source for Layout {
    fn open(&mut self, descriptor: &Descriptor) -> Result<Box<dyn Read + '_>, ImageError> {
        self.read(descriptor)
            .map(|bytes| Box::new(std::io::Cursor::new(bytes)) as Box<dyn Read>)
            .map_err(|source| match source {
                Error::Io { source } if source.kind() == std::io::ErrorKind::NotFound => {
                    ImageError::NotFound {
                        digest: descriptor.digest.clone(),
                    }
                }
                source => ImageError::Transfer {
                    source: Box::new(source),
                },
            })
    }
}

fn read_file(path: PathBuf, max: u64) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    File::open(path)?.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(Error::Layout {
            reason: "metadata exceeds size limit",
        });
    }
    Ok(bytes)
}

fn blob_path(path: &Path, digest: &Digest) -> Result<PathBuf, Error> {
    if digest.registered().is_none() {
        return Err(Error::Layout {
            reason: "unsupported digest algorithm",
        });
    }
    Ok(path
        .join("blobs")
        .join(digest.algorithm())
        .join(digest.encoded()))
}

pub(crate) fn media(descriptor: &Descriptor) -> &str {
    descriptor
        .media_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
}

pub(crate) fn graph(
    root: &Descriptor,
    read: &mut impl FnMut(&Descriptor) -> Result<Bytes, Error>,
) -> Result<Vec<(Descriptor, bool)>, Error> {
    let mut graph = Graph {
        read,
        done: BTreeMap::new(),
        active: BTreeSet::new(),
        ordered: Vec::new(),
        remaining_bytes: MAX_TOTAL,
        remaining_visits: MAX_VISITS,
    };
    graph.visit(root, true, 0)?;
    Ok(graph.ordered)
}

struct Graph<'a, R> {
    read: &'a mut R,
    done: BTreeMap<Digest, (u64, bool)>,
    active: BTreeSet<Digest>,
    ordered: Vec<(Descriptor, bool)>,
    remaining_bytes: u64,
    remaining_visits: usize,
}

impl<R: FnMut(&Descriptor) -> Result<Bytes, Error>> Graph<'_, R> {
    fn visit(
        &mut self,
        descriptor: &Descriptor,
        document: bool,
        depth: usize,
    ) -> Result<(), Error> {
        self.remaining_visits = self.remaining_visits.checked_sub(1).ok_or(Error::Layout {
            reason: "descriptor count exceeds limit",
        })?;
        if let Some(&(size, earlier_document)) = self.done.get(&descriptor.digest) {
            if size != descriptor.size || earlier_document != document {
                return Err(Error::Layout {
                    reason: "conflicting descriptors for a digest",
                });
            }
            return Ok(());
        }
        if depth > MAX_INDEX_LEVELS || !self.active.insert(descriptor.digest.clone()) {
            return Err(Error::Layout {
                reason: "index exceeds depth limit or contains a cycle",
            });
        }
        let limit = if document { MAX_DOCUMENT } else { MAX_BLOB };
        if descriptor.size > limit {
            return Err(Error::Layout {
                reason: "descriptor exceeds size limit",
            });
        }
        self.remaining_bytes =
            self.remaining_bytes
                .checked_sub(descriptor.size)
                .ok_or(Error::Layout {
                    reason: "graph exceeds size limit",
                })?;
        let bytes = (self.read)(descriptor)?;
        if bytes.len() as u64 != descriptor.size {
            return Err(Error::Size {
                expected: descriptor.size,
                actual: bytes.len() as u64,
            });
        }
        if document {
            let media = media(descriptor);
            if media_type::is_index(media) {
                let index = Index::from_json(&bytes)?;
                check_media(media, index.media_type.as_deref())?;
                for child in index.manifests {
                    self.visit(&child, true, depth + 1)?;
                }
            } else if media_type::is_image_manifest(media) {
                let manifest = Manifest::from_json(&bytes)?;
                check_media(media, manifest.media_type.as_deref())?;
                for child in std::iter::once(&manifest.config).chain(&manifest.layers) {
                    self.visit(child, false, depth)?;
                }
            } else {
                return Err(Error::Layout {
                    reason: "unsupported manifest media type",
                });
            }
        }
        self.done
            .insert(descriptor.digest.clone(), (descriptor.size, document));
        self.active.remove(&descriptor.digest);
        self.ordered.push((descriptor.clone(), document));
        Ok(())
    }
}

pub(crate) fn check_media(expected: &str, actual: Option<&str>) -> Result<(), Error> {
    if actual.is_some_and(|actual| actual != expected) {
        return Err(Error::Protocol {
            reason: "manifest media type disagrees with its descriptor",
        });
    }
    Ok(())
}

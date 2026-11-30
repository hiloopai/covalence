use std::{
    io::{self, Cursor, Read, Seek, Write},
    sync::Arc,
};

use covalence_cas_oci::{
    Artifact, Closure, Image, ImageError, Limits, Source, import_artifact, import_from,
};
use covalence_cas_trait::Cas;
use covalence_oci_spec::{
    Algorithm, Descriptor, Digest, Index, Manifest, PlatformSelector, Reference, media_type,
};
use sha2::Digest as _;
use ureq::{
    Body,
    http::{HeaderMap, Method, Response, StatusCode},
};
use url::Url;

use crate::{
    Error, PushScope, Registry, RegistryReference,
    layout::{MAX_BLOB, MAX_DOCUMENT, check_media, graph, media},
    transport::{ACCEPT, Access, HttpRequest, expect, header, read_bounded},
};

const CHUNK: usize = 4 << 20;
const MAX_REFERRERS: usize = 16_384;

impl Registry {
    /// Resolve a tag or digest to a verified manifest or index descriptor.
    pub fn resolve(&self, reference: &RegistryReference) -> Result<Descriptor, Error> {
        self.resolve_bytes(reference, reference.reference())
            .map(|(descriptor, _)| descriptor)
    }

    fn resolve_bytes(
        &self,
        reference: &RegistryReference,
        target: &Reference,
    ) -> Result<(Descriptor, Vec<u8>), Error> {
        let path = format!("/v2/{}/manifests/{target}", reference.repository());
        let response = self.get(reference, &path, false)?;
        expect(response.status(), &[StatusCode::OK], "resolve manifest")?;
        let media = header(response.headers(), "content-type")
            .filter(|value| {
                media_type::MANIFESTS.contains(&value.split(';').next().unwrap_or_default().trim())
            })
            .ok_or(Error::Protocol {
                reason: "manifest Content-Type",
            })?
            .to_owned();
        let reported = digest_header(response.headers())?;
        let length = length_header(response.headers())?;
        let bytes = read_bounded(response.into_body(), MAX_DOCUMENT)?;
        if let Some(expected) = length {
            check_size(expected, bytes.len() as u64)?;
        }
        let digest = if let Reference::Digest(pinned) = target {
            verify_digest(pinned, &bytes)?;
            pinned.clone()
        } else {
            reported.clone().unwrap_or_else(|| Digest::sha256(&bytes))
        };
        if let Some(reported) = &reported {
            verify_digest(reported, &bytes)?;
        }
        // Preserve HTTP media type on the wire and use the base type for graph traversal.
        let media_type = media
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if media_type::is_index(&media_type) {
            check_media(&media_type, Index::from_json(&bytes)?.media_type.as_deref())?;
        } else {
            check_media(
                &media_type,
                Manifest::from_json(&bytes)?.media_type.as_deref(),
            )?;
        }
        Ok((
            Descriptor {
                media_type: media,
                digest,
                size: bytes.len() as u64,
                urls: Vec::new(),
                annotations: Default::default(),
                platform: None,
                extra: Default::default(),
            },
            bytes,
        ))
    }

    /// Open a descriptor source for the repository in this reference.
    pub fn source<'a>(&'a self, reference: &'a RegistryReference) -> impl Source + 'a {
        RegistrySource {
            registry: self,
            reference,
            root: None,
        }
    }

    /// Resolve, verify and import an image into the supplied CAS.
    ///
    /// The selected Linux layers' DiffIDs are checked by the OCI importer.
    pub fn pull(
        &self,
        cas: Arc<dyn Cas>,
        reference: &RegistryReference,
        platform: &PlatformSelector,
        closure: Closure,
        limits: Limits,
    ) -> Result<Image, Error> {
        let (root, bytes) = self.resolve_bytes(reference, reference.reference())?;
        let mut source = RegistrySource {
            registry: self,
            reference,
            root: Some((&root, bytes)),
        };
        import_result(import_from(
            cas,
            &root,
            platform,
            closure,
            &mut source,
            limits,
        ))
    }

    /// Fetch and verify a standalone referrer and its required descendants.
    ///
    /// The root's subject must match the requested digest. The subject
    /// content is independent of the artifact closure.
    pub fn pull_artifact(
        &self,
        cas: Arc<dyn Cas>,
        reference: &RegistryReference,
        descriptor: &Descriptor,
        subject: &Digest,
        limits: Limits,
    ) -> Result<Artifact, Error> {
        import_result(import_artifact(
            cas,
            descriptor,
            subject,
            &mut self.source(reference),
            limits,
        ))
    }

    /// List referrers from the v1.1 API or the fallback tag schema.
    pub fn referrers(
        &self,
        reference: &RegistryReference,
        subject: &Digest,
        artifact_type: Option<&str>,
    ) -> Result<Vec<Descriptor>, Error> {
        let path = format!("/v2/{}/referrers/{subject}", reference.repository());
        let mut url = self.transport.url(reference, &path)?;
        if let Some(artifact) = artifact_type {
            url.query_pairs_mut().append_pair("artifactType", artifact);
        }
        let mut all = Vec::new();
        for page in 0..128 {
            let (current, response) = self.transport.request(
                reference,
                HttpRequest {
                    method: Method::GET,
                    url,
                    headers: &[("accept", media_type::OCI_INDEX)],
                    body: &[],
                },
                Access::Pull,
                false,
            )?;
            if page == 0 && response.status() == StatusCode::NOT_FOUND {
                let tag = format!("{}-{}", subject.algorithm(), subject.encoded()).parse()?;
                let descriptors = match self.resolve_bytes(reference, &Reference::Tag(tag)) {
                    Ok((descriptor, bytes)) if media(&descriptor) == media_type::OCI_INDEX => {
                        Index::from_json(&bytes)?.manifests
                    }
                    Ok(_) => {
                        return Err(Error::Protocol {
                            reason: "referrers fallback must be an OCI image index",
                        });
                    }
                    Err(Error::Status { status: 404, .. }) => Vec::new(),
                    Err(error) => return Err(error),
                };
                return filter_referrers(descriptors, artifact_type);
            }
            expect(response.status(), &[StatusCode::OK], "get referrers")?;
            let next = next_link(response.headers()).map(str::to_owned);
            let document = read_bounded(response.into_body(), MAX_DOCUMENT)?;
            let index = Index::from_json(&document)?;
            check_media(media_type::OCI_INDEX, index.media_type.as_deref())?;
            if all.len() + index.manifests.len() > MAX_REFERRERS {
                return Err(Error::Protocol {
                    reason: "referrer count exceeds limit",
                });
            }
            all.extend(index.manifests);
            let Some(next) = next else {
                return filter_referrers(all, artifact_type);
            };
            url = self.transport.same_origin(reference, &current, &next)?;
            if url.path() != path {
                return Err(Error::UntrustedLocation);
            }
        }
        Err(Error::Protocol {
            reason: "too many referrer pages",
        })
    }

    /// Push the selected manifest or the complete image graph.
    ///
    /// The full requested closure is checked before the first upload. An
    /// interrupted push may leave untagged members in the target repository.
    pub fn push(
        &self,
        image: &Image,
        target: &RegistryReference,
        scope: PushScope,
    ) -> Result<Descriptor, Error> {
        self.push_closure(scope.root(image)?, target, |digest| Ok(image.blob(digest)?))
    }

    /// Push a complete standalone artifact without publishing its subject.
    pub fn push_artifact(
        &self,
        artifact: &Artifact,
        target: &RegistryReference,
    ) -> Result<Descriptor, Error> {
        if !artifact.has_complete_closure() {
            return Err(Error::Layout {
                reason: "whole artifact closure was not verified",
            });
        }
        self.push_closure(artifact.root(), target, |digest| Ok(artifact.blob(digest)?))
    }

    fn push_closure(
        &self,
        root: &Descriptor,
        target: &RegistryReference,
        read: impl Fn(&Digest) -> Result<covalence_lib_data::Bytes, Error>,
    ) -> Result<Descriptor, Error> {
        if let Reference::Digest(digest) = target.reference()
            && digest != &root.digest
        {
            return Err(Error::Digest {
                expected: digest.clone(),
            });
        }
        let ordered = graph(root, &mut |descriptor| read(&descriptor.digest))?;
        for (descriptor, document) in ordered {
            let bytes = read(&descriptor.digest)?;
            if document {
                let target_ref = if descriptor.digest == root.digest {
                    target.reference().as_str()
                } else {
                    descriptor.digest.as_str()
                };
                let path = format!("/v2/{}/manifests/{target_ref}", target.repository());
                let (_, response) = self.transport.request(
                    target,
                    HttpRequest {
                        method: Method::PUT,
                        url: self.transport.url(target, &path)?,
                        headers: &[("content-type", &descriptor.media_type)],
                        body: &bytes,
                    },
                    Access::Push,
                    false,
                )?;
                expect(response.status(), &[StatusCode::CREATED], "push manifest")?;
                verify_reported_digest(response.headers(), &bytes)?;
            } else {
                self.upload(target, &descriptor, &bytes)?;
            }
        }
        Ok(root.clone())
    }

    fn upload(
        &self,
        target: &RegistryReference,
        descriptor: &Descriptor,
        bytes: &[u8],
    ) -> Result<(), Error> {
        let repo = target.repository();
        let path = format!("/v2/{repo}/blobs/{}", descriptor.digest);
        let (_, response) = self.transport.request(
            target,
            HttpRequest {
                method: Method::HEAD,
                url: self.transport.url(target, &path)?,
                headers: &[],
                body: &[],
            },
            Access::Push,
            false,
        )?;
        if response.status() == StatusCode::OK {
            if let Some(size) = length_header(response.headers())? {
                check_size(descriptor.size, size)?;
            }
            return verify_reported_digest(response.headers(), bytes);
        }
        expect(
            response.status(),
            &[StatusCode::NOT_FOUND, StatusCode::FORBIDDEN],
            "check blob membership",
        )?;
        drop(response);
        let prefix = format!("/v2/{repo}/blobs/uploads/");
        let (current, response) = self.transport.request(
            target,
            HttpRequest {
                method: Method::POST,
                url: self.transport.url(target, &prefix)?,
                headers: &[],
                body: &[],
            },
            Access::Push,
            false,
        )?;
        expect(response.status(), &[StatusCode::ACCEPTED], "start upload")?;
        let mut url = self.upload_location(target, &current, response.headers(), &prefix)?;
        drop(response);
        for (chunk_number, chunk) in bytes.chunks(CHUNK).enumerate() {
            let start = chunk_number * CHUNK;
            let content_range = format!("{start}-{}", start + chunk.len() - 1);
            let (current, response) = self.transport.request(
                target,
                HttpRequest {
                    method: Method::PATCH,
                    url,
                    headers: &[
                        ("content-type", "application/octet-stream"),
                        ("content-range", &content_range),
                    ],
                    body: chunk,
                },
                Access::Push,
                false,
            )?;
            expect(
                response.status(),
                &[StatusCode::ACCEPTED],
                "upload blob chunk",
            )?;
            url = self.upload_location(target, &current, response.headers(), &prefix)?;
        }
        url.query_pairs_mut()
            .append_pair("digest", descriptor.digest.as_str());
        let (_, response) = self.transport.request(
            target,
            HttpRequest {
                method: Method::PUT,
                url,
                headers: &[("content-type", "application/octet-stream")],
                body: &[],
            },
            Access::Push,
            false,
        )?;
        expect(
            response.status(),
            &[StatusCode::CREATED],
            "complete blob upload",
        )?;
        verify_reported_digest(response.headers(), bytes)
    }

    fn upload_location(
        &self,
        target: &RegistryReference,
        current: &Url,
        headers: &HeaderMap,
        prefix: &str,
    ) -> Result<Url, Error> {
        let location = header(headers, "location").ok_or(Error::Protocol {
            reason: "upload Location",
        })?;
        self.transport
            .upload_location(target, current, location, prefix)
    }

    fn get(
        &self,
        reference: &RegistryReference,
        path: &str,
        blob: bool,
    ) -> Result<Response<Body>, Error> {
        let headers: &[(&str, &str)] = if blob { &[] } else { &[("accept", ACCEPT)] };
        self.transport
            .request(
                reference,
                HttpRequest {
                    method: Method::GET,
                    url: self.transport.url(reference, path)?,
                    headers,
                    body: &[],
                },
                Access::Pull,
                blob,
            )
            .map(|(_, response)| response)
    }

    fn fetch(
        &self,
        reference: &RegistryReference,
        descriptor: &Descriptor,
    ) -> Result<Box<dyn Read>, Error> {
        let document = media_type::MANIFESTS.contains(&media(descriptor));
        let section = if document { "manifests" } else { "blobs" };
        let limit = if document { MAX_DOCUMENT } else { MAX_BLOB };
        if descriptor.size > limit {
            return Err(Error::Protocol {
                reason: "descriptor exceeds transfer limit",
            });
        }
        let path = format!(
            "/v2/{}/{section}/{}",
            reference.repository(),
            descriptor.digest
        );
        let mut response = self.get(reference, &path, !document)?;
        let mut external = false;
        if !document && response.status() == StatusCode::NOT_FOUND {
            for url in descriptor.urls.iter().take(5) {
                if let Ok(alternative) = self.transport.external_blob(reference, url)
                    && alternative.status() == StatusCode::OK
                {
                    response = alternative;
                    external = true;
                    break;
                }
            }
        }
        expect(response.status(), &[StatusCode::OK], "get descriptor")?;
        if let Some(size) = length_header(response.headers())? {
            check_size(descriptor.size, size)?;
        }
        if document {
            let actual = header(response.headers(), "content-type")
                .map(|value| value.split(';').next().unwrap_or_default().trim());
            check_media(media(descriptor), actual)?;
            let mut bytes = Vec::new();
            copy_verified(response.into_body().into_reader(), &mut bytes, descriptor)?;
            Ok(Box::new(Cursor::new(bytes)))
        } else {
            let mut file = tempfile::tempfile()?;
            let reader = response.into_body().into_reader();
            if external {
                copy_verified(reader, &mut file, descriptor)?;
            } else {
                copy_verified(
                    ResumableBlob {
                        registry: self,
                        reference,
                        descriptor,
                        path: &path,
                        offset: 0,
                        resumed: false,
                        reader: Box::new(reader),
                    },
                    &mut file,
                    descriptor,
                )?;
            }
            file.rewind()?;
            Ok(Box::new(file))
        }
    }
}

// Resume at most once. The verifier consumes the assembled stream and checks
// the whole digest before the spool is handed to the caller.
struct ResumableBlob<'a> {
    registry: &'a Registry,
    reference: &'a RegistryReference,
    descriptor: &'a Descriptor,
    path: &'a str,
    offset: u64,
    resumed: bool,
    reader: Box<dyn Read>,
}

impl ResumableBlob<'_> {
    fn resume(&mut self) -> Result<(), Error> {
        let range = format!("bytes={}-", self.offset);
        let (_, response) = self.registry.transport.request(
            self.reference,
            HttpRequest {
                method: Method::GET,
                url: self.registry.transport.url(self.reference, self.path)?,
                headers: &[("range", &range)],
                body: &[],
            },
            Access::Pull,
            true,
        )?;
        expect(
            response.status(),
            &[StatusCode::PARTIAL_CONTENT],
            "resume blob",
        )?;
        let size = self.descriptor.size;
        let content_range = format!("bytes {}-{}/{size}", self.offset, size - 1);
        if header(response.headers(), "content-range") != Some(&content_range) {
            return Err(Error::Protocol {
                reason: "invalid resumed Content-Range",
            });
        }
        if let Some(length) = length_header(response.headers())? {
            check_size(size - self.offset, length)?;
        }
        self.reader = Box::new(response.into_body().into_reader());
        Ok(())
    }
}

impl Read for ResumableBlob<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut read = self.reader.read(buffer);
        let stopped = matches!(&read, Ok(0))
            || read
                .as_ref()
                .is_err_and(|err| err.kind() != io::ErrorKind::Interrupted);
        if stopped
            && !buffer.is_empty()
            && !self.resumed
            && self.offset > 0
            && self.offset < self.descriptor.size
        {
            self.reader = Box::new(io::empty());
            self.resumed = true;
            self.resume().map_err(io::Error::other)?;
            read = self.reader.read(buffer);
        }
        let read = read?;
        self.offset += read as u64;
        Ok(read)
    }
}

struct RegistrySource<'a> {
    registry: &'a Registry,
    reference: &'a RegistryReference,
    root: Option<(&'a Descriptor, Vec<u8>)>,
}

impl Source for RegistrySource<'_> {
    fn open(&mut self, descriptor: &Descriptor) -> Result<Box<dyn Read + '_>, ImageError> {
        if self
            .root
            .as_ref()
            .is_some_and(|(root, _)| *root == descriptor)
        {
            return Ok(Box::new(Cursor::new(
                self.root.take().expect("matching root").1,
            )));
        }
        self.registry
            .fetch(self.reference, descriptor)
            .map_err(|source| match source {
                Error::Status { status: 404, .. } => ImageError::NotFound {
                    digest: descriptor.digest.clone(),
                },
                source => ImageError::Transfer {
                    source: Box::new(source),
                },
            })
    }
}

pub(crate) fn copy_verified(
    reader: impl Read,
    mut writer: impl Write,
    descriptor: &Descriptor,
) -> Result<(), Error> {
    let mut reader = reader.take(descriptor.size.saturating_add(1));
    let mut sha256 = sha2::Sha256::new();
    let mut sha512 = sha2::Sha512::new();
    let algorithm = descriptor.digest.registered().ok_or(Error::Protocol {
        reason: "unsupported OCI digest algorithm",
    })?;
    let mut observed = 0;
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = match reader.read(&mut buffer) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) if observed < descriptor.size => {
                return Err(Error::Truncated {
                    expected: descriptor.size,
                    actual: observed,
                });
            }
            Err(_) => return Err(Error::Transport),
        };
        if n == 0 {
            break;
        }
        let bytes = &buffer[..n];
        observed += n as u64;
        if observed > descriptor.size {
            check_size(descriptor.size, observed)?;
        }
        match algorithm {
            Algorithm::Sha256 => sha256.update(bytes),
            Algorithm::Sha512 => sha512.update(bytes),
        }
        writer.write_all(bytes)?;
    }
    if observed < descriptor.size {
        return Err(Error::Truncated {
            expected: descriptor.size,
            actual: observed,
        });
    }
    let expected = descriptor.digest.raw()?;
    let matches = match algorithm {
        Algorithm::Sha256 => sha256.finalize().as_slice() == expected,
        Algorithm::Sha512 => sha512.finalize().as_slice() == expected,
    };
    if !matches {
        return Err(Error::Digest {
            expected: descriptor.digest.clone(),
        });
    }
    Ok(())
}

fn verify_digest(digest: &Digest, bytes: &[u8]) -> Result<(), Error> {
    digest.verify(bytes).map_err(|_| Error::Digest {
        expected: digest.clone(),
    })
}

fn digest_header(headers: &HeaderMap) -> Result<Option<Digest>, Error> {
    header(headers, "docker-content-digest")
        .map(str::parse)
        .transpose()
        .map_err(Into::into)
}

fn verify_reported_digest(headers: &HeaderMap, bytes: &[u8]) -> Result<(), Error> {
    if let Some(digest) = digest_header(headers)? {
        verify_digest(&digest, bytes)?;
    }
    Ok(())
}

fn import_result<T>(result: Result<T, ImageError>) -> Result<T, Error> {
    match result {
        Err(ImageError::Transfer { source }) => match source.downcast::<Error>() {
            Ok(error) => Err(*error),
            Err(source) => Err(ImageError::Transfer { source }.into()),
        },
        result => Ok(result?),
    }
}

fn length_header(headers: &HeaderMap) -> Result<Option<u64>, Error> {
    header(headers, "content-length")
        .map(str::parse)
        .transpose()
        .map_err(|_| Error::Protocol {
            reason: "invalid Content-Length",
        })
}

fn check_size(expected: u64, actual: u64) -> Result<(), Error> {
    if actual != expected {
        return Err(Error::Size { expected, actual });
    }
    Ok(())
}

fn next_link(headers: &HeaderMap) -> Option<&str> {
    for link in headers
        .get_all("link")
        .iter()
        .filter_map(|value| value.to_str().ok())
    {
        for value in link.split(',') {
            let (url, attributes) = value.trim_start().strip_prefix('<')?.split_once('>')?;
            if attributes
                .split(';')
                .any(|attr| matches!(attr.trim(), "rel=next" | "rel=\"next\""))
            {
                return Some(url);
            }
        }
    }
    None
}

fn filter_referrers(
    mut descriptors: Vec<Descriptor>,
    artifact: Option<&str>,
) -> Result<Vec<Descriptor>, Error> {
    if descriptors.len() > MAX_REFERRERS {
        return Err(Error::Protocol {
            reason: "referrer count exceeds limit",
        });
    }
    if let Some(artifact) = artifact {
        descriptors.retain(|descriptor| {
            descriptor
                .extra
                .get("artifactType")
                .and_then(serde_json::Value::as_str)
                == Some(artifact)
        });
    }
    Ok(descriptors)
}

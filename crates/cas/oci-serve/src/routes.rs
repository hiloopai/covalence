use std::{
    borrow::Cow,
    io::{self, Read},
};

use covalence_cas_oci::{Evidence, ImageError};
use covalence_lib_sqlite::Transaction;
use covalence_oci_spec::{Descriptor, Digest, Index, Manifest, Name, Reference, media_type};
use hyper::{HeaderMap, Method, StatusCode};
use serde_json::json;
use uuid::Uuid;

use crate::{
    Error, Failure, MAX_BLOB, MAX_MANIFEST, Payload, RegistryServer, Reply, auth::Decision, empty,
    error as error_reply, header, ranges::RangeCache, refs, response, value,
};

const BINARY: &str = "application/octet-stream";
const DIGEST_HEADER: &str = "docker-content-digest";

pub(crate) struct Query<'a>(Vec<(Cow<'a, str>, Cow<'a, str>)>);

impl<'a> Query<'a> {
    pub(crate) fn new(query: Option<&'a str>) -> Self {
        Self(url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()).collect())
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_ref())
    }

    fn page(&self, default: usize) -> Result<usize, Failure> {
        self.get("n")
            .map(str::parse::<usize>)
            .transpose()
            .map(|n| n.unwrap_or(default).min(1000))
            .map_err(|_| bad("PAGINATION_NUMBER_INVALID"))
    }

    fn next(&self, path: &str, n: usize, last: &str) -> String {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("n", &n.to_string())
            .append_pair("last", last);
        if let Some(artifact) = self.get("artifactType") {
            query.append_pair("artifactType", artifact);
        }
        format!("<{path}?{}>; rel=\"next\"", query.finish())
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Blob,
    UploadStart,
    Upload,
    Manifest,
    Tags,
    Referrers,
}

pub(crate) struct Route {
    repo: Name,
    resource: String,
    kind: Kind,
    method: Method,
}

impl Route {
    pub(crate) fn parse(path: &str, method: &Method) -> Result<Self, Failure> {
        let path = path
            .strip_prefix("/v2/")
            .ok_or_else(|| unknown("NAME_UNKNOWN"))?;
        let parsed = if let Some(repo) = path.strip_suffix("/blobs/uploads/") {
            Some((repo, "", Kind::UploadStart))
        } else if let Some(repo) = path.strip_suffix("/tags/list") {
            Some((repo, "", Kind::Tags))
        } else {
            let mut parts = path.rsplitn(3, '/');
            match (parts.next(), parts.next(), parts.next()) {
                (Some(id), Some("uploads"), Some(prefix)) => prefix
                    .strip_suffix("/blobs")
                    .map(|repo| (repo, id, Kind::Upload)),
                (Some(digest), Some("blobs"), Some(repo)) => Some((repo, digest, Kind::Blob)),
                (Some(reference), Some("manifests"), Some(repo)) => {
                    Some((repo, reference, Kind::Manifest))
                }
                (Some(digest), Some("referrers"), Some(repo)) => {
                    Some((repo, digest, Kind::Referrers))
                }
                _ => None,
            }
        };
        let (repo, resource, kind) = parsed.ok_or_else(|| unknown("NAME_UNKNOWN"))?;
        let repo = repo.parse().map_err(|_| bad("NAME_INVALID"))?;
        Ok(Self {
            repo,
            resource: resource.into(),
            kind,
            method: method.clone(),
        })
    }

    pub(crate) fn required(&self) -> (&str, &str) {
        let action = match (&self.method, self.kind) {
            (_, Kind::UploadStart | Kind::Upload) => "push",
            (&Method::GET | &Method::HEAD, _) => "pull",
            (&Method::DELETE, _) => "delete",
            _ => "push",
        };
        (self.repo.as_str(), action)
    }

    pub(crate) fn body_limit(&self) -> Option<u64> {
        match (self.kind, &self.method) {
            (Kind::UploadStart, &Method::POST) | (Kind::Upload, &Method::PATCH | &Method::PUT) => {
                Some(MAX_BLOB)
            }
            (Kind::Manifest, &Method::PUT) => Some(MAX_MANIFEST),
            _ => None,
        }
    }

    pub(crate) fn reads_object(&self) -> bool {
        matches!(self.method, Method::GET | Method::HEAD)
            && matches!(self.kind, Kind::Blob | Kind::Manifest)
    }

    pub(crate) fn tagged_put(&self) -> bool {
        matches!(self.kind, Kind::Manifest)
            && self.method == Method::PUT
            && matches!(self.resource.parse::<Reference>(), Ok(Reference::Tag(_)))
    }

    pub(crate) fn tag_snapshot(&self, server: &RegistryServer) -> Result<Option<i64>, Failure> {
        server.refs.transaction(false, |tx| {
            Ok(refs::tag_version(tx, self.repo.as_str(), &self.resource)?)
        })
    }

    pub(crate) fn run(
        &self,
        server: &RegistryServer,
        headers: &HeaderMap,
        query: &Query<'_>,
        payload: Payload,
        tag_version: Option<i64>,
    ) -> Result<Reply, Failure> {
        let (repo, action) = self.required();
        let target = &self.resource;
        let writes =
            action != "pull" && !(matches!(self.kind, Kind::Upload) && self.method == Method::GET);

        // Verify the immutable CAS bytes after releasing the refs snapshot.
        if self.reads_object() {
            let object = server
                .refs
                .transaction(false, |tx| self.object(server, tx))?;
            return object.read(&server.ranges, &self.method, headers);
        }
        server
            .refs
            .transaction(writes, |tx| match (self.kind, &self.method) {
                (Kind::Blob, &Method::DELETE) => {
                    let digest = parse_digest(target)?;
                    let changed = tx.execute_changed(
                        "DELETE FROM blobs WHERE repo=?1 AND digest=?2",
                        (&(repo), &(digest.as_str())),
                    )?;
                    removed(changed, "BLOB_UNKNOWN")
                }
                (Kind::Manifest, &Method::DELETE) => {
                    let (statement, key) = match target
                        .parse::<Reference>()
                        .map_err(|_| bad("MANIFEST_INVALID"))?
                    {
                        Reference::Tag(_) => ("DELETE FROM tags WHERE repo=?1 AND tag=?2", target),
                        Reference::Digest(_) => {
                            ("DELETE FROM manifests WHERE repo=?1 AND digest=?2", target)
                        }
                    };
                    removed(
                        tx.execute_changed(statement, (&(repo), &(key)))?,
                        "MANIFEST_UNKNOWN",
                    )
                }
                (Kind::Manifest, &Method::PUT) => {
                    self.put_manifest(server, tx, headers, payload, tag_version)
                }
                (Kind::UploadStart, &Method::POST) => {
                    self.start(server, tx, headers, query, payload)
                }
                (Kind::Upload, &Method::GET | &Method::DELETE | &Method::PATCH | &Method::PUT) => {
                    self.upload(server, tx, headers, query, payload)
                }
                (Kind::Tags, &Method::GET) => self.tags(tx, query),
                (Kind::Referrers, &Method::GET) => self.referrers(tx, query),
                _ => Err(Failure::Client(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "UNSUPPORTED",
                )),
            })
    }

    fn object(&self, server: &RegistryServer, tx: &Transaction<'_>) -> Result<Object, Failure> {
        let repo = self.repo.as_str();
        let blob = matches!(self.kind, Kind::Blob);
        let (digest, media) = if blob {
            let digest = parse_digest(&self.resource)?;
            if !refs::has_blob(tx, repo, digest.as_str())? {
                return Err(unknown("BLOB_UNKNOWN"));
            }
            (digest, BINARY.into())
        } else {
            let reference: Reference = self
                .resource
                .parse()
                .map_err(|_| unknown("MANIFEST_UNKNOWN"))?;
            let statement = match reference {
                Reference::Tag(_) => {
                    "SELECT descriptor FROM tags JOIN manifests USING (repo,digest) WHERE repo=?1 AND tag=?2"
                }
                Reference::Digest(_) => {
                    "SELECT descriptor FROM manifests WHERE repo=?1 AND digest=?2"
                }
            };
            let descriptor: String = tx
                .query_row_with(statement, (&(repo), &(reference.as_str())), |r| r.column(0))?
                .ok_or_else(|| unknown("MANIFEST_UNKNOWN"))?;
            let descriptor: Descriptor =
                serde_json::from_str(&descriptor).map_err(|_| Error::State)?;
            (descriptor.digest, descriptor.media_type)
        };
        Ok(Object {
            digest,
            media,
            blob,
            map: server.refs.rosetta(tx)?.1,
        })
    }

    fn start(
        &self,
        server: &RegistryServer,
        tx: &Transaction<'_>,
        headers: &HeaderMap,
        query: &Query<'_>,
        payload: Payload,
    ) -> Result<Reply, Failure> {
        let repo = self.repo.as_str();
        if let Some(mount) = query.get("mount") {
            // Invalid, missing and unauthorized sources all follow the upload path.
            if let Some(from) = query
                .get("from")
                .filter(|from| from.parse::<Name>().is_ok())
                && matches!(
                    server.auth.authorize(headers, Some((from, "pull"))),
                    Decision::Allow
                )
                && let Ok(digest) = parse_digest(mount)
                && refs::has_blob(tx, from, digest.as_str())?
            {
                refs::add_blob(tx, repo, digest.as_str())?;
                return Ok(created(repo, "blobs", &digest));
            }
        } else if let Some(digest) = query.get("digest") {
            return self.publish_blob(
                server,
                tx,
                parse_digest(digest)?,
                payload.size,
                payload.reader(),
            );
        }
        let id = Uuid::new_v4().to_string();
        tx.execute("INSERT INTO uploads VALUES (?1, ?2, 0)", (&(repo), &(id)))?;
        let size = payload.size;
        refs::append(tx, repo, &id, 0, payload.reader())?;
        Ok(upload_reply(repo, &id, size, StatusCode::ACCEPTED))
    }

    fn upload(
        &self,
        server: &RegistryServer,
        tx: &Transaction<'_>,
        headers: &HeaderMap,
        query: &Query<'_>,
        payload: Payload,
    ) -> Result<Reply, Failure> {
        let repo = self.repo.as_str();
        let id = self.resource.as_str();
        let start = refs::upload_size(tx, repo, id)?;
        if self.method == Method::GET {
            return Ok(upload_reply(repo, id, start, StatusCode::NO_CONTENT));
        }
        if self.method == Method::DELETE {
            tx.execute(
                "DELETE FROM uploads WHERE repo=?1 AND id=?2",
                (&(repo), &(id)),
            )?;
            return Ok(empty(StatusCode::NO_CONTENT));
        }
        let end = start + payload.size;
        if end > MAX_BLOB {
            return Err(Failure::Client(
                StatusCode::PAYLOAD_TOO_LARGE,
                "SIZE_INVALID",
            ));
        }
        if let Some(range) = value(headers, "content-range")
            && (payload.size == 0 || parse_chunk(range) != Some((start, end - 1)))
        {
            let mut reply = error_reply(StatusCode::RANGE_NOT_SATISFIABLE, "RANGE_INVALID");
            upload_headers(&mut reply, repo, id, start);
            return Ok(reply);
        }
        if self.method == Method::PATCH {
            refs::append(tx, repo, id, start, payload.reader())?;
            return Ok(upload_reply(repo, id, end, StatusCode::ACCEPTED));
        }
        let digest = parse_digest(query.get("digest").ok_or_else(|| bad("DIGEST_INVALID"))?)?;
        let previous = refs::UploadReader::new(tx, repo, id, start);
        let reply = self.publish_blob(server, tx, digest, end, previous.chain(payload.reader()))?;
        tx.execute(
            "DELETE FROM uploads WHERE repo=?1 AND id=?2",
            (&(repo), &(id)),
        )?;
        Ok(reply)
    }

    fn publish_blob(
        &self,
        server: &RegistryServer,
        tx: &Transaction<'_>,
        digest: Digest,
        size: u64,
        reader: impl Read,
    ) -> Result<Reply, Failure> {
        let (old, mut map) = server.refs.rosetta(tx)?;
        map.put_stream(&digest, BINARY, size, reader, Evidence::SelfHashed)
            .map_err(|err| match err {
                ImageError::Spec { .. } | ImageError::Unsupported { .. } => bad("DIGEST_INVALID"),
                ImageError::Size { .. } => bad("SIZE_INVALID"),
                other => other.into(),
            })?;
        refs::advance(tx, old, &map)?;
        refs::add_blob(tx, self.repo.as_str(), digest.as_str())?;
        Ok(created(self.repo.as_str(), "blobs", &digest))
    }

    fn put_manifest(
        &self,
        server: &RegistryServer,
        tx: &Transaction<'_>,
        headers: &HeaderMap,
        payload: Payload,
        expected: Option<i64>,
    ) -> Result<Reply, Failure> {
        let reference: Reference = self.resource.parse().map_err(|_| bad("MANIFEST_INVALID"))?;
        let content_type = value(headers, "content-type").ok_or_else(|| bad("MANIFEST_INVALID"))?;
        let media = content_type.split(';').next().unwrap_or_default().trim();
        let mut bytes = Vec::new();
        payload.reader().read_to_end(&mut bytes)?;
        let repo = self.repo.as_str();
        if let Reference::Tag(tag) = &reference
            && refs::tag_version(tx, repo, tag.as_str())? != expected
        {
            return Err(Failure::Client(StatusCode::CONFLICT, "TAG_CONFLICT"));
        }
        let details = ManifestDetails::parse(media, &bytes)?;
        for child in &details.children {
            let present = if details.index {
                tx.query_one_with(
                    "SELECT EXISTS(SELECT 1 FROM manifests WHERE repo=?1 AND digest=?2)",
                    (&(repo), &(child.digest.as_str())),
                    |row| row.column(0),
                )?
            } else {
                refs::has_blob(tx, repo, child.digest.as_str())?
            };
            if !present {
                return Err(bad("MANIFEST_BLOB_UNKNOWN"));
            }
        }
        let digest = Digest::sha256(&bytes);
        if let Reference::Digest(expected) = &reference
            && &digest != expected
        {
            return Err(bad("DIGEST_INVALID"));
        }
        let size = bytes.len() as u64;
        let (old, mut map) = server.refs.rosetta(tx)?;
        map.put(&digest, media, bytes.into())?;
        refs::advance(tx, old, &map)?;
        details.publish(tx, repo, &digest, content_type, size)?;
        if let Reference::Tag(tag) = reference {
            tx.execute(
                "INSERT INTO tags VALUES (?1, ?2, ?3)
                ON CONFLICT(repo,tag) DO UPDATE SET digest=excluded.digest",
                (&(repo), &(tag.as_str()), &(digest.as_str())),
            )?;
        }
        let mut reply = created(repo, "manifests", &digest);
        if let Some(subject) = details.subject {
            header(&mut reply, "oci-subject", subject.as_str());
        }
        Ok(reply)
    }

    fn tags(&self, tx: &Transaction<'_>, query: &Query<'_>) -> Result<Reply, Failure> {
        let repo = self.repo.as_str();
        let exists = tx.query_one_with(
            "SELECT EXISTS(SELECT 1 FROM blobs WHERE repo=?1)
            OR EXISTS(SELECT 1 FROM manifests WHERE repo=?1)",
            (repo,),
            |r| r.column::<bool>(0),
        )?;
        if !exists {
            return Err(unknown("NAME_UNKNOWN"));
        }
        let n = query.page(1000)?;
        let mut stmt = tx.prepare(
            "SELECT tag FROM tags WHERE repo=?1 AND (tag COLLATE NOCASE, tag) > (?2, ?2)
                ORDER BY tag COLLATE NOCASE, tag LIMIT ?3",
        )?;
        let mut tags = stmt
            .rows((
                &(repo),
                &(query.get("last").unwrap_or_default()),
                &(n as i64 + 1),
            ))?
            .map(|r| r.column::<String>(0))
            .collect::<Result<Vec<_>, _>>()?;
        let more = tags.len() > n;
        tags.truncate(n);
        let mut reply = crate::json(
            StatusCode::OK,
            "application/json",
            json!({"name":repo, "tags":tags}),
        );
        if more && let Some(last) = tags.last() {
            header(
                &mut reply,
                "link",
                &query.next(&format!("/v2/{repo}/tags/list"), n, last),
            );
        }
        Ok(reply)
    }

    fn referrers(&self, tx: &Transaction<'_>, query: &Query<'_>) -> Result<Reply, Failure> {
        let repo = self.repo.as_str();
        let digest = parse_digest(&self.resource)?;
        let n = query.page(100)?;
        let filter = query.get("artifactType");
        let mut stmt = tx.prepare(
            "SELECT digest, descriptor FROM manifests
            WHERE repo=?1 AND subject=?2 AND digest>?3 AND (?4 IS NULL OR artifact=?4)
            ORDER BY digest LIMIT ?5",
        )?;
        let mut rows = stmt
            .rows(&[
                covalence_lib_sqlite::ToSql::to_sql(&(repo)),
                covalence_lib_sqlite::ToSql::to_sql(&(digest.as_str())),
                covalence_lib_sqlite::ToSql::to_sql(&(query.get("last").unwrap_or_default())),
                covalence_lib_sqlite::ToSql::to_sql(&(filter)),
                covalence_lib_sqlite::ToSql::to_sql(&(n as i64 + 1)),
            ])?
            .map(|row| Ok((row.column::<String>(0)?, row.column::<String>(1)?)))
            .collect::<Result<Vec<_>, _>>()?;
        let more = rows.len() > n;
        rows.truncate(n);
        let manifests = rows
            .iter()
            .map(|(_, desc)| serde_json::from_str::<serde_json::Value>(desc))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| Error::State)?;
        let mut reply = crate::json(
            StatusCode::OK,
            media_type::OCI_INDEX,
            json!({
                "schemaVersion": 2, "mediaType":media_type::OCI_INDEX, "manifests":manifests
            }),
        );
        if filter.is_some() {
            header(&mut reply, "oci-filters-applied", "artifactType");
        }
        if more && let Some((last, _)) = rows.last() {
            header(
                &mut reply,
                "link",
                &query.next(&format!("/v2/{repo}/referrers/{digest}"), n, last),
            );
        }
        Ok(reply)
    }
}

pub(crate) struct ManifestDetails {
    pub(crate) children: Vec<Descriptor>,
    pub(crate) index: bool,
    subject: Option<Digest>,
    artifact: Option<String>,
    annotations: std::collections::BTreeMap<String, String>,
}

impl ManifestDetails {
    pub(crate) fn parse(media: &str, bytes: &[u8]) -> Result<Self, Failure> {
        if media_type::is_index(media) {
            let index = Index::from_json(bytes).map_err(|_| bad("MANIFEST_INVALID"))?;
            matches_media(index.media_type.as_deref(), media)?;
            Ok(Self {
                children: index.manifests,
                index: true,
                subject: subject(&index.extra)?,
                artifact: artifact(&index.extra)?,
                annotations: index.annotations,
            })
        } else if media_type::is_image_manifest(media) {
            let manifest = Manifest::from_json(bytes).map_err(|_| bad("MANIFEST_INVALID"))?;
            matches_media(manifest.media_type.as_deref(), media)?;
            let artifact =
                artifact(&manifest.extra)?.or_else(|| Some(manifest.config.media_type.clone()));
            Ok(Self {
                children: std::iter::once(manifest.config)
                    .chain(manifest.layers)
                    .collect(),
                index: false,
                subject: subject(&manifest.extra)?,
                artifact,
                annotations: manifest.annotations,
            })
        } else {
            Err(bad("MANIFEST_INVALID"))
        }
    }

    pub(crate) fn publish(
        &self,
        tx: &Transaction<'_>,
        repo: &str,
        digest: &Digest,
        content_type: &str,
        size: u64,
    ) -> Result<(), Failure> {
        let mut descriptor = json!({"mediaType":content_type, "digest":digest, "size":size});
        if let Some(artifact) = &self.artifact {
            descriptor["artifactType"] = json!(artifact);
        }
        if !self.annotations.is_empty() {
            descriptor["annotations"] = json!(self.annotations);
        }
        tx.execute(
            "INSERT INTO manifests VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(repo,digest) DO UPDATE SET descriptor=excluded.descriptor",
            &[
                covalence_lib_sqlite::ToSql::to_sql(&(repo)),
                covalence_lib_sqlite::ToSql::to_sql(&(digest.as_str())),
                covalence_lib_sqlite::ToSql::to_sql(&(descriptor.to_string())),
                covalence_lib_sqlite::ToSql::to_sql(&(self.subject.as_ref().map(Digest::as_str))),
                covalence_lib_sqlite::ToSql::to_sql(&(self.artifact)),
            ],
        )?;
        Ok(())
    }
}

struct Object {
    digest: Digest,
    media: String,
    blob: bool,
    map: covalence_cas_oci::Rosetta,
}

impl Object {
    fn read(
        self,
        ranges: &RangeCache,
        method: &Method,
        headers: &HeaderMap,
    ) -> Result<Reply, Failure> {
        let mut reply = if self.blob && method == Method::GET && headers.contains_key("range") {
            let bytes = ranges.get(&self.map, &self.digest)?;
            let length = bytes.len();
            let Some((start, end)) = parse_range(headers, length) else {
                let mut reply = error_reply(StatusCode::RANGE_NOT_SATISFIABLE, "RANGE_INVALID");
                header(&mut reply, "content-range", &format!("bytes */{length}"));
                return Ok(reply);
            };
            let mut reply = response(StatusCode::PARTIAL_CONTENT, bytes.slice(start..=end));
            header(
                &mut reply,
                "content-range",
                &format!("bytes {start}-{end}/{length}"),
            );
            header(&mut reply, "content-length", &(end - start + 1).to_string());
            reply
        } else {
            let bytes = self.map.get(&self.digest)?.ok_or(Error::State)?;
            let length = bytes.len();
            let mut reply = response(StatusCode::OK, bytes);
            header(&mut reply, DIGEST_HEADER, self.digest.as_str());
            header(&mut reply, "content-length", &length.to_string());
            reply
        };
        if self.blob {
            header(&mut reply, "accept-ranges", "bytes");
        }
        header(&mut reply, "content-type", &self.media);
        Ok(reply)
    }
}

impl Payload {
    fn reader(self) -> Box<dyn Read> {
        match self.file {
            Some(file) => Box::new(file),
            None => Box::new(io::empty()),
        }
    }
}

fn parse_digest(text: &str) -> Result<Digest, Failure> {
    text.parse().map_err(|_| bad("DIGEST_INVALID"))
}

fn subject(extra: &covalence_oci_spec::Extra) -> Result<Option<Digest>, Failure> {
    extra
        .get("subject")
        .map(|value| {
            serde_json::from_value::<Descriptor>(value.clone())
                .map(|subject| subject.digest)
                .map_err(|_| bad("MANIFEST_INVALID"))
        })
        .transpose()
}

fn artifact(extra: &covalence_oci_spec::Extra) -> Result<Option<String>, Failure> {
    extra
        .get("artifactType")
        .map(|value| value.as_str().ok_or_else(|| bad("MANIFEST_INVALID")))
        .transpose()
        .map(|value| value.filter(|text| !text.is_empty()).map(str::to_owned))
}

fn matches_media(document: Option<&str>, media: &str) -> Result<(), Failure> {
    if document.is_some_and(|value| value != media) {
        return Err(bad("MANIFEST_INVALID"));
    }
    Ok(())
}

fn parse_range(headers: &HeaderMap, length: usize) -> Option<(usize, usize)> {
    let mut ranges = headers.get_all("range").iter();
    let text = ranges.next()?.to_str().ok()?;
    if ranges.next().is_some() || text.contains('+') {
        return None;
    }
    let (start, end) = text.strip_prefix("bytes=")?.split_once('-')?;
    let last = length.checked_sub(1)?;
    if start.is_empty() {
        let suffix: usize = end.parse().ok()?;
        return (suffix > 0).then_some((length.saturating_sub(suffix), last));
    }
    let start = start.parse().ok()?;
    let end = if end.is_empty() {
        last
    } else {
        end.parse::<usize>().ok()?.min(last)
    };
    (start <= end).then_some((start, end))
}

fn parse_chunk(text: &str) -> Option<(u64, u64)> {
    let (start, end) = text
        .strip_prefix("bytes ")
        .unwrap_or(text)
        .split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()?))
}

fn upload_headers(reply: &mut Reply, repo: &str, id: &str, size: u64) {
    header(reply, "location", &format!("/v2/{repo}/blobs/uploads/{id}"));
    header(reply, "range", &format!("0-{}", size.saturating_sub(1)));
    header(reply, "docker-upload-uuid", id);
}

fn upload_reply(repo: &str, id: &str, size: u64, status: StatusCode) -> Reply {
    let mut reply = empty(status);
    upload_headers(&mut reply, repo, id, size);
    reply
}

fn created(repo: &str, path: &str, digest: &Digest) -> Reply {
    let mut reply = empty(StatusCode::CREATED);
    header(
        &mut reply,
        "location",
        &format!("/v2/{repo}/{path}/{digest}"),
    );
    header(&mut reply, DIGEST_HEADER, digest.as_str());
    reply
}

fn removed(changed: usize, code: &'static str) -> Result<Reply, Failure> {
    if changed == 0 {
        return Err(unknown(code));
    }
    Ok(empty(StatusCode::ACCEPTED))
}

fn bad(code: &'static str) -> Failure {
    Failure::Client(StatusCode::BAD_REQUEST, code)
}

fn unknown(code: &'static str) -> Failure {
    Failure::Client(StatusCode::NOT_FOUND, code)
}

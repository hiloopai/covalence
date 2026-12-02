use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, BufReader, Read, Write},
    path::{Component, Path},
    sync::Mutex,
};

use covalence_cas_car::{
    CarLimits, CarV2Reader, CarV2WriteOptions, FULLY_INDEXED, export_blocks_to,
};
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Put, PutDrisl, ready};
use covalence_cas_xorb::{XorbPackOptions, XorbStore, put_large_blob};
use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

use covalence_proto_milawa_corpus::level_for_source_path;

use crate::{
    Result,
    directory::{DirectoryCas, backend},
};

const ROOT: &str = "vc.cov.milawa.files.v1";
const LEVEL: &str = "vc.cov.milawa.files.level.v1";
const MANIFEST: &str = "manifest.car";
const BUNDLE: &str = "bundle.car";
const PACKS: &str = "packs";
const C3_LIMIT: u64 = 32 * 1024 * 1024;

type Levels = [Vec<String>; 11];

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn validate_revision(revision: &str) -> io::Result<()> {
    if revision.len() != 40
        || !revision
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid(
            "upstream SHA must be 40 lowercase hexadecimal digits",
        ));
    }
    Ok(())
}

fn inventory(root: &Path) -> Result<Levels> {
    fn walk(root: &Path, dir: &Path, levels: &mut Levels) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            let path = entry.path();
            if ty.is_dir() {
                walk(root, &path, levels)?;
            } else if ty.is_file() {
                let parts = path
                    .strip_prefix(root)?
                    .components()
                    .map(|part| match part {
                        Component::Normal(part) => {
                            part.to_str().filter(|part| !part.contains('\\'))
                        }
                        _ => None,
                    });
                let name = parts
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| invalid(format!("unsupported source path {}", path.display())))?
                    .join("/");
                levels[level_for_source_path(&name) as usize - 1].push(name);
            } else {
                return Err(invalid(format!("unsupported source entry {}", path.display())).into());
            }
        }
        Ok(())
    }

    let mut levels = Levels::default();
    walk(root, root, &mut levels)?;
    for (i, paths) in levels.iter_mut().enumerate() {
        if paths.is_empty() {
            return Err(invalid(format!("level {} has no source files", i + 1)).into());
        }
        paths.sort_unstable();
    }
    Ok(levels)
}

fn level_record(number: usize, rows: Vec<Value>) -> Value {
    Value::List(vec![
        Value::String(LEVEL.into()),
        Value::Integer(number as i64),
        Value::List(rows),
    ])
}

fn root_record(revision: &str, levels: Vec<Value>) -> Value {
    Value::List(vec![
        Value::String(ROOT.into()),
        Value::String(revision.into()),
        Value::List(levels),
    ])
}

pub(super) fn pack(source: &Path, output: &Path, revision: &str, bundle: bool) -> Result<()> {
    validate_revision(revision)?;
    let levels = inventory(source)?;
    if output.exists() {
        return Err(invalid("output directory already exists").into());
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if parent.canonicalize()?.starts_with(source.canonicalize()?) {
        return Err(invalid("output must be outside the source directory").into());
    }
    let staging = tempfile::tempdir_in(parent)?;
    let blocks = tempfile::tempdir_in(staging.path())?;
    let store = DirectoryCas(blocks.path().to_owned());
    let mut metadata = BTreeSet::new();
    let mut packs = BTreeSet::new();
    let mut level_links = Vec::new();

    for (i, paths) in levels.into_iter().enumerate() {
        let mut rows = Vec::new();
        for name in paths {
            let file = File::open(source.join(&name))?;
            let (blob, cid) =
                put_large_blob(&store, BufReader::new(file), &XorbPackOptions::default())?;
            packs.extend(blob.slices().iter().map(|slice| slice.xorb_cid));
            metadata.insert(cid);
            rows.push(Value::List(vec![
                Value::String(name),
                Value::Link(cid.try_into()?),
            ]));
        }
        let level = store.put_bdasl(level_record(i + 1, rows).encode()?.into())?;
        metadata.insert(level.into());
        level_links.push(Value::Link(level));
    }
    let root = store.put_bdasl(root_record(revision, level_links.clone()).encode()?.into())?;
    metadata.insert(root.into());

    let options = CarV2WriteOptions::default();
    let mut sections: Vec<_> = metadata.into_iter().collect();
    export_blocks_to(
        &store,
        &[root.into()],
        &sections,
        &options,
        File::create(staging.path().join(MANIFEST))?,
    )?;
    if bundle {
        sections.extend(packs.iter().copied());
        export_blocks_to(
            &store,
            &[root.into()],
            &sections,
            &options,
            File::create(staging.path().join(BUNDLE))?,
        )?;
    }

    let pack_dir = staging.path().join(PACKS);
    fs::create_dir(&pack_dir)?;
    for cid in packs {
        let name = cid.to_string();
        fs::rename(blocks.path().join(&name), pack_dir.join(name))?;
    }
    blocks.close()?;
    fs::rename(staging.path(), output)?;
    println!("root {root}");
    for (i, link) in level_links.iter().enumerate() {
        if let Value::Link(cid) = link {
            println!("level {} {cid}", i + 1);
        }
    }
    Ok(())
}

struct ArchiveCas {
    archive: Mutex<CarV2Reader<File>>,
    packs: Option<DirectoryCas>,
}

impl Get for ArchiveCas {
    fn get_unchecked(
        &self,
        cid: &Cid,
    ) -> std::result::Result<Option<Bytes>, covalence_cas_trait::Error> {
        if let Some(packs) = &self.packs
            && cid.format() == Format::BLAKE3
        {
            return packs.get_unchecked(cid);
        }
        self.archive
            .lock()
            .map_err(|_| backend(invalid("CAR reader lock poisoned")))?
            .get_block(cid)
            .map_err(|source| covalence_cas_trait::Error::Backend {
                source: Box::new(source),
            })
    }
}

impl AsyncGet for ArchiveCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for ArchiveCas {
    fn put(&self, _: Bytes) -> std::result::Result<Cid, covalence_cas_trait::Error> {
        Err(backend(io::Error::new(
            io::ErrorKind::Unsupported,
            "read-only CAR",
        )))
    }
}

impl AsyncPut for ArchiveCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for ArchiveCas {}

struct Compare(BufReader<File>);

impl Write for Compare {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut buffer = [0; 8192];
        for chunk in bytes.chunks(buffer.len()) {
            let expected = &mut buffer[..chunk.len()];
            self.0.read_exact(expected)?;
            if chunk != expected {
                return Err(invalid("source bytes differ from Xorb"));
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn record(store: &ArchiveCas, cid: Cid<Bdasl>) -> Result<Vec<Value>> {
    if cid.format() != Format::DRISL_BLAKE3 {
        return Err(invalid("expected a DRISL BLAKE3 record").into());
    }
    let bytes = store
        .get(&cid.into())?
        .ok_or_else(|| invalid(format!("missing CAR record {cid}")))?;
    match Value::decode(&bytes)? {
        Value::List(fields) => Ok(fields),
        _ => Err(invalid(format!("invalid CAR record {cid}")).into()),
    }
}

struct Report {
    root: Cid,
    files: usize,
    raw_bytes: u64,
    distinct_bytes: u64,
    packs: BTreeSet<Cid>,
    pack_bytes: u64,
}

fn check(source: &Path, output: &Path, revision: &str, bundle: bool) -> Result<Report> {
    validate_revision(revision)?;
    let inventory = inventory(source)?;
    let archive = CarV2Reader::open(
        File::open(output.join(if bundle { BUNDLE } else { MANIFEST }))?,
        &CarLimits::default(),
    )?;
    let Some(index) = archive.index().filter(|_| {
        archive
            .header()
            .is_some_and(|header| header.characteristics == FULLY_INDEXED)
    }) else {
        return Err(invalid("expected a fully indexed CARv2 archive").into());
    };
    let &[root] = archive.roots() else {
        return Err(invalid("expected one CAR root").into());
    };
    let index_len = index.len();
    let store = ArchiveCas {
        archive: Mutex::new(archive),
        packs: (!bundle).then(|| DirectoryCas(output.join(PACKS))),
    };
    let root_fields = record(&store, root.try_into()?)?;
    let [
        Value::String(tag),
        Value::String(pinned),
        Value::List(levels),
    ] = root_fields.as_slice()
    else {
        return Err(invalid("invalid corpus manifest").into());
    };
    if tag != ROOT || pinned != revision || levels.len() != inventory.len() {
        return Err(invalid("manifest type, upstream SHA or level count differs").into());
    }

    let mut report = Report {
        root,
        files: 0,
        raw_bytes: 0,
        distinct_bytes: 0,
        packs: BTreeSet::new(),
        pack_bytes: 0,
    };
    let mut distinct = BTreeSet::new();
    let mut metadata = BTreeSet::from([root]);
    for (i, (level, paths)) in levels.iter().zip(inventory).enumerate() {
        let Value::Link(level) = level else {
            return Err(invalid("expected a level link").into());
        };
        metadata.insert((*level).into());
        let fields = record(&store, *level)?;
        let [
            Value::String(tag),
            Value::Integer(number),
            Value::List(rows),
        ] = fields.as_slice()
        else {
            return Err(invalid("invalid level manifest").into());
        };
        if tag != LEVEL || *number != i as i64 + 1 || rows.len() != paths.len() {
            return Err(invalid(format!("level {} inventory differs", i + 1)).into());
        }
        for (row, expected) in rows.iter().zip(paths) {
            let Value::List(fields) = row else {
                return Err(invalid("invalid file record").into());
            };
            let [Value::String(name), Value::Link(cid)] = fields.as_slice() else {
                return Err(invalid("invalid file record").into());
            };
            if *name != expected {
                return Err(invalid(format!("expected file {expected}, found {name}")).into());
            }
            metadata.insert((*cid).into());
            let blob = XorbStore::open(&store, &(*cid).into())?;
            let mut compare = Compare(BufReader::new(File::open(source.join(name))?));
            let bytes = blob
                .write_to(&mut compare)
                .map_err(|err| invalid(format!("{name}: {err}")))?;
            if compare.0.read(&mut [0])? != 0 {
                return Err(invalid(format!("{name}: trailing source bytes")).into());
            }
            report.files += 1;
            report.raw_bytes += bytes;
            if distinct.insert(blob.manifest().blob_cid()) {
                report.distinct_bytes += bytes;
            }
            report
                .packs
                .extend(blob.manifest().slices().iter().map(|slice| slice.xorb_cid));
        }
    }

    if index_len != metadata.len() + if bundle { report.packs.len() } else { 0 } {
        return Err(invalid("CAR contains unexpected or duplicate blocks").into());
    }
    for cid in &report.packs {
        report.pack_bytes += if bundle {
            store
                .get(cid)?
                .ok_or_else(|| invalid(format!("missing pack {cid}")))?
                .len() as u64
        } else {
            fs::metadata(output.join(PACKS).join(cid.to_string()))?.len()
        };
    }
    Ok(report)
}

pub(super) fn verify(source: &Path, output: &Path, revision: &str, bundle: bool) -> Result<()> {
    let report = check(source, output, revision, bundle)?;
    println!("root {}", report.root);
    println!(
        "files {}\nraw_bytes {}\ndistinct_file_bytes {}\npacks {}\npack_bytes {}",
        report.files,
        report.raw_bytes,
        report.distinct_bytes,
        report.packs.len(),
        report.pack_bytes
    );
    Ok(())
}

pub(super) fn publish_dry_run(source: &Path, output: &Path, revision: &str) -> Result<()> {
    let report = check(source, output, revision, false)?;
    let mut objects = Vec::new();
    for cid in report.packs {
        objects.push((output.join(PACKS).join(cid.to_string()), cid));
    }
    let manifest = output.join(MANIFEST);
    let mut bytes = Vec::new();
    File::open(&manifest)?
        .take(C3_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > C3_LIMIT {
        return Err(invalid(format!(
            "{} exceeds the C3 32 MiB limit",
            manifest.display()
        ))
        .into());
    }
    objects.push((manifest, covalence_lib_cid::Blake3::of(&bytes).into()));
    let mut rows = Vec::new();
    for (path, cid) in objects {
        let size = fs::metadata(&path)?.len();
        if size > C3_LIMIT {
            return Err(invalid(format!("{} exceeds the C3 32 MiB limit", path.display())).into());
        }
        let path = path
            .to_str()
            .filter(|p| !p.contains(['\t', '\n', '\r']))
            .ok_or_else(|| invalid("output path cannot be represented in TSV"))?;
        let key = r2_key(cid.digest());
        rows.push(format!(
            "{path}\t{key}\t{PUBLIC_ENDPOINT}/{key}\t{size}\t{cid}"
        ));
    }
    println!("path\tr2_key\turl\tbytes\traw_cid");
    for row in rows {
        println!("{row}");
    }
    Ok(())
}

/// Public read endpoint of the C3 Worker.
pub(super) const PUBLIC_ENDPOINT: &str = "https://public-cas.autoresearch.inc";
const LEGACY_PUBLIC_ENDPOINT: &str = "https://cas.autoresearch.inc";
const TSV_HEADER: &str = "path\tr2_key\turl\tbytes\traw_cid";
const REPORT: &str = "vc.cov.milawa.publish-verify.v1";

/// Return the C3 R2 key of a raw BLAKE3 object.
fn r2_key(digest: &[u8]) -> String {
    let digest = data_encoding::BASE32_NOPAD
        .encode(digest)
        .to_ascii_lowercase();
    format!("blake3/{digest}/bytes")
}

fn json_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Read the root, upstream SHA and every pack linked from `manifest.car`.
fn manifest_packs(output: &Path) -> Result<(Cid, String, BTreeSet<Cid>)> {
    let archive = CarV2Reader::open(File::open(output.join(MANIFEST))?, &CarLimits::default())?;
    let Some(index_len) = archive
        .index()
        .filter(|_| {
            archive
                .header()
                .is_some_and(|header| header.characteristics == FULLY_INDEXED)
        })
        .map(|index| index.len())
    else {
        return Err(invalid("expected a fully indexed CARv2 archive").into());
    };
    let &[root] = archive.roots() else {
        return Err(invalid("expected one CAR root").into());
    };
    let store = ArchiveCas {
        archive: Mutex::new(archive),
        packs: None,
    };
    let fields = record(&store, root.try_into()?)?;
    let [
        Value::String(tag),
        Value::String(revision),
        Value::List(levels),
    ] = fields.as_slice()
    else {
        return Err(invalid("invalid corpus manifest").into());
    };
    validate_revision(revision)?;
    if tag != ROOT || levels.len() != 11 {
        return Err(invalid("manifest type or level count differs").into());
    }
    let mut metadata = BTreeSet::from([root]);
    let mut packs = BTreeSet::new();
    for (i, level) in levels.iter().enumerate() {
        let Value::Link(level) = level else {
            return Err(invalid("expected a level link").into());
        };
        metadata.insert((*level).into());
        let fields = record(&store, *level)?;
        let [
            Value::String(tag),
            Value::Integer(number),
            Value::List(rows),
        ] = fields.as_slice()
        else {
            return Err(invalid("invalid level manifest").into());
        };
        if tag != LEVEL || *number != i as i64 + 1 {
            return Err(invalid(format!("invalid level {} record", i + 1)).into());
        }
        for row in rows {
            let Value::List(fields) = row else {
                return Err(invalid("invalid file record").into());
            };
            let [Value::String(_), Value::Link(cid)] = fields.as_slice() else {
                return Err(invalid("invalid file record").into());
            };
            metadata.insert((*cid).into());
            let blob = XorbStore::open(&store, &(*cid).into())?;
            packs.extend(blob.manifest().slices().iter().map(|slice| slice.xorb_cid));
        }
    }
    if index_len != metadata.len() {
        return Err(invalid("CAR contains unexpected or duplicate blocks").into());
    }
    Ok((root, revision.clone(), packs))
}

/// Options for `publish-verify`.
pub(super) struct PublishVerify<'a> {
    /// Pack output directory.
    pub output: &'a Path,
    /// TSV written by `publish-dry-run`.
    pub tsv: &'a Path,
    /// Base URL to read objects from, when checking remote availability.
    pub endpoint: Option<&'a str>,
    /// Per-request timeout in seconds.
    pub timeout: u64,
    /// Fail unless every object is published.
    pub require_published: bool,
}

struct Row {
    key: String,
    cid: covalence_lib_cid::Blake3,
    manifest: bool,
    bytes: u64,
    remote: Option<String>,
}

fn fetch(endpoint: &str, key: &str, timeout: u64, row: &Row, scratch: &Path) -> Result<String> {
    let body = scratch.join("body");
    let _ = fs::remove_file(&body);
    let out = std::process::Command::new("curl")
        .args(["--silent", "--show-error", "--proto", "=http,https"])
        .args(["--max-time", &timeout.to_string()])
        .args(["--max-filesize", &C3_LIMIT.to_string()])
        .args(["--write-out", "%{http_code}", "--output"])
        .arg(&body)
        .arg(format!("{endpoint}/{key}"))
        .output()
        .map_err(|err| invalid(format!("cannot run curl: {err}")))?;
    match out.status.code() {
        Some(0) => {}
        // curl stops at --max-filesize, so the object cannot match.
        Some(63) => return Ok("mismatch".into()),
        _ => return Ok("unreachable".into()),
    }
    Ok(match String::from_utf8_lossy(&out.stdout).trim() {
        "200" => {
            let bytes = fs::read(&body)?;
            if bytes.len() as u64 == row.bytes && covalence_lib_cid::Blake3::of(&bytes) == row.cid {
                "published".into()
            } else {
                "mismatch".into()
            }
        }
        "404" => "missing".into(),
        code => format!("http-{code}"),
    })
}

pub(super) fn publish_verify(options: &PublishVerify) -> Result<()> {
    let output = options.output;
    let (root, revision, packs) = manifest_packs(output)?;
    let text = fs::read_to_string(options.tsv)?;
    let mut lines = text.lines();
    if lines.next() != Some(TSV_HEADER) {
        return Err(invalid("expected the publish-dry-run TSV header").into());
    }
    let mut rows = Vec::new();
    let mut keys = BTreeSet::new();
    let mut listed = BTreeSet::new();
    let mut manifests = 0;
    for (line, row) in lines.enumerate() {
        let line = line + 2;
        let fail = |what: &str| invalid(format!("r2.tsv line {line}: {what}"));
        let [path, key, url, bytes, cid] = row.split('\t').collect::<Vec<_>>()[..] else {
            return Err(fail("expected 5 tab-separated fields").into());
        };
        let cid: covalence_lib_cid::Blake3 = cid
            .parse()
            .map_err(|_| fail("raw_cid is not a raw BLAKE3 CID"))?;
        if key != r2_key(cid.digest()) {
            return Err(fail("r2_key does not match raw_cid").into());
        }
        if url != format!("{PUBLIC_ENDPOINT}/{key}")
            && url != format!("{LEGACY_PUBLIC_ENDPOINT}/{key}")
        {
            return Err(fail("url does not match r2_key").into());
        }
        let bytes: u64 = bytes.parse().map_err(|_| fail("invalid byte count"))?;
        if bytes > C3_LIMIT {
            return Err(fail("object exceeds the C3 32 MiB limit").into());
        }
        if !keys.insert(key.to_owned()) {
            return Err(fail("duplicate r2_key").into());
        }
        let path = Path::new(path);
        let manifest = path.file_name() == Some(MANIFEST.as_ref());
        let local = if manifest {
            manifests += 1;
            output.join(MANIFEST)
        } else {
            let name = cid.to_string();
            if path.file_name() != Some(name.as_ref())
                || path.parent().and_then(Path::file_name) != Some(PACKS.as_ref())
            {
                return Err(fail("path is neither manifest.car nor packs/<raw_cid>").into());
            }
            listed.insert(Cid::from(cid));
            output.join(PACKS).join(name)
        };
        let size = fs::metadata(&local)?.len();
        if size != bytes || size > C3_LIMIT {
            return Err(fail("local object size differs or exceeds 32 MiB").into());
        }
        if covalence_lib_cid::Blake3::of(&fs::read(&local)?) != cid {
            return Err(fail("local object does not hash to raw_cid").into());
        }
        rows.push(Row {
            key: key.to_owned(),
            cid,
            manifest,
            bytes,
            remote: None,
        });
    }
    if manifests != 1 {
        return Err(invalid("r2.tsv must list manifest.car exactly once").into());
    }
    if listed != packs {
        return Err(invalid("r2.tsv packs differ from those linked by manifest.car").into());
    }
    rows.sort_by(|a, b| a.key.cmp(&b.key));

    let endpoint = options.endpoint.map(|e| e.trim_end_matches('/'));
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    if let Some(endpoint) = endpoint {
        let scratch = tempfile::tempdir()?;
        for row in &mut rows {
            let status = fetch(endpoint, &row.key, options.timeout, row, scratch.path())?;
            *counts.entry(status.clone()).or_default() += 1;
            row.remote = Some(status);
        }
    }

    let manifest = rows.iter().find(|row| row.manifest).expect("one manifest");
    let mut json = String::from("{\n");
    json += &format!("  \"schema\": {},\n", json_string(REPORT));
    json += &format!("  \"root\": \"{root}\",\n");
    json += &format!("  \"upstream_sha\": \"{revision}\",\n");
    json += &format!(
        "  \"manifest\": {{\"raw_cid\": \"{}\", \"r2_key\": \"{}\", \"bytes\": {}}},\n",
        manifest.cid, manifest.key, manifest.bytes
    );
    json += &format!("  \"limit_bytes\": {C3_LIMIT},\n");
    json += &format!("  \"objects\": {},\n", rows.len());
    json += &format!("  \"packs\": {},\n", packs.len());
    json += &format!(
        "  \"total_bytes\": {},\n",
        rows.iter().map(|row| row.bytes).sum::<u64>()
    );
    json += &format!(
        "  \"max_object_bytes\": {},\n",
        rows.iter().map(|row| row.bytes).max().unwrap_or(0)
    );
    json += "  \"local\": \"verified\",\n";
    match endpoint {
        None => json += "  \"online\": null,\n",
        Some(endpoint) => {
            let status = counts
                .iter()
                .map(|(status, n)| format!("{}: {n}", json_string(status)))
                .collect::<Vec<_>>()
                .join(", ");
            json += &format!(
                "  \"online\": {{\"endpoint\": {}, \"status\": {{{status}}}}},\n",
                json_string(endpoint)
            );
        }
    }
    json += "  \"objects_by_key\": [";
    for (i, row) in rows.iter().enumerate() {
        json += if i == 0 { "\n" } else { ",\n" };
        json += &format!(
            "    {{\"r2_key\": \"{}\", \"raw_cid\": \"{}\", \"kind\": \"{}\", \"bytes\": {}, \"remote\": {}}}",
            row.key,
            row.cid,
            if row.manifest { "manifest" } else { "pack" },
            row.bytes,
            row.remote.as_deref().map_or("null".into(), json_string)
        );
    }
    json += "\n  ]\n}\n";
    print!("{json}");

    let bad = |status: &str| match status {
        "published" => false,
        "missing" => options.require_published,
        _ => true,
    };
    let failed: usize = counts
        .iter()
        .filter(|(status, _)| bad(status))
        .map(|(_, n)| n)
        .sum();
    if failed != 0 {
        return Err(invalid(format!("{failed} objects failed online verification")).into());
    }
    Ok(())
}

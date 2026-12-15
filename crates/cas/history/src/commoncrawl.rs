//! Index WARC responses and revisits against their compressed Common Crawl CDXJ rows.

use std::collections::BTreeMap;

use covalence_lib_cid::Codec;
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use sha1::{Digest, Sha1};

use crate::{Compression, Error, Link, Manifest, Projection, Result, Store};
use crate::{block, get, inflate, invalid, map, put, timestamp};

/// Identify a compressed WARC range by its matching CDXJ row.
pub struct CommonCrawl<'a> {
    /// One compressed CDXJ member.
    pub cdx: &'a [u8],
    /// Zero-based line in the decompressed member.
    pub line: u64,
    /// WARC file containing the member.
    pub filename: &'a str,
    /// Compressed byte offset in the WARC file.
    pub offset: u64,
}

fn check_filename(name: &str) -> Result<()> {
    let bad = || invalid("expected complete crawl-data WARC range");
    let name = name.strip_prefix("crawl-data/CC-MAIN-").ok_or_else(bad)?;
    let (date, name) = name.split_once("/segments/").ok_or_else(bad)?;
    let (segment, file) = name.split_once("/warc/").ok_or_else(bad)?;
    let file = file.strip_suffix(".warc.gz").ok_or_else(bad)?;
    let date = date.as_bytes();
    if date.len() != 7
        || date[4] != b'-'
        || !date[..4].iter().chain(&date[5..]).all(u8::is_ascii_digit)
        || segment.is_empty()
        || !segment.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || file.is_empty()
        || !file.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(bad());
    }
    Ok(())
}

pub(crate) fn validate(schema: &str, d: &Projection) -> Result<()> {
    d.check_roots(&[("captures", Codec::Drisl), ("cdx", Codec::Raw)])?;
    d.check_cursor(&["boundary", "filename", "offset", "length", "line", "utc"])?;
    if schema != CommonCrawl::INPUT_SCHEMA || d.text("boundary")? != CommonCrawl::BOUNDARY {
        return Err(invalid("invalid Common Crawl projection"));
    }
    check_filename(d.text("filename")?)?;
    d.count("line")?;
    d.count("offset")?;
    if d.count("length")? == 0 {
        return Err(invalid("empty range"));
    }
    timestamp(d.text("utc")?)
}

fn cdx_line(mut bytes: &[u8], index: u64) -> Result<&[u8]> {
    for n in 0..=index {
        if bytes.is_empty() {
            break;
        }
        let len = bytes
            .iter()
            .position(|b| matches!(b, b'\r' | b'\n'))
            .unwrap_or(bytes.len());
        let (line, rest) = bytes.split_at(len);
        if n == index {
            return Ok(line);
        }
        bytes = rest
            .strip_prefix(b"\r\n")
            .or_else(|| rest.get(1..))
            .unwrap_or_default();
    }
    Err(Error::Index { index })
}

fn headers(bytes: &[u8]) -> Result<BTreeMap<String, &str>> {
    let mut lines = std::str::from_utf8(bytes).map_err(invalid)?.split("\r\n");
    if !matches!(lines.next(), Some("WARC/1.0" | "WARC/1.1")) {
        return Err(invalid("invalid WARC framing"));
    }
    let mut headers = BTreeMap::new();
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| invalid("invalid WARC header"))?;
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || headers
                .insert(name.to_ascii_lowercase(), value.trim_matches([' ', '\t']))
                .is_some()
        {
            return Err(invalid("invalid or duplicate WARC header"));
        }
    }
    Ok(headers)
}

fn split_body(bytes: &[u8]) -> Result<(&[u8], &[u8])> {
    let end = bytes
        .windows(4)
        .position(|x| x == b"\r\n\r\n")
        .ok_or_else(|| invalid("missing header terminator"))?;
    Ok((&bytes[..end], &bytes[end + 4..]))
}

fn digest(data: &[u8]) -> String {
    format!("sha1:{}", data_encoding::BASE32.encode(&Sha1::digest(data)))
}

impl CommonCrawl<'_> {
    /// Accepted input profile.
    pub const INPUT_SCHEMA: &'static str = "commoncrawl.cdxj+warc-response-revisit/1";
    /// Identifier for the capture index and cursor.
    pub const TRANSLATION: &'static str = "commoncrawl.capture/v1";
    const BOUNDARY: &'static str = "end-of-member";
}

impl crate::Adapter for CommonCrawl<'_> {
    fn input_schema(&self) -> &str {
        Self::INPUT_SCHEMA
    }

    fn translation(&self) -> &str {
        Self::TRANSLATION
    }

    /// Check the CDXJ row, WARC framing and SHA-1 digests before storing the index.
    fn derive(&self, store: &Store, data: &[u8]) -> Result<Projection> {
        check_filename(self.filename)?;
        let cdx = inflate(self.cdx, Compression::Gzip)?;
        let mut fields = cdx_line(&cdx, self.line)?.splitn(3, |b| *b == b' ');
        let (_, Some(time), Some(json)) = (fields.next(), fields.next(), fields.next()) else {
            return Err(invalid("invalid CDXJ row"));
        };
        let row: serde_json::Value = serde_json::from_slice(json).map_err(invalid)?;
        let field = |name: &str| {
            row.get(name)
                .ok_or_else(|| Error::Key { key: name.into() })?
                .as_str()
                .ok_or_else(|| invalid("expected a string in CDXJ row"))
        };
        let record = inflate(data, Compression::Gzip)?;
        let (header, body) = split_body(&record)?;
        let h = headers(header)?;
        let required = |name: &str| {
            h.get(name)
                .copied()
                .ok_or_else(|| Error::Key { key: name.into() })
        };
        let length = required("content-length")?;
        let body = body
            .strip_suffix(b"\r\n\r\n")
            .ok_or_else(|| invalid("invalid WARC framing"))?;
        if !length.bytes().all(|b| b.is_ascii_digit()) || length.parse::<usize>() != Ok(body.len())
        {
            return Err(invalid("invalid WARC framing"));
        }
        let utc = required("warc-date")?;
        timestamp(utc)?;
        let url = required("warc-target-uri")?;
        let kind = required("warc-type")?;
        let id = required("warc-record-id")?;
        let checksum = required("warc-payload-digest")?;
        if field("filename")? != self.filename
            || field("offset")? != self.offset.to_string()
            || field("length")? != data.len().to_string()
            || field("url")? != url
            || !utc
                .bytes()
                .filter(u8::is_ascii_digit)
                .eq(time.iter().copied())
            || checksum.strip_prefix("sha1:") != Some(field("digest")?)
        {
            return Err(invalid("CDX does not describe this range/record"));
        }
        if digest(body) != required("warc-block-digest")? {
            return Err(invalid("wrong WARC block digest"));
        }
        let payload = match kind {
            "response" => {
                let (http, payload) = split_body(body)?;
                if !http.starts_with(b"HTTP/") || digest(payload) != checksum {
                    return Err(invalid("unsupported HTTP framing or wrong payload digest"));
                }
                Some(payload)
            }
            "revisit" => None,
            _ => return Err(invalid("expected WARC response or revisit")),
        };
        if let Some(date) = h.get("warc-refers-to-date") {
            timestamp(date)?;
        }
        let optional = |name: &str| {
            h.get(name)
                .map_or(Value::Null, |s| Value::String((*s).into()))
        };
        let value = Value::List(vec![
            Value::String(utc.into()),
            Value::String(kind.into()),
            Value::String(id.into()),
            Value::String(checksum.into()),
            Value::Link(put(store, &record)?),
            match payload {
                Some(bytes) => Value::Link(put(store, bytes)?),
                None => Value::Null,
            },
            optional("warc-refers-to"),
            optional("warc-refers-to-target-uri"),
            optional("warc-refers-to-date"),
        ]);
        let captures = map(store, vec![(Bytes::copy_from_slice(url.as_bytes()), value)])?;
        Ok(Projection {
            roots: [
                ("captures".into(), captures.to_string()),
                ("cdx".into(), put(store, self.cdx)?.to_string()),
            ]
            .into(),
            cursor: serde_json::json!({
                "boundary":Self::BOUNDARY, "filename":self.filename, "offset":self.offset,
                "length":data.len(), "line":self.line, "utc":utc,
            }),
        })
    }
}

/// An exact decompressed WARC record and its response payload when known.
pub struct Capture {
    /// Whole-second UTC capture time.
    pub utc: String,
    /// Original WARC record identifier.
    pub record_id: String,
    /// Complete decompressed record including its terminator.
    pub record: Bytes,
    /// Response, resolved revisit or unresolved revisit.
    pub state: &'static str,
    /// Entity bytes or None for an unresolved revisit.
    pub payload: Option<Bytes>,
}

struct Entry {
    utc: String,
    id: String,
    digest: String,
    raw: Link,
    payload: Option<Link>,
    ref_id: Option<String>,
    ref_url: Option<String>,
    ref_time: Option<String>,
}

impl Entry {
    fn read(store: &Store, root: Link, url: &str) -> Result<Option<Self>> {
        use Value::{Link, List, Null, String as Text};
        let bad = || invalid("invalid capture row");
        let Some(value) = get(store, root, url.as_bytes())? else {
            return Ok(None);
        };
        let List(items) = value else {
            return Err(bad());
        };
        let fields: [Value; 9] = items.try_into().map_err(|_| bad())?;
        let [
            Text(utc),
            Text(kind),
            Text(id),
            Text(digest),
            Link(raw),
            payload,
            rid,
            url,
            time,
        ] = fields
        else {
            return Err(bad());
        };
        let payload = match (kind.as_str(), payload) {
            ("response", Link(cid)) => Some(cid),
            ("revisit", Null) => None,
            _ => return Err(bad()),
        };
        let optional = |v| match v {
            Null => Ok(None),
            Text(s) => Ok((!s.is_empty()).then_some(s)),
            _ => Err(bad()),
        };
        Ok(Some(Self {
            utc,
            id,
            digest,
            raw,
            payload,
            ref_id: optional(rid)?,
            ref_url: optional(url)?,
            ref_time: optional(time)?,
        }))
    }

    fn resolves_to(&self, target: &Self) -> bool {
        target.payload.is_some()
            && self.digest == target.digest
            && (self.ref_id.is_some() || (self.ref_url.is_some() && self.ref_time.is_some()))
            && self.ref_id.as_ref().is_none_or(|id| id == &target.id)
            && self.ref_time.as_ref().is_none_or(|utc| utc == &target.utc)
    }
}

/// Look up the latest exact URL at or before UTC across already verified manifests.
///
/// The larger record identifier breaks a time tie. A revisit only borrows bytes
/// from a retained response matching its reference and payload digest.
pub fn lookup(
    store: &Store,
    manifests: &[Manifest],
    url: &str,
    utc: &str,
) -> Result<Option<Capture>> {
    timestamp(utc)?;
    let mut selected: Option<Entry> = None;
    for manifest in manifests {
        manifest.check(CommonCrawl::TRANSLATION)?;
        if let Some(entry) = Entry::read(store, manifest.derived.root("captures")?, url)?
            && entry.utc.as_str() <= utc
            && selected
                .as_ref()
                .is_none_or(|old| (&entry.utc, &entry.id) > (&old.utc, &old.id))
        {
            selected = Some(entry);
        }
    }
    let Some(entry) = selected else {
        return Ok(None);
    };
    let mut payload = entry.payload;
    let mut state = "response";
    if payload.is_none() {
        state = "unresolved-revisit";
        let target = entry.ref_url.as_deref().unwrap_or(url);
        for manifest in manifests {
            if let Some(response) = Entry::read(store, manifest.derived.root("captures")?, target)?
                && entry.resolves_to(&response)
            {
                payload = response.payload;
                state = "resolved-revisit";
                break;
            }
        }
    }
    Ok(Some(Capture {
        utc: entry.utc,
        record_id: entry.id,
        record: block(store, entry.raw)?,
        state,
        payload: payload.map(|id| block(store, id)).transpose()?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdx_lines_count_crlf_once_and_exclude_the_final_terminator() {
        let data = b"one\r\ntwo\rthree\n";
        assert_eq!(cdx_line(data, 1).unwrap(), b"two");
        assert_eq!(cdx_line(data, 2).unwrap(), b"three");
        assert!(matches!(cdx_line(data, 3), Err(Error::Index { index: 3 })));
    }

    #[test]
    fn warc_header_names_are_unique_without_regard_to_case() {
        assert!(headers(b"WARC/1.1\r\nContent-Length: 3\r\ncontent-length: 3").is_err());
        let fields = headers(b"WARC/1.1\r\nWARC-Target-Uri: https://example.org/").unwrap();
        assert_eq!(fields["warc-target-uri"], "https://example.org/");
    }
}

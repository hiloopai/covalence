//! Bounded, paginated inventories using the same signed transport as reads.

use std::time::SystemTime;

use aws_smithy_types::date_time::{DateTime, Format};
use covalence_lib_error::snafu::ResultExt;
use instant_xml::FromXml;
use rusty_s3::{Credentials, S3Action};
use url::Url;

use crate::{
    EXPIRY, Error, ListingXmlSnafu, RETRIES, S3Kv, body, status_error, timeout, valid_key,
    versioned::{self, MAX_LISTING},
};

/// The S3 operation named in async transport errors.
const OPERATION: &str = "ListObjectsV2";
/// The most objects S3 returns in one page.
const MAX_KEYS: u16 = 1000;

/// One object's key, stored size and modification time, without its value.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObjectInfo {
    /// The key relative to the store's configured prefix.
    pub key: String,
    /// The object's size in bytes.
    pub size: u64,
    /// When the object was last written, from the listing's `LastModified`,
    /// or `None` if the server sent none.
    pub last_modified: Option<SystemTime>,
}

/// Up to 1,000 objects from a listing, with an optional next-page token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListPage {
    /// The objects in this page, without a guaranteed order.
    pub objects: Vec<ObjectInfo>,
    /// An opaque token to pass to the next call; `None` ends the listing.
    ///
    /// It is set exactly when S3 reports the page as truncated.
    pub next: Option<String>,
}

/// Where a listing page starts and how many objects it may hold.
///
/// The default lists from the start of the prefix, up to 1,000 objects.
///
/// ```
/// use covalence_kv_s3::ListOptions;
///
/// let options = ListOptions {
///     start_after: Some("a/0999"),
///     max_keys: Some(100),
///     ..ListOptions::default()
/// };
/// assert_eq!(options.continuation, None);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListOptions<'a> {
    /// A token from [`ListPage::next`], continuing the listing it came from.
    /// Must not be empty.
    pub continuation: Option<&'a str>,
    /// List only keys that sort after this one in UTF-8 byte order. It is
    /// relative to the store, like the prefix, but need not be a valid key
    /// or start with the prefix. Must not be empty.
    pub start_after: Option<&'a str>,
    /// The most objects in the page, 1 to 1,000. `None` asks for 1,000.
    /// S3 may return fewer, even with more to list.
    pub max_keys: Option<u16>,
}

/// A checked listing request, with names relative to the bucket.
struct Request<'a> {
    prefix: String,
    start_after: Option<String>,
    continuation: Option<&'a str>,
    max_keys: u16,
}

const NS: &str = "http://s3.amazonaws.com/doc/2006-03-01/";

#[derive(FromXml)]
#[xml(rename = "ListBucketResult", ns(NS))]
struct Reply {
    #[xml(rename = "Prefix")]
    prefix: String,
    #[xml(rename = "IsTruncated")]
    truncated: bool,
    #[xml(rename = "NextContinuationToken")]
    next: Option<String>,
    #[xml(rename = "EncodingType")]
    encoding: Option<String>,
    contents: Vec<Object>,
}

#[derive(FromXml)]
#[xml(rename = "Contents", ns(NS))]
struct Object {
    #[xml(rename = "Key")]
    key: String,
    #[xml(rename = "Size")]
    size: u64,
    #[xml(rename = "LastModified")]
    last_modified: Option<String>,
}

fn invalid(reason: &'static str) -> Error {
    Error::Listing { reason }
}

fn decode(value: &str, encoded: bool) -> Result<String, Error> {
    if encoded {
        percent_encoding::percent_decode_str(value)
            .decode_utf8()
            .map(|s| s.into_owned())
            .map_err(|_| invalid("a percent-encoded key is not UTF-8"))
    } else {
        Ok(value.to_owned())
    }
}

/// An RFC 3339 timestamp, such as `2026-12-01T12:34:56.789Z`.
fn timestamp(value: &str) -> Result<SystemTime, Error> {
    DateTime::from_str(value, Format::DateTimeWithOffset)
        .ok()
        .and_then(|time| SystemTime::try_from(time).ok())
        .ok_or_else(|| invalid("invalid LastModified timestamp"))
}

impl S3Kv {
    /// List a page of keys starting with `prefix`, relative to this store.
    ///
    /// The same as [`S3Kv::list_with`] with only a continuation token set.
    pub fn list(&self, prefix: &str, continuation: Option<&str>) -> Result<ListPage, Error> {
        self.list_with(
            prefix,
            &ListOptions {
                continuation,
                ..ListOptions::default()
            },
        )
    }

    /// List a page of keys starting with `prefix`, relative to this store,
    /// as `options` direct, blocking until S3 answers.
    ///
    /// An empty prefix lists the store. A nonempty prefix follows the store's
    /// key rules, with an optional final `/`. Pass the returned token to read
    /// another page. Callers must detect cycles across multiple tokens.
    ///
    /// Each response is limited to 8 MiB. Keys are requested URL-encoded and
    /// returned decoded. Listings across pages are not a snapshot of
    /// concurrent writes. These fail before a request is sent:
    ///
    /// - an invalid prefix, with [`Error::Key`];
    /// - an empty continuation token, with [`Error::Listing`];
    /// - an empty `start_after`, or `max_keys` outside 1 to 1,000, with
    ///   [`Error::Argument`].
    ///
    /// A response fails with [`Error::Listing`] or [`Error::ListingXml`]
    /// instead of returning a partial inventory when it:
    ///
    /// - echoes a different prefix, or holds more than `max_keys` objects;
    /// - holds a key outside the prefix or the store, a key that is not a
    ///   valid store key, or with `start_after` and no continuation token, a
    ///   key that does not sort after it;
    /// - is truncated without a new continuation token, or not truncated
    ///   with one;
    /// - has an unknown key encoding or a malformed `LastModified`.
    pub fn list_with(&self, prefix: &str, options: &ListOptions<'_>) -> Result<ListPage, Error> {
        let request = self.list_request(prefix, options)?;
        let credentials = self.credentials()?;
        let (status, bytes) = self.send(|| {
            body(
                &mut self
                    .agent
                    .get(self.list_url(&credentials, &request).as_str())
                    .call()?,
                MAX_LISTING,
                Vec::new(),
            )
        })?;
        if status != 200 {
            return Err(status_error(status, &bytes));
        }
        self.parse_page(&bytes, &request)
    }

    /// As [`S3Kv::list_with`], but waiting for S3 without blocking the
    /// thread.
    ///
    /// It must run inside a Tokio runtime with I/O and time enabled. A
    /// failure to connect or read the response is [`Error::Transport`],
    /// after the retries described on [`S3Kv`]. Each attempt may take 38
    /// seconds.
    pub async fn alist_with(
        &self,
        prefix: &str,
        options: &ListOptions<'_>,
    ) -> Result<ListPage, Error> {
        let request = self.list_request(prefix, options)?;
        let mut attempt = 0;
        loop {
            let credentials = self.credentials_async().await?;
            let url = self.list_url(&credentials, &request);
            let sent = self
                .list_client()?
                .get(url.as_str())
                .timeout(timeout(MAX_LISTING))
                .send()
                .await;
            let (result, retry) = match sent {
                Ok(response) if response.status().as_u16() == 200 => {
                    match versioned::read(response, MAX_LISTING, OPERATION).await {
                        Ok(bytes) => return self.parse_page(&bytes, &request),
                        Err(error) => {
                            let retry = matches!(error, Error::Transport { .. });
                            (error, retry)
                        }
                    }
                }
                Ok(response) => {
                    let status = response.status();
                    let retry = status.as_u16() == 429 || status.is_server_error();
                    (versioned::status_error(response).await, retry)
                }
                Err(error) => (
                    versioned::transport(OPERATION, &error),
                    !error.is_builder() && !error.is_redirect(),
                ),
            };
            if !retry || attempt == RETRIES {
                return Err(result);
            }
            tokio::time::sleep(std::time::Duration::from_millis(500 << attempt)).await;
            attempt += 1;
        }
    }

    /// The client for async listings, with this store's TLS roots.
    fn list_client(&self) -> Result<&reqwest::Client, Error> {
        if let Some(client) = self.list_http.get() {
            return Ok(client);
        }
        let client = crate::async_http::client(self.agent.config().tls_config())?;
        Ok(self.list_http.get_or_init(|| client))
    }

    /// Check `prefix` and `options`, before fetching credentials.
    fn list_request<'a>(
        &self,
        prefix: &str,
        options: &ListOptions<'a>,
    ) -> Result<Request<'a>, Error> {
        if !prefix.is_empty() && !valid_key(prefix.strip_suffix('/').unwrap_or(prefix)) {
            return Err(Error::Key {
                key: prefix.as_bytes().to_vec(),
            });
        }
        if options.continuation.is_some_and(str::is_empty) {
            return Err(invalid("empty continuation token"));
        }
        if options.start_after.is_some_and(str::is_empty) {
            return Err(Error::Argument {
                reason: "empty start_after",
            });
        }
        let max_keys = options.max_keys.unwrap_or(MAX_KEYS);
        if !(1..=MAX_KEYS).contains(&max_keys) {
            return Err(Error::Argument {
                reason: "max_keys must be 1 to 1000",
            });
        }
        Ok(Request {
            prefix: format!("{}{prefix}", self.prefix),
            start_after: options
                .start_after
                .map(|after| format!("{}{after}", self.prefix)),
            continuation: options.continuation,
            max_keys,
        })
    }

    /// A presigned `ListObjectsV2` URL for `request`, asking for URL-encoded
    /// keys.
    fn list_url(&self, credentials: &Credentials, request: &Request<'_>) -> Url {
        let mut action = self.bucket.list_objects_v2(Some(credentials));
        action.with_prefix(request.prefix.as_str());
        action.with_max_keys(usize::from(request.max_keys));
        if let Some(after) = &request.start_after {
            action.with_start_after(after.as_str());
        }
        if let Some(token) = request.continuation {
            action.with_continuation_token(token);
        }
        action.sign(EXPIRY)
    }

    fn parse_page(&self, bytes: &[u8], request: &Request<'_>) -> Result<ListPage, Error> {
        let xml = str::from_utf8(bytes).map_err(|_| invalid("XML is not UTF-8"))?;
        let reply: Reply = instant_xml::from_str(xml).context(ListingXmlSnafu)?;
        let encoded = match reply.encoding.as_deref() {
            Some("url") => true,
            None => false,
            _ => return Err(invalid("unsupported key encoding")),
        };
        let prefix = request.prefix.as_str();
        if decode(&reply.prefix, encoded)? != prefix
            || reply.contents.len() > usize::from(request.max_keys)
        {
            return Err(invalid("wrong prefix or too many objects"));
        }
        match (reply.truncated, reply.next.as_deref()) {
            (false, None) => {}
            (true, Some(next)) if !next.is_empty() && Some(next) != request.continuation => {}
            _ => return Err(invalid("inconsistent or repeated continuation token")),
        }
        let after = request
            .start_after
            .as_deref()
            .filter(|_| request.continuation.is_none());
        let objects = reply
            .contents
            .into_iter()
            .map(|object| {
                let key = decode(&object.key, encoded)?;
                if !key.starts_with(prefix) {
                    return Err(invalid("object outside requested prefix"));
                }
                if after.is_some_and(|after| key.as_str() <= after) {
                    return Err(invalid("object not after start_after"));
                }
                let key = key
                    .strip_prefix(&self.prefix)
                    .ok_or_else(|| invalid("object outside store"))?;
                if !valid_key(key) {
                    return Err(invalid("object is not a supported store key"));
                }
                Ok(ObjectInfo {
                    key: key.to_owned(),
                    size: object.size,
                    last_modified: object.last_modified.as_deref().map(timestamp).transpose()?,
                })
            })
            .collect::<Result<_, Error>>()?;
        Ok(ListPage {
            objects,
            next: reply.next,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, time::Duration};

    use super::*;

    /// A store under `s3://bucket/p/`, at an endpoint that is never contacted.
    fn store() -> S3Kv {
        let location = "s3://bucket/p".parse().unwrap();
        let credentials = Credentials::new("key", "secret");
        S3Kv::new("http://127.0.0.1:9", "us-east-1", location, credentials).unwrap()
    }

    /// The query parameters of the URL `options` list `prefix` with.
    fn query(prefix: &str, options: &ListOptions<'_>) -> BTreeMap<String, String> {
        let store = store();
        let request = store.list_request(prefix, options).unwrap();
        let url = store.list_url(&Credentials::new("key", "secret"), &request);
        assert_eq!(url.path(), "/bucket/");
        url.query_pairs()
            .filter(|(name, _)| !name.starts_with("X-Amz-"))
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect()
    }

    fn pairs(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|&(name, value)| (name.to_owned(), value.to_owned()))
            .collect()
    }

    #[test]
    fn default_query_lists_a_full_page_of_url_encoded_keys() {
        let expected = [
            ("encoding-type", "url"),
            ("list-type", "2"),
            ("max-keys", "1000"),
            ("prefix", "p/a/"),
        ];
        assert_eq!(query("a/", &ListOptions::default()), pairs(&expected));
        assert_eq!(query("", &ListOptions::default())["prefix"], "p/");
    }

    #[test]
    fn options_are_sent_under_the_store_prefix() {
        let options = ListOptions {
            continuation: Some("1/token+=="),
            start_after: Some("a/snow ☃%+"),
            max_keys: Some(7),
        };
        let expected = [
            ("continuation-token", "1/token+=="),
            ("encoding-type", "url"),
            ("list-type", "2"),
            ("max-keys", "7"),
            ("prefix", "p/a/"),
            ("start-after", "p/a/snow ☃%+"),
        ];
        assert_eq!(query("a/", &options), pairs(&expected));

        // SigV4 needs RFC 3986 encoding: no `+` for a space, and `/` escaped.
        let store = store();
        let request = store.list_request("a/", &options).unwrap();
        let url = store.list_url(&Credentials::new("key", "secret"), &request);
        let raw = url.query().unwrap();
        assert!(
            raw.contains("start-after=p%2Fa%2Fsnow%20%E2%98%83%25%2B"),
            "{raw}"
        );
        assert!(
            raw.contains("continuation-token=1%2Ftoken%2B%3D%3D"),
            "{raw}"
        );
    }

    #[test]
    fn invalid_options_fail_before_a_request() {
        let store = store();
        let argument = |options: ListOptions<'_>| match store.list_with("a/", &options).unwrap_err()
        {
            Error::Argument { reason } => reason,
            error => panic!("{error}"),
        };
        assert_eq!(
            argument(ListOptions {
                start_after: Some(""),
                ..ListOptions::default()
            }),
            "empty start_after"
        );
        for max_keys in [0, 1001, u16::MAX] {
            assert_eq!(
                argument(ListOptions {
                    max_keys: Some(max_keys),
                    ..ListOptions::default()
                }),
                "max_keys must be 1 to 1000"
            );
        }
        let empty = ListOptions {
            continuation: Some(""),
            ..ListOptions::default()
        };
        assert!(matches!(
            store.list_with("a/", &empty),
            Err(Error::Listing { .. })
        ));
        assert!(matches!(
            store.list("a/", Some("")),
            Err(Error::Listing { .. })
        ));
        for prefix in ["/a", "a//", "a/../b", "a//b/"] {
            assert!(matches!(
                store.list_with(prefix, &ListOptions::default()),
                Err(Error::Key { .. })
            ));
        }
        let async_error = pollster::block_on(store.alist_with("a/", &empty)).unwrap_err();
        assert!(matches!(async_error, Error::Listing { .. }));
        for max_keys in [1, 1000] {
            let options = ListOptions {
                max_keys: Some(max_keys),
                ..ListOptions::default()
            };
            assert!(store.list_request("a/", &options).is_ok());
        }
    }

    fn reply(body: &str) -> String {
        format!(r#"<ListBucketResult xmlns="{NS}">{body}</ListBucketResult>"#)
    }

    fn parse(options: &ListOptions<'_>, body: &str) -> Result<ListPage, Error> {
        let store = store();
        let request = store.list_request("a/", options).unwrap();
        store.parse_page(reply(body).as_bytes(), &request)
    }

    fn object(key: &str, size: u64, modified: Option<&str>) -> String {
        let modified = modified
            .map(|time| format!("<LastModified>{time}</LastModified>"))
            .unwrap_or_default();
        format!(
            "<Contents><Key>{key}</Key>{modified}<ETag>\"e\"</ETag><Size>{size}</Size><StorageClass>STANDARD</StorageClass></Contents>"
        )
    }

    #[test]
    fn pages_carry_keys_sizes_and_times() {
        let body = format!(
            "<Name>bucket</Name><Prefix>p%2Fa%2F</Prefix><KeyCount>4</KeyCount>\
             <MaxKeys>4</MaxKeys><EncodingType>url</EncodingType>\
             <IsTruncated>true</IsTruncated><NextContinuationToken>next/+=</NextContinuationToken>{}{}{}{}",
            object("p%2Fa%2Fplain", 3, Some("2026-12-01T12:34:56.789Z")),
            object(
                "p%2Fa%2Fsnow%20%E2%98%83%25%2B",
                0,
                Some("2026-12-01T12:34:56Z")
            ),
            object("p/a/unescaped", 5, Some("2026-12-01T13:34:56.5+01:00")),
            object("p%2Fa%2Fundated", u64::MAX, None),
        );
        let page = parse(
            &ListOptions {
                max_keys: Some(4),
                ..ListOptions::default()
            },
            &body,
        )
        .unwrap();
        let at = |seconds, nanos| SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos);
        let expected = [
            ("a/plain", 3, Some(at(1_796_128_496, 789_000_000))),
            ("a/snow ☃%+", 0, Some(at(1_796_128_496, 0))),
            ("a/unescaped", 5, Some(at(1_796_128_496, 500_000_000))),
            ("a/undated", u64::MAX, None),
        ]
        .map(|(key, size, last_modified)| ObjectInfo {
            key: key.to_owned(),
            size,
            last_modified,
        });
        assert_eq!(page.objects, expected);
        assert_eq!(page.next.as_deref(), Some("next/+="));
    }

    #[test]
    fn unencoded_pages_keep_keys_verbatim() {
        let body = format!(
            "<Prefix>p/a/</Prefix><IsTruncated>false</IsTruncated>{}",
            object("p/a/100%25", 1, Some("1970-01-01T00:00:00.000Z")),
        );
        let page = parse(&ListOptions::default(), &body).unwrap();
        assert_eq!(page.objects[0].key, "a/100%25");
        assert_eq!(page.objects[0].last_modified, Some(SystemTime::UNIX_EPOCH));
        assert_eq!(page.next, None);
    }

    #[test]
    fn malformed_pages_fail() {
        let page = |objects: &str| {
            format!(
                "<Prefix>p%2Fa%2F</Prefix><EncodingType>url</EncodingType>\
                 <IsTruncated>false</IsTruncated>{objects}"
            )
        };
        let after = ListOptions {
            start_after: Some("a/m"),
            max_keys: Some(2),
            ..ListOptions::default()
        };
        let continued = ListOptions {
            continuation: Some("token"),
            ..after
        };
        let timestamp = "invalid LastModified timestamp";
        let early = "object not after start_after";
        let token = "inconsistent or repeated continuation token";
        let three = [
            object("p/a/x", 1, None),
            object("p/a/y", 1, None),
            object("p/a/z", 1, None),
        ];
        let next = "<NextContinuationToken>n</NextContinuationToken><IsTruncated>false";
        for (options, body, reason) in [
            // Timestamps must be RFC 3339.
            (
                after,
                page(&object("p/a/x", 1, Some("yesterday"))),
                timestamp,
            ),
            (
                after,
                page(&object("p/a/x", 1, Some("2026-12-01"))),
                timestamp,
            ),
            (
                after,
                page(&object("p/a/x", 1, Some("Tue, 01 Dec 2026 12:34:56 GMT"))),
                timestamp,
            ),
            (after, page(&object("p/a/x", 1, Some(""))), timestamp),
            (
                after,
                page(&three.concat()),
                "wrong prefix or too many objects",
            ),
            // Keys at or before `start_after`, unless continuing.
            (after, page(&object("p/a/m", 1, None)), early),
            (after, page(&object("p/a/a", 1, None)), early),
            (
                continued,
                page(&object("p/a/%FF", 1, None)),
                "a percent-encoded key is not UTF-8",
            ),
            (
                continued,
                page(&object("p/a//x", 1, None)),
                "object is not a supported store key",
            ),
            (
                continued,
                page(&object("p/b/x", 1, None)),
                "object outside requested prefix",
            ),
            (
                continued,
                page("").replace("url", "base64"),
                "unsupported key encoding",
            ),
            (
                continued,
                page("").replace("<IsTruncated>false", next),
                token,
            ),
            (continued, page("").replace("false", "true"), token),
        ] {
            match parse(&options, &body) {
                Err(Error::Listing { reason: actual }) => assert_eq!(actual, reason, "{body}"),
                result => panic!("{body}: {result:?}"),
            }
        }
        // The same key passes once continuing, and with no `start_after`.
        assert!(parse(&continued, &page(&object("p/a/a", 1, None))).is_ok());
        assert!(parse(&ListOptions::default(), &page(&object("p/a/m", 1, None))).is_ok());
    }

    #[test]
    fn async_listing_is_send() {
        fn send<T: Send>(_: T) {}
        let store = store();
        send(store.alist_with("", &ListOptions::default()));
    }
}

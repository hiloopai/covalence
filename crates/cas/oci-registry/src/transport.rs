use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime},
};

use ureq::{
    Agent, Body,
    http::{HeaderMap, Method, Request, Response, StatusCode},
    unversioned::transport::DefaultConnector,
};
use url::Url;

use crate::{
    Credential, Credentials, Error, RegistryConfig, RegistryReference,
    policy::{OutboundResolver, Realm, plain_url},
};

const MAX_REDIRECTS: usize = 5;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(15);
const TOKEN_BODY_LIMIT: u64 = 64 << 10;

pub(crate) const ACCEPT: &str = "application/vnd.oci.image.manifest.v1+json, application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.v2+json, application/vnd.docker.distribution.manifest.list.v2+json";

pub(crate) struct Transport {
    config: RegistryConfig,
    credentials: Arc<dyn Credentials>,
    client: Agent,
    outbound: Agent,
    tokens: Mutex<BTreeMap<TokenKey, CachedToken>>,
}

type TokenKey = (String, String, &'static str);
struct CachedToken {
    realm: Realm,
    token: String,
    expiry: Instant,
}

#[derive(Clone, Copy)]
pub(crate) enum Access {
    Pull,
    Push,
}

impl Access {
    fn scope(self) -> &'static str {
        match self {
            Self::Pull => "pull",
            Self::Push => "pull,push",
        }
    }
}

pub(crate) struct HttpRequest<'a> {
    pub method: Method,
    pub url: Url,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: &'a [u8],
}

impl Transport {
    pub(crate) fn new(config: RegistryConfig, credentials: Arc<dyn Credentials>) -> Self {
        let settings = || {
            Agent::config_builder()
                .max_redirects(0)
                .http_status_as_error(false)
                .timeout_global(Some(Duration::from_secs(300)))
                .timeout_connect(Some(Duration::from_secs(10)))
        };
        let outbound = Agent::with_parts(
            settings().proxy(None).build(),
            DefaultConnector::new(),
            OutboundResolver {
                allow_http_loopback: config.insecure_http,
            },
        );
        Self {
            client: settings().build().new_agent(),
            outbound,
            config,
            credentials,
            tokens: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn url(&self, reference: &RegistryReference, path: &str) -> Result<Url, Error> {
        let scheme = if self.config.insecure_http {
            "http"
        } else {
            "https"
        };
        Url::parse(&format!("{scheme}://{}{path}", reference.api_host()))
            .map_err(|_| Error::Reference)
    }

    pub(crate) fn same_origin(
        &self,
        reference: &RegistryReference,
        base: &Url,
        location: &str,
    ) -> Result<Url, Error> {
        let url = base.join(location).map_err(|_| Error::UntrustedLocation)?;
        if !plain_url(&url) || url.origin() != self.url(reference, "/")?.origin() {
            return Err(Error::UntrustedLocation);
        }
        Ok(url)
    }

    fn cached_token(
        &self,
        reference: &RegistryReference,
        registry: &Url,
        key: &TokenKey,
        now: Instant,
    ) -> Result<Option<String>, Error> {
        Ok(self
            .tokens
            .lock()
            .map_err(|_| Error::Transport)?
            .get(key)
            .filter(|token| {
                token.expiry > now
                    && self
                        .config
                        .realm(
                            reference,
                            registry,
                            token.realm.url.as_str(),
                            token.realm.service.as_deref(),
                        )
                        .is_ok()
            })
            .map(|token| format!("Bearer {}", token.token)))
    }

    pub(crate) fn upload_location(
        &self,
        target: &RegistryReference,
        current: &Url,
        location: &str,
        prefix: &str,
    ) -> Result<Url, Error> {
        let url = self.same_origin(target, current, location)?;
        if !url.path().starts_with(prefix) || url.path() == prefix {
            return Err(Error::UntrustedLocation);
        }
        Ok(url)
    }

    pub(crate) fn request(
        &self,
        reference: &RegistryReference,
        request: HttpRequest<'_>,
        access: Access,
        blob_redirects: bool,
    ) -> Result<(Url, Response<Body>), Error> {
        let registry = self.url(reference, "/")?;
        if request.url.origin() != registry.origin() || !plain_url(&request.url) {
            return Err(Error::UntrustedLocation);
        }
        let key = token_key(reference, &registry, access);
        let cached = self.cached_token(reference, &registry, &key, Instant::now())?;
        // Resolve credentials lazily. Public reads need no credential helper.
        let mut response = self.send(&request, cached.as_deref())?;
        if response.status() == StatusCode::UNAUTHORIZED {
            self.tokens
                .lock()
                .map_err(|_| Error::Transport)?
                .remove(&key);
            let credential = self.credentials.get(reference.registry())?;
            let challenge = Challenge::parse(response.headers());
            drop(response);
            let authorization = match (challenge, credential) {
                (_, Some(Credential::Bearer(token))) => format!("Bearer {token}"),
                (Some(Challenge::Basic), Some(credential)) => {
                    credential.basic_header().ok_or(Error::Unauthorized)?
                }
                (Some(Challenge::Bearer { realm, service }), credential) => {
                    let token = self.exchange(
                        reference,
                        &registry,
                        &realm,
                        service.as_deref(),
                        access,
                        credential.as_ref(),
                    )?;
                    let header = format!("Bearer {}", token.token);
                    let mut tokens = self.tokens.lock().map_err(|_| Error::Transport)?;
                    if tokens.len() >= 256 {
                        tokens.retain(|_, value| value.expiry > Instant::now());
                        if tokens.len() >= 256 {
                            tokens.pop_first();
                        }
                    }
                    tokens.insert(key.clone(), token);
                    header
                }
                _ => return Err(Error::Unauthorized),
            };
            response = self.send(&request, Some(&authorization))?;
            if response.status() == StatusCode::UNAUTHORIZED {
                self.tokens
                    .lock()
                    .map_err(|_| Error::Transport)?
                    .remove(&key);
            }
        }
        if response.status().is_redirection() && blob_redirects {
            return self.follow(reference, request, response, false);
        }
        Ok((request.url, response))
    }

    pub(crate) fn external_blob(
        &self,
        reference: &RegistryReference,
        url: &str,
    ) -> Result<Response<Body>, Error> {
        let url = Url::parse(url).map_err(|_| Error::UntrustedLocation)?;
        if !plain_url(&url) || !self.config.descriptor(reference, &url) {
            return Err(Error::UntrustedLocation);
        }
        let request = HttpRequest {
            method: Method::GET,
            url,
            headers: &[],
            body: &[],
        };
        let response = self.send_via(&self.outbound, &request, None)?;
        self.follow(reference, request, response, true)
            .map(|(_, response)| response)
    }

    fn redirect_outbound(
        &self,
        reference: &RegistryReference,
        previous: &Url,
        next: &Url,
        already_outbound: bool,
    ) -> Result<bool, Error> {
        let cross_origin = next.origin() != previous.origin();
        if !plain_url(next)
            || previous.scheme() == "https" && next.scheme() != "https"
            || cross_origin && !self.config.redirect(reference, next)
        {
            return Err(Error::UntrustedLocation);
        }
        Ok(already_outbound || cross_origin)
    }

    fn follow(
        &self,
        reference: &RegistryReference,
        mut request: HttpRequest<'_>,
        mut response: Response<Body>,
        mut outbound: bool,
    ) -> Result<(Url, Response<Body>), Error> {
        for _ in 0..MAX_REDIRECTS {
            if !response.status().is_redirection() {
                return Ok((request.url, response));
            }
            let location =
                header(response.headers(), "location").ok_or(Error::UntrustedLocation)?;
            let next = request
                .url
                .join(location)
                .map_err(|_| Error::UntrustedLocation)?;
            outbound = self.redirect_outbound(reference, &request.url, &next, outbound)?;
            request.url = next;
            drop(response);
            let agent = if outbound {
                &self.outbound
            } else {
                &self.client
            };
            response = self.send_via(agent, &request, None)?;
        }
        if response.status().is_redirection() {
            return Err(Error::UntrustedLocation);
        }
        Ok((request.url, response))
    }

    fn exchange(
        &self,
        reference: &RegistryReference,
        registry: &Url,
        challenge: &str,
        service: Option<&str>,
        access: Access,
        credential: Option<&Credential>,
    ) -> Result<CachedToken, Error> {
        let binding = self.config.realm(reference, registry, challenge, service)?;
        let mut realm = binding.url.clone();
        {
            let mut query = realm.query_pairs_mut();
            if let Some(service) = &binding.service {
                query.append_pair("service", service);
            }
            query.append_pair(
                "scope",
                &format!("repository:{}:{}", reference.repository(), access.scope()),
            );
        }
        let request = HttpRequest {
            method: Method::GET,
            url: realm,
            headers: &[],
            body: &[],
        };
        let basic = credential.and_then(Credential::basic_header);
        let agent = if binding.url.origin() == registry.origin() {
            &self.client
        } else {
            &self.outbound
        };
        let response = self.send_via(agent, &request, basic.as_deref())?;
        expect(response.status(), &[StatusCode::OK], "token exchange")?;
        let document: serde_json::Value =
            serde_json::from_slice(&read_bounded(response.into_body(), TOKEN_BODY_LIMIT)?)
                .map_err(|_| Error::Protocol {
                    reason: "token JSON",
                })?;
        let token = document["token"]
            .as_str()
            .filter(|value| !value.is_empty())
            .or_else(|| {
                document["access_token"]
                    .as_str()
                    .filter(|value| !value.is_empty())
            })
            .ok_or(Error::Protocol {
                reason: "token missing",
            })?;
        let lifetime = document["expires_in"]
            .as_u64()
            .unwrap_or(60)
            .min(300)
            .saturating_sub(5);
        Ok(CachedToken {
            realm: binding,
            token: token.into(),
            expiry: Instant::now() + Duration::from_secs(lifetime),
        })
    }

    fn send(
        &self,
        request: &HttpRequest<'_>,
        authorization: Option<&str>,
    ) -> Result<Response<Body>, Error> {
        self.send_via(&self.client, request, authorization)
    }

    fn send_via(
        &self,
        agent: &Agent,
        request: &HttpRequest<'_>,
        authorization: Option<&str>,
    ) -> Result<Response<Body>, Error> {
        for attempt in 0..=2 {
            let mut builder = Request::builder()
                .method(request.method.clone())
                .uri(request.url.as_str())
                .header(
                    "user-agent",
                    concat!("covalence-oci/", env!("CARGO_PKG_VERSION")),
                )
                .header("accept-encoding", "identity");
            if let Some(authorization) = authorization {
                builder = builder.header("authorization", authorization);
            }
            for (name, value) in request.headers {
                builder = builder.header(*name, *value);
            }
            let request = builder.body(request.body).map_err(|_| Error::Protocol {
                reason: "invalid HTTP metadata",
            })?;
            let response = agent.run(request).map_err(|error| match error {
                ureq::Error::Io(source)
                    if source.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    Error::UntrustedLocation
                }
                _ => Error::Transport,
            })?;
            if response.status() != StatusCode::TOO_MANY_REQUESTS || attempt == 2 {
                return Ok(response);
            }
            let delay = header(response.headers(), "retry-after")
                .and_then(retry_after)
                .unwrap_or(Duration::from_secs(1));
            if delay > MAX_RETRY_DELAY {
                return Err(Error::RateLimited);
            }
            drop(response);
            thread::sleep(delay);
        }
        unreachable!()
    }
}

fn token_key(reference: &RegistryReference, registry: &Url, access: Access) -> TokenKey {
    (
        registry.origin().ascii_serialization(),
        reference.repository().to_string(),
        access.scope(),
    )
}

#[cfg(test)]
#[path = "origin_model.rs"]
mod origin_model;

fn retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    Some(
        httpdate::parse_http_date(value)
            .ok()?
            .duration_since(SystemTime::now())
            .unwrap_or_default(),
    )
}

pub(crate) fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

pub(crate) fn expect(
    status: StatusCode,
    allowed: &[StatusCode],
    operation: &'static str,
) -> Result<(), Error> {
    if allowed.contains(&status) {
        return Ok(());
    }
    Err(match status {
        StatusCode::UNAUTHORIZED => Error::Unauthorized,
        StatusCode::FORBIDDEN => Error::Denied,
        StatusCode::TOO_MANY_REQUESTS => Error::RateLimited,
        _ => Error::Status {
            status: status.as_u16(),
            operation,
        },
    })
}

pub(crate) fn read_bounded(body: Body, limit: u64) -> Result<Vec<u8>, Error> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    body.into_reader()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::Transport)?;
    if bytes.len() as u64 > limit {
        return Err(Error::Protocol {
            reason: "response body exceeds limit",
        });
    }
    Ok(bytes)
}

enum Challenge {
    Basic,
    Bearer {
        realm: String,
        service: Option<String>,
    },
}

impl Challenge {
    fn parse(headers: &HeaderMap) -> Option<Self> {
        let mut basic = false;
        for value in headers.get_all("www-authenticate") {
            let Ok(value) = value.to_str() else { continue };
            let (scheme, parameters) = value.split_once(' ').unwrap_or((value, ""));
            if scheme.eq_ignore_ascii_case("bearer") {
                let values = challenge_parameters(parameters);
                if let Some(realm) = values.get("realm") {
                    return Some(Self::Bearer {
                        realm: realm.clone(),
                        service: values.get("service").cloned(),
                    });
                }
            } else if scheme.eq_ignore_ascii_case("basic") {
                basic = true;
            }
        }
        basic.then_some(Self::Basic)
    }
}

fn challenge_parameters(mut text: &str) -> BTreeMap<&str, String> {
    let mut output = BTreeMap::new();
    while let Some((name, next)) = text.trim_start_matches([',', ' ']).split_once('=') {
        let next = next.trim_start();
        if let Some(quoted) = next.strip_prefix('"') {
            let mut value = String::new();
            let mut escape = false;
            let mut end = None;
            for (index, ch) in quoted.char_indices() {
                if escape {
                    value.push(ch);
                    escape = false;
                } else if ch == '\\' {
                    escape = true;
                } else if ch == '"' {
                    end = Some(index);
                    break;
                } else {
                    value.push(ch);
                }
            }
            let Some(end) = end else { break };
            output.insert(name.trim(), value);
            text = &quoted[end + 1..];
        } else {
            let (value, rest) = next.split_once(',').unwrap_or((next, ""));
            output.insert(name.trim(), value.trim().to_owned());
            text = rest;
        }
    }
    output
}

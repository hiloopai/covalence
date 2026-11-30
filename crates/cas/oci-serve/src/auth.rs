use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use covalence_lib_serde::{Deserialize, Serialize};
use covalence_oci_spec::Name;
use hmac::{Hmac, KeyInit, Mac};
use hyper::{HeaderMap, header::AUTHORIZATION};
use sha2::Sha256;

use crate::Error;

const HEADER: &[u8] = br#"{"alg":"HS256","typ":"JWT"}"#;

/// Credentials accepted by a private registry.
#[derive(Clone)]
pub enum Auth {
    /// Allow all actions on a loopback listener.
    Anonymous,
    /// Require a shared HTTP Basic login on a loopback listener.
    Basic(Basic),
    /// Require scoped fixture tokens.
    Bearer(TokenIssuer),
}

/// A shared HTTP Basic login.
#[derive(Clone)]
pub struct Basic(String);

impl Basic {
    /// Build a login from the configured username and password.
    pub fn new(username: &str, password: &str) -> Self {
        Self(format!(
            "Basic {}",
            STANDARD.encode(format!("{username}:{password}"))
        ))
    }

    fn matches(&self, headers: &HeaderMap) -> bool {
        // Compare MACs so comparison time does not disclose matching prefixes.
        let mut mac = Hmac::<Sha256>::new_from_slice(b"covalence registry login comparison")
            .expect("HMAC accepts any key length");
        mac.update(self.0.as_bytes());
        let expected = mac.finalize().into_bytes();
        let mut mac = Hmac::<Sha256>::new_from_slice(b"covalence registry login comparison")
            .expect("HMAC accepts any key length");
        let actual = authorization(headers);
        let Some((scheme, credentials)) = actual.split_once(' ') else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("Basic") {
            return false;
        }
        mac.update(b"Basic ");
        mac.update(credentials.as_bytes());
        mac.verify_slice(&expected).is_ok()
    }
}

/// Issue and verify short-lived, audience-bound HS256 fixture tokens.
#[derive(Clone)]
pub struct TokenIssuer {
    key: Vec<u8>,
    realm: String,
    service: String,
    login: Option<(Basic, Vec<String>)>,
}

#[derive(Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Claims {
    aud: String,
    exp: u64,
    scopes: Vec<String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl TokenIssuer {
    /// Configure a token key, challenge realm URL and service audience.
    ///
    /// The key must contain at least 32 bytes. Use a unique key for each
    /// fixture. The realm and service appear in HTTP response headers.
    pub fn new(key: &[u8], realm: &str, service: &str) -> Result<Self, Error> {
        let url = url::Url::parse(realm).map_err(|_| Error::Configuration)?;
        if key.len() < 32
            || service.is_empty()
            || !matches!(url.scheme(), "http" | "https")
            || [realm, service].iter().any(|value| {
                !value
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\\'))
            })
        {
            return Err(Error::Configuration);
        }
        Ok(Self {
            key: key.to_vec(),
            realm: realm.into(),
            service: service.into(),
            login: None,
        })
    }

    /// Enable the fixture's `/token` endpoint with a login and fixed grants.
    ///
    /// The endpoint can issue only the requested actions present in these
    /// grants. Each grant uses `repository:<name>:<actions>`.
    pub fn with_login(mut self, login: Basic, grants: Vec<String>) -> Result<Self, Error> {
        if !grants.iter().all(|grant| scope(grant).is_some()) {
            return Err(Error::Configuration);
        }
        self.login = Some((login, grants));
        Ok(self)
    }

    /// Issue a token with explicit repository scopes and lifetime.
    pub fn issue(&self, scopes: &[String], lifetime: Duration) -> Result<String, Error> {
        if !scopes.iter().all(|grant| scope(grant).is_some()) {
            return Err(Error::Configuration);
        }
        let claims = Claims {
            aud: self.service.clone(),
            exp: now().saturating_add(lifetime.as_secs()),
            scopes: scopes.to_vec(),
        };
        let claims = serde_json::to_vec(&claims).expect("serializable token claims");
        let data = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(HEADER),
            URL_SAFE_NO_PAD.encode(claims)
        );
        let mut mac = self.mac();
        mac.update(data.as_bytes());
        Ok(format!(
            "{data}.{}",
            URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
        ))
    }

    fn mac(&self) -> Hmac<Sha256> {
        Hmac::new_from_slice(&self.key).expect("HMAC accepts any key length")
    }

    fn verify(&self, token: &str) -> Option<Claims> {
        let (data, signature) = token.rsplit_once('.')?;
        let (header, payload) = data.split_once('.')?;
        if URL_SAFE_NO_PAD.decode(header).ok()? != HEADER {
            return None;
        }
        let mut mac = self.mac();
        mac.update(data.as_bytes());
        mac.verify_slice(&URL_SAFE_NO_PAD.decode(signature).ok()?)
            .ok()?;
        let claims: Claims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
        (claims.aud == self.service && claims.exp > now()).then_some(claims)
    }

    pub(crate) fn exchange(&self, headers: &HeaderMap, requested: &[String]) -> Option<String> {
        let (login, grants) = self.login.as_ref()?;
        if !login.matches(headers) {
            return None;
        }
        let scopes: Vec<_> = requested
            .iter()
            .flat_map(|value| value.split_ascii_whitespace())
            .filter_map(scope)
            .filter_map(|(repo, actions)| {
                let actions = actions
                    .filter(|action| permits(grants, repo, action))
                    .collect::<Vec<_>>()
                    .join(",");
                (!actions.is_empty()).then(|| format!("repository:{repo}:{actions}"))
            })
            .collect();
        self.issue(&scopes, Duration::from_secs(300)).ok()
    }
}

fn scope(text: &str) -> Option<(&str, impl Iterator<Item = &str>)> {
    let (repository, actions) = text.strip_prefix("repository:")?.split_once(':')?;
    repository.parse::<Name>().ok()?;
    let actions = actions.split(',');
    actions
        .clone()
        .all(|action| matches!(action, "pull" | "push" | "delete"))
        .then_some((repository, actions))
}

fn permits(scopes: &[String], repository: &str, action: &str) -> bool {
    scopes
        .iter()
        .filter_map(|value| scope(value))
        .any(|(name, mut actions)| name == repository && actions.any(|grant| grant == action))
}

fn authorization(headers: &HeaderMap) -> &str {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

pub(crate) enum Decision {
    Allow,
    Challenge(String),
    Deny,
}

impl Auth {
    pub(crate) fn authorize(
        &self,
        headers: &HeaderMap,
        resource: Option<(&str, &str)>,
    ) -> Decision {
        match self {
            Self::Anonymous => Decision::Allow,
            Self::Basic(login) => {
                if login.matches(headers) {
                    Decision::Allow
                } else {
                    Decision::Challenge("Basic realm=\"covalence\"".into())
                }
            }
            Self::Bearer(issuer) => {
                let claims = authorization(headers)
                    .split_once(' ')
                    .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
                    .and_then(|(_, token)| issuer.verify(token));
                if let Some(claims) = claims {
                    if resource.is_none_or(|(repo, action)| permits(&claims.scopes, repo, action)) {
                        return Decision::Allow;
                    }
                    return Decision::Deny;
                }
                let mut challenge = format!(
                    "Bearer realm=\"{}\",service=\"{}\"",
                    issuer.realm, issuer.service
                );
                if let Some((repo, action)) = resource {
                    challenge.push_str(&format!(",scope=\"repository:{repo}:{action}\""));
                }
                Decision::Challenge(challenge)
            }
        }
    }
}

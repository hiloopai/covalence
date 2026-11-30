use std::{
    collections::BTreeMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

use ureq::{
    config::Config,
    http::Uri,
    unversioned::{
        resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver},
        transport::NextTimeout,
    },
};
use url::{Origin, Url};

use crate::{Error, RegistryReference};

/// Rules for registry HTTP requests and token exchanges.
#[derive(Clone, Default)]
pub struct RegistryConfig {
    pub(crate) insecure_http: bool,
    redirects: BTreeMap<String, Vec<Origin>>,
    descriptor_urls: BTreeMap<String, Vec<Origin>>,
    realms: BTreeMap<String, Realm>,
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Realm {
    pub url: Url,
    pub service: Option<String>,
}

impl RegistryConfig {
    /// Use HTTP for the registry and permit explicit HTTP loopback fixture destinations.
    pub fn insecure_http(mut self, enabled: bool) -> Self {
        self.insecure_http = enabled;
        self
    }

    /// Approve a cross-origin blob redirect destination for one registry.
    ///
    /// Use an exact HTTPS origin, or an HTTP loopback origin for an insecure
    /// fixture. Docker Hub's published CDN origins are included by default.
    pub fn trust_blob_redirect(mut self, registry: &str, origin: &str) -> Result<Self, Error> {
        let origin = self.approved_url(origin)?.origin();
        self.redirects
            .entry(registry.into())
            .or_default()
            .push(origin);
        Ok(self)
    }

    /// Approve a descriptor URL origin for anonymous blob fetches from one registry.
    ///
    /// This approval is independent of blob redirect approval.
    pub fn trust_descriptor_url(mut self, registry: &str, origin: &str) -> Result<Self, Error> {
        let origin = self.approved_url(origin)?.origin();
        self.descriptor_urls
            .entry(registry.into())
            .or_default()
            .push(origin);
        Ok(self)
    }

    /// Pin a registry's token endpoint and audience.
    ///
    /// Use the full token endpoint, including its path. The client sets the
    /// service and scope on the token request. Docker Hub's endpoint and
    /// audience are pinned by default. Other registries default to
    /// same-origin `/token` with their API authority as the audience.
    pub fn trust_realm(
        mut self,
        registry: &str,
        realm: &str,
        service: &str,
    ) -> Result<Self, Error> {
        let url = self.approved_url(realm)?;
        if url.query().is_some() || service.is_empty() {
            return Err(Error::UntrustedLocation);
        }
        self.realms.insert(
            registry.into(),
            Realm {
                url,
                service: Some(service.into()),
            },
        );
        Ok(self)
    }

    fn approved_url(&self, text: &str) -> Result<Url, Error> {
        let url = Url::parse(text).map_err(|_| Error::UntrustedLocation)?;
        if plain_url(&url) && (url.scheme() == "https" || self.insecure_http && loopback_url(&url))
        {
            return Ok(url);
        }
        Err(Error::UntrustedLocation)
    }

    pub(crate) fn redirect(&self, registry: &RegistryReference, url: &Url) -> bool {
        let origin = url.origin();
        self.redirects
            .get(registry.registry())
            .is_some_and(|origins| origins.contains(&origin))
            || registry.registry() == "docker.io"
                && matches!(
                    origin.ascii_serialization().as_str(),
                    "https://production.cloudfront.docker.com"
                        | "https://production.cloudflare.docker.com"
                        | "https://docker-images-prod.6aa30f8b08e16409b46e0173d6de2f56.r2.cloudflarestorage.com"
                )
    }

    pub(crate) fn descriptor(&self, registry: &RegistryReference, url: &Url) -> bool {
        self.descriptor_urls
            .get(registry.registry())
            .is_some_and(|origins| origins.contains(&url.origin()))
    }

    pub(crate) fn realm(
        &self,
        reference: &RegistryReference,
        registry: &Url,
        challenge: &str,
        service: Option<&str>,
    ) -> Result<Realm, Error> {
        let challenged = self.approved_url(challenge)?;
        let policy = if let Some(realm) = self.realms.get(reference.registry()) {
            realm.clone()
        } else if reference.registry() == "docker.io" {
            Realm {
                url: Url::parse("https://auth.docker.io/token").expect("Docker Hub token endpoint"),
                service: Some("registry.docker.io".into()),
            }
        } else {
            Realm {
                url: registry.join("/token").expect("valid origin"),
                service: Some(reference.api_host().to_owned()),
            }
        };
        if challenged != policy.url || service != policy.service.as_deref() {
            return Err(Error::UntrustedLocation);
        }
        Ok(policy)
    }
}

pub(crate) fn plain_url(url: &Url) -> bool {
    url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

fn loopback_url(url: &Url) -> bool {
    url.scheme() == "http" && url.host_str().is_some_and(loopback_host)
}

fn loopback_host(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Resolve exactly the socket addresses passed to ureq's direct connector.
#[derive(Debug)]
pub(crate) struct OutboundResolver {
    pub allow_http_loopback: bool,
}

impl OutboundResolver {
    pub(crate) fn allows(&self, uri: &Uri, address: IpAddr) -> bool {
        match uri.scheme_str() {
            Some("https") => public_ip(address),
            Some("http") => {
                self.allow_http_loopback
                    && uri.host().is_some_and(loopback_host)
                    && address.is_loopback()
            }
            _ => false,
        }
    }
}

impl Resolver for OutboundResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let candidates = DefaultResolver::default().resolve(uri, config, timeout)?;
        let mut allowed = self.empty();
        for &address in &candidates {
            if self.allows(uri, address.ip()) {
                allowed.push(address);
            }
        }
        if allowed.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "registry outbound address",
            )
            .into());
        }
        Ok(allowed)
    }
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => public_v6(ip),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    !matches!(
        ip.octets(),
        [0 | 10 | 127 | 224..=255, ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 0, 0 | 2, _]
            | [192, 88, 99, _]
            | [192, 168, ..]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
    )
}

fn public_v6(ip: Ipv6Addr) -> bool {
    if let Some(ip) = ip.to_ipv4_mapped() {
        return public_v4(ip);
    }
    let [a, b, ..] = ip.segments();
    a & 0xe000 == 0x2000 && !matches!((a, b), (0x2001, 0..=0x1ff | 0xdb8) | (0x2002 | 0x3fff, _))
}

#[cfg(test)]
mod tests {
    use super::public_ip;

    #[test]
    fn outbound_addresses_exclude_private_and_special_networks() {
        for address in [
            "127.0.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "10.0.0.1",
            "198.18.0.1",
            "::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "2001:db8::1",
            "2002:7f00:1::",
        ] {
            assert!(!public_ip(address.parse().unwrap()), "{address}");
        }
        assert!(public_ip("1.1.1.1".parse().unwrap()));
        assert!(public_ip("2606:4700::1111".parse().unwrap()));
    }
}

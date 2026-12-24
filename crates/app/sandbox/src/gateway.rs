//! Sandboxes behind an HTTP service that launches, finds and stops them.
//!
//! The service holds the provider's credentials and client library. This side
//! needs only its address and a bearer token, so any provider can sit behind
//! it. The crate's front page describes the requests.

use std::{collections::BTreeMap, num::NonZeroU16, time::Duration};

use async_trait::async_trait;
use covalence_lib_serde::Deserialize;
use reqwest::{
    Client, StatusCode, Url,
    header::{AUTHORIZATION, HeaderValue},
    redirect,
};
use serde_json::{Value, json};

use crate::{
    capabilities::Continuity,
    launch::{LaunchOption, Name, SandboxSpec},
    provider::{Error, Health, ProviderCapabilities, SandboxProvider, Status},
};

/// The most of an answer that is read.
const MAX_ANSWER: usize = 64 << 10;

/// A sandbox as the gateway reports it. Other fields are ignored.
#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Report {
    name: String,
    state: State,
    #[serde(default)]
    endpoints: BTreeMap<NonZeroU16, String>,
}

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", rename_all = "lowercase")]
enum State {
    Pending,
    Starting,
    Running,
    Suspending,
    Suspended,
    Ended,
}

/// A client for one sandbox gateway.
///
/// Each call is one request that can be repeated safely. The caller chooses
/// when to try again. Redirects are not followed.
#[derive(Clone)]
pub struct Gateway {
    http: Client,
    base: String,
    bearer: HeaderValue,
    capabilities: ProviderCapabilities,
}

impl Gateway {
    /// Use the gateway at `url`, giving each call at most `timeout`.
    ///
    /// The address needs HTTPS, except on a loopback IP address. It can have
    /// a path, but no credentials, query or fragment.
    pub fn new(url: &str, token: &str, timeout: Duration) -> Result<Self, Error> {
        let config = |reason| Error::Config { reason };
        let base: Url = url.parse().map_err(|_| config("expected a URL"))?;
        let loopback = matches!(base.host_str(), Some("127.0.0.1" | "[::1]"));
        let http = base.scheme() == "http" && loopback;
        if !(base.scheme() == "https" || http)
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(config("expected a plain HTTPS address"));
        }
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(config("expected a printable token"));
        }
        if timeout.is_zero() {
            return Err(config("expected a positive timeout"));
        }
        let mut bearer = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| config("expected a printable token"))?;
        bearer.set_sensitive(true);
        let mut client = Client::builder()
            .redirect(redirect::Policy::none())
            .timeout(timeout)
            // Calls are rare. A kept connection that the server has closed
            // would only fail the next one.
            .pool_max_idle_per_host(0);
        if http {
            // A proxy would see the token.
            client = client.no_proxy();
        }
        Ok(Self {
            http: client.build().map_err(|_| config("could not set up TLS"))?,
            base: base.as_str().trim_end_matches('/').to_owned(),
            bearer,
            capabilities: ProviderCapabilities::new([
                LaunchOption::Caches,
                LaunchOption::DiskGib,
                LaunchOption::Gpu,
                LaunchOption::Internet,
                LaunchOption::LifetimeSeconds,
            ]),
        })
    }

    /// Say which options the service enforces, instead of the default
    /// `caches`, `disk_gib`, `gpu`, `internet` and `lifetime_seconds`.
    ///
    /// Startup plans link to stored inputs, which a request cannot carry.
    pub fn with_options(
        mut self,
        options: impl IntoIterator<Item = LaunchOption>,
    ) -> Result<Self, Error> {
        self.capabilities.options = options.into_iter().collect();
        if self.capabilities.options.contains(&LaunchOption::Startup) {
            return Err(Error::Config {
                reason: "a gateway takes no startup plan",
            });
        }
        Ok(self)
    }

    /// Say that the service can suspend a sandbox and keep at least this.
    pub fn with_suspend(mut self, keeps: Continuity) -> Self {
        self.capabilities.suspend = Some(keeps);
        self
    }

    /// Make a request that names a sandbox and is answered with one.
    async fn ask(&self, verb: &str, name: &Name) -> Result<Status, Error> {
        match self.post(verb, &json!({"name": name.as_str()})).await? {
            (StatusCode::OK, answer) => report(name, &answer),
            (status, _) => Err(Error::unavailable(status.to_string())),
        }
    }

    async fn post(&self, verb: &str, body: &Value) -> Result<(StatusCode, Vec<u8>), Error> {
        let lost = |error: reqwest::Error| {
            if error.is_timeout() {
                Error::unavailable("no answer in time")
            } else {
                Error::unavailable(error.without_url())
            }
        };
        let request = self
            .http
            .post(format!("{}/sandboxes/{verb}", self.base))
            .header(AUTHORIZATION, &self.bearer)
            .json(body);
        let mut response = request.send().await.map_err(lost)?;
        let mut answer = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(lost)? {
            let room = MAX_ANSWER - answer.len();
            answer.extend_from_slice(&chunk[..chunk.len().min(room)]);
            if chunk.len() > room {
                break;
            }
        }
        Ok((response.status(), answer))
    }
}

#[async_trait]
impl SandboxProvider for Gateway {
    fn capabilities(&self) -> ProviderCapabilities {
        self.capabilities.clone()
    }

    async fn launch(&self, name: &Name, spec: &SandboxSpec) -> Result<Status, Error> {
        spec.check(&self.capabilities)?;
        let body = json!({"name": name.as_str(), "spec": encode(spec)});
        match self.post("launch", &body).await? {
            (StatusCode::OK, answer) => match report(name, &answer)? {
                status if status.health == Health::Missing => Err(Error::unavailable("no sandbox")),
                status => Ok(status),
            },
            (StatusCode::UNPROCESSABLE_ENTITY, answer) => {
                Err(Error::refused(String::from_utf8_lossy(&answer)))
            }
            (status, _) => Err(Error::unavailable(status.to_string())),
        }
    }

    async fn status(&self, name: &Name) -> Result<Status, Error> {
        self.ask("get", name).await
    }

    async fn stop(&self, name: &Name) -> Result<(), Error> {
        match self.post("stop", &json!({"name": name.as_str()})).await? {
            (StatusCode::NO_CONTENT, _) => Ok(()),
            (status, _) => Err(Error::unavailable(status.to_string())),
        }
    }

    async fn suspend(&self, name: &Name) -> Result<Status, Error> {
        if self.capabilities.suspend.is_none() {
            return Err(Error::refused("the service cannot suspend a sandbox"));
        }
        self.ask("suspend", name).await
    }

    async fn resume(&self, name: &Name) -> Result<Status, Error> {
        if self.capabilities.suspend.is_none() {
            return Err(Error::refused("the service cannot resume a sandbox"));
        }
        self.ask("resume", name).await
    }
}

fn report(name: &Name, answer: &[u8]) -> Result<Status, Error> {
    let report: Option<Report> =
        serde_json::from_slice(answer).map_err(|_| Error::unavailable("unexpected answer"))?;
    let Some(report) = report else {
        return Ok(Health::Missing.into());
    };
    if report.name != name.as_str() {
        return Err(Error::unavailable("another sandbox"));
    }
    let health = match report.state {
        State::Pending | State::Starting => Health::Starting,
        State::Running => Health::Up,
        State::Suspending => Health::Suspending,
        State::Suspended => Health::Suspended,
        State::Ended => Health::Ended,
    };
    Ok(Status {
        health,
        endpoints: report.endpoints,
    })
}

/// Encode a checked spec. Options it does not use are left out.
fn encode(spec: &SandboxSpec) -> Value {
    let policy = &spec.policy;
    let requirements = &policy.requirements;
    let argv = &spec.command.argv;
    let command: Vec<_> = std::iter::once(argv.program())
        .chain(argv.args().iter().map(String::as_str))
        .collect();
    let gpu = requirements.gpu.as_ref();
    let mut body = json!({
        "image": spec.image,
        "command": command,
        "env": spec.command.env,
        "resources": {
            "cpu": f64::from(policy.cpu_millis.get()) / 1000.0,
            "memoryMiB": policy.memory_mib,
            "gpu": gpu.map(|gpu| json!({"type": gpu.model, "count": gpu.count})),
        },
        "caches": spec.caches.iter().map(Name::as_str).collect::<Vec<_>>(),
    });
    if let Some(disk) = requirements.disk_gib {
        body["resources"]["diskGiB"] = json!(disk);
    }
    for option in spec.options() {
        let (key, value) = match option {
            LaunchOption::Cwd => ("cwd", json!(spec.cwd())),
            LaunchOption::DenyEgress | LaunchOption::HttpsHosts => {
                ("egress", json!(policy.https_hosts))
            }
            LaunchOption::Extension(name) => {
                body["extensions"][&name] = json!(requirements.extensions[&name]);
                continue;
            }
            LaunchOption::IdentityUrl => ("identityUrl", json!(spec.identity_url)),
            LaunchOption::IdleSeconds => ("idleS", json!(requirements.idle_seconds)),
            LaunchOption::LifetimeSeconds => ("lifetimeS", json!(spec.lifetime_seconds)),
            LaunchOption::StartupSeconds => ("startupS", json!(spec.startup_seconds)),
            LaunchOption::SuspendOnIdle => ("suspendOnIdle", json!(requirements.suspend_on_idle)),
            LaunchOption::Labels => ("labels", json!(spec.labels)),
            LaunchOption::Mounts => {
                let mounts = requirements.mounts.iter().map(|mount| {
                    json!({
                        "volume": mount.volume,
                        "target": mount.target,
                        "readOnly": mount.read_only,
                    })
                });
                ("mounts", mounts.collect())
            }
            LaunchOption::NestedDocker => ("docker", json!(true)),
            LaunchOption::Ports => ("ports", json!(spec.ports)),
            LaunchOption::SecretEnv => ("secretEnv", json!(spec.secret_env)),
            LaunchOption::Secrets => ("secrets", json!(spec.secrets)),
            // Sent above, said by leaving a field out, or refused by
            // `with_options`.
            LaunchOption::Caches
            | LaunchOption::DiskGib
            | LaunchOption::Gpu
            | LaunchOption::Internet
            | LaunchOption::Startup
            | LaunchOption::Unbounded => continue,
        };
        body[key] = value;
    }
    body
}

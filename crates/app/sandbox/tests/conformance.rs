//! One suite for every provider: what a caller may rely on without knowing
//! which provider it has.
//!
//! A new provider needs one more test at the end of this file. The Docker ones
//! are ignored by default. Set `COVALENCE_TEST_IMAGE` to use a local image
//! other than `alpine:3.22`, and `COVALENCE_TEST_NETWORK` to use a Docker
//! network other than `bridge`, or none if it is empty.
#![cfg(feature = "gateway")]

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
use covalence_app_sandbox::{
    Attachments,
    capabilities::{Continuity, Gpu, Mount, Requirements},
    gateway::Gateway,
    launch::{LaunchOption, Name, SandboxSpec},
    provider::{
        Error, Health, ProviderCapabilities, Providers, SandboxProvider, Status, async_trait,
    },
    sandbox::{Argv, Command, Policy, Startup},
};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

const OPTIONS: [&str; 21] = [
    "caches",
    "cwd",
    "deny_egress",
    "disk_gib",
    "example.com/region",
    "gpu",
    "https_hosts",
    "identity_url",
    "idle_seconds",
    "internet",
    "labels",
    "lifetime_seconds",
    "mounts",
    "nested_docker",
    "ports",
    "secret_env",
    "secrets",
    "startup",
    "startup_seconds",
    "suspend_on_idle",
    "unbounded",
];

fn argv(text: &str) -> Argv {
    Argv::new(text.split(' ')).unwrap()
}

/// A spec that uses this option, and else only network access and an end that
/// the provider has.
fn asking_for(option: &LaunchOption, capabilities: &BTreeSet<LaunchOption>) -> SandboxSpec {
    let image = std::env::var("COVALENCE_TEST_IMAGE").unwrap_or("alpine:3.22".into());
    let policy = Policy {
        cpu_millis: 500.try_into().unwrap(),
        memory_mib: 64.try_into().unwrap(),
        https_hosts: Default::default(),
        requirements: Requirements {
            internet: !capabilities.contains(&LaunchOption::DenyEgress),
            ..Default::default()
        },
    };
    let command = Command::new(argv("sleep 300"));
    let lifetime = NonZeroU32::new(300);
    let bounded = capabilities.contains(&LaunchOption::LifetimeSeconds);
    let mut spec = SandboxSpec::new(image, command, policy, lifetime.filter(|_| bounded));
    let requirements = &mut spec.policy.requirements;
    match option {
        LaunchOption::Caches => {
            requirements.reuse_setup = true;
            spec.caches = vec!["warm".parse().unwrap()];
        }
        LaunchOption::Cwd => spec.command.cwd = Some("/tmp".parse().unwrap()),
        LaunchOption::DenyEgress => requirements.internet = false,
        LaunchOption::DiskGib => requirements.disk_gib = Some(10.try_into().unwrap()),
        LaunchOption::Gpu => {
            requirements.gpu = Some(Gpu {
                model: "H100".into(),
                count: 2.try_into().unwrap(),
            });
        }
        LaunchOption::HttpsHosts => {
            requirements.internet = false;
            spec.policy.https_hosts = ["example.com".parse().unwrap()].into();
        }
        LaunchOption::IdentityUrl => {
            requirements.internet = true;
            spec.identity_url = Some("https://boot.example.com/start".into());
        }
        LaunchOption::IdleSeconds => requirements.idle_seconds = Some(60.try_into().unwrap()),
        LaunchOption::Internet => requirements.internet = true,
        LaunchOption::Labels => {
            spec.labels.insert("team".into(), "tools".into());
        }
        LaunchOption::LifetimeSeconds => spec.lifetime_seconds = lifetime,
        LaunchOption::StartupSeconds => spec.startup_seconds = lifetime,
        LaunchOption::SuspendOnIdle => {
            requirements.idle_seconds = Some(60.try_into().unwrap());
            requirements.suspend_on_idle = Some(Continuity::Files);
        }
        LaunchOption::Unbounded => spec.lifetime_seconds = None,
        LaunchOption::Mounts => requirements.mounts.push(Mount {
            volume: "data".into(),
            target: "/data".parse().unwrap(),
            read_only: true,
        }),
        LaunchOption::NestedDocker => requirements.nested_docker = true,
        LaunchOption::Ports => {
            requirements.internet |= capabilities.contains(&LaunchOption::Internet);
            spec.ports.insert(8080.try_into().unwrap());
        }
        LaunchOption::SecretEnv => {
            spec.secret_env.insert("SESSION".into(), "hidden".into());
        }
        LaunchOption::Secrets => {
            spec.secrets.insert("TOKEN".into(), "token".into());
        }
        LaunchOption::Startup => {
            spec.startup = Some(Startup {
                cwd: "/tmp/tree".parse().unwrap(),
                setup: Some(argv("true")),
                inputs: Attachments::default(),
            });
        }
        LaunchOption::Extension(name) => {
            requirements.extensions.insert(name.clone(), "eu".into());
        }
        _ => unreachable!("add a spec for {option}"),
    }
    assert!(spec.options().contains(option), "{option}");
    spec
}

async fn becomes(provider: &dyn SandboxProvider, name: &Name, health: Health) -> Status {
    let reached = async {
        loop {
            let status = provider.status(name).await.unwrap();
            if status.health == health {
                return status;
            }
            sleep(Duration::from_millis(50)).await;
        }
    };
    let reached = timeout(Duration::from_secs(60), reached).await;
    reached.unwrap_or_else(|_| panic!("{name} never became {health:?}"))
}

/// The contract. Nothing in it depends on the provider.
async fn conforms(provider: Arc<dyn SandboxProvider>) {
    let provider = &*provider;
    let ProviderCapabilities {
        options: capabilities,
        suspend,
        ..
    } = provider.capabilities();
    let test = format!("{:016x}", covalence_lib_rand::random::<u64>());
    let name = |test_case: &str| format!("{test}-{test_case}").parse::<Name>().unwrap();
    let network = if capabilities.contains(&LaunchOption::DenyEgress) {
        LaunchOption::DenyEgress
    } else {
        LaunchOption::Internet
    };
    let plain = asking_for(&network, &capabilities);

    // What does not exist is missing, and stopping it succeeds.
    let main = name("main");
    let missing = Status::from(Health::Missing);
    assert_eq!(provider.status(&main).await.unwrap(), missing);
    provider.stop(&main).await.unwrap();

    // Overlapping and repeated launches make one sandbox, whatever they say.
    let mut other = plain.clone();
    other.command.argv = argv("true");
    let (first, second) = tokio::join!(
        provider.launch(&main, &plain),
        provider.launch(&main, &plain)
    );
    first.and(second).unwrap();
    becomes(provider, &main, Health::Up).await;
    let again = provider.launch(&main, &other).await.unwrap();
    assert_eq!(again.health, Health::Up);
    provider.stop(&main).await.unwrap();
    provider.stop(&main).await.unwrap();
    assert_eq!(provider.status(&main).await.unwrap(), missing);

    // A stopped name can be used again. A sandbox ends with its main process
    // and stays visible until it is stopped.
    provider.launch(&main, &other).await.unwrap();
    becomes(provider, &main, Health::Ended).await;
    let ended = provider.launch(&main, &plain).await.unwrap();
    assert_eq!(ended.health, Health::Ended);
    provider.stop(&main).await.unwrap();

    // The provider ends a sandbox at its lifetime.
    if capabilities.contains(&LaunchOption::LifetimeSeconds) {
        let mut brief = plain.clone();
        brief.lifetime_seconds = NonZeroU32::new(2);
        provider.launch(&main, &brief).await.unwrap();
        becomes(provider, &main, Health::Ended).await;
        provider.stop(&main).await.unwrap();
    }

    // Only a provider that says so suspends, and only what is up. A suspended
    // sandbox waits to be resumed or stopped, whoever launches it again.
    provider.launch(&main, &plain).await.unwrap();
    becomes(provider, &main, Health::Up).await;
    if suspend.is_some() {
        let absent = name("absent");
        assert_eq!(provider.suspend(&absent).await.unwrap(), missing);
        assert_eq!(provider.resume(&absent).await.unwrap(), missing);
        assert_eq!(provider.resume(&main).await.unwrap().health, Health::Up);
        for _ in 0..2 {
            provider.suspend(&main).await.unwrap();
            becomes(provider, &main, Health::Suspended).await;
        }
        let asleep = provider.launch(&main, &plain).await.unwrap();
        assert_eq!(asleep.health, Health::Suspended);
        for _ in 0..2 {
            provider.resume(&main).await.unwrap();
            becomes(provider, &main, Health::Up).await;
        }
        provider.suspend(&main).await.unwrap();
    } else {
        for refused in [provider.suspend(&main).await, provider.resume(&main).await] {
            assert!(refused.unwrap_err().is_refusal());
        }
        assert_eq!(provider.status(&main).await.unwrap().health, Health::Up);
    }
    provider.stop(&main).await.unwrap();
    assert_eq!(provider.status(&main).await.unwrap(), missing);

    // Every option works or is refused by name. None is ignored.
    for (index, option) in OPTIONS.iter().enumerate() {
        let option: LaunchOption = option.parse().unwrap();
        let spec = asking_for(&option, &capabilities);
        let name = name(&format!("option-{index}"));
        let launched = provider.launch(&name, &spec).await;
        let unsupported = &spec.options() - &capabilities;
        if unsupported.is_empty() {
            launched.unwrap_or_else(|error| panic!("{option}: {error:?}"));
            let status = becomes(provider, &name, Health::Up).await;
            assert!(status.endpoints.keys().eq(&spec.ports), "{option}");
        } else {
            match launched {
                Err(Error::Unsupported { options }) => {
                    assert!(options.contains(&option));
                    assert_eq!(options, unsupported);
                }
                other => panic!("{option}: {other:?}"),
            }
            assert_eq!(provider.status(&name).await.unwrap(), missing);
        }
        provider.stop(&name).await.unwrap();
    }

    // A spec that no provider could run is refused.
    for image in ["", "--privileged", "two words"] {
        let mut invalid = plain.clone();
        invalid.image = image.into();
        let refused = provider.launch(&main, &invalid).await.unwrap_err();
        assert!(matches!(refused, Error::Invalid { .. }) && refused.is_refusal());
        assert_eq!(provider.status(&main).await.unwrap(), missing);
    }
}

/// Sandboxes that only exist in memory. `sleep` runs, anything else ends.
#[derive(Default)]
struct Memory(Mutex<BTreeMap<Name, Simulated>>);

struct Simulated {
    started: Instant,
    asleep: bool,
    spec: SandboxSpec,
}

impl Memory {
    fn observe(&self, name: &Name) -> Status {
        let sandboxes = self.0.lock().unwrap();
        let Some(Simulated {
            started,
            asleep,
            spec,
        }) = sandboxes.get(name)
        else {
            return Health::Missing.into();
        };
        let lifetime = |limit: NonZeroU32| Duration::from_secs(limit.get().into());
        let over = |limit| started.elapsed() > lifetime(limit);
        if spec.command.argv.program() != "sleep" || spec.lifetime_seconds.is_some_and(over) {
            return Health::Ended.into();
        }
        if *asleep {
            return Health::Suspended.into();
        }
        let url = |port| (port, format!("https://{port}.example.com"));
        Status {
            health: Health::Up,
            endpoints: spec.ports.iter().copied().map(url).collect(),
        }
    }

    fn sleep(&self, name: &Name, asleep: bool) -> Status {
        if let Some(sandbox) = self.0.lock().unwrap().get_mut(name) {
            sandbox.asleep = asleep;
        }
        self.observe(name)
    }
}

#[async_trait]
impl SandboxProvider for Memory {
    fn capabilities(&self) -> ProviderCapabilities {
        let options = OPTIONS.map(|option| option.parse().unwrap());
        ProviderCapabilities::new(options).with_suspend(Continuity::Memory)
    }

    async fn launch(&self, name: &Name, spec: &SandboxSpec) -> Result<Status, Error> {
        spec.check(&self.capabilities())?;
        let sandbox = || Simulated {
            started: Instant::now(),
            asleep: false,
            spec: spec.clone(),
        };
        let mut sandboxes = self.0.lock().unwrap();
        sandboxes.entry(name.clone()).or_insert_with(sandbox);
        drop(sandboxes);
        Ok(self.observe(name))
    }

    async fn status(&self, name: &Name) -> Result<Status, Error> {
        Ok(self.observe(name))
    }

    async fn stop(&self, name: &Name) -> Result<(), Error> {
        self.0.lock().unwrap().remove(name);
        Ok(())
    }

    async fn suspend(&self, name: &Name) -> Result<Status, Error> {
        Ok(self.sleep(name, true))
    }

    async fn resume(&self, name: &Name) -> Result<Status, Error> {
        Ok(self.sleep(name, false))
    }
}

/// Serve any provider over the gateway protocol, and return a client for it
/// that has every option a request can carry.
async fn behind_a_gateway(provider: Arc<dyn SandboxProvider>) -> Arc<dyn SandboxProvider> {
    type Served = State<Arc<dyn SandboxProvider>>;
    type Answer = Result<Json<Value>, (StatusCode, String)>;

    fn name(body: &Value) -> Name {
        body["name"].as_str().unwrap().parse().unwrap()
    }
    fn answer(name: &Name, status: Result<Status, Error>) -> Answer {
        let failed = |error: Error| match error {
            Error::Refused { reason } => (StatusCode::UNPROCESSABLE_ENTITY, reason),
            error if error.is_refusal() => (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()),
            error => (StatusCode::BAD_GATEWAY, error.to_string()),
        };
        let status = status.map_err(failed)?;
        let state = match status.health {
            Health::Missing => return Ok(Json(Value::Null)),
            Health::Starting => "starting",
            Health::Up => "running",
            Health::Suspending => "suspending",
            Health::Suspended => "suspended",
            Health::Ended => "ended",
        };
        let name = name.as_str();
        Ok(Json(
            json!({"name": name, "state": state, "endpoints": status.endpoints}),
        ))
    }
    async fn launch(State(provider): Served, Json(body): Json<Value>) -> Answer {
        let name = name(&body);
        answer(&name, provider.launch(&name, &decode(&body["spec"])).await)
    }
    async fn get(State(provider): Served, Json(body): Json<Value>) -> Answer {
        let name = name(&body);
        answer(&name, provider.status(&name).await)
    }
    async fn suspend(State(provider): Served, Json(body): Json<Value>) -> Answer {
        let name = name(&body);
        answer(&name, provider.suspend(&name).await)
    }
    async fn resume(State(provider): Served, Json(body): Json<Value>) -> Answer {
        let name = name(&body);
        answer(&name, provider.resume(&name).await)
    }
    async fn stop(State(provider): Served, Json(body): Json<Value>) -> StatusCode {
        provider.stop(&name(&body)).await.unwrap();
        StatusCode::NO_CONTENT
    }

    let ProviderCapabilities {
        mut options,
        suspend: keeps,
        ..
    } = provider.capabilities();
    options.remove(&LaunchOption::Startup);
    let routes = Router::new()
        .route("/sandboxes/launch", post(launch))
        .route("/sandboxes/get", post(get))
        .route("/sandboxes/stop", post(stop))
        .route("/sandboxes/suspend", post(suspend))
        .route("/sandboxes/resume", post(resume))
        .with_state(provider);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await });
    let gateway = Gateway::new(&url, "token", Duration::from_secs(60)).unwrap();
    let gateway = gateway.with_options(options).unwrap();
    Arc::new(match keeps {
        Some(keeps) => gateway.with_suspend(keeps),
        None => gateway,
    })
}

/// Read a spec back from a request.
fn decode(spec: &Value) -> SandboxSpec {
    fn read<T: covalence_lib_serde::serde::de::DeserializeOwned>(value: &Value) -> T {
        serde_json::from_value(value.clone()).unwrap()
    }
    let resources = &spec["resources"];
    let gpu = resources["gpu"].as_object().map(|gpu| Gpu {
        model: read(&gpu["type"]),
        count: read(&gpu["count"]),
    });
    let mounts = spec["mounts"].as_array().into_iter().flatten();
    let mounts = mounts.map(|mount| Mount {
        volume: read(&mount["volume"]),
        target: read::<String>(&mount["target"]).parse().unwrap(),
        read_only: read(&mount["readOnly"]),
    });
    let hosts: Option<Vec<String>> = read(&spec["egress"]);
    let caches: Vec<String> = read(&spec["caches"]);
    let policy = Policy {
        cpu_millis: ((read::<f64>(&resources["cpu"]) * 1000.0) as u32)
            .try_into()
            .unwrap(),
        memory_mib: read(&resources["memoryMiB"]),
        requirements: Requirements {
            disk_gib: read(&resources["diskGiB"]),
            gpu,
            nested_docker: spec["docker"] == true,
            internet: hosts.is_none(),
            mounts: mounts.collect(),
            idle_seconds: read(&spec["idleS"]),
            suspend_on_idle: read(&spec["suspendOnIdle"]),
            reuse_setup: !caches.is_empty(),
            extensions: read::<Option<_>>(&spec["extensions"]).unwrap_or_default(),
        },
        https_hosts: hosts
            .unwrap_or_default()
            .iter()
            .map(|host| host.parse().unwrap())
            .collect(),
    };
    let mut command = Command::new(Argv::new(read::<Vec<String>>(&spec["command"])).unwrap());
    command.env = read(&spec["env"]);
    command.cwd = read::<Option<String>>(&spec["cwd"]).map(|cwd| cwd.parse().unwrap());
    let image: String = read(&spec["image"]);
    SandboxSpec {
        identity_url: read(&spec["identityUrl"]),
        secret_env: read::<Option<_>>(&spec["secretEnv"]).unwrap_or_default(),
        secrets: read::<Option<_>>(&spec["secrets"]).unwrap_or_default(),
        ports: read::<Option<_>>(&spec["ports"]).unwrap_or_default(),
        labels: read::<Option<_>>(&spec["labels"]).unwrap_or_default(),
        caches: caches.iter().map(|name| name.parse().unwrap()).collect(),
        startup_seconds: read(&spec["startupS"]),
        ..SandboxSpec::new(
            image,
            command,
            policy,
            read::<Option<NonZeroU32>>(&spec["lifetimeS"]),
        )
    }
}

#[tokio::test]
async fn a_provider_from_outside_the_crate_conforms() {
    conforms(Arc::new(Memory::default())).await;
}

#[tokio::test]
async fn a_gateway_conforms() {
    conforms(behind_a_gateway(Arc::new(Memory::default())).await).await;
}

#[tokio::test]
async fn a_caller_chooses_by_what_a_provider_can_do() {
    let gateway = Gateway::new("https://sandboxes.example", "token", Duration::from_secs(1));
    let providers = Providers::from_iter([
        (
            "remote",
            Arc::new(gateway.unwrap()) as Arc<dyn SandboxProvider>,
        ),
        ("local", Arc::new(Memory::default())),
    ]);
    let supporting = |option: LaunchOption| -> Vec<&str> {
        let mut spec = asking_for(&option, &BTreeSet::new());
        spec.lifetime_seconds = NonZeroU32::new(60);
        let supporting = providers.supporting(&spec);
        supporting.map(|(name, _)| name).collect()
    };
    assert_eq!(supporting(LaunchOption::Gpu), ["remote", "local"]);
    assert_eq!(supporting(LaunchOption::DenyEgress), ["local"]);
    // A provider whose sandboxes share templates or snapshots has to refuse
    // `secret_env`, but takes the same variables if they are not secret.
    let mut spec = asking_for(&LaunchOption::SecretEnv, &BTreeSet::new());
    let sharing = ProviderCapabilities::new([LaunchOption::Internet, LaunchOption::Unbounded]);
    assert_eq!(sharing.missing(&spec), [LaunchOption::SecretEnv].into());
    spec.command.env = std::mem::take(&mut spec.secret_env);
    assert!(sharing.missing(&spec).is_empty());

    // Keeping files is not enough for a sandbox that needs its memory.
    let mut spec = asking_for(&LaunchOption::SuspendOnIdle, &BTreeSet::new());
    let keeps = |keeps| ProviderCapabilities::new(spec.options()).with_suspend(keeps);
    let (files, memory) = (keeps(Continuity::Files), keeps(Continuity::Memory));
    assert!(files.missing(&spec).is_empty() && memory.missing(&spec).is_empty());
    spec.policy.requirements.suspend_on_idle = Some(Continuity::Memory);
    assert_eq!(files.missing(&spec), [LaunchOption::SuspendOnIdle].into());
    assert!(memory.missing(&spec).is_empty());
    assert!(providers.select("local").is_ok());
    assert!(providers.select("other").err().unwrap().is_refusal());
}

#[cfg(all(unix, feature = "host"))]
mod docker {
    use covalence_app_sandbox::Docker;
    use covalence_cas_memory::MemoryCas;

    use super::*;

    /// With every option that Docker has.
    fn docker() -> Arc<dyn SandboxProvider> {
        let network = std::env::var("COVALENCE_TEST_NETWORK").unwrap_or("bridge".into());
        let mut docker = Docker::new();
        if !network.is_empty() {
            docker = docker.with_network(&network).unwrap();
        }
        let docker = docker
            .with_store(MemoryCas::default(), Duration::from_secs(60))
            .grant_volume("data", "covalence-conformance")
            .unwrap()
            .grant_secret("token", "hidden");
        Arc::new(docker)
    }

    #[tokio::test]
    #[ignore = "needs Docker"]
    async fn docker_conforms() {
        conforms(docker()).await;
    }

    #[tokio::test]
    #[ignore = "needs Docker"]
    async fn docker_without_grants_conforms() {
        conforms(Arc::new(Docker::new())).await;
    }

    #[tokio::test]
    #[ignore = "needs Docker"]
    async fn docker_behind_a_gateway_conforms() {
        conforms(behind_a_gateway(docker()).await).await;
    }
}

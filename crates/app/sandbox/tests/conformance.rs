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
    capabilities::{Gpu, Mount, Requirements},
    gateway::Gateway,
    launch::{LaunchOption, Name, SandboxSpec},
    provider::{Error, Health, Providers, SandboxProvider, Status, async_trait},
    sandbox::{Argv, Command, Policy, Startup},
};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

const OPTIONS: [&str; 15] = [
    "caches",
    "cwd",
    "deny_egress",
    "disk_gib",
    "example.com/region",
    "gpu",
    "https_hosts",
    "idle_seconds",
    "internet",
    "labels",
    "mounts",
    "nested_docker",
    "ports",
    "secrets",
    "startup",
];

fn argv(text: &str) -> Argv {
    Argv::new(text.split(' ')).unwrap()
}

/// A spec that uses this option, and else only network access that the
/// provider has.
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
    let mut spec = SandboxSpec::new(image, command, policy, 300.try_into().unwrap());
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
        LaunchOption::IdleSeconds => requirements.idle_seconds = Some(60.try_into().unwrap()),
        LaunchOption::Internet => requirements.internet = true,
        LaunchOption::Labels => {
            spec.labels.insert("team".into(), "tools".into());
        }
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
    let capabilities = provider.capabilities();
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
    let brief = SandboxSpec {
        lifetime_seconds: NonZeroU32::new(2).unwrap(),
        ..plain.clone()
    };
    provider.launch(&main, &brief).await.unwrap();
    becomes(provider, &main, Health::Ended).await;
    provider.stop(&main).await.unwrap();

    // Every option works or is refused by name. None is ignored.
    for (index, option) in OPTIONS.iter().enumerate() {
        let option: LaunchOption = option.parse().unwrap();
        let spec = asking_for(&option, &capabilities);
        let name = name(&format!("option-{index}"));
        let launched = provider.launch(&name, &spec).await;
        if capabilities.contains(&option) {
            launched.unwrap_or_else(|error| panic!("{option}: {error:?}"));
            let status = becomes(provider, &name, Health::Up).await;
            assert!(status.endpoints.keys().eq(&spec.ports), "{option}");
        } else {
            match launched {
                Err(Error::Unsupported { options }) => assert_eq!(options, [option].into()),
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
struct Memory(Mutex<BTreeMap<Name, (Instant, SandboxSpec)>>);

impl Memory {
    fn observe(&self, name: &Name) -> Status {
        let sandboxes = self.0.lock().unwrap();
        let Some((started, spec)) = sandboxes.get(name) else {
            return Health::Missing.into();
        };
        let lifetime = Duration::from_secs(spec.lifetime_seconds.get().into());
        if spec.command.argv.program() != "sleep" || started.elapsed() > lifetime {
            return Health::Ended.into();
        }
        let url = |port| (port, format!("https://{port}.example.com"));
        Status {
            health: Health::Up,
            endpoints: spec.ports.iter().copied().map(url).collect(),
        }
    }
}

#[async_trait]
impl SandboxProvider for Memory {
    fn capabilities(&self) -> BTreeSet<LaunchOption> {
        OPTIONS.map(|option| option.parse().unwrap()).into()
    }

    async fn launch(&self, name: &Name, spec: &SandboxSpec) -> Result<Status, Error> {
        spec.check(&self.capabilities())?;
        let sandbox = || (Instant::now(), spec.clone());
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
    async fn stop(State(provider): Served, Json(body): Json<Value>) -> StatusCode {
        provider.stop(&name(&body)).await.unwrap();
        StatusCode::NO_CONTENT
    }

    let mut options = provider.capabilities();
    options.remove(&LaunchOption::Startup);
    let routes = Router::new()
        .route("/sandboxes/launch", post(launch))
        .route("/sandboxes/get", post(get))
        .route("/sandboxes/stop", post(stop))
        .with_state(provider);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await });
    let gateway = Gateway::new(&url, "token", Duration::from_secs(60)).unwrap();
    Arc::new(gateway.with_options(options).unwrap())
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
        secrets: read::<Option<_>>(&spec["secrets"]).unwrap_or_default(),
        ports: read::<Option<_>>(&spec["ports"]).unwrap_or_default(),
        labels: read::<Option<_>>(&spec["labels"]).unwrap_or_default(),
        caches: caches.iter().map(|name| name.parse().unwrap()).collect(),
        ..SandboxSpec::new(image, command, policy, read(&spec["lifetimeS"]))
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
        let spec = asking_for(&option, &BTreeSet::new());
        let supporting = providers.supporting(&spec);
        supporting.map(|(name, _)| name).collect()
    };
    assert_eq!(supporting(LaunchOption::Gpu), ["remote", "local"]);
    assert_eq!(supporting(LaunchOption::DenyEgress), ["local"]);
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

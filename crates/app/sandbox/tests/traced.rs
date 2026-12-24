//! The spans of a traced provider.
#![cfg(all(feature = "host", unix))]

use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use covalence_app_sandbox::{
    Traced,
    capabilities::{Exec, Requirements},
    launch::{Name, SandboxSpec},
    provider::{Error, Health, ProviderCapabilities, SandboxProvider, Status, async_trait},
    sandbox::{Argv, Command, Policy},
};
use covalence_lib_process::local::{self, LocalChild};
use tracing_subscriber::fmt::format::FmtSpan;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A provider that is always up, except that `slow` never answers.
struct Fake;

#[async_trait]
impl SandboxProvider for Fake {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    async fn launch(&self, _: &Name, _: &SandboxSpec) -> Result<Status, Error> {
        Ok(Health::Up.into())
    }

    async fn status(&self, name: &Name) -> Result<Status, Error> {
        if name.as_str() == "slow" {
            std::future::pending::<()>().await;
        }
        Ok(Health::Missing.into())
    }

    async fn stop(&self, _: &Name) -> Result<(), Error> {
        Err(Error::Refused {
            reason: "private".into(),
        })
    }
}

impl Exec for Fake {
    type Child = LocalChild;

    async fn spawn(&self, _: &Name, command: Command) -> Result<LocalChild, Error> {
        local::spawn(&command).map_err(|error| Error::Unavailable {
            source: error.into(),
        })
    }
}

fn command(program: &str) -> Command {
    Command {
        env: BTreeMap::from([("KEY".into(), "private".into())]),
        ..Command::new(Argv::new([program, "private"]).unwrap())
    }
}

fn spec() -> SandboxSpec {
    let policy = Policy {
        requirements: Requirements::default(),
        cpu_millis: 500.try_into().unwrap(),
        memory_mib: 64.try_into().unwrap(),
        https_hosts: Default::default(),
    };
    SandboxSpec::new("alpine:3", command("true"), policy, None)
}

#[tokio::test]
async fn calls_have_an_outcome_and_nothing_private() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_span_events(FmtSpan::CLOSE)
        .with_ansi(false)
        .without_time()
        .with_level(false)
        .finish();
    let recording = tracing::subscriber::set_default(subscriber);
    let provider = Traced::new(Fake, "fake");
    let name: Name = "run-1".parse().unwrap();
    provider.launch(&name, &spec()).await.unwrap();
    provider.stop(&name).await.unwrap_err();
    provider.suspend(&name).await.unwrap_err();
    provider.spawn(&name, command("true")).await.unwrap();
    let absent = provider.spawn(&name, command("/nowhere/program")).await;
    assert!(absent.is_err());
    // Giving up drops the call.
    let slow = "slow".parse().unwrap();
    let status = tokio::time::timeout(Duration::from_millis(1), provider.status(&slow));
    status.await.unwrap_err();
    let renamed = Traced::new(Fake, "fake").with_error_type(|_| "Refusal");
    renamed.stop(&name).await.unwrap_err();
    drop(recording);

    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let text = text
        .replace("covalence.", "")
        .replace(": covalence: close", "");
    let spans: Vec<_> = text.lines().map(str::trim).collect();
    assert_eq!(
        spans,
        [
            r#"sandbox.launch{provider="fake" image="alpine:3" resources.cpu=0.5 resources.memory=64 resources.gpu=0 sandbox.id="run-1" sandbox.health="up" outcome="ok"}"#,
            r#"sandbox.stop{provider="fake" sandbox.id="run-1" outcome="error" error.type="refused" otel.status_code="ERROR"}"#,
            r#"sandbox.suspend{provider="fake" sandbox.id="run-1" outcome="error" error.type="refused" otel.status_code="ERROR"}"#,
            r#"sandbox.exec{provider="fake" sandbox.id="run-1" outcome="ok"}"#,
            r#"sandbox.exec{provider="fake" sandbox.id="run-1" outcome="error" error.type="unavailable" otel.status_code="ERROR"}"#,
            r#"sandbox.status{provider="fake" sandbox.id="slow" outcome="cancelled"}"#,
            r#"sandbox.stop{provider="fake" sandbox.id="run-1" outcome="error" error.type="Refusal" otel.status_code="ERROR"}"#,
        ]
    );
}

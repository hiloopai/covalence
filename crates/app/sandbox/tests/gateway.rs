//! What the gateway sends and accepts. `conformance.rs` has the rest.
#![cfg(feature = "gateway")]

use std::{num::NonZeroU32, sync::Arc, time::Duration};

use axum::{Router, extract::State, http::StatusCode, routing::post};
use covalence_app_sandbox::{
    capabilities::{Gpu, Requirements},
    gateway::Gateway,
    launch::{LaunchOption, Name, SandboxSpec},
    provider::{Error, Health, SandboxProvider as _},
    sandbox::{Argv, Command, Policy},
};
use serde_json::{Value, json};
use tokio::sync::Mutex;

type Sent = Arc<Mutex<Vec<(String, Value)>>>;

/// A gateway that gives every request the same answer, and what it was sent.
async fn answering(status: StatusCode, answer: impl ToString) -> (Gateway, Sent) {
    let sent = Sent::default();
    let answer = answer.to_string();
    let handle =
        async move |State(sent): State<Sent>, headers: axum::http::HeaderMap, body: String| {
            let token = headers["authorization"].to_str().unwrap().to_owned();
            let body = serde_json::from_str(&body).unwrap();
            sent.lock().await.push((token, body));
            (status, [("location", "/elsewhere")], answer.clone())
        };
    let routes = Router::new()
        .route("/base/sandboxes/{call}", post(handle))
        .with_state(sent.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/base/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await });
    let gateway = Gateway::new(&url, "token", Duration::from_secs(10)).unwrap();
    (gateway, sent)
}

fn name() -> Name {
    "run-1".parse().unwrap()
}

fn spec() -> SandboxSpec {
    let policy = Policy {
        cpu_millis: 1500.try_into().unwrap(),
        memory_mib: 512.try_into().unwrap(),
        https_hosts: Default::default(),
        requirements: Requirements {
            internet: true,
            ..Default::default()
        },
    };
    let command = Command::new(Argv::new(["agent", "--token=secret"]).unwrap());
    SandboxSpec::new("agent", command, policy, NonZeroU32::new(3600))
}

#[tokio::test]
async fn a_request_says_what_the_spec_does() {
    let running = json!({"name": "run-1", "state": "running", "other": 1});
    let (gateway, sent) = answering(StatusCode::OK, running).await;
    let mut spec = spec();
    assert_eq!(
        gateway.launch(&name(), &spec).await.unwrap().health,
        Health::Up
    );
    spec.policy.requirements.gpu = Some(Gpu {
        model: "H100".into(),
        count: 2.try_into().unwrap(),
    });
    spec.policy.requirements.disk_gib = Some(100.try_into().unwrap());
    spec.policy.requirements.reuse_setup = true;
    spec.command.env.insert("KEY".into(), "value".into());
    spec.caches = vec!["warm".parse().unwrap()];
    gateway.launch(&name(), &spec).await.unwrap();
    gateway.status(&name()).await.unwrap();

    let sent = sent.lock().await;
    assert!(sent.iter().all(|(token, _)| token == "Bearer token"));
    // An option that is not used is not sent.
    let plain = json!({"name": "run-1", "spec": {
        "image": "agent",
        "command": ["agent", "--token=secret"],
        "env": {},
        "resources": {"cpu": 1.5, "memoryMiB": 512, "gpu": null},
        "lifetimeS": 3600,
        "caches": [],
    }});
    assert_eq!(sent[0].1, plain);
    let full = json!({"name": "run-1", "spec": {
        "image": "agent",
        "command": ["agent", "--token=secret"],
        "env": {"KEY": "value"},
        "resources": {
            "cpu": 1.5, "memoryMiB": 512, "gpu": {"type": "H100", "count": 2}, "diskGiB": 100,
        },
        "lifetimeS": 3600,
        "caches": ["warm"],
    }});
    assert_eq!(sent[1].1, full);
    assert_eq!(sent[2].1, json!({"name": "run-1"}));
}

#[tokio::test]
async fn only_a_422_refuses_a_launch() {
    let (gateway, _) = answering(StatusCode::UNPROCESSABLE_ENTITY, "no such image").await;
    match gateway.launch(&name(), &spec()).await {
        Err(Error::Refused { reason }) => assert_eq!(reason, "no such image"),
        other => panic!("{other:?}"),
    }
    let another = json!({"name": "run-2", "state": "running"}).to_string();
    let unknown = json!({"name": "run-1", "state": "asleep"}).to_string();
    let long = "x".repeat(1 << 17);
    for (status, answer) in [
        (StatusCode::UNAUTHORIZED, ""),
        (StatusCode::TEMPORARY_REDIRECT, ""),
        (StatusCode::BAD_GATEWAY, ""),
        (StatusCode::OK, "null"),
        (StatusCode::OK, "not JSON"),
        (StatusCode::OK, &another),
        (StatusCode::OK, &unknown),
        (StatusCode::OK, &long),
    ] {
        let (gateway, sent) = answering(status, answer).await;
        let lost = gateway.launch(&name(), &spec()).await;
        assert!(
            matches!(lost, Err(Error::Unavailable { .. })),
            "{status}: {lost:?}"
        );
        assert_eq!(sent.lock().await.len(), 1, "{status}");
    }
}

#[test]
fn settings_that_cannot_work_are_errors() {
    let gateway = |url, token| Gateway::new(url, token, Duration::from_secs(1));
    assert!(gateway("http://127.0.0.1:1", "token").is_ok());
    for (url, token) in [
        ("http://sandboxes.example", "token"),
        ("https://sandboxes.example?a=b", "token"),
        ("sandboxes.example", "token"),
        ("https://sandboxes.example", "two\nlines"),
    ] {
        let refused = gateway(url, token);
        assert!(matches!(refused, Err(Error::Config { .. })), "{url}");
    }
    let startup = gateway("https://sandboxes.example", "token").unwrap();
    let startup = startup.with_options([LaunchOption::Startup]);
    assert!(matches!(startup, Err(Error::Config { .. })));
}

#[test]
fn an_identity_goes_only_to_a_plain_address_the_policy_allows() {
    let mut spec = spec();
    for (url, valid) in [
        ("https://boot.example.com", true),
        ("https://boot.example.com/start", true),
        ("http://boot.example.com", false),
        ("https://user@boot.example.com", false),
        ("https://boot.example.com:8443", false),
        ("https://boot.example.com?a=b", false),
        ("https://boot.example.com\\@other.example", false),
        ("https://boot.example.com/two words", false),
        ("https://127.0.0.1/start", false),
        ("https:///start", false),
    ] {
        spec.identity_url = Some(url.into());
        assert_eq!(spec.validate().is_ok(), valid, "{url}");
    }
    spec.identity_url = Some("https://boot.example.com/start".into());
    spec.policy.requirements.internet = false;
    assert!(spec.validate().is_err());
    spec.policy.https_hosts = ["other.example.com".parse().unwrap()].into();
    assert!(spec.validate().is_err());
    spec.policy
        .https_hosts
        .insert("boot.example.com".parse().unwrap());
    assert!(spec.validate().is_ok());
}

#[test]
fn debug_output_leaves_out_arguments() {
    let mut spec = spec();
    spec.command.env.insert("KEY".into(), "hidden".into());
    spec.secret_env.insert("SESSION".into(), "hidden".into());
    let text = format!("{spec:?}");
    assert!(
        !text.contains("secret") && !text.contains("hidden"),
        "{text}"
    );
}

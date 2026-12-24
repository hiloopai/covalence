//! What only the Docker provider does. `conformance.rs` has the rest.
//!
//! Set `COVALENCE_TEST_IMAGE` to use a local image other than `alpine:3.22`.
#![cfg(all(unix, feature = "host"))]

use std::{io::Cursor, num::NonZeroU32, time::Duration};

use covalence_app_sandbox::{
    Attachments, ContentRef, Docker, Item, ItemRef, Record, SchemaRef, Timestamp,
    capabilities::{Exec as _, Mount, Requirements},
    launch::{Name, SandboxSpec},
    provider::{Error, Health, SandboxProvider as _},
    sandbox::{Argv, Child as _, Command, Exit, Policy, Startup},
};
use covalence_cas_client::ChunkedFile;
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{Put, PutDrisl};
use covalence_lib_cid::{Cid, Sha256};
use covalence_lib_dasl::Value;
use covalence_lib_process::{Limits, run};
use tokio::time::{sleep, timeout};

const LIMITS: Limits = Limits {
    time: Duration::from_secs(60),
    output: 1 << 20,
};

fn sh(script: &str) -> Command {
    Command::new(Argv::new(["sh", "-c", script]).unwrap())
}

fn name() -> Name {
    let name = format!("test-{:016x}", covalence_lib_rand::random::<u64>());
    name.parse().unwrap()
}

fn spec(command: Command) -> SandboxSpec {
    let image = std::env::var("COVALENCE_TEST_IMAGE").unwrap_or("alpine:3.22".into());
    let policy = Policy {
        requirements: Requirements::default(),
        cpu_millis: 500.try_into().unwrap(),
        memory_mib: 64.try_into().unwrap(),
        https_hosts: Default::default(),
    };
    SandboxSpec::new(image, command, policy, NonZeroU32::new(600))
}

/// A sandbox that only waits for more commands.
fn idle() -> SandboxSpec {
    spec(sh("while :; do sleep 1; done"))
}

/// A plan with two inputs and a setup command, and a store that has them.
fn startup(setup: &str) -> (MemoryCas, Startup) {
    let store = MemoryCas::default();
    let put = |record: Vec<u8>| store.put_bdasl(record.into()).unwrap();
    let schema = Value::String("schema".into()).encode().unwrap();
    let schema = SchemaRef::new(put(schema)).unwrap();
    let item = |data| -> ItemRef {
        let item = Item { schema, data }.encode().unwrap();
        put(item).try_into().unwrap()
    };
    let cid: Cid = store.put(b"notes".as_slice().into()).unwrap();
    let file = item(ContentRef::new(cid.cast().unwrap()).unwrap());
    let sha256: Cid = Sha256::of(b"in three blocks").into();
    let sha256 = *sha256.digest().first_chunk().unwrap();
    let mut source = Cursor::new(b"in three blocks");
    let chunked = ChunkedFile::store(&store, &mut source, 15, sha256, 6).unwrap();
    let manifest = put(chunked.to_value().encode().unwrap());
    let chunked = item(ContentRef::new(manifest).unwrap());
    let inputs = [("a/b/notes", file), ("big file", chunked)];
    let inputs = inputs.map(|(name, item)| (name.parse().unwrap(), item));
    let startup = Startup {
        cwd: "/work/tree".parse().unwrap(),
        setup: Some(Argv::new(["sh", "-c", setup]).unwrap()),
        inputs: Attachments::new(inputs).unwrap(),
    };
    (store, startup)
}

async fn stdout(docker: &Docker, name: &Name, command: Command) -> String {
    let child = docker.spawn(name, command).await.unwrap();
    let output = run(child, b"", LIMITS).await.unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.exit, Exit::Code(0), "{stderr}");
    String::from_utf8(output.stdout).unwrap()
}

async fn becomes(docker: &Docker, name: &Name, health: Health) {
    let reached = async {
        while docker.status(name).await.unwrap().health != health {
            sleep(Duration::from_millis(100)).await;
        }
    };
    let reached = timeout(LIMITS.time, reached).await;
    reached.unwrap_or_else(|_| panic!("{name} never became {health:?}"));
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn setup_runs_once_before_the_main_process() {
    let (store, startup) = startup("sleep 1; cat a/b/notes 'big file' > made; echo once >> count");
    let docker = Docker::new().with_store(store, LIMITS.time);
    let name = name();
    let mut spec = spec(sh(
        "pwd > seen; cat made count >> seen; while :; do sleep 1; done",
    ));
    spec.startup = Some(startup);
    // Overlapping requests prepare it once.
    let (first, second) = tokio::join!(docker.launch(&name, &spec), docker.launch(&name, &spec));
    first.and(second).unwrap();
    let mut seen = sh("until grep -q once seen; do sleep 0.1; done; cat seen");
    seen.cwd = Some("/work/tree".parse().unwrap());
    let expected = "/work/tree\nnotesin three blocksonce\n";
    assert_eq!(stdout(&docker, &name, seen).await, expected);

    // Suspending keeps files and does not repeat the setup.
    // Both calls can return before Docker reports the new state.
    let asleep = docker.suspend(&name).await.unwrap().health;
    assert!(matches!(asleep, Health::Suspending | Health::Suspended));
    becomes(&docker, &name, Health::Suspended).await;
    docker.resume(&name).await.unwrap();
    becomes(&docker, &name, Health::Up).await;
    let count = stdout(&docker, &name, sh("cat /work/tree/count")).await;
    assert_eq!(count, "once\n");
    docker.stop(&name).await.unwrap();
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn the_main_process_gets_its_options_and_no_more() {
    let docker = Docker::new().grant_secret("token", " # a=b ");
    let name = name();
    let mut spec = spec(sh(
        r#"[ "$TOKEN" = " # a=b " ] && [ "$SESSION" = hidden ] && [ "$PLAIN" = 'x"y' ] && [ "$(pwd)" = /tmp ] &&
        [ "$1" = "two words" ] && [ "$#" = 1 ] && [ "$(grep -c : /proc/net/dev)" = 1 ] && touch /tmp/ok;
        while :; do sleep 1; done"#,
    ));
    spec.command.argv = Argv::new(
        std::iter::once(spec.command.argv.program())
            .chain(spec.command.argv.args().iter().map(String::as_str))
            .chain(["sh", "two words"]),
    )
    .unwrap();
    spec.command.cwd = Some("/tmp".parse().unwrap());
    spec.command.env.insert("PLAIN".into(), "x\"y".into());
    spec.secret_env.insert("SESSION".into(), "hidden".into());
    spec.secrets.insert("TOKEN".into(), "token".into());
    docker.launch(&name, &spec).await.unwrap();
    let ok = "for i in 1 2 3 4 5 6 7 8 9; do [ -e /tmp/ok ] && exit; sleep 1; done; exit 1";
    stdout(&docker, &name, sh(ok)).await;

    let mut command = sh("pwd; echo \"$SECRET\"");
    command.cwd = Some("/etc".parse().unwrap());
    command.env.insert("SECRET".into(), " # a=b ".into());
    assert_eq!(stdout(&docker, &name, command).await, "/etc\n # a=b \n");
    let child = docker.spawn(&name, sh("cat; exit 7")).await.unwrap();
    let echoed = run(child, b"in", LIMITS).await.unwrap();
    assert_eq!(echoed.exit, Exit::Code(7));
    assert_eq!(echoed.stdout, b"in");
    docker.stop(&name).await.unwrap();
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn ending_a_process_ends_what_it_started() {
    let (docker, name) = (Docker::new(), name());
    docker.launch(&name, &idle()).await.unwrap();
    let count = || async {
        let script = r#"n=0; for p in /proc/[0-9]*; do
            [ "$(tr '\0' ' ' < $p/cmdline 2>/dev/null)" = "sleep 300 " ] && n=$((n + 1))
        done; echo $n"#;
        stdout(&docker, &name, sh(script))
            .await
            .trim()
            .parse::<u32>()
            .unwrap()
    };
    let busy = "sleep 300 & setsid sleep 300 & sleep 300";

    let mut child = docker.spawn(&name, sh(busy)).await.unwrap();
    sleep(Duration::from_secs(1)).await;
    assert!(count().await >= 3);
    child.kill().await.unwrap();
    assert_eq!(count().await, 0);

    // Before the process has had time to start.
    docker
        .spawn(&name, sh(busy))
        .await
        .unwrap()
        .kill()
        .await
        .unwrap();
    sleep(Duration::from_secs(1)).await;
    assert_eq!(count().await, 0);

    let child = docker.spawn(&name, sh(busy)).await.unwrap();
    sleep(Duration::from_secs(1)).await;
    drop(child);
    let ended = async {
        while count().await > 0 {
            sleep(Duration::from_millis(100)).await;
        }
    };
    timeout(LIMITS.time, ended)
        .await
        .expect("dropped processes survived");
    docker.stop(&name).await.unwrap();
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn what_was_not_granted_or_fails_to_prepare_leaves_nothing() {
    let (store, startup) = startup("echo sorry >&2; exit 4");
    let docker = Docker::new()
        .with_store(store, LIMITS.time)
        .grant_volume("data", "covalence-test-unused")
        .unwrap()
        .grant_secret("token", "hidden");
    let name = name();
    let refused = async |change: &dyn Fn(&mut SandboxSpec)| {
        let mut spec = idle();
        change(&mut spec);
        let refused = docker.launch(&name, &spec).await;
        let health = docker.status(&name).await.unwrap().health;
        assert_eq!(health, Health::Missing);
        match refused {
            Err(Error::Refused { reason }) => reason,
            other => panic!("{other:?}"),
        }
    };
    let setup = refused(&|spec| spec.startup = Some(startup.clone())).await;
    assert!(setup.contains("sorry"), "{setup}");
    let slow = refused(&|spec| {
        let setup = Argv::new(["sleep", "60"]).unwrap();
        let startup = startup.clone();
        spec.startup = Some(Startup {
            setup: Some(setup),
            ..startup
        });
        spec.startup_seconds = NonZeroU32::new(5);
    })
    .await;
    assert!(slow.contains("too long"), "{slow}");
    refused(&|spec| spec.image = "covalence.invalid/none".into()).await;
    refused(&|spec| {
        spec.secrets.insert("TOKEN".into(), "other".into());
    })
    .await;
    refused(&|spec| {
        spec.labels.insert("covalence.until".into(), "0".into());
    })
    .await;
    refused(&|spec| {
        spec.command.env.insert("KEY".into(), "two\nlines".into());
    })
    .await;
    refused(&|spec| {
        spec.policy.requirements.mounts.push(Mount {
            volume: "other".into(),
            target: "/data".parse().unwrap(),
            read_only: true,
        });
    })
    .await;
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn only_expired_sandboxes_are_removed() {
    let (docker, old, new, unbounded) = (Docker::new(), name(), name(), name());
    let mut brief = idle();
    brief.lifetime_seconds = NonZeroU32::new(1);
    docker.launch(&old, &brief).await.unwrap();
    docker.launch(&new, &idle()).await.unwrap();
    let mut forever = idle();
    forever.lifetime_seconds = None;
    docker.launch(&unbounded, &forever).await.unwrap();
    becomes(&docker, &old, Health::Ended).await;
    // Other tests share the daemon, so only look for these two.
    sleep(Duration::from_secs(2)).await;
    let now = Timestamp::from(std::time::SystemTime::now());
    let removed = docker.remove_expired(now).await.unwrap();
    assert!(removed.contains(&old));
    assert!(!removed.contains(&new) && !removed.contains(&unbounded));
    let health = async |name| docker.status(name).await.unwrap().health;
    assert_eq!(health(&old).await, Health::Missing);
    for name in [&new, &unbounded] {
        assert_eq!(health(name).await, Health::Up);
        docker.stop(name).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn volumes_survive_and_can_be_read_only() {
    let (writer, reader) = (name(), name());
    let volume = format!("covalence-{writer}");
    let docker = Docker::new().grant_volume("data", &volume).unwrap();
    let mounting = |script, read_only| {
        let mut spec = spec(sh(script));
        spec.policy.requirements.mounts = vec![Mount {
            volume: "data".into(),
            target: "/persist".parse().unwrap(),
            read_only,
        }];
        spec
    };
    let write = mounting("echo saved > /persist/file", false);
    docker.launch(&writer, &write).await.unwrap();
    becomes(&docker, &writer, Health::Ended).await;
    docker.stop(&writer).await.unwrap();
    let read = mounting("while :; do sleep 1; done", true);
    docker.launch(&reader, &read).await.unwrap();
    let script = sh("! touch /persist/other 2>/dev/null && cat /persist/file");
    assert_eq!(stdout(&docker, &reader, script).await, "saved\n");
    docker.stop(&reader).await.unwrap();
    let removed = std::process::Command::new("docker")
        .args(["volume", "rm", &volume])
        .output();
    assert!(removed.unwrap().status.success());
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn an_entrypoint_can_change_user_only_with_the_capabilities_for_it() {
    let (least, name) = (Docker::new(), name());
    let become_nobody = |script| {
        let argv = Argv::new(["su", "nobody", "-s", "/bin/sh", "-c", script]);
        Command::new(argv.unwrap())
    };
    least.launch(&name, &idle()).await.unwrap();
    let child = least.spawn(&name, become_nobody("true")).await.unwrap();
    let refused = run(child, b"", LIMITS).await.unwrap();
    assert_ne!(refused.exit, Exit::Code(0));
    least.stop(&name).await.unwrap();

    let docker = Docker::new().cap_add("SETUID").unwrap();
    let docker = docker.cap_add("SETGID").unwrap();
    let mut spec = spec(become_nobody("id -un > /tmp/user; exec sleep 300"));
    spec.lifetime_seconds = NonZeroU32::new(10);
    docker.launch(&name, &spec).await.unwrap();
    let user =
        "until [ -s /tmp/user ]; do sleep 0.1; done; cat /tmp/user; grep CapEff /proc/self/status";
    let seen = stdout(&docker, &name, sh(user)).await;
    assert_eq!(seen, "nobody\nCapEff:\t00000000000000c0\n");
    // Root in the container can no longer signal it, but it still ends in time.
    timeout(
        Duration::from_secs(30),
        becomes(&docker, &name, Health::Ended),
    )
    .await
    .expect("the sandbox outlived its lifetime");
    docker.stop(&name).await.unwrap();
}

#[test]
fn only_capabilities_that_docker_gives_by_default_can_be_added() {
    for capability in [
        "ALL",
        "SYS_ADMIN",
        "CAP_SETUID",
        "setuid",
        "SETUID,KILL",
        "",
    ] {
        let refused = Docker::new().cap_add(capability);
        assert!(matches!(refused, Err(Error::Config { .. })), "{capability}");
    }
}

#[test]
fn a_network_must_isolate_containers() {
    for name in ["host", "none", "container:other", ""] {
        let refused = Docker::new().with_network(name);
        assert!(matches!(refused, Err(Error::Config { .. })), "{name}");
    }
}

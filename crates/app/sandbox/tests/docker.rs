//! The Docker provider against a real daemon.
//!
//! Set `COVALENCE_TEST_IMAGE` to use a local image other than `alpine:3.22`.
#![cfg(all(unix, feature = "host"))]

use std::{io::Cursor, time::Duration};

use covalence_app_sandbox::{
    Attachments, ContentRef, ImageRef, Item, ItemRef, Record, SandboxId, SchemaRef, Timestamp,
    sandbox::{Argv, Child as _, Command, Environment, Exit, Policy, SandboxRoot, Startup},
};
use covalence_app_sandbox::{
    Docker, DockerError as Error,
    capabilities::{Exec as _, Health, Mount, Requirements, SandboxProvider as _, Suspend as _},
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

fn put(store: &MemoryCas, record: Vec<u8>) -> covalence_app_sandbox::Link {
    store.put_bdasl(record.into()).unwrap()
}

struct Setup {
    store: MemoryCas,
    image: ImageRef,
    file: ItemRef,
    chunked: ItemRef,
}

impl Setup {
    fn new() -> Self {
        let store = MemoryCas::default();
        let text = |text: &str| Value::String(text.into()).encode().unwrap();
        let image = ImageRef::new(put(&store, text("image"))).unwrap();
        let schema = SchemaRef::new(put(&store, text("schema"))).unwrap();
        let item = |data| {
            put(&store, Item { schema, data }.encode().unwrap())
                .try_into()
                .unwrap()
        };
        let cid: Cid = store.put(b"notes".as_slice().into()).unwrap();
        let file = item(ContentRef::new(cid.cast().unwrap()).unwrap());
        let sha256 = Sha256::of(b"in three blocks");
        let sha256: Cid = sha256.into();
        let sha256 = *sha256.digest().first_chunk().unwrap();
        let mut source = Cursor::new(b"in three blocks");
        let chunked = ChunkedFile::store(&store, &mut source, 15, sha256, 6).unwrap();
        let manifest = put(&store, chunked.to_value().encode().unwrap());
        let chunked = item(ContentRef::new(manifest).unwrap());
        Self {
            store,
            image,
            file,
            chunked,
        }
    }

    fn sandbox(&self, setup: &str, hosts: &[&str]) -> SandboxId {
        self.with_requirements(setup, hosts, Default::default())
    }

    fn with_requirements(
        &self,
        setup: &str,
        hosts: &[&str],
        requirements: Requirements,
    ) -> SandboxId {
        let inputs = [("a/b/notes", self.file), ("big file", self.chunked)];
        let inputs = inputs.map(|(name, item)| (name.parse().unwrap(), item));
        let startup = Startup {
            cwd: "/work/tree".parse().unwrap(),
            setup: Some(Argv::new(["sh", "-c", setup]).unwrap()),
            inputs: Attachments::new(inputs).unwrap(),
        };
        let policy = Policy {
            requirements,
            cpu_millis: 500.try_into().unwrap(),
            memory_mib: 64.try_into().unwrap(),
            https_hosts: hosts.iter().map(|host| host.parse().unwrap()).collect(),
        };
        let environment = Environment {
            image: self.image,
            startup: put(&self.store, startup.encode().unwrap())
                .try_into()
                .unwrap(),
            policy: put(&self.store, policy.encode().unwrap())
                .try_into()
                .unwrap(),
        };
        let environment = put(&self.store, environment.encode().unwrap());
        let root = SandboxRoot::new(environment.try_into().unwrap());
        put(&self.store, root.encode().unwrap()).try_into().unwrap()
    }

    fn docker(self) -> Docker<MemoryCas> {
        let image = std::env::var("COVALENCE_TEST_IMAGE").unwrap_or("alpine:3.22".into());
        Docker::new(self.store, [(self.image, image)].into(), LIMITS.time)
    }
}

fn at(seconds: u64) -> Timestamp {
    Timestamp::from_timestamp(seconds as i64, 0).unwrap()
}

async fn stdout(docker: &Docker<MemoryCas>, id: SandboxId, command: Command) -> String {
    let output = run(docker.spawn(id, command).await.unwrap(), b"", LIMITS)
        .await
        .unwrap();
    assert_eq!(
        output.exit,
        Exit::Code(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn a_sandbox_lives_from_create_to_destroy() {
    let setup = Setup::new();
    let id = setup.sandbox("cat a/b/notes 'big file' > made; echo once >> count", &[]);
    let docker = setup.docker();
    assert_eq!(docker.health(id).await.unwrap(), Health::Missing);
    // Overlapping and repeated requests make one sandbox and prepare it once.
    let (first, second) = tokio::join!(
        docker.create(id, at(1 << 32)),
        docker.create(id, at(1 << 32))
    );
    first.and(second).unwrap();
    docker.create(id, at(1 << 32)).await.unwrap();
    assert!(matches!(docker.health(id).await.unwrap(), Health::Up));
    assert_eq!(
        stdout(&docker, id, sh("cat made count")).await,
        "notesin three blocksonce\n"
    );

    let mut command = sh("pwd; echo \"$SECRET\"; test -z \"$OUTSIDE\"");
    command.cwd = Some("/tmp".parse().unwrap());
    command.env.insert("SECRET".into(), " # a=b ".into());
    assert_eq!(stdout(&docker, id, command).await, "/tmp\n # a=b \n");
    let echoed = run(
        docker.spawn(id, sh("cat; exit 7")).await.unwrap(),
        b"in",
        LIMITS,
    );
    let echoed = echoed.await.unwrap();
    assert_eq!(
        (echoed.exit, echoed.stdout),
        (Exit::Code(7), b"in".to_vec())
    );

    docker.suspend(id).await.unwrap();
    assert_eq!(docker.health(id).await.unwrap(), Health::Suspended);
    docker.resume(id).await.unwrap();
    assert_eq!(stdout(&docker, id, sh("cat count")).await, "once\n");

    docker.destroy(id).await.unwrap();
    docker.destroy(id).await.unwrap();
    assert_eq!(docker.health(id).await.unwrap(), Health::Missing);
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn ending_a_process_ends_what_it_started() {
    let setup = Setup::new();
    let id = setup.sandbox("true", &[]);
    let docker = setup.docker();
    docker.create(id, at(1 << 32)).await.unwrap();
    let count = || async {
        let script = r#"n=0; for p in /proc/[0-9]*; do
            [ "$(tr '\0' ' ' < $p/cmdline 2>/dev/null)" = "sleep 300 " ] && n=$((n + 1))
        done; echo $n"#;
        stdout(&docker, id, sh(script))
            .await
            .trim()
            .parse::<u32>()
            .unwrap()
    };
    let busy = "sleep 300 & setsid sleep 300 & sleep 300";

    let mut child = docker.spawn(id, sh(busy)).await.unwrap();
    sleep(Duration::from_secs(1)).await;
    assert!(count().await >= 3);
    child.kill().await.unwrap();
    assert_eq!(count().await, 0);

    // Before the process has had time to start.
    docker
        .spawn(id, sh(busy))
        .await
        .unwrap()
        .kill()
        .await
        .unwrap();
    sleep(Duration::from_secs(1)).await;
    assert_eq!(count().await, 0);

    let child = docker.spawn(id, sh(busy)).await.unwrap();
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
    docker.destroy(id).await.unwrap();
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn what_cannot_be_enforced_or_prepared_leaves_nothing() {
    let setup = Setup::new();
    let networked = setup.sandbox("true", &["example.com"]);
    let foreign = Requirements {
        extensions: [("example.com/region".into(), "eu".into())].into(),
        ..Default::default()
    };
    let foreign = setup.with_requirements("true", &[], foreign);
    let broken = setup.sandbox("echo sorry >&2; exit 4", &[]);
    let docker = setup.docker();
    for id in [networked, foreign] {
        let refused = docker.create(id, at(1 << 32)).await;
        assert!(
            matches!(refused, Err(Error::Unsupported { .. })),
            "{refused:?}"
        );
    }
    match docker.create(broken, at(1 << 32)).await {
        Err(Error::Setup {
            exit: Exit::Code(4),
            stderr,
        }) => assert_eq!(stderr, "sorry"),
        other => panic!("{other:?}"),
    }
    for id in [networked, foreign, broken] {
        assert_eq!(docker.health(id).await.unwrap(), Health::Missing);
    }
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn only_expired_sandboxes_are_removed() {
    let setup = Setup::new();
    let (old, new) = (setup.sandbox("true", &[]), setup.sandbox("true", &[]));
    let docker = setup.docker();
    docker.create(old, at(1000)).await.unwrap();
    docker.create(new, at(3000)).await.unwrap();
    assert!(
        docker
            .remove_expired(at(2000))
            .await
            .unwrap()
            .contains(&old)
    );
    assert_eq!(docker.health(old).await.unwrap(), Health::Missing);
    assert!(matches!(docker.health(new).await.unwrap(), Health::Up));
    docker.destroy(new).await.unwrap();
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn only_granted_volumes_survive_recreation() {
    let setup = Setup::new();
    let mount = Mount {
        volume: "data".into(),
        target: "/persist".parse().unwrap(),
        read_only: false,
    };
    let writer = setup.with_requirements(
        "echo saved > /persist/file",
        &[],
        Requirements {
            mounts: vec![mount.clone()],
            ..Default::default()
        },
    );
    let reader = setup.with_requirements(
        "true",
        &[],
        Requirements {
            mounts: vec![Mount {
                read_only: true,
                ..mount
            }],
            ..Default::default()
        },
    );
    let mut docker = setup.docker();
    assert!(matches!(
        docker.create(writer, at(3000)).await,
        Err(Error::Unsupported { .. })
    ));
    let volume = format!("test-{writer}");
    docker.grant_volume("data".into(), volume.clone()).unwrap();
    docker.create(writer, at(3000)).await.unwrap();
    docker.destroy(writer).await.unwrap();
    docker.create(reader, at(3000)).await.unwrap();
    assert_eq!(
        stdout(
            &docker,
            reader,
            sh("! touch /persist/other && cat /persist/file")
        )
        .await,
        "saved\n"
    );
    docker.destroy(reader).await.unwrap();
    assert!(
        std::process::Command::new("docker")
            .args(["volume", "rm", &volume])
            .output()
            .unwrap()
            .status
            .success()
    );
}

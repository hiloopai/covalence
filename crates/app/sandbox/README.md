# Sandbox capabilities and Docker execution

Describe a sandbox by its image, setup, inputs and policy. A [content identifier
(CID)](https://dasl.ing/cid.html) names each record in a content-addressed
store (CAS). The records use [DASL](https://dasl.ing/) values encoded as
[DRISL](https://dasl.ing/drisl.html), a deterministic CBOR profile.

## Provider contract

Only create, observe and destroy are required. An operation that needs more
bounds its provider by the corresponding trait in `capabilities`.

| Need | Contract |
| --- | --- |
| CPU and RAM limits, GPU model and count, disk capacity, Docker in the guest | `Policy` and `Requirements` |
| Deny outbound traffic, allow named HTTPS hosts or request internet access | `Policy` and `Requirements` |
| Storage that survives deletion, including read-only access | Named `Mount` grants |
| Private filesystem restore or fork | `Snapshots` |
| Sleep and wake with files or with live processes | `Suspend` and `Continuity` |
| Fresh setup or a prepared environment | `reuse_setup` and `Preparation` |
| Absolute deadline, extension, idle timeout | `create`, `Renew` and `idle_seconds` |
| Process pipes, interactive terminals and resize | `Exec`, `Pty` and `Terminal` |
| Uploads, downloads and tree synchronization | `Files` and `SyncTree` |
| TCP forwarding, HTTP previews and tunnels | `Ports` |
| Live CPU, memory, disk and GPU samples | `Telemetry` |
| Anything else a provider offers | `Requirements::extensions` |

The distinction matters on hosted providers. See
[Modal snapshots](https://modal.com/docs/guide/sandbox-snapshots),
[Cloudflare snapshots](https://developers.cloudflare.com/containers/guides/snapshots/),
[E2B persistence](https://e2b.dev/docs/sandbox/persistence),
[Daytona volumes](https://www.daytona.io/docs/en/volumes/) and
[Sprites checkpoints](https://docs.fly.io/sprites/concepts/checkpoints).
Check mount coverage, retention and process continuity separately.
A resource reservation does not imply a hard limit.

## Adding a provider

Implement `SandboxProvider`, then each capability the provider has. Nothing
in this crate lists providers, so yours can live in any crate. This one runs
commands on the host without isolation, which can be useful in tests:

```rust
# #[cfg(all(feature = "host", unix))] {
use std::{collections::BTreeSet, io, sync::Mutex};

use covalence_app_sandbox::{
    SandboxId, Timestamp,
    capabilities::{Exec, Health, SandboxProvider},
    sandbox::Command,
};
use covalence_lib_process::local::{self, LocalChild};

#[derive(Default)]
struct Unisolated(Mutex<BTreeSet<SandboxId>>);

impl SandboxProvider for Unisolated {
    type Error = io::Error;

    async fn create(&self, id: SandboxId, _until: Timestamp) -> io::Result<()> {
        // A real provider loads the policy and refuses what it cannot enforce.
        self.0.lock().unwrap().insert(id);
        Ok(())
    }

    async fn health(&self, id: SandboxId) -> io::Result<Health> {
        let up = self.0.lock().unwrap().contains(&id);
        Ok(if up { Health::Up } else { Health::Missing })
    }

    async fn destroy(&self, id: SandboxId) -> io::Result<()> {
        self.0.lock().unwrap().remove(&id);
        Ok(())
    }
}

impl Exec for Unisolated {
    type Child = LocalChild;

    async fn spawn(&self, _id: SandboxId, command: Command) -> io::Result<LocalChild> {
        local::spawn(&command)
    }
}
# }
```

## Running commands

The default `host` feature includes the Docker provider on Unix. Disable
it for portable records and capabilities.

[`capabilities::Exec`] returns a [`sandbox::Child`] from
`covalence-lib-process`. Feed the child to a streaming protocol or collect
bounded output with `covalence_lib_process::run`. The same interface
works with ordinary Unix processes. Those run as the host user.

## Docker

`Docker` uses the `docker` command. You choose which local image stands for
each image link, so a record cannot name an image to pull.

- The container has no network, no Linux capabilities and the CPU, memory and
  process limits of its policy. A policy that lists HTTPS hosts is refused,
  because Docker alone cannot enforce it.
- The image needs `sh`, `cat`, `grep`, `mkdir` and `tail`.
- An input is staged from a raw block or a `ChunkedFile` of
  `covalence-cas-client`. Directory trees are refused.
- Suspending stops the container and keeps its files. Processes end.
- Only explicitly granted named volumes may be mounted. Docker retains
  them after destruction. The operator owns volume cleanup and access control.
- Other additional launch requirements are refused. Setup runs on first
  creation. A retry uses the prepared container with the same identity.
- Docker does not expire containers. Call `Docker::remove_expired` regularly.

A container shares the host's kernel. Use a stronger boundary for code you do
not trust.

Docker tests are ignored by default. With Docker running, use
`cargo test -p covalence-app-sandbox -- --ignored`.

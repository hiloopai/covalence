# Portable sandboxes

Launch a sandbox from one [`launch::SandboxSpec`] with any provider: a Docker
daemon, an HTTP gateway or your own. A caller asks for what it needs and never
branches on which provider it has.

```rust
use covalence_app_sandbox::{
    launch::{Name, SandboxSpec},
    provider::{Error, Providers, Status},
};

/// Run the spec on the first provider that has all it asks for.
async fn run(providers: &Providers, name: &Name, spec: &SandboxSpec) -> Result<Status, Error> {
    let (_, provider) = providers.supporting(spec).next().expect("a provider");
    provider.launch(name, spec).await
}
```

A sandbox can also be recorded: its image, setup, inputs and policy. A [content
identifier (CID)](https://dasl.ing/cid.html) names each record in a
content-addressed store (CAS). The records use [DASL](https://dasl.ing/) values
encoded as [DRISL](https://dasl.ing/drisl.html), a deterministic CBOR profile.
`SandboxSpec::from_workspace` turns loaded records into a spec.

## Provider contract

[`provider::SandboxProvider`] has `capabilities`, `launch`, `status` and `stop`,
and `suspend` and `resume` for providers that can. Each can be repeated with
the same [`launch::Name`]. Derive the name from the record a sandbox works for. A repeated launch then
finds the first sandbox instead of starting another.

Every provider enforces the CPU and memory limits, sets the variables, and
ends the sandbox with its main process. Anything else is a
[`launch::LaunchOption`]. A provider lists those it can enforce, and
**refuses a spec that uses another** with `Error::Unsupported`, which names
each one:

| Option | Asks for | Docker | Gateway |
| --- | --- | --- | --- |
| `caches` | Start from a saved cache | no | default |
| `cwd` | A directory for the main process | yes | can enable |
| `deny_egress` | No outbound traffic | yes | can enable |
| `disk_gib` | A disk of this size | no | default |
| `gpu` | GPUs of a model and count | no | default |
| `https_hosts` | Outbound traffic only to these hosts | no | can enable |
| `identity_url` | A signed identity on requests to this host | no | can enable |
| `idle_seconds` | An end after this long without activity | no | can enable |
| `internet` | Outbound traffic | with a network | default |
| `labels` | Labels for the operator's tools | yes | can enable |
| `lifetime_seconds` | An end this long after the start, whatever it is doing | yes | default |
| `mounts` | Named persistent volumes, also read-only | with a grant | can enable |
| `nested_docker` | A Docker daemon in the guest | no | can enable |
| `ports` | TCP ports, reached through `Status::endpoints` | with a network | can enable |
| `secret_env` | Variables that only this sandbox can ever hold | yes | can enable |
| `secrets` | Variables whose values the provider holds | with a grant | can enable |
| `startup` | Staged files and a setup command | with a store | no |
| `startup_seconds` | Give up unless it is up this long after the launch | yes | can enable |
| `suspend_on_idle` | Suspend it once idle, instead of ending it | no | can enable |
| `unbounded` | No lifetime: run until stopped | yes | can enable |
| `example.com/region` | Your own requirement, named by its owner | no | can enable |

Two options stand for something left out, so that no provider can quietly do
otherwise. A policy that allows neither internet access nor any hosts asks for
`deny_egress`. A spec without a lifetime asks for `unbounded`.

Never put a secret in `env`, the arguments or a label. A provider may keep those in
templates and snapshots that other sandboxes start from. **A provider that
cannot keep `secret_env` out of them must refuse it**, by not listing the option.

With such a provider, a sandbox can collect its secrets while it runs. Give it an
`identity_url`. The provider sets the `Authorization` header of its requests to
that host to a short-lived signed token that names the sandbox, so neither the
sandbox nor a snapshot holds a credential. The form of the token is the
provider's. Your service must check its signature, its expiry and which sandbox
it names before it hands anything out.

A launch can return while the sandbox waits for capacity or setup. Its status is
then `Starting`. Poll `status`, and set `startup_seconds` to bound the wait.

A spec can hold secrets, and anyone who can read a store can read its records,
so a spec is not a record.

## Suspend and resume

`ProviderCapabilities::suspend` says what survives a suspend. `Continuity::Files`
keeps the disk and ends the processes. `Continuity::Memory` also keeps memory
and every process. `None` means the provider cannot suspend.

- `suspend` and `resume` ask, and can return before it is done. Poll `status`.
- A suspended sandbox stays so until `resume` or `stop`. A repeated launch does
  not wake it. Its lifetime goes on.
- `suspend_on_idle` names the least that must survive. A provider that keeps
  only files refuses a spec that needs memory.
- A service that keeps nothing of an idle sandbox **ends** it. It has
  `idle_seconds` but not `suspend_on_idle`.

## More than launching

Some providers can do more with a running sandbox. An operation that needs it
bounds its provider by the trait in `capabilities`:

| Need | Trait |
| --- | --- |
| Process pipes, interactive terminals and resize | `Exec`, `Pty` and `Terminal` |
| Private filesystem restore or fork | `Snapshots` |
| A prepared environment | `Preparation` |
| A later deadline | `Renew` |
| Uploads, downloads and tree synchronization | `Files` and `SyncTree` |
| TCP forwarding, HTTP previews and tunnels | `Ports` |
| Live CPU, memory, disk and GPU samples | `Telemetry` |

Check mount coverage, retention and process continuity separately.
A resource reservation does not imply a hard limit.

## Adding a provider

Implement `SandboxProvider`, then each further trait the provider has. Nothing
in this crate lists providers, so yours can live in any crate. This one runs
commands on the host without isolation, which can be useful in tests:

```rust
# #[cfg(all(feature = "host", unix))] {
use std::{collections::BTreeMap, sync::Mutex};

use covalence_app_sandbox::{
    launch::{LaunchOption, Name, SandboxSpec},
    provider::{Error, Health, ProviderCapabilities, SandboxProvider, Status, async_trait},
    sandbox::Child as _,
};
use covalence_lib_process::local::{self, LocalChild};

#[derive(Default)]
struct Unisolated(Mutex<BTreeMap<Name, LocalChild>>);

fn lost(error: std::io::Error) -> Error {
    Error::Unavailable { source: error.into() }
}

#[async_trait]
impl SandboxProvider for Unisolated {
    fn capabilities(&self) -> ProviderCapabilities {
        use LaunchOption::*;
        ProviderCapabilities::new([Cwd, Internet, Unbounded])
    }

    async fn launch(&self, name: &Name, spec: &SandboxSpec) -> Result<Status, Error> {
        spec.check(&self.capabilities())?;
        // A real provider also enforces the limits.
        let mut running = self.0.lock().unwrap();
        if !running.contains_key(name) {
            running.insert(name.clone(), local::spawn(&spec.command).map_err(lost)?);
        }
        Ok(Health::Up.into())
    }

    async fn status(&self, name: &Name) -> Result<Status, Error> {
        let up = self.0.lock().unwrap().contains_key(name);
        Ok(if up { Health::Up } else { Health::Missing }.into())
    }

    async fn stop(&self, name: &Name) -> Result<(), Error> {
        let child = self.0.lock().unwrap().remove(name);
        match child {
            Some(mut child) => child.kill().await.map_err(lost),
            None => Ok(()),
        }
    }
}
# }
```

`tests/conformance.rs` holds every provider to the same suite. Copy it to
check your own.

## Running commands

The default `host` feature includes the Docker provider on Unix. Disable
it for portable records and capabilities.

[`capabilities::Exec`] returns a [`sandbox::Child`] from
`covalence-lib-process`. Feed the child to a streaming protocol or collect
bounded output with `covalence_lib_process::run`. The same interface
works with ordinary Unix processes. Those run as the host user.

## Tracing calls

[`Traced`] wraps any provider and records a `tracing` span for each call, such
as `sandbox.launch` or `sandbox.exec`. It has the provider, sandbox name,
health, image and resources, but no command, variables or error message.
`covalence-lib-telemetry` lists the attributes.

## HTTP gateway

The `gateway` feature adds `gateway::Gateway`, a client for an HTTP service
that launches sandboxes. The service keeps the provider's credentials and
client library, so a host can use any provider without linking it.

Each request is a `POST` of JSON with a bearer token:

| Path | Body | Success |
| --- | --- | --- |
| `/sandboxes/launch` | `name`, `spec` | 200 with a sandbox, new or existing |
| `/sandboxes/get` | `name` | 200 with a sandbox, or `null` if there is none |
| `/sandboxes/stop` | `name` | 204, also if there is none |
| `/sandboxes/suspend` | `name` | 200 as for `get`. Only if the service can suspend |
| `/sandboxes/resume` | `name` | 200 as for `get`. Only if the service can suspend |

```json
{
  "name": "run-1",
  "spec": {
    "image": "registry.example/agent@sha256:...",
    "command": ["agent", "--serve"],
    "env": {"LOG_LEVEL": "info"},
    "resources": {"cpu": 2.0, "memoryMiB": 4096, "gpu": {"type": "H100", "count": 1}, "diskGiB": 100},
    "lifetimeS": 3600,
    "caches": []
  }
}
```

`gpu` is `null` and `caches` is empty if the spec does not use them. Without
`lifetimeS` the sandbox is `unbounded`. Any other
option adds its own field to `spec`, and only when it is used:

| Option | Field |
| --- | --- |
| `cwd` | `"cwd": "/work"` |
| `deny_egress`, `https_hosts` | `"egress": []`, or the hosts. Without it, internet access is allowed |
| `disk_gib` | `"diskGiB"` in `resources` |
| `identity_url` | `"identityUrl": "https://boot.example.com/start"` |
| `idle_seconds` | `"idleS": 600` |
| `labels` | `"labels": {"team": "tools"}` |
| `mounts` | `"mounts": [{"volume": "data", "target": "/data", "readOnly": false}]` |
| `nested_docker` | `"docker": true` |
| `ports` | `"ports": [8080]` |
| `secret_env` | `"secretEnv": {"SESSION_TOKEN": "..."}`. Never keep it in anything shared |
| `secrets` | `"secrets": {"API_TOKEN": "name-of-the-secret"}` |
| `startup_seconds` | `"startupS": 120` |
| `suspend_on_idle` | `"suspendOnIdle": "files"` or `"memory"`, with `idleS` |
| Your own | `"extensions": {"example.com/region": "eu"}` |

- `Gateway::with_options` says which options the service enforces, and
  `Gateway::with_suspend` what it keeps of a suspended sandbox. Anything else is
  refused before a request. **A service must refuse a field it does not know.**
- A sandbox has its `name` and a `state`: `pending`, `starting`, `running`,
  `suspending`, `suspended` or `ended`. Its `endpoints` give the URL of each
  exposed port, as in `{"8080": "https://..."}`. Other fields are ignored.
- **A launch answered with 422 is refused for good.** After any other failure
  the call may have taken effect. Every call can be repeated with the same
  name, and the caller decides when.

## Docker

`Docker` uses the `docker` command and local images. It never pulls one.

- The container has the CPU, memory and process limits of its policy. It has no
  Linux capabilities unless you add them with `Docker::cap_add`. An entrypoint
  that changes user needs `SETUID` and `SETGID`. It has no network unless you name one with
  `with_network` and the policy asks for internet access.
- The image needs `sh`, `cat`, `date`, `grep`, `mkdir`, `sleep`, `tail` and
  `touch`, and a writable `/tmp`.
- A named volume or a secret is refused unless you granted it. Docker keeps
  the volumes when a sandbox is removed, and you own their cleanup.
- Setup runs once. The main process starts after it. An input is staged from
  a raw block or a `ChunkedFile` of `covalence-cas-client`. Directory trees
  are refused.
- Suspending stops the container and keeps its files. Resuming starts the
  main process again.
- An exposed port is published on `127.0.0.1` of the Docker host.
- The container ends itself at the end of its lifetime, but stays visible. Processes in
  it could prevent that, so also call `Docker::remove_expired` regularly.

A container shares the host's kernel. Use a stronger boundary for code you do
not trust.

Docker tests are ignored by default. With Docker running, use
`cargo test -p covalence-app-sandbox --features gateway -- --ignored`.

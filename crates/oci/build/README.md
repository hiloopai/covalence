# Image builds

Turn a content-addressed recipe into an image in a registry, once. Build with
a [BuildKit](https://github.com/moby/buildkit) daemon or with your own builder.
Get back a reference that can never change.

```rust
use covalence_oci_build::{Builds, RecipeRef, builder::{Builder, Error}};

/// Build a recipe unless that was done before, and say what to run.
async fn image(builds: &Builds, builder: &dyn Builder, recipe: RecipeRef) -> Result<String, Error> {
    let build = builds.ensure(recipe, builder).await?;
    Ok(build.image.into()) // ghcr.io/acme/app@sha256:...
}
```

An image follows the [OCI image specification](https://github.com/opencontainers/image-spec/tree/v1.1.1).
A [content identifier (CID)](https://dasl.ing/cid.html) names each record in a
content-addressed store (CAS) by a hash of its bytes.

| Part | What it is | Where |
| --- | --- | --- |
| [`Recipe`] | A Dockerfile, a build context and every other declared input, pinned | `covalence-cas-oci` |
| [`RecipeRef`] | The CID of a stored recipe. **This is the key of a build** | `covalence-cas-oci::ingest_recipe` |
| [`builder::Builder`] | Turns a recipe into an image in a registry | [`BuildKit`], or yours |
| [`Build`] | The record of the image that a recipe gave | the same CAS |
| [`Builds`] | Finds the build of a recipe, or makes it | the CAS, and a ref in `covalence-cas-refs` |
| [`PinnedImage`] | `registry/name@digest` | `covalence-oci-spec` |

The [design](https://github.com/hiloopai/covalence/blob/main/docs/spec/oci-build.md)
says why the parts are split this way, and what comes next.

## Contract

- **A recipe has one build, or none.** [`Builds::ensure`] stores the build under
  a ref that is only ever created, never moved. If two callers race, the first to
  finish decides, and both get its build.
- **There is no state for a running or failed build.** Nothing has to be cleaned
  up after a crash. Call `ensure` again.
- **To build again, change an input.** A command such as `apt-get update` can
  give another result tomorrow, but the recipe is the same, so its build is too.
  A build argument with a date makes a recipe for each day.
- **Two checkouts of the same files are one recipe** if the context comes from
  `covalence-cas-oci::hash_reproducible_build_context`. Leave `.git` out of it.
- A builder **refuses** what it does not have with `Error::Unsupported`, which
  names each thing: a BuildKit version, a platform, a secret, or package
  snapshots.
- `Error::Failed` means that the recipe did not build, and has the end of the log.
  After `Error::Unavailable`, repeat the call.

## BuildKit

[`BuildKit`] runs `buildctl` against a local or remote daemon.

```rust
# #[cfg(all(feature = "buildkit", unix))] {
use std::time::Duration;
use covalence_oci_build::BuildKit;

let hour = Duration::from_secs(3600);
let local = BuildKit::new("docker-container://buildkitd", "ghcr.io/acme/app", hour)?;
let remote = BuildKit::new("tcp://builder.example:1234", "ghcr.io/acme/app", hour)?
    .with_tls("/etc/buildkit/tls")?
    .grant_secret("npm", "the value");
# }
# Ok::<(), covalence_oci_build::builder::Error>(())
```

- The daemon must have the BuildKit version in the recipe. It loads the Dockerfile
  frontend and the base images by digest.
- The daemon pushes the image itself, so its layers do not pass through this
  process. To keep an image in a CAS, push it to `covalence-oci-serve`, which
  is a registry on one.
- `BuildKit::arguments` returns the `buildctl` arguments without building.
- The context keeps file contents, modes and times. BuildKit gives copied files
  the owner 0:0 unless the Dockerfile says otherwise. Extended attributes are not
  sent. A context without file metadata is refused.
- A secret is written to a file that only this user can read, for as long as the
  build runs. The recipe has only its ID, so a new value gives the same build.
- Dropping the call ends `buildctl`.

## Sandboxes

`covalence-app-sandbox` takes an image as text and an image record as a link, so
neither crate depends on the other. Link the [`Build`] in the environment, and
give its image to whichever provider launches it:

```rust
use covalence_app_sandbox::{
    EnvironmentRef, Error, ImageRef, PolicyRef, Record as _, StartupRef,
    launch::SandboxSpec,
    sandbox::{Command, Environment, Workspace},
};
use covalence_oci_build::Build;

/// Record what a sandbox starts from.
fn environment(build: &Build, startup: StartupRef, policy: PolicyRef) -> Result<EnvironmentRef, Error> {
    let image = ImageRef::new(build.link()?.link())?;
    Environment { image, startup, policy }.link()
}

/// Describe a sandbox of a recorded environment, whose image link is to `build`.
fn spec(build: &Build, workspace: &Workspace, command: Command) -> SandboxSpec {
    SandboxSpec::from_workspace(workspace, build.image.clone(), command, None)
}
```

## Adding a builder

Implement [`builder::Builder`]. This one gives every recipe the same image, which
can be useful in tests:

```rust
use std::sync::Arc;
use covalence_cas_trait::Cas;
use covalence_oci_build::{
    Build, PinnedImage, RecipeRef,
    builder::{Builder, Capabilities, Error, async_trait, load},
};
use covalence_oci_spec::media_type;

struct Fixed(PinnedImage);

#[async_trait]
impl Builder for Fixed {
    async fn capabilities(&self) -> Result<Capabilities, Error> {
        Ok(Capabilities {
            buildkit_version: "v0.35.2".into(),
            platforms: ["linux/amd64".into()].into(),
            ..Default::default()
        })
    }

    async fn build(&self, store: Arc<dyn Cas>, recipe: RecipeRef) -> Result<Build, Error> {
        let inputs = load(store, recipe).await?;
        self.capabilities().await?.check(&inputs)?;
        Ok(Build {
            recipe,
            image: self.0.clone(),
            media_type: media_type::OCI_MANIFEST.into(),
            size: 1,
        })
    }
}
```

`tests/conformance.rs` holds every builder to the same suite. Copy it to check
your own. With a daemon, also run

```sh
COVALENCE_TEST_BUILDKIT=docker-container://buildkitd \
  cargo test -p covalence-oci-build -- --ignored
```

# Container images as a core primitive

Status: the parts marked *here* or *exists* below are implemented. The rest is
the plan, in the [order of work](#order-of-work).

Anything that runs in a container needs an image. This design gives Covalence
one way to get one: **store what the image is made from, build it once, and pass
on a reference that can never change.** The same few parts serve sandboxes,
services, tests and release images.

Two ideas carry it:

- **The recipe is the key.** A recipe holds every declared input of a build and
  is stored in a content-addressed store (CAS). Its
  [content identifier (CID)](https://dasl.ing/cid.html) says which build is
  wanted, so nobody has to invent a cache key.
- **A finished build is a fact.** It is an immutable record under a name that is
  created once. There is no table of jobs with states to keep in step.

## What exists

This design adds one crate and a little glue to what is there. It has no second
image model, recipe, registry or file format.

| Part | Where | Status |
| --- | --- | --- |
| Digests, descriptors, manifests, platforms, names | `crates/oci/spec` | exists |
| `Repository`, `PinnedImage` (`registry/name@digest`) | `crates/oci/spec` | *here* |
| Recipes, build contexts, canonical root filesystems, convergence checks | [`crates/cas/oci`](../../crates/cas/oci/README.md) | exists |
| A build context that two checkouts share | `crates/cas/oci` | *here* |
| Registry client | `crates/cas/oci-registry` | exists |
| A registry on a CAS | [`crates/cas/oci-serve`](../../crates/cas/oci-serve/README.md) | exists |
| Read-only and writable mounts from a CAS (FUSE, composefs) | `crates/cas/mount`, [`crates/cas/overlay`](../../crates/cas/overlay/README.md) | exists |
| Names for immutable roots, moved by compare-and-swap | [`crates/cas/refs`](../../crates/cas/refs/README.md) | exists |
| Builders, build records and "build once" | [`crates/oci/build`](../../crates/oci/build/README.md) | *here* |
| The same for Python | `covalence.oci` | *here* |
| Sandboxes that run an image | [`crates/app/sandbox`](../../crates/app/sandbox/README.md) | exists |

The Lean models in `formal/models` cover the parts below this one:
`RecipeConvergence` (canonical trees do not depend on how layers were split),
`OciClosure` (only a complete, checked image is published), `RegistryOrigin` and
`RegistryServe`. `prototypes/cas-provider-laws/RefLaws.lean` models the names.

## Architecture

```text
 Dockerfile, directory, pinned bases, builder version, arguments, epoch
        │  store_recipe
        ▼
   recipe CID ───────────────► ref  <prefix><recipe CID>  ──► build record
        │                        (created once, never moved)      │
        │  if there is none                                       │ image
        ▼                                                         ▼
     Builder ── pushes by digest ──► OCI registry  ◄──── registry/name@sha256:…
   (BuildKit, …)                  (hosted, or on a CAS)           │
                                          │                       ▼
                                          ▼                SandboxSpec.image
                              CAS root ─► FUSE, composefs   Docker, Gateway, …
```

There are three seams. Each can be replaced without the others noticing.

| Seam | Contract | Implementations |
| --- | --- | --- |
| Who builds | `Builder`: a recipe in, a pushed image out | `BuildKit` *here*; any service that takes a recipe CID |
| Where images are | The [OCI distribution API](https://github.com/opencontainers/distribution-spec/tree/v1.1.1) | Any registry; `covalence-oci-serve` keeps images in a CAS |
| Who runs | `SandboxProvider`, which takes `SandboxSpec.image` | `Docker`, `Gateway`, or your own |

A registry is the seam on purpose. BuildKit writes to one and every container
runtime reads from one, so a CAS becomes a source and a destination of images by
being a registry. No builder or runtime needs a plugin for it.

## Identities

Four hashes describe an image. They answer different questions, so none replaces
another.

| Identity | Says | Equal when |
| --- | --- | --- |
| Recipe CID | What was asked for | Every declared input is equal |
| Manifest digest | The exact bytes to pull and run | The registry bytes are equal |
| Runnable identity | What a container would see and start | Files, platform and runtime configuration are equal |
| Root filesystem CID | The files | Files and their metadata are equal |

- The **recipe CID** is the key. It is known before anything is built.
- The **manifest digest** is what is passed on. A runtime checks it.
- The other two come from importing an image into a CAS. They show that two
  builds of one recipe agree although their compressed layers differ
  (`converge` in `crates/cas/oci`).

A recipe does not promise an equal image. `RUN apt-get update` reads the
network. This is why the first build of a recipe is kept, rather than any build.

### What a recipe holds

The Dockerfile, the context's CID, the digest of every base image, the BuildKit
version, the digest of the Dockerfile frontend, the export settings, the target
platform, build arguments, the *IDs* of secrets, and the latest file time.

Two checkouts of the same commit have files with other owners and times. The
context for a recipe therefore leaves out owners and extended attributes, and
sets every time later than the recipe's to it. A build cannot tell the
difference, since `BuildKit` sends the context the same way.

## Builders

```rust,ignore
trait Builder {
    async fn capabilities(&self) -> Result<Capabilities, Error>;
    async fn build(&self, store: Arc<dyn Cas>, recipe: RecipeRef) -> Result<Build, Error>;
}
```

This follows the contract of a sandbox provider:

- A builder **says what it has**: a BuildKit version, platforms, secrets, package
  snapshots. It refuses a recipe that asks for more and names each thing. It
  never ignores one.
- A call **can be repeated**. A crash leaves nothing that has to be repaired.
- Errors say what to do: a **refusal** will always fail, a **failed** build has a
  log, and **unavailable** means try again.

### BuildKit

One implementation covers local and remote daemons, since `buildctl` takes the
address of either: a Unix socket, a container, a Kubernetes pod, or TCP with
mutual TLS. It adds no second code path for `docker buildx`, whose builders are
such containers.

It runs a command instead of speaking BuildKit's gRPC protocol. That keeps the
session protocol, registry login and progress output in BuildKit's own client.
A native client can replace it behind the same trait.

`BuildKit::arguments` returns the exact arguments without building.

BuildKit's own layer cache stays an optimisation of the daemon. It can make a
build faster, but never decides whether to build.

### Other builders

A builder can be a call to a service that holds the registry credentials and the
daemon. It gets a recipe CID and returns a build record. The caller then needs
no permission to push. Whoever can write the refs decides which images others
run, so in that setup only the service should write them.

## Names instead of job states

`Builds::ensure(recipe, builder)` is the whole protocol:

1. Read the ref `<prefix><recipe CID>`. If it exists, return its build.
2. Run the builder.
3. Store the build record, then create the ref. If someone else created it
   first, return their build.

| Question | Answer |
| --- | --- |
| Two callers race | Both may build. One ref is created, and both return its build |
| A builder crashes | There is no ref, so the next call builds |
| A build fails | The caller gets the log. Nothing is stored, and the caller decides when to try again |
| Who may share an image | Callers with the same prefix, and access to those refs |
| It must be rebuilt | Change an input. A build argument with a date gives one recipe per day |
| Which image is current | A second ref, moved by compare-and-swap, points at a build record |
| Cleaning up | Delete refs that are no longer wanted, then unreachable blocks. The registry's own retention removes images |

The price is that callers who race do the work twice. Where builds are expensive
and races common, put one queue in front of the builder. It is then an
optimisation that can lose its state, not the record of what is true.

A caller that must not wait uses the "current" ref: launch the last good build
and call `ensure` for the new recipe in the background.

## Registries, lazy pulls and the CAS

A build names an image by digest in a registry. How a host gets the files is the
host's choice, unless the format must be in the image.

| Way to start sooner | How it relates to a build | Status |
| --- | --- | --- |
| Ordinary pull | The digest is enough | *here* |
| [eStargz](https://github.com/containerd/stargz-snapshotter/blob/main/docs/estargz.md) or zstd layers | Another export setting, so another recipe | needs recipe v2 |
| [SOCI](https://github.com/awslabs/soci-snapshotter) index v2 | `soci convert` makes an image index with a new digest. A builder that converts after building returns that index | planned |
| CAS root, mounted with FUSE | Pull the image into a CAS (`Registry::pull`) and mount its root. Files are read when they are used | exists |
| CAS root, mounted with [composefs](https://github.com/composefs/composefs) | The same root as an EROFS image over files that hosts share by content | exists for trees without owners; needs image metadata |

- Lazy formats change the bytes, never the key's meaning: they are part of what
  was asked for.
- With a CAS root, two images share every equal file, however their layers were
  split. A layer cache shares only equal layers.
- To put an image in a CAS without a pull, let the builder push to
  `covalence-oci-serve`. The end-to-end test does this.

## Contract with sandboxes

`crates/app/sandbox` takes `image` as text and links an image *record* in
`Environment`. Neither crate depends on the other:

- `Environment::image` links the **build record**, so a recorded environment says
  which recipe its image came from.
- `SandboxSpec::image` gets `build.image`, which is always
  `registry/name@digest`.

What a provider does with it:

| Provider | Resolves the image | To add |
| --- | --- | --- |
| `Docker` | From local images. It never pulls | The host pulls `build.image` first |
| Hosted containers behind `Gateway`, such as Modal | The service pulls by digest, and needs access to the registry | Nothing here |
| Kubernetes | The pod's `image` is the digest. A node can use a lazy snapshotter | A provider, or a service behind `Gateway` |
| Virtual machines behind `Gateway`, such as a Firecracker fleet | The service turns the digest into a disk, once | The service keys its disks and snapshots by the digest |

**Provider snapshots stay caches.** A snapshot of a disk or of memory belongs to
one provider and can vanish. Key it by the image digest and whatever else went
into it, and pass its name in `SandboxSpec::caches`. A launch without it must
still work from the image. An image replaces a snapshot of *files*. It cannot
replace a snapshot of *memory* with running processes.

## Replacing a prebuild state machine

Many systems prepare a repository for later sandboxes: clone it, run its setup
script, keep the result. They often track that work in a database table with
states, attempts, leases and expiry. With this design the prepared repository is
an image like any other:

```dockerfile
FROM registry.example/agent-base@sha256:…
COPY . /workspace
RUN --mount=type=secret,id=packages /workspace/.setup.sh
```

| State machine | Here |
| --- | --- |
| A computed cache key | The recipe CID |
| Begin, attempt number, lease | None. `ensure` can run anywhere, any number of times |
| Report success | The ref is created once |
| Report failure | The error, to the caller. Keep it in logs, not in state |
| Settle a lost worker | None. It left no state |
| Expiry | A date in a build argument, or a later clean-up of refs |
| Ask what to launch | Read the "current" ref |
| Separate tenants | A prefix for each tenant, and access rules on it |

Move over one kind of image at a time:

1. **Build beside it.** Build images for the same repositories and compare what
   sandboxes see. Launch nothing from them.
2. **Launch from images** where the provider starts from files, with the old path
   as the fallback.
3. **Stop writing** the old table once nothing falls back. Keep reading until its
   entries expire.
4. **Delete** the state machine, its table, its callbacks and its timers.

Three things need care:

- A setup script that starts services, or needs a Docker daemon, does not work in
  a `RUN` step as it is. Split what installs from what starts.
- A provider that resumes *memory* still needs its own snapshot. Key it by the
  image digest.
- A setup script's credentials become BuildKit secrets, which are only mounted
  while the command runs. The script must not write them into the image.

## Recipe v2

The first recipe format is deliberately strict. Common Dockerfiles need more:

- a target stage and image labels
- zstd or eStargz layers, and compression levels
- heredocs, and build arguments in `FROM` that resolve to a pinned digest
- package snapshots in `BuildKit`, which refuses them now

These belong in one new version of the record in `crates/cas/oci`. Recipes of
the first version keep their CIDs and builds.

## Trust and limits

- A recipe is not secret. Whoever can read the store can read the Dockerfile, the
  context and the arguments. Only secret *IDs* are in it.
- The value of a secret is not part of the key. A new value finds the old build.
- A log can repeat what commands printed. It is returned, never stored.
- Whoever can write the refs, the registry repository or the daemon can choose
  what others run. A digest protects an image after it was built, not before.
- `BuildKit` takes the daemon's word for its version. It does not measure it.
- `covalence-oci-serve` takes layers up to 512 MiB, and an import into a CAS takes
  images up to 4 GiB.

## Order of work

1. *Here*: `Builder`, `BuildKit`, `Build`, `Builds`, `PinnedImage`, reproducible
   contexts, Python, and one conformance suite, also run with a real daemon.
2. Recipe v2, driven by the first images that move over.
3. A builder service that alone holds push credentials and writes refs.
4. A builder that adds a SOCI index, and composefs for whole images.
5. Move prebuilt repositories over, then remove their state machine.

//! Bind image recipes, their builds and the BuildKit builder.

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use covalence_cas_oci::{
    Builder as Pins, PinnedSerialization, Recipe, RecipeError, Source as _,
    hash_reproducible_build_context, ingest_recipe_with,
};
use covalence_cas_oci_registry::{
    DockerCredentials, Error as RegistryError, Registry, RegistryConfig, RegistryReference,
};
use covalence_lib_data::Bytes;
use covalence_lib_python::pyo3::{
    create_exception,
    prelude::*,
    types::{PyFrozenSet, PyMapping, PyType},
};
use covalence_oci_build::{
    self as builds, Record as _,
    builder::{self, Builder as _},
};
use covalence_oci_spec::{Descriptor, Platform, PlatformSelector};

use crate::{
    PyCid, PyValue, clients, count,
    errors::{self, Class, raise_as},
    fail, mapping,
    sandbox::{cid, error, link, record, runtime, seconds},
    to_native,
};

create_exception!(
    covalence.oci,
    UnsupportedRecipeError,
    errors::Error,
    "The recipe asks for things that this builder does not have.\n\nrequirements names each one. Nothing was built."
);

create_exception!(
    covalence.oci,
    BuildFailedError,
    errors::Error,
    "The recipe did not build: it cannot be parsed, or one of its commands failed.\n\nlog has the end of the builder's log. It can repeat whatever the commands\nprinted, so show it only to those who may see the recipe."
);

create_exception!(
    covalence.oci,
    BuilderUnavailableError,
    errors::Error,
    "The builder or a store failed. The build may have finished. Repeat the call."
);

fn failed(error: builder::Error) -> PyErr {
    let message = error.to_string();
    Python::attach(|py| {
        let (raised, set) = match error {
            builder::Error::Config { .. } | builder::Error::Recipe { .. } => return fail(message),
            builder::Error::Unsupported { requirements } => {
                let names = PyFrozenSet::new(py, requirements.iter().map(ToString::to_string));
                let raised = UnsupportedRecipeError::new_err(message);
                let set = names.and_then(|names| raised.value(py).setattr("requirements", names));
                (raised, set)
            }
            builder::Error::Failed { log } => {
                let raised = BuildFailedError::new_err(message);
                let set = raised.value(py).setattr("log", log);
                (raised, set)
            }
            _ => return BuilderUnavailableError::new_err(message),
        };
        set.err().unwrap_or(raised)
    })
}

fn refused(error: RecipeError) -> PyErr {
    if let RecipeError::Io { source } = error {
        return source.into();
    }
    match builder::Error::from(error) {
        builder::Error::Recipe { source } => fail(source),
        error => raise_as(Class::Store, error),
    }
}

fn unreachable(error: RegistryError) -> PyErr {
    raise_as(Class::Store, error)
}

fn registry(insecure: bool) -> PyResult<Registry> {
    let credentials = DockerCredentials::from_env().map_err(unreachable)?;
    let config = RegistryConfig::default().insecure_http(insecure);
    Ok(Registry::new(config, Arc::new(credentials)))
}

/// Return the name of the image that a tag has now, which can never change.
///
/// "alpine:3.22" gives "docker.io/library/alpine@sha256:...". A name with a
/// digest is checked and given back in this form.
///
/// Credentials come from this user's Docker configuration. Set insecure for
/// plain HTTP to a registry on this host.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", signature = (image, *, insecure=false))]
fn pin_image(py: Python<'_>, image: &str, insecure: bool) -> PyResult<String> {
    let image: RegistryReference = image.parse().map_err(fail)?;
    let found = py.detach(|| registry(insecure)?.resolve(&image).map_err(unreachable))?;
    Ok(image.pin(found.digest).into())
}

/// Store everything that an image is built from, and return its CID.
///
/// The CID is the key of the build. Two checkouts of the same files give the
/// same one. The recipe is public to whoever can read the store.
///
/// - dockerfile is the text of the Dockerfile.
/// - context is a directory, without what its ignore file excludes. The ignore
///   file is .dockerignore in the directory, or the one at the path ignore.
///   Exclude .git, which differs between clones.
/// - buildkit_version and frontend pin the builder: a version such as
///   "v0.35.2", and the digest of a docker/dockerfile image.
/// - platform is the target, such as "linux/amd64".
/// - bases has the name of each image that a FROM uses, exactly as it is
///   written there. Every one needs a digest, as pin_image returns. Their
///   manifests are read from their registries.
/// - secret_ids names the secrets that commands mount. Never put the value of a
///   secret in the Dockerfile, the context or build_args.
/// - source_date_epoch, in Unix seconds, is the latest time that a file which
///   the build writes can have.
///
/// A recipe that is not allowed raises ValueError.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", signature = (store, dockerfile, context, *, buildkit_version, frontend, platform, bases=vec![], build_args=None, secret_ids=vec![], source_date_epoch=0, ignore=None, insecure=false))]
#[allow(clippy::too_many_arguments)]
fn store_recipe(
    py: Python<'_>,
    store: Bound<'_, PyAny>,
    dockerfile: String,
    context: PathBuf,
    buildkit_version: String,
    frontend: &str,
    platform: &str,
    bases: Vec<String>,
    build_args: Option<&Bound<'_, PyMapping>>,
    secret_ids: Vec<String>,
    source_date_epoch: u64,
    ignore: Option<PathBuf>,
    insecure: bool,
) -> PyResult<PyCid> {
    let store = clients::store(store);
    let builder = Pins {
        buildkit_version,
        frontend_digest: frontend.parse().map_err(fail)?,
        serialization: PinnedSerialization::default(),
    };
    let platform: PlatformSelector = platform.parse().map_err(fail)?;
    let build_args = mapping(build_args, |value| value.extract())?;
    let references = bases.iter().map(|base| base.parse().map_err(fail));
    let references: Vec<RegistryReference> = references.collect::<PyResult<_>>()?;
    py.detach(|| {
        let ignore = ignore.unwrap_or_else(|| context.join(".dockerignore"));
        let context =
            hash_reproducible_build_context(store.clone(), &context, &ignore, source_date_epoch)
                .map_err(refused)?;
        let registry = registry(insecure)?;
        let manifests = references.iter().map(|base| manifest(&registry, base));
        let manifests: Vec<_> = manifests.collect::<PyResult<_>>()?;
        let found = manifests.iter().map(|(base, _)| base.clone());
        let recipe = Recipe {
            dockerfile: dockerfile.into(),
            context,
            bases: bases.into_iter().zip(found).collect(),
            package_snapshots: Vec::new(),
            builder,
            platform: Platform {
                os: platform.os,
                architecture: platform.architecture,
                variant: platform.variant,
                os_version: None,
                os_features: Vec::new(),
                extra: Default::default(),
            },
            build_args,
            secret_ids,
            source_date_epoch,
        };
        let recipe = ingest_recipe_with(store, &recipe, |wanted| {
            let base = manifests.iter().find(|(base, _)| base == wanted);
            Ok(base.map(|(_, bytes)| bytes.clone()))
        });
        recipe.map(cid).map_err(refused)
    })
}

/// Read the manifest or index of an image.
fn manifest(registry: &Registry, image: &RegistryReference) -> PyResult<(Descriptor, Bytes)> {
    let found = registry.resolve(image).map_err(unreachable)?;
    let mut source = registry.source(image);
    let opened = source.open(&found);
    let mut opened = opened.map_err(|error| raise_as(Class::Store, error))?;
    let mut bytes = Vec::new();
    opened.read_to_end(&mut bytes)?;
    drop(opened);
    drop(source);
    Ok((found, bytes.into()))
}

record! {
    "covalence.oci"
    /// Record the image that a builder made from a recipe.
    ///
    /// Pass image to SandboxSpec, or use cid() as the image of an Environment.
    Build(builds::Build) {
        #[new]
        #[pyo3(signature = (recipe, image, *, size, media_type="application/vnd.oci.image.manifest.v1+json"))]
        fn new(recipe: &PyCid, image: &str, #[pyo3(from_py_with = count)] size: u64, media_type: &str) -> PyResult<Self> {
            let build = builds::Build {
                recipe: link(recipe)?,
                image: image.parse().map_err(fail)?,
                media_type: media_type.into(),
                size,
            };
            build.validate().map_err(error)?;
            Ok(Self(build))
        }

        /// The recipe that was built.
        #[getter]
        fn recipe(&self) -> PyCid { cid(self.0.recipe) }

        /// The image as registry/name@digest, which can never change.
        #[getter]
        fn image(&self) -> String { self.0.image.to_string() }

        /// The media type of the image's manifest or index.
        #[getter]
        fn media_type(&self) -> &str { &self.0.media_type }

        /// The size of the image's manifest or index in bytes.
        #[getter]
        fn size(&self) -> u64 { self.0.size }
    }
}

/// Build with a BuildKit daemon, and push to one repository.
///
/// It runs the buildctl command, which finds registry credentials in this
/// user's Docker configuration. The daemon pushes the image itself.
///
/// - address is one that buildctl --addr takes, such as
///   "docker-container://name" or "tcp://builder.example:1234".
/// - repository is where images go, such as "ghcr.io/acme/app".
/// - A build can run for at most timeout seconds.
/// - tls is an absolute directory with ca.pem, cert.pem and key.pem. Use it for
///   every daemon on a network.
/// - secrets maps the IDs that a recipe can mount to their values.
/// - program is the absolute path of buildctl, if it is not on the PATH.
/// - frontend is a repository to pull the Dockerfile frontend from instead of
///   docker/dockerfile.
/// - Set insecure for plain HTTP to a registry on this host.
///
/// Calls block and release the GIL. Threads can share a builder.
#[pyclass(frozen, module = "covalence.oci")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct BuildKit {
    inner: builds::BuildKit,
    runtime: tokio::runtime::Runtime,
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl BuildKit {
    #[new]
    #[pyo3(signature = (address, repository, *, timeout, tls=None, secrets=None, program=None, frontend=None, insecure=false))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        address: &str,
        repository: &str,
        timeout: f64,
        tls: Option<PathBuf>,
        secrets: Option<BTreeMap<String, String>>,
        program: Option<PathBuf>,
        frontend: Option<&str>,
        insecure: bool,
    ) -> PyResult<Self> {
        let timeout = seconds(timeout)?;
        let mut inner = builds::BuildKit::new(address, repository, timeout).map_err(failed)?;
        if let Some(tls) = tls {
            inner = inner.with_tls(tls).map_err(failed)?;
        }
        for (id, value) in secrets.unwrap_or_default() {
            inner = inner.grant_secret(&id, &value);
        }
        if let Some(program) = program {
            inner = inner.with_program(program).map_err(failed)?;
        }
        if let Some(frontend) = frontend {
            inner = inner.with_frontend(frontend).map_err(failed)?;
        }
        if insecure {
            inner = inner.with_insecure_registry();
        }
        Ok(Self {
            inner,
            runtime: runtime()?,
        })
    }

    /// Build a stored recipe, push the image and say where it is.
    ///
    /// store is any CasClient with the recipe and its context. Repeating the
    /// call is safe. Use Builds to build each recipe once.
    fn build(&self, py: Python<'_>, store: Bound<'_, PyAny>, recipe: &PyCid) -> PyResult<Build> {
        let (store, recipe) = (clients::store(store), link(recipe)?);
        let build = py.detach(|| self.runtime.block_on(self.inner.build(store, recipe)));
        build.map(Build).map_err(failed)
    }

    /// Return the arguments that build gives buildctl, without building.
    ///
    /// Paths are relative to a scratch directory. No argument has the value of
    /// a secret.
    fn arguments(
        &self,
        py: Python<'_>,
        store: Bound<'_, PyAny>,
        recipe: &PyCid,
    ) -> PyResult<Vec<String>> {
        let (store, recipe) = (clients::store(store), link(recipe)?);
        let recipe = py.detach(|| self.runtime.block_on(builder::load(store, recipe)));
        Ok(self.inner.arguments(&recipe.map_err(failed)?))
    }
}

pub(super) fn add(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let unsupported = m.py().get_type::<UnsupportedRecipeError>();
    unsupported.setattr("requirements", PyFrozenSet::empty(m.py())?)?;
    m.add("UnsupportedRecipeError", unsupported)?;
    let failed = m.py().get_type::<BuildFailedError>();
    failed.setattr("log", "")?;
    m.add("BuildFailedError", failed)?;
    m.add(
        "BuilderUnavailableError",
        m.py().get_type::<BuilderUnavailableError>(),
    )?;
    m.add_function(wrap_pyfunction!(pin_image, m)?)?;
    m.add_function(wrap_pyfunction!(store_recipe, m)?)?;
    m.add_class::<Build>()?;
    m.add_class::<BuildKit>()
}

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use covalence_cas_trait::{Cas, GetExt, map};
use covalence_cas_vfs::Tree;
use covalence_lib_cid::{Bdasl, Cid, Codec, Format};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;
use covalence_lib_serde::{Deserialize, Serialize};
use covalence_oci_spec::{
    Algorithm, Descriptor, Digest, Index, Manifest, Platform, PlatformSelector, media_type,
};

use crate::{
    Error, ImageError, Limits, Rootfs,
    image::{check_document_media, check_inline, verify_blob, write_block},
    import_platform,
    rootfs::PORTABLE,
};

const TYPE: &str = "covalence.oci.recipe.v1";

/// The identity of the builder and its image exporter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub struct Builder {
    /// The exact BuildKit version selected by the caller.
    pub buildkit_version: String,
    /// The content digest of the Dockerfile frontend.
    pub frontend_digest: Digest,
    /// The image exporter's pinned serialization settings.
    pub serialization: PinnedSerialization,
}

/// The OCI image export settings bound into a recipe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub struct PinnedSerialization {
    /// Use OCI media types.
    pub oci_mediatypes: bool,
    /// BuildKit image compatibility version.
    pub compatibility_version: u32,
    /// Layer compression format.
    pub compression: String,
    /// Compression level for newly serialized layers.
    pub compression_level: u8,
    /// Require the selected compression for all layers.
    pub force_compression: bool,
}

impl Default for PinnedSerialization {
    fn default() -> Self {
        Self {
            oci_mediatypes: true,
            compatibility_version: 30,
            compression: "gzip".into(),
            compression_level: 6,
            force_compression: true,
        }
    }
}

/// Declared build inputs stored separately from the resulting image.
#[derive(Clone, PartialEq)]
pub struct Recipe {
    /// The original Dockerfile bytes.
    pub dockerfile: Bytes,
    /// The filtered build context's extended x1 root or portable source tree root.
    pub context: Cid<Bdasl>,
    /// External `FROM` operands and the descriptors that resolve them.
    pub bases: Vec<(String, Descriptor)>,
    /// Named package snapshot contexts and their single-platform manifest descriptors.
    pub package_snapshots: Vec<(String, Descriptor)>,
    /// The pinned builder and export settings.
    pub builder: Builder,
    /// The build's target platform.
    pub platform: Platform,
    /// Public build arguments. Supply secrets to the builder by ID separately.
    pub build_args: BTreeMap<String, String>,
    /// Secret mount identifiers.
    pub secret_ids: Vec<String>,
    /// The build's timestamp ceiling, in seconds from the Unix epoch.
    pub source_date_epoch: u64,
}

/// Failure to admit a recipe, capture its context or reload its record.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum RecipeError {
    /// An external FROM operand has no digest.
    #[snafu(display("Dockerfile FROM on line {line} must name a pinned digest"))]
    TagOnlyBase {
        /// The Dockerfile line number, starting at one.
        line: usize,
    },
    /// A FROM operand cannot be resolved to the declared digest and bytes.
    #[snafu(display("cannot resolve the pinned Dockerfile base on line {line}"))]
    UnresolvedBase {
        /// The Dockerfile line number, starting at one.
        line: usize,
    },
    /// A Dockerfile directive cannot be inspected safely for recipe admission.
    #[snafu(display("unsupported Dockerfile syntax on line {line}"))]
    Dockerfile {
        /// The Dockerfile line number, starting at one.
        line: usize,
    },
    /// A package snapshot is missing, invalid or outside the supported image format.
    #[snafu(display("invalid package snapshot {name}: {source}"))]
    PackageSnapshot {
        /// The declared BuildKit context name.
        name: String,
        /// The image validation error.
        source: Box<ImageError>,
    },
    /// The recipe parameters or its stored encoding are invalid.
    #[snafu(display("invalid OCI recipe: {reason}"))]
    Invalid {
        /// The invalid part of the recipe.
        reason: &'static str,
    },
    /// A required recipe record could not be found in the store.
    #[snafu(display("missing recipe record {cid}"))]
    Missing {
        /// The requested recipe record CID.
        cid: Cid<Bdasl>,
    },
    /// Reading the build context failed.
    #[snafu(context(false), display("build context: {source}"))]
    Io {
        /// The filesystem error.
        source: std::io::Error,
    },
    /// A checked CAS or filesystem operation failed.
    #[snafu(context(false), display("{source}"))]
    Projection {
        /// The projection error.
        source: Error,
    },
    /// Admitting or storing verified OCI bytes failed.
    #[snafu(context(false), display("{source}"))]
    Image {
        /// The OCI error.
        source: ImageError,
    },
    /// Encoding or decoding the recipe parameters failed.
    #[snafu(context(false), display("recipe parameters: {source}"))]
    Json {
        /// The record's JSON error.
        source: serde_json::Error,
    },
}

fn invalid(reason: &'static str) -> RecipeError {
    RecipeError::Invalid { reason }
}

// Both encoding and decoding use this ordered shape. Descriptor extensions
// are kept by the OCI spec types, and a round-trip rejects shadowed fields.
#[derive(PartialEq, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct Inputs {
    bases: Vec<(String, Descriptor)>,
    package_snapshots: Vec<(String, Descriptor)>,
    builder: Builder,
    platform: Platform,
    build_args: BTreeMap<String, String>,
    secret_ids: Vec<String>,
    source_date_epoch: u64,
}

impl From<&Recipe> for Inputs {
    fn from(recipe: &Recipe) -> Self {
        Self {
            bases: recipe.bases.clone(),
            package_snapshots: recipe.package_snapshots.clone(),
            builder: recipe.builder.clone(),
            platform: recipe.platform.clone(),
            build_args: recipe.build_args.clone(),
            secret_ids: recipe.secret_ids.clone(),
            source_date_epoch: recipe.source_date_epoch,
        }
    }
}

/// Admit a recipe using blobs available by their OCI digest in the store.
///
/// For stores keyed only by BLAKE3, use [`ingest_recipe_with`] to supply the
/// manifest, config and layer bytes by descriptor.
pub fn ingest_recipe(cas: Arc<dyn Cas>, recipe: &Recipe) -> Result<Cid<Bdasl>, RecipeError> {
    ingest_recipe_with(cas.clone(), recipe, |desc| {
        let format = match desc.digest.registered() {
            Some(Algorithm::Sha256) => Format::SHA2_256,
            Some(Algorithm::Sha512) => Format::SHA2_512,
            None => return Ok(None),
        };
        let key = Cid::new(format, &desc.digest.raw()?)?;
        Ok(cas.get(&key)?)
    })
}

/// Admit a recipe with a caller-supplied source for its pinned OCI blobs.
///
/// External FROM operands must name a digest and have a matching descriptor
/// and verified manifest or index. Stage aliases and `scratch` need no blob.
/// Package snapshots must be OCI image manifests for the target platform
/// and their configs, layers and DiffIDs must pass image admission.
/// The callback receives descriptors only. This operation performs no build.
pub fn ingest_recipe_with(
    cas: Arc<dyn Cas>,
    recipe: &Recipe,
    mut fetch: impl FnMut(&Descriptor) -> Result<Option<Bytes>, ImageError>,
) -> Result<Cid<Bdasl>, RecipeError> {
    let bases = validate(recipe)?;
    let inputs = Inputs::from(recipe);
    let metadata = serde_json::to_vec(&inputs)?;
    if serde_json::from_slice::<Inputs>(&metadata)? != inputs {
        return Err(invalid("shadowed OCI descriptor or platform fields"));
    }
    match Rootfs::open(cas.clone(), recipe.context) {
        Ok(context) => {
            context.tree().verify().map_err(Error::from)?;
            context.checked_metadata()?;
        }
        Err(Error::Record) => Tree::open(cas.clone(), PORTABLE, recipe.context)
            .verify()
            .map_err(Error::from)?,
        Err(error) => return Err(error.into()),
    }
    let limits = Limits::default();
    for ((_, desc), line) in bases {
        if desc.size > limits.max_blob_bytes {
            return Err(RecipeError::UnresolvedBase { line });
        }
        let bytes = fetch(desc)?.ok_or(RecipeError::UnresolvedBase { line })?;
        if check_base(desc, &bytes).is_err() {
            return Err(RecipeError::UnresolvedBase { line });
        }
    }
    for (name, desc) in &recipe.package_snapshots {
        check_snapshot(cas.clone(), &recipe.platform, desc, &mut fetch, limits).map_err(
            |source| RecipeError::PackageSnapshot {
                name: name.clone(),
                source: Box::new(source),
            },
        )?;
    }
    let bytes = map([
        ("$type", Value::String(TYPE.into())),
        ("dockerfile", Value::Bytes(recipe.dockerfile.clone())),
        ("context", Value::Link(recipe.context)),
        ("inputs", Value::Bytes(metadata.into())),
    ])
    .encode()
    .map_err(Error::from)?;
    Ok(write_block(&*cas, bytes.into(), Codec::Drisl)?)
}

/// Load and check the versioned recipe record at a CID.
///
/// This validates the stored record and its declarations. Admission checks
/// on the context and OCI blobs run when ingesting the recipe.
pub fn load_recipe(cas: Arc<dyn Cas>, cid: &Cid<Bdasl>) -> Result<Recipe, RecipeError> {
    if cid.format() != Format::DRISL_BLAKE3 {
        return Err(invalid("recipe CID format"));
    }
    let fact = cas
        .get_fact(&(*cid).into())
        .map_err(Error::from)?
        .ok_or(RecipeError::Missing { cid: *cid })?;
    let Value::Map(fields) = Value::decode(fact.bytes()).map_err(Error::from)? else {
        return Err(invalid("recipe record shape"));
    };
    let (
        Some(Value::String(tag)),
        Some(Value::Bytes(dockerfile)),
        Some(Value::Link(context)),
        Some(Value::Bytes(metadata)),
    ) = (
        fields.get("$type"),
        fields.get("dockerfile"),
        fields.get("context"),
        fields.get("inputs"),
    )
    else {
        return Err(invalid("recipe record fields"));
    };
    if tag != TYPE || fields.len() != 4 {
        return Err(invalid("recipe record version or fields"));
    }
    let inputs: Inputs = serde_json::from_slice(metadata)?;
    if serde_json::to_vec(&inputs)?.as_slice() != metadata.as_ref() {
        return Err(invalid("noncanonical recipe parameters"));
    }
    let recipe = Recipe {
        dockerfile: dockerfile.clone(),
        context: *context,
        bases: inputs.bases,
        package_snapshots: inputs.package_snapshots,
        builder: inputs.builder,
        platform: inputs.platform,
        build_args: inputs.build_args,
        secret_ids: inputs.secret_ids,
        source_date_epoch: inputs.source_date_epoch,
    };
    validate(&recipe)?;
    Ok(recipe)
}

fn check_base(desc: &Descriptor, bytes: &[u8]) -> Result<(), ImageError> {
    verify_blob(desc, bytes)?;
    check_inline(desc, bytes)?;
    if media_type::is_index(&desc.media_type) {
        let index = Index::from_json(bytes)?;
        check_document_media(desc, index.media_type.as_deref())?;
        if !index.manifests.is_empty() && !index.extra.contains_key("artifactType") {
            return Ok(());
        }
    } else if media_type::is_image_manifest(&desc.media_type) {
        let manifest = Manifest::from_json(bytes)?;
        check_document_media(desc, manifest.media_type.as_deref())?;
        if matches!(
            manifest.config.media_type.as_str(),
            media_type::OCI_CONFIG | media_type::DOCKER_CONFIG
        ) && !manifest.extra.contains_key("artifactType")
        {
            return Ok(());
        }
    }
    Err(ImageError::Invalid {
        reason: "base is not an image manifest or index",
    })
}

fn check_snapshot(
    cas: Arc<dyn Cas>,
    platform: &Platform,
    snapshot: &Descriptor,
    fetch: &mut impl FnMut(&Descriptor) -> Result<Option<Bytes>, ImageError>,
    limits: Limits,
) -> Result<(), ImageError> {
    let bad_kind = || ImageError::Unsupported {
        reason: "package snapshot must be a single-platform OCI image",
    };
    if snapshot.media_type != media_type::OCI_MANIFEST
        || snapshot
            .extra
            .get("artifactType")
            .is_some_and(|value| value.as_str() != Some(media_type::OCI_CONFIG))
    {
        return Err(bad_kind());
    }
    let selector = PlatformSelector {
        os: platform.os.clone(),
        architecture: platform.architecture.clone(),
        variant: platform.variant.clone(),
    };
    let image = import_platform(
        cas,
        snapshot,
        &selector,
        |desc| {
            let bytes = fetch(desc)?.ok_or_else(|| ImageError::NotFound {
                digest: desc.digest.clone(),
            })?;
            if desc.digest == snapshot.digest {
                verify_blob(desc, &bytes)?;
                let manifest = Manifest::from_json(&bytes)?;
                if manifest.config.media_type != media_type::OCI_CONFIG
                    || manifest.extra.contains_key("artifactType")
                    || manifest.extra.contains_key("subject")
                    || manifest.layers.iter().any(|layer| {
                        !matches!(
                            layer.media_type.as_str(),
                            media_type::OCI_LAYER
                                | media_type::OCI_LAYER_GZIP
                                | media_type::OCI_LAYER_ZSTD
                        )
                    })
                {
                    return Err(bad_kind());
                }
            }
            Ok(bytes)
        },
        limits,
    )?;
    if let Some(declared) = &snapshot.platform {
        let actual = image.platform();
        if declared.os != actual.os
            || declared.architecture != actual.architecture
            || declared.variant != actual.variant
            || declared.os_version != actual.os_version
            || declared.os_features != actual.os_features
        {
            return Err(ImageError::Invalid {
                reason: "snapshot descriptor platform disagrees with image config",
            });
        }
    }
    // Check the typed OCI launch fields too.
    crate::descriptor(&image).map_err(|source| ImageError::Projection { source })?;
    Ok(())
}

type Base<'a> = (&'a (String, Descriptor), usize);

fn validate(recipe: &Recipe) -> Result<Vec<Base<'_>>, RecipeError> {
    if recipe.context.format() != Format::DRISL_BLAKE3
        || recipe.platform.os != "linux"
        || recipe.platform.architecture.is_empty()
        || recipe
            .platform
            .variant
            .as_ref()
            .is_some_and(String::is_empty)
        || recipe.builder.buildkit_version.trim().is_empty()
        || recipe.builder.frontend_digest.registered().is_none()
        || recipe.builder.serialization != PinnedSerialization::default()
        || recipe
            .build_args
            .get("SOURCE_DATE_EPOCH")
            .is_some_and(|value| value.parse::<u64>().ok() != Some(recipe.source_date_epoch))
        || recipe.build_args.contains_key("BUILDKIT_SYNTAX")
    {
        return Err(invalid(
            "context, builder, platform or reserved build arguments",
        ));
    }
    let mut ids = BTreeSet::new();
    if recipe
        .secret_ids
        .iter()
        .any(|id| !valid_id(id) || !ids.insert(id))
    {
        return Err(invalid("empty, invalid or duplicate secret ID"));
    }
    ids.clear();
    if recipe.package_snapshots.iter().any(|(name, _)| {
        !valid_id(name) || name.bytes().any(|c| c.is_ascii_uppercase()) || !ids.insert(name)
    }) {
        return Err(invalid("empty, invalid or duplicate package context name"));
    }

    let from = dockerfile_bases(&recipe.dockerfile, &recipe.builder.frontend_digest, &ids)?;
    let mut selected = Vec::new();
    for (operand, pin, line) in from {
        let mut bindings = recipe.bases.iter().filter(|(name, _)| name == &operand);
        let binding = bindings
            .next()
            .filter(|(_, desc)| desc.digest == pin)
            .ok_or(RecipeError::UnresolvedBase { line })?;
        if bindings.next().is_some() {
            return Err(RecipeError::UnresolvedBase { line });
        }
        selected.push((binding, line));
    }
    if selected.len() != recipe.bases.len() {
        return Err(invalid("unused base descriptor"));
    }
    Ok(selected)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

// This is a fail-closed pin check, not a Dockerfile frontend. In particular,
// interpolated FROM operands and heredocs are rejected rather than guessed.
fn dockerfile_bases(
    bytes: &[u8],
    frontend: &Digest,
    contexts: &BTreeSet<&String>,
) -> Result<Vec<(String, Digest, usize)>, RecipeError> {
    let input = std::str::from_utf8(bytes).map_err(|_| RecipeError::Dockerfile { line: 1 })?;
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut aliases = BTreeSet::new();
    let mut bases = BTreeMap::new();
    let mut escape = '\\';
    let mut directives = BTreeSet::new();
    let mut preamble = true;
    let mut logical = String::new();
    let mut continuing = false;
    let mut start = 1;
    let mut stages = 0;

    for (index, raw) in input.lines().enumerate() {
        let line = index + 1;
        let raw = raw.trim_end_matches('\r');
        let trimmed = raw.trim_start();
        if index == 0
            && ["#!", "//", "{"]
                .iter()
                .any(|prefix| trimmed.starts_with(prefix))
        {
            // BuildKit can dispatch to a custom frontend using these
            // alternate preambles. Admit the standard pinned form only.
            return Err(RecipeError::Dockerfile { line });
        }
        if preamble {
            if let Some((key, value)) = trimmed.strip_prefix('#').and_then(|s| s.split_once('=')) {
                let key = key
                    .trim_start()
                    .trim_end_matches([' ', '\t', '\x0c', '\r'])
                    .to_ascii_lowercase();
                let value = value.trim_matches([' ', '\t', '\x0c', '\r']);
                if !value.is_empty() && matches!(key.as_str(), "escape" | "syntax" | "check") {
                    if !directives.insert(key.clone()) {
                        return Err(RecipeError::Dockerfile { line });
                    }
                    match key.as_str() {
                        "escape" if matches!(value, "\\" | "`") => {
                            escape = value
                                .chars()
                                .next()
                                .expect("one supported escape character");
                        }
                        "syntax"
                            if value
                                .split(' ')
                                .next()
                                .and_then(|reference| reference.rsplit_once('@'))
                                .and_then(|(_, pin)| pin.parse::<Digest>().ok())
                                .as_ref()
                                == Some(frontend) => {}
                        "check" => {}
                        _ => return Err(RecipeError::Dockerfile { line }),
                    }
                    continue;
                }
            }
            preamble = false;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let text = if continuing { raw } else { trimmed };
        if !continuing {
            start = line;
        }
        // BuildKit treats only a single final escape as a continuation.
        let without_space = text.trim_end_matches([' ', '\t']);
        if let Some(head) = without_space.strip_suffix(escape)
            && !head.ends_with(escape)
        {
            logical.push_str(head);
            continuing = true;
            continue;
        }
        logical.push_str(text);
        continuing = false;
        if logical.contains("<<") || logical.contains('\0') || logical.contains('\r') {
            return Err(RecipeError::Dockerfile { line: start });
        }
        let words: Vec<_> = logical
            .split(|ch: char| ch.is_ascii_whitespace() || ch == '\x0b')
            .filter(|word| !word.is_empty())
            .collect();
        if let [instruction, args @ ..] = words.as_slice()
            && instruction.eq_ignore_ascii_case("FROM")
        {
            stages += 1;
            let args = match args {
                [flag, rest @ ..]
                    if flag.starts_with("--platform=") && flag.len() > "--platform=".len() =>
                {
                    rest
                }
                _ => args,
            };
            let (operand, alias) = match args {
                [operand] => (*operand, None),
                [operand, keyword, alias]
                    if keyword.eq_ignore_ascii_case("AS") && valid_id(alias) =>
                {
                    (*operand, Some(alias.to_ascii_lowercase()))
                }
                _ => return Err(RecipeError::Dockerfile { line: start }),
            };
            let lower = operand.to_ascii_lowercase();
            if !aliases.contains(&lower) && lower != "scratch" && !contexts.contains(&lower) {
                if operand.contains(['$', '"', '\'', escape]) {
                    return Err(RecipeError::UnresolvedBase { line: start });
                }
                let (name, digest) = operand
                    .rsplit_once('@')
                    .ok_or(RecipeError::TagOnlyBase { line: start })?;
                let digest: Digest = digest
                    .parse()
                    .map_err(|_| RecipeError::UnresolvedBase { line: start })?;
                if name.is_empty() || digest.registered().is_none() || name.contains('@') {
                    return Err(RecipeError::UnresolvedBase { line: start });
                }
                bases.entry(operand.to_owned()).or_insert((digest, start));
            }
            if let Some(alias) = alias
                && !aliases.insert(alias)
            {
                return Err(RecipeError::Dockerfile { line: start });
            }
        }
        logical.clear();
    }
    if continuing || stages == 0 {
        return Err(RecipeError::Dockerfile { line: start });
    }
    Ok(bases
        .into_iter()
        .map(|(name, (digest, line))| (name, digest, line))
        .collect())
}

use covalence_cas_client::record::{Error, Record, Reference};
use covalence_cas_oci::Recipe;
use covalence_lib_serde::{Deserialize, Serialize};
use covalence_oci_spec::{Descriptor, PinnedImage, media_type};

/// A link to a stored recipe, as `covalence_cas_oci::ingest_recipe` returns.
pub type RecipeRef = Reference<Recipe>;
/// A link to the record of a build.
pub type BuildRef = Reference<Build>;

/// The record of one build: the image that a builder made from a recipe.
///
/// ```
/// use covalence_cas_client::record::Record;
/// use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
/// use covalence_oci_build::{Build, RecipeRef};
/// use covalence_oci_spec::{Digest, media_type};
///
/// let recipe = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"a recipe");
/// let build = Build {
///     recipe: RecipeRef::new(recipe)?,
///     image: format!("ghcr.io/acme/app@{}", Digest::sha256(b"a manifest")).parse()?,
///     media_type: media_type::OCI_MANIFEST.into(),
///     size: 10,
/// };
/// // Equal builds have equal links.
/// assert_eq!(build.link()?, build.clone().link()?);
/// // As the base of another recipe:
/// let base = (build.image.to_string(), build.descriptor());
/// assert_eq!(base.1.digest, *build.image.digest());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    crate = "covalence_lib_serde::serde",
    tag = "kind",
    rename = "oci-build",
    rename_all = "kebab-case"
)]
pub struct Build {
    /// What was built.
    pub recipe: RecipeRef,
    /// The image, by the digest of its manifest or index.
    pub image: PinnedImage,
    /// The media type of the manifest or index.
    pub media_type: String,
    /// The size of the manifest or index in bytes.
    pub size: u64,
}

impl Build {
    /// Describe the image as OCI documents do, for example to make it the base
    /// of another recipe.
    pub fn descriptor(&self) -> Descriptor {
        Descriptor {
            media_type: self.media_type.clone(),
            digest: self.image.digest().clone(),
            size: self.size,
            urls: Vec::new(),
            annotations: Default::default(),
            platform: None,
            extra: Default::default(),
        }
    }
}

impl Record for Build {
    type Ref = BuildRef;
    const NAME: &'static str = "build";

    fn validate(&self) -> Result<(), Error> {
        let invalid = |field, reason| Err(Error::Invalid { field, reason });
        if self.image.digest().registered().is_none() {
            return invalid("image", "expected a sha256 or sha512 digest");
        }
        if !media_type::MANIFESTS.contains(&self.media_type.as_str()) {
            return invalid("media-type", "expected an image manifest or index");
        }
        Ok(())
    }
}

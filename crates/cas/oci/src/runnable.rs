use std::collections::BTreeMap;

use covalence_cas_trait::map;
use covalence_lib_cid::{Bdasl, Blake3, Cid, Codec, Format};
use covalence_lib_dasl::Value;
use covalence_lib_serde::{Deserialize, Serialize};
use covalence_oci_spec::Platform;

use crate::{Error, Image};

/// The filesystem and OCI configuration fields retained for launch.
#[derive(Clone, Debug, PartialEq)]
pub struct RunnableDescriptor {
    /// The extended OCI filesystem root.
    pub rootfs_root: Cid<Bdasl>,
    /// The selected OCI platform.
    pub platform: Platform,
    /// Executable and initial arguments.
    pub entrypoint: Option<Vec<String>>,
    /// Default arguments or command.
    pub cmd: Option<Vec<String>>,
    /// Environment entries, in their original order.
    pub env: Option<Vec<String>>,
    /// Initial working directory.
    pub working_dir: Option<String>,
    /// Default user and optional group.
    pub user: Option<String>,
    /// Declared network ports.
    pub exposed_ports: Option<BTreeMap<String, BTreeMap<String, String>>>,
    /// Image labels.
    pub labels: Option<BTreeMap<String, String>>,
    /// Default signal for stopping the container.
    pub stop_signal: Option<String>,
}

type Ports = BTreeMap<String, BTreeMap<String, String>>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", rename_all = "PascalCase")]
struct Launch {
    #[serde(skip_serializing_if = "Option::is_none")]
    entrypoint: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cmd: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    env: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    working_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exposed_ports: Option<Ports>,
    #[serde(skip_serializing_if = "Option::is_none")]
    labels: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_signal: Option<String>,
}

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Config {
    #[serde(default)]
    config: Option<Launch>,
}

#[derive(Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct ConfigFragment {
    #[serde(flatten)]
    platform: Platform,
    config: Launch,
}

impl RunnableDescriptor {
    fn new(rootfs_root: Cid<Bdasl>, platform: Platform, launch: Launch) -> Self {
        Self {
            rootfs_root,
            platform,
            entrypoint: launch.entrypoint,
            cmd: launch.cmd,
            env: launch.env,
            working_dir: launch.working_dir,
            user: launch.user,
            exposed_ports: launch.exposed_ports,
            labels: launch.labels,
            stop_signal: launch.stop_signal,
        }
    }

    fn launch(&self) -> Launch {
        Launch {
            entrypoint: self.entrypoint.clone(),
            cmd: self.cmd.clone(),
            env: self.env.clone(),
            working_dir: self.working_dir.clone(),
            user: self.user.clone(),
            exposed_ports: self.exposed_ports.clone(),
            labels: self.labels.clone(),
            stop_signal: self.stop_signal.clone(),
        }
    }
}

/// Extract the selected image's launch fields and check that they translate back.
pub fn descriptor(image: &Image) -> Result<RunnableDescriptor, Error> {
    let (_, bytes) = image.selected_config()?;
    let launch = serde_json::from_slice::<Config>(&bytes)?
        .config
        .unwrap_or_default();
    let desc = RunnableDescriptor::new(image.rootfs().root(), image.platform().clone(), launch);
    to_oci_config(&desc)?;
    Ok(desc)
}

/// Render the platform and retained launch fields as an OCI config fragment.
///
/// The fragment omits `created`, `author`, `history`, the entire `rootfs`
/// (including DiffIDs), and every launch field outside the descriptor, such
/// as `Volumes` and Docker's `Healthcheck`. An absent field and JSON null
/// both mean unset. The fragment is checked by decoding its platform and
/// launch fields again before it is returned.
pub fn to_oci_config(desc: &RunnableDescriptor) -> Result<serde_json::Value, Error> {
    // OCI index extensions are descriptor metadata, not platform fields in
    // an image config. Keep only the platform fields defined by the spec.
    let mut platform = desc.platform.clone();
    platform.extra.clear();
    let fragment = ConfigFragment {
        platform,
        config: desc.launch(),
    };
    let config = serde_json::to_value(&fragment)?;
    let decoded: ConfigFragment = serde_json::from_value(config.clone())?;
    if decoded.config != fragment.config || decoded.platform != fragment.platform {
        return Err(Error::Record);
    }
    Ok(config)
}

/// Compute the DRISL BLAKE3 CID of the filesystem and its launch configuration.
pub fn runnable_identity(desc: &RunnableDescriptor) -> Result<Cid<Bdasl>, Error> {
    if desc.rootfs_root.format() != Format::DRISL_BLAKE3 {
        return Err(Error::Record);
    }
    let config = to_oci_config(desc)?;
    let record = map([
        ("$type", Value::String("covalence.oci.runnable.v1".into())),
        ("rootfs", Value::Link(desc.rootfs_root)),
        ("config", dasl_config(config)?),
    ]);
    Ok(Cid::<Bdasl>::from(Blake3::of(&record.encode()?)).with_codec(Codec::Drisl))
}

fn dasl_config(value: serde_json::Value) -> Result<Value, Error> {
    match value {
        serde_json::Value::Object(fields) => fields
            .into_iter()
            .map(|(key, value)| Ok((key, dasl_config(value)?)))
            .collect::<Result<_, _>>()
            .map(Value::Map),
        serde_json::Value::Array(entries) => entries
            .into_iter()
            .map(dasl_config)
            .collect::<Result<_, _>>()
            .map(Value::List),
        serde_json::Value::String(text) => Ok(Value::String(text)),
        _ => Err(Error::Record),
    }
}

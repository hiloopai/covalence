use std::{
    collections::BTreeMap,
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use covalence_lib_serde::Deserialize;
use url::Url;

use crate::Error;

/// A registry login or a preissued Bearer token.
#[derive(Clone)]
pub enum Credential {
    /// Username and password for a Basic challenge or trusted token realm.
    Basic {
        /// The login name.
        username: String,
        /// The login password.
        password: String,
    },
    /// A token for the registry origin.
    Bearer(String),
}

impl Credential {
    pub(crate) fn basic_header(&self) -> Option<String> {
        match self {
            Self::Basic { username, password } => Some(format!(
                "Basic {}",
                STANDARD.encode(format!("{username}:{password}"))
            )),
            Self::Bearer(_) => None,
        }
    }
}

/// Look up a login for the canonical host and port of a registry.
pub trait Credentials: Send + Sync {
    /// Return the login for this registry, if configured.
    fn get(&self, host: &str) -> Result<Option<Credential>, Error>;
}

/// Make registry requests without a configured login.
pub struct Anonymous;

impl Credentials for Anonymous {
    fn get(&self, _host: &str) -> Result<Option<Credential>, Error> {
        Ok(None)
    }
}

/// Docker configuration and credential helper lookup.
#[derive(Default, Deserialize)]
#[serde(
    crate = "covalence_lib_serde::serde",
    default,
    rename_all = "camelCase"
)]
pub struct DockerCredentials {
    auths: BTreeMap<String, Login>,
    cred_helpers: BTreeMap<String, String>,
    creds_store: String,
}

#[derive(Default, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", default)]
struct Login {
    auth: Option<String>,
    #[serde(rename = "registrytoken")]
    registry_token: Option<String>,
    #[serde(rename = "identitytoken")]
    identity_token: Option<String>,
    username: Option<String>,
    password: Option<String>,
}

impl DockerCredentials {
    /// Read the configuration that this user's `docker` reads: `config.json` in
    /// the directory that `DOCKER_CONFIG` names, or else in `~/.docker`.
    pub fn from_env() -> Result<Self, Error> {
        let directory = env::var_os("DOCKER_CONFIG")
            .map(PathBuf::from)
            .or_else(|| env::home_dir().map(|home| home.join(".docker")));
        directory.map_or_else(
            || Ok(Self::default()),
            |directory| Self::open(directory.join("config.json")),
        )
    }

    /// Read a Docker `config.json`; a missing file means no configured login.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| Error::Credentials),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err.into()),
        }
    }
}

impl Credentials for DockerCredentials {
    fn get(&self, host: &str) -> Result<Option<Credential>, Error> {
        let key = if host == "docker.io" {
            "https://index.docker.io/v1/"
        } else {
            host
        };
        let helper = lookup(&self.cred_helpers, host, key)
            .map(String::as_str)
            .unwrap_or(&self.creds_store);
        if !helper.is_empty()
            && let Some(credential) = helper_get(helper, key)?
        {
            return Ok(Some(credential));
        }
        lookup(&self.auths, host, key)
            .map(Login::credential)
            .transpose()
            .map(Option::flatten)
    }
}

fn lookup<'a, T>(map: &'a BTreeMap<String, T>, host: &str, key: &str) -> Option<&'a T> {
    map.get(key).or_else(|| map.get(host)).or_else(|| {
        map.iter()
            .find(|(entry, _)| {
                let Some(origin) = Url::parse(entry).ok() else {
                    return false;
                };
                origin.scheme() == "https"
                    && origin.username().is_empty()
                    && origin.password().is_none()
                    && origin.host_str().is_some_and(|name| {
                        origin
                            .port()
                            .map_or_else(|| name.to_owned(), |port| format!("{name}:{port}"))
                            == host
                    })
            })
            .map(|(_, value)| value)
    })
}

impl Login {
    fn credential(&self) -> Result<Option<Credential>, Error> {
        if let Some(token) = &self.registry_token {
            return Ok(Some(Credential::Bearer(token.clone())));
        }
        if let Some(token) = &self.identity_token {
            return Ok(Some(Credential::Basic {
                username: "<token>".into(),
                password: token.clone(),
            }));
        }
        if let Some(encoded) = &self.auth {
            let data = STANDARD.decode(encoded).map_err(|_| Error::Credentials)?;
            let text = String::from_utf8(data).map_err(|_| Error::Credentials)?;
            let (username, password) = text.split_once(':').ok_or(Error::Credentials)?;
            return Ok(Some(Credential::Basic {
                username: username.into(),
                password: password.into(),
            }));
        }
        Ok(self
            .username
            .as_ref()
            .zip(self.password.as_ref())
            .map(|(name, pass)| Credential::Basic {
                username: name.clone(),
                password: pass.clone(),
            }))
    }
}

fn helper_get(helper: &str, host: &str) -> Result<Option<Credential>, Error> {
    if !helper
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(Error::Credentials);
    }
    let mut child = Command::new(format!("docker-credential-{helper}"))
        .arg("get")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Error::Credentials)?;
    let mut stdin = child.stdin.take().expect("piped");
    let written = writeln!(stdin, "{host}");
    drop(stdin);
    let output = child.wait_with_output().map_err(|_| Error::Credentials)?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stdout);
        if message.trim() == "credentials not found in native keychain" {
            return Ok(None);
        }
        return Err(Error::Credentials);
    }
    written.map_err(|_| Error::Credentials)?;
    let login: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|_| Error::Credentials)?;
    let username = login["Username"].as_str().ok_or(Error::Credentials)?;
    let secret = login["Secret"].as_str().ok_or(Error::Credentials)?;
    Ok(Some(Credential::Basic {
        username: username.into(),
        password: secret.into(),
    }))
}

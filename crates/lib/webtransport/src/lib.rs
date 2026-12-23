#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

use std::borrow::Cow;

use covalence_lib_serde::{Deserialize, Serialize};

#[cfg(feature = "webtransport")]
pub mod native;
#[cfg(feature = "webtransport")]
pub use native::*;
#[cfg(feature = "webtransport")]
mod selection;
#[cfg(feature = "webtransport")]
pub use selection::{Error, Selected, connect};
#[cfg(feature = "framing")]
pub mod framing;
#[cfg(feature = "websocket")]
pub mod websocket;

/// How a client can connect to a service, named as in its descriptor.
///
/// The set is open, like HTTP methods. A host can offer a transport this
/// crate does not implement, and a client skips the names it does not know.
///
/// ```
/// use covalence_lib_webtransport::Transport;
///
/// const WEBRTC: Transport = Transport::new("webrtc");
/// assert_eq!(Transport::from("ws".to_owned()), Transport::WEB_SOCKET);
/// assert_ne!(WEBRTC, Transport::WEB_TRANSPORT);
/// ```
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", transparent)]
// `string & {}` accepts any name while editors still suggest the known ones.
#[cfg_attr(
    feature = "typescript",
    derive(tsify::Tsify),
    tsify(type = "\"wt\" | \"ws\" | (string & {})")
)]
pub struct Transport(Cow<'static, str>);

impl Transport {
    /// WebTransport, named `wt`.
    pub const WEB_TRANSPORT: Self = Self::new("wt");
    /// WebSocket, named `ws`.
    pub const WEB_SOCKET: Self = Self::new("ws");

    /// Name a transport.
    pub const fn new(name: &'static str) -> Self {
        Self(Cow::Borrowed(name))
    }

    /// The name in a descriptor.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for Transport {
    fn from(name: String) -> Self {
        Self(Cow::Owned(name))
    }
}

/// A service that a ready sandbox or task offers, such as its agent.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct Service {
    /// The name to connect to.
    pub name: String,
    /// The transports it accepts.
    pub transports: Vec<Transport>,
}

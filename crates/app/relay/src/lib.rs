#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod relay;
mod stream;
#[cfg(feature = "websocket")]
mod websocket;
#[cfg(feature = "webtransport")]
mod webtransport;

pub use relay::{End, Error, Limits};
pub use stream::{messages, stream};
#[cfg(feature = "websocket")]
pub use websocket::{limit, websocket};
#[cfg(feature = "webtransport")]
pub use webtransport::webtransport;

#[cfg(feature = "host")]
pub mod host;

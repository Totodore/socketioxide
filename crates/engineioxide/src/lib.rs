#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

pub use engineioxide_core::{ProtocolVersion, Str, TransportType};
pub use socket::{DisconnectReason, Socket};

#[doc(hidden)]
#[cfg(feature = "__test_harness")]
pub use engineioxide_core::{OpenPacket, Packet, PacketParseError};

/// The websocket layer of the ws transport, to test it without the engine.io protocol on top.
#[doc(hidden)]
#[cfg(feature = "__test_harness")]
pub mod ws {
    pub use crate::transport::ws::{ws_config, ws_response};
    #[cfg(feature = "ws-deflate")]
    pub use crate::transport::ws_deflate as deflate;
}

pub mod config;
pub mod handler;
pub mod layer;
pub mod service;
pub mod socket;

/// Socket id type and generator
pub mod sid {
    #[deprecated(since = "0.16.2", note = "Use engineioxide::socket::Sid instead")]
    pub use engineioxide_core::Sid;
}

mod body;
mod engine;
mod errors;
mod transport;

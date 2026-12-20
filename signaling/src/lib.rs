//! Telinhas signaling server.
//!
//! Keeps the ephemeral state of rooms in memory and relays SDP/ICE between
//! peers. No media goes through it. The wire format is described in
//! `docs/PROTOCOLO.md`.

pub mod code;
pub mod hub;
pub mod limiter;
pub mod relay;
pub mod server;
pub mod telemetry;

pub use hub::{Config, Hub, parse_ip_list};
pub use protocol::PROTOCOL_VERSION;
pub use server::{
    Files, router, router_with_downloads, router_with_files, serve, serve_all,
    serve_with_downloads, serve_with_files,
};
pub use telinhas_protocol as protocol;

//! Persistent MCP daemon: lifecycle, stdio proxy and volume management.
//!
//! One long-lived container owns the task manager, queue, leases and results.
//! [`proxy::run_proxy`] gives any stdio MCP client a stable process to talk to
//! and repairs the connection underneath it. See `docs/persistent-mcp-daemon.md`.

pub mod cli;
pub mod config;
pub mod ensure;
pub mod error;
pub mod manage;
pub mod podman;
pub mod proxy;
pub mod volumes;

pub use config::{DaemonConfig, DaemonSpec, SpecError, WIRE_VERSION};
pub use error::DaemonError;
pub use podman::Podman;

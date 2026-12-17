//! Connector framework: manifest, runner protocol, runner, registry.
//!
//! This is the framework layer of `hatch-connectors`. The older mail /
//! calendar modules are the original hardcoded connectors; new connectors
//! are subprocess CLIs described by a manifest and spoken to through the
//! runner protocol. This crate ships `hatch-notes-connector` for local
//! file notes. The HTTP fixture belongs to `hatch-integration-tests`.
//!
//! Each additional provider needs a manifest and a subprocess CLI.

pub mod manifest;
pub mod protocol;
pub mod registry;
pub mod runner;

pub use manifest::{ConnectorManifest, OpDef};
pub use protocol::{
    ConnectorError, ConnectorRequest, ConnectorResponse, ERR_AUTH, ERR_BAD_RESPONSE,
    ERR_INTERNAL, ERR_INVALID_ARGS, ERR_NOT_CONFIGURED, ERR_NOT_FOUND, ERR_TIMEOUT,
    ERR_UNKNOWN_OP, ERR_UPSTREAM,
};
pub use registry::{default_dir, find, load_dir, resolve_env};
pub use runner::{call, parse_stdout, request_line, run_child, status, ChildOutcome, StatusCheck};

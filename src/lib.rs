mod adapter;
#[cfg(feature = "fusion-probe")]
#[doc(hidden)]
pub use adapter::complete_json;
#[cfg(feature = "fusion-probe")]
#[doc(hidden)]
pub use adapter::probe_stage;
pub mod agent;
pub mod auth;
pub mod catalog;
pub mod chat;
pub mod engine;
pub mod events;
mod fusion;
pub mod history;
pub mod host;
pub mod metrics;
pub mod native;
// Import the release's shared OAuth routines without building a second
// credential manager, device login flow, or agent.
#[rustfmt::skip]
#[allow(dead_code, clippy::all)]
mod oauth;
pub mod permission;
pub mod plan;
pub mod router;
pub mod runtime;
pub mod storage;
pub mod upstream;
pub mod vscode;
pub mod wire;

const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

#[cfg(test)]
extern crate self as hydra_fusion_copilot;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod support;

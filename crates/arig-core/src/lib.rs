//! What the `arig` command is made of: the config, the supervisor that runs a
//! stack from it, and the client that talks to a running one.
//!
//! This exists for the crates in this repository. Its API follows their needs
//! and changes with them; to run a stack from a test, use `arig-test`.
//!
//! Nothing in here handles signals, prints, or depends on the current
//! directory. That is for whatever is built on it: see
//! [`supervisor::Supervisor`].

pub mod client;
pub mod config;
mod dag;
pub mod event;
pub mod ipc;
pub mod logs;
mod probe;
pub mod protocol;
mod refs;
mod registry;
mod runtime;
pub mod sink;
mod state;
pub mod supervisor;

pub use refs::Address;

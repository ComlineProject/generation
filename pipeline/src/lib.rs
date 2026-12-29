//! Generating a Comline package on disk.
//!
//! [`comline_codegen`] is the contract a generator builds against, and it
//! builds for wasm: it takes frozen config and schemas, never a path. This
//! crate is the part that reads a package from disk around it, for any host
//! that generates a real package (`comline generation`, a server):
//!
//! - [`locate`]: which `comline.toml` a run reads, and the package it
//!   names.
//! - [`output`]: which directories a run may write to.
//! - [`history`]: the package's build history in `.comline/`, and what each
//!   build stored.
//! - [`versions`]: the package versions a target selects
//!   (`package_versions`), each with what its request is built from, and
//!   their facts.
//! - [`linking`]: the dependencies a target links as packages of their own
//!   (`dependencies = "link"`), and where each one's crate goes.
//! - [`workspace`]: whether a generated crate builds under the Cargo
//!   workspace it lands in.
//!
//! - [`generate`]: all of it, from a package's directory to every file its
//!   targets write, its linked dependencies' crates among them.
//!
//! Running an external generator and writing the files stay with the host.

pub mod dependency_config;
pub mod error;
pub mod generate;
pub mod history;
pub mod linking;
pub mod locate;
pub mod output;
pub mod versions;
pub mod workspace;

pub use error::{ConfigError, HistoryError};

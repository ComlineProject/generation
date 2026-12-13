//! Generating a Comline package on disk.
//!
//! [`comline_codegen`] is the contract a generator builds against, and it
//! builds for wasm: it takes frozen config and schemas, never a path. This
//! crate is the part that reads a package from disk around it, for any host
//! that generates a real package (`comline generation`, a server):
//!
//! - [`history`]: the package's build history in `.comline/`, and what each
//!   build stored.
//! - [`versions`]: the package versions a target selects
//!   (`package_versions`), each with what its request is built from, and
//!   their facts.
//! - [`linking`]: the dependencies a target links as packages of their own
//!   (`dependencies = "link"`), and where each one's crate goes.
//!
//! Running a generator and writing its files stay with the host.

pub mod error;
pub mod history;
pub mod linking;
pub mod versions;

pub use error::HistoryError;

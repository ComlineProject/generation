//! What a host tells apart in this crate's errors.
//!
//! Every function returns a [`miette::Report`]: most failures are a message
//! to show as it is. The two that are a precondition rather than a failure,
//! which a host may answer differently (`comline` exits 2 for them), are a
//! [`HistoryError`] inside it.

use std::path::PathBuf;

use comline_core::package::build::cas::object_store::StoreError;

/// The package's history can't be read: nothing was built yet, or its
/// store is one this build of comline can't use.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum HistoryError {
    #[error("no builds found in `{}` — run `comline build` first", .0.display())]
    NothingBuilt(PathBuf),

    /// Core's own message: which format the store is in, and that nothing
    /// was changed.
    #[error("{0}")]
    Store(StoreError),
}

/// A `comline-core` error, with `context` in front: a store core refused is
/// a [`HistoryError::Store`]. A multi-line detail (a rendered diagnostic)
/// gets its own paragraph, so the prefix doesn't run into its box-drawing.
pub(crate) fn core_err(context: &str, e: eyre::Report) -> miette::Report {
    if let Some(store) = e.downcast_ref::<StoreError>() {
        return HistoryError::Store(store.clone()).into();
    }
    let detail = format!("{e:#}");
    if detail.contains('\n') {
        miette::miette!("{context}:\n\n{detail}")
    } else {
        miette::miette!("{context}: {detail}")
    }
}

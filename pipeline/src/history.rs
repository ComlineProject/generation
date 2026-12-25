//! A package's build history: the commit chain in `.comline/`, and what
//! each build stored (its schemas, config and provenance).
//!
//! The store is an append-only linear chain (no branches), so it's walked
//! once from `refs/heads/main` and specs are resolved against that list.

use std::path::Path;

use crate::HistoryError;

use comline_core::package::build::cas::object_store::{ensure_compatible_store, StoreState};
use comline_core::package::build::cas::objects::{Commit, EntryMode, Tree};
use comline_core::package::build::cas::storage::Hash;
use comline_core::package::build::cas::{refs, ObjectStore};
use comline_core::package::config::ir::frozen::cas::blob::{
    read_config, StoredConfigs, DEPENDENCY_PREFIX,
};
use comline_core::package::config::ir::frozen::FrozenUnit as ConfigUnit;
use comline_core::schema::ir::frozen::cas::blob::load_schema_from_tree;
use comline_core::schema::ir::frozen::unit::FrozenUnit;
use miette::Result;

/// One commit in the chain, with its object hash.
pub struct Entry {
    pub hash: Hash,
    pub commit: Commit,
}

/// Refuse to use a `.comline/` store this comline can't read or write.
///
/// The stamp (`.comline/FORMAT_VERSION`) says which IR format the store's
/// objects are in. Decoding another format's objects gives garbage or a
/// confusing decode error, so each read goes through this first, and a
/// store of another format is refused: nothing here deletes, moves or
/// rewrites it (core's [`ensure_compatible_store`] is read-only). [`load`]
/// and [`open_store`] call it; a caller that reads the store some other way
/// calls it directly.
///
/// No `.comline/`, or one with no stamp and no history, is "nothing built
/// yet": fine here, for the caller to report.
pub fn ensure_readable(work_dir: &Path) -> Result<()> {
    match ensure_compatible_store(work_dir) {
        Ok(StoreState::Fresh | StoreState::Current) => Ok(()),
        Err(e) => Err(HistoryError::Store(e).into()),
    }
}

/// The object store of `work_dir`, after [`ensure_readable`].
pub fn open_store(work_dir: &Path) -> Result<ObjectStore> {
    ensure_readable(work_dir)?;
    Ok(ObjectStore::new(work_dir))
}

/// The whole commit chain for `work_dir`, newest-first.
///
/// Errors with [`HistoryError::NothingBuilt`] if the project has never been
/// built, and with [`HistoryError::Store`] if its store can't be used.
pub fn load(work_dir: &Path) -> Result<Vec<Entry>> {
    ensure_readable(work_dir)?;
    if !refs::ref_exists(work_dir, refs::REF_HEAD_MAIN_FILENAME) {
        return Err(HistoryError::NothingBuilt(work_dir.to_path_buf()).into());
    }
    let store = open_store(work_dir)?;
    let head = refs::read_ref(work_dir, refs::REF_HEAD_MAIN_FILENAME)
        .map_err(|e| miette::miette!("failed to read HEAD ref: {e:#}"))?;
    walk(&store, head)
}

/// Collect commits newest-first by following the first parent from `head`.
fn walk(store: &ObjectStore, head: Hash) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut next = Some(head);
    while let Some(hash) = next {
        let commit = read_commit(store, &hash)?;
        next = commit.parents.first().copied();
        entries.push(Entry { hash, commit });
    }
    Ok(entries)
}

/// The commit `hash`.
pub fn read_commit(store: &ObjectStore, hash: &Hash) -> Result<Commit> {
    let bytes = store
        .read(hash)
        .map_err(|e| miette::miette!("failed to read commit {hash}: {e:#}"))?;
    Commit::from_bytes(&bytes).map_err(|e| miette::miette!("corrupt commit {hash}: {e:#}"))
}

/// Resolve `HEAD`, a version string, or a full/short (>= 4 char) commit hash to a
/// commit in `history`.
pub fn resolve<'a>(history: &'a [Entry], spec: &str) -> Result<&'a Commit> {
    if spec.eq_ignore_ascii_case("HEAD") {
        return history
            .first()
            .map(|e| &e.commit)
            .ok_or_else(|| miette::miette!("history is empty"));
    }
    if let Some(entry) = history.iter().find(|e| e.commit.version == spec) {
        return Ok(&entry.commit);
    }
    if let Some(entry) = history.iter().find(|e| e.hash.to_hex() == spec) {
        return Ok(&entry.commit);
    }
    if spec.len() >= 4 {
        let mut matches = history.iter().filter(|e| e.hash.to_hex().starts_with(spec));
        if let (Some(entry), None) = (matches.next(), matches.next()) {
            return Ok(&entry.commit);
        }
    }

    let available: Vec<&str> = history.iter().map(|e| e.commit.version.as_str()).collect();
    Err(miette::miette!(
        "no built version matches `{spec}` (available: {})",
        available.join(", ")
    ))
}

/// What `commit` stored, by entry.
fn root_tree(store: &ObjectStore, commit: &Commit) -> Result<Tree> {
    let root_bytes = store
        .read(&commit.tree)
        .map_err(|e| miette::miette!("failed to read root tree: {e:#}"))?;
    Tree::from_bytes(&root_bytes).map_err(|e| miette::miette!("corrupt root tree: {e:#}"))
}

/// The package config `commit` was built with; empty for a commit made
/// before config was stored.
pub fn load_config(store: &ObjectStore, commit: &Commit) -> Result<Vec<ConfigUnit>> {
    let root = root_tree(store, commit)?;
    root.entries
        .iter()
        .find(|e| e.name == "config" && e.mode == EntryMode::Blob)
        .map(|e| read_config(store, &e.hash))
        .transpose()
        .map(Option::unwrap_or_default)
        .map_err(|e| miette::miette!("failed to read the package config: {e:#}"))
}

/// Every config `commit` holds: the package's own and each vendored
/// dependency's, for the wire entries its changelogs are judged under.
pub fn load_stored_configs(store: &ObjectStore, commit: &Commit) -> Result<StoredConfigs> {
    let root = root_tree(store, commit)?;
    StoredConfigs::read(store, &root)
        .map_err(|e| miette::miette!("failed to read the package's configs: {e:#}"))
}

/// Where `commit`'s schemas came from. The stored format records no
/// provenance of its own, so it is worked out from the `dep_<name>` entries
/// of the commit's tree, as core does for everything that reads a version.
pub fn load_provenance(
    store: &ObjectStore,
    commit: &Commit,
) -> Result<comline_core::compat::StoredProvenance> {
    let root = root_tree(store, commit)?;
    Ok(comline_core::compat::StoredProvenance::of([&root]))
}

/// Load every local schema's frozen units from a commit's root tree, in tree
/// order. Vendored dependencies (`dep_<name>` trees) aren't this package's
/// schemas and are skipped.
pub fn load_schemas(store: &ObjectStore, commit: &Commit) -> Result<Vec<Vec<FrozenUnit>>> {
    let root = root_tree(store, commit)?;
    schemas_in(store, &root)
}

/// Every schema of the dependency `name` that `commit` vendored, as the
/// dependency's own compile froze it: with its own names, where
/// [`load_schemas`] has the package's for them. The schemas of the packages
/// it depends on, and `std`'s, are among them. Empty when `commit` has no
/// such dependency.
pub fn load_dependency(
    store: &ObjectStore,
    commit: &Commit,
    name: &str,
) -> Result<Vec<Vec<FrozenUnit>>> {
    let root = root_tree(store, commit)?;
    let entry = format!("{DEPENDENCY_PREFIX}{name}");
    let Some(vendored) = root
        .entries
        .iter()
        .find(|e| e.mode == EntryMode::Tree && e.name == entry)
    else {
        return Ok(vec![]);
    };
    let bytes = store
        .read(&vendored.hash)
        .map_err(|e| miette::miette!("failed to read dependency `{name}`: {e:#}"))?;
    let tree = Tree::from_bytes(&bytes)
        .map_err(|e| miette::miette!("corrupt dependency `{name}`: {e:#}"))?;
    schemas_in(store, &tree)
}

/// The frozen units of each schema of `tree`, in tree order.
fn schemas_in(store: &ObjectStore, tree: &Tree) -> Result<Vec<Vec<FrozenUnit>>> {
    let mut schemas = Vec::new();
    for entry in &tree.entries {
        if entry.mode != EntryMode::Tree || !entry.name.starts_with("schema_") {
            continue;
        }
        let sub_bytes = store
            .read(&entry.hash)
            .map_err(|e| miette::miette!("failed to read schema tree `{}`: {e:#}", entry.name))?;
        let sub = Tree::from_bytes(&sub_bytes)
            .map_err(|e| miette::miette!("corrupt schema tree `{}`: {e:#}", entry.name))?;
        let units = load_schema_from_tree(store, &sub)
            .map_err(|e| miette::miette!("failed to load schema `{}`: {e:#}", entry.name))?;
        schemas.push(units);
    }

    Ok(schemas)
}

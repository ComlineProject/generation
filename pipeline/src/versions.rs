//! The package versions a target generates (`package_versions` in
//! `comline.toml`), each with what its request is built from, and their
//! facts.

use std::collections::BTreeMap;
use std::path::Path;

use comline_codegen::config::VersionSpec;
use comline_codegen::facts::PackageFacts;
use comline_codegen::protocol::{ConnectionSet, Provenance};
use comline_codegen::request::{self, PackageVersion};
use comline_codegen::GenerateRequest;
use comline_core::package::build::cas::objects::Commit;
use comline_core::package::build::cas::storage::Hash;
use comline_core::package::build::cas::ObjectStore;
use comline_core::package::config::ir::context::ProjectContext;
use comline_core::package::config::ir::frozen::FrozenUnit as ConfigUnit;
use comline_core::schema::ir::frozen::unit::{schema_namespace, FrozenUnit};
use miette::{miette, Result};

use crate::error::core_err;
use crate::history;

/// One package version to generate: its version string and what it had.
pub struct Version {
    /// Empty for a working tree that was never built.
    pub package_version: String,

    /// Every schema, by canonical namespace (`a::b`).
    pub schemas: Vec<(String, Vec<FrozenUnit>)>,

    /// The names the version gives its dependencies. A dependency's schemas
    /// are among `schemas`, under its name as the namespace's first segment.
    /// Filled for a generator that reads names instead of `provenance`.
    pub dependencies: Vec<String>,

    /// Which package each of `schemas` came from, by namespace: how a
    /// generator tells a dependency's from the package's own. A working
    /// tree's is the compile's, a built version's is worked out from what its
    /// store kept of it (`StoredProvenance`).
    pub provenance: BTreeMap<String, Provenance>,

    /// The version's own frozen `config.idp`: a built version keeps the
    /// `wire.format` it was built with.
    pub config: Vec<ConfigUnit>,

    /// Its connection sets: the working tree's. Empty for a built
    /// version, which doesn't record them (core#302).
    pub connection_sets: Vec<ConnectionSet>,

    /// Where its facts come from (`comline_core::compat`), for a package that
    /// needs them: a built version's, or the working tree's.
    pub facts: FactsSource,
}

impl Version {
    /// This version as [`request::request`] builds from it: the package
    /// `name`d in its `config.idp`, with the wire entries the package and its
    /// dependencies declare.
    pub fn package<'a>(
        &'a self,
        name: &'a str,
        declared_wire: &'a [ConfigUnit],
    ) -> PackageVersion<'a> {
        PackageVersion {
            name,
            version: &self.package_version,
            schemas: &self.schemas,
            provenance: &self.provenance,
            dependencies: &self.dependencies,
            config: &self.config,
            declared_wire,
            connection_sets: &self.connection_sets,
        }
    }

    /// Whether the version's own schemas name something of its dependency
    /// `name` that its code would refer to: by a `use`, or by a type's full
    /// path.
    pub fn uses(&self, name: &str) -> bool {
        let names = |path: &str| {
            path.split_once("::")
                .is_some_and(|(first, _)| first == name)
        };
        self.schemas
            .iter()
            .filter(|(namespace, _)| self.provenance.get(namespace) == Some(&Provenance::Own))
            .flat_map(|(_, units)| units)
            .any(|unit| {
                let mut found = matches!(unit, FrozenUnit::Import(import) if names(&import.path));
                unit.for_each_type(&mut |ty| ty.for_each_name(&mut |path| found |= names(path)));
                found
            })
    }
}

/// Where a generated version's facts come from.
pub enum FactsSource {
    /// This commit's.
    Commit(Hash),

    /// The working tree's, as its next build would record them.
    WorkingTree,
}

/// The working tree, as a compile of it produced: what
/// `package_versions = "latest"` generates.
pub struct WorkingTree<'a> {
    pub schemas: &'a [(String, Vec<FrozenUnit>)],
    pub dependencies: &'a [String],
    pub provenance: &'a BTreeMap<String, Provenance>,
    pub config: &'a [ConfigUnit],
    /// Its connection sets ([`comline_codegen::sets::live`]).
    pub connection_sets: &'a [ConnectionSet],
}

/// Turn a [`VersionSpec`] into the concrete list of versions to generate.
///
/// `Latest` is the working tree (`live`), stamped with the last committed
/// version if there is one. `All` / `List` read the history in `work_dir`
/// and require the project to have been built.
pub fn expand_versions(
    spec: &VersionSpec,
    work_dir: &Path,
    live: &WorkingTree,
) -> Result<Vec<Version>> {
    match spec {
        VersionSpec::Latest => {
            let head = history::load(work_dir)
                .ok()
                .and_then(|chain| chain.into_iter().next());
            let package_version = head
                .as_ref()
                .map(|e| e.commit.version.clone())
                .unwrap_or_default();
            Ok(vec![Version {
                package_version,
                schemas: live.schemas.to_vec(),
                dependencies: live.dependencies.to_vec(),
                provenance: live.provenance.clone(),
                config: live.config.to_vec(),
                connection_sets: live.connection_sets.to_vec(),
                facts: FactsSource::WorkingTree,
            }])
        }
        VersionSpec::All => {
            // Every release: what consumers see. The builds between them
            // are named one by one when wanted.
            let chain = history::load(work_dir)?;
            let store = history::open_store(work_dir)?;
            let releases: Vec<_> = chain.iter().filter(|e| e.commit.is_release()).collect();
            if releases.is_empty() {
                return Err(miette!(
                    "`package_versions = \"all\"` generates every release, and there's none yet; \
                     run `comline package release`, or name the builds to generate"
                ));
            }
            releases
                .iter()
                .map(|e| version_from_commit(&store, &e.commit.version, &e.commit, &e.hash))
                .collect()
        }
        VersionSpec::List(specs) => {
            let chain = history::load(work_dir)?;
            let store = history::open_store(work_dir)?;
            specs
                .iter()
                .map(|s| {
                    let commit = history::resolve(&chain, s)?;
                    let entry = chain
                        .iter()
                        .find(|e| std::ptr::eq(&e.commit, commit))
                        .expect("resolve gives a commit of the chain");
                    version_from_commit(&store, &commit.version, commit, &entry.hash)
                })
                .collect()
        }
    }
}

/// The built version `commit` (`hash`), as its store kept it.
pub fn version_from_commit(
    store: &ObjectStore,
    version: &str,
    commit: &Commit,
    hash: &Hash,
) -> Result<Version> {
    // Each schema by its canonical namespace, and the package it came from,
    // worked out from the `dep_<name>` entries the version stored.
    let stored = history::load_provenance(store, commit)?;
    let mut provenance: BTreeMap<String, Provenance> = BTreeMap::new();
    let schemas = history::load_schemas(store, commit)?
        .into_iter()
        .map(|units| {
            let ns = schema_namespace(&units).unwrap_or_default().to_string();
            provenance.insert(ns.clone(), stored.of_schema(&units).into());
            (ns, units)
        })
        .collect();

    let config = history::load_config(store, commit)?;
    // The dependencies the build vendored, by the names it stored them under.
    let configs = history::load_stored_configs(store, commit)?;
    let mut dependencies: Vec<String> = configs
        .dependencies
        .into_iter()
        .map(|(name, _)| name)
        .chain(configs.unstored)
        .collect();
    dependencies.sort();
    dependencies.dedup();
    Ok(Version {
        package_version: version.to_owned(),
        schemas,
        dependencies,
        provenance,
        config,
        connection_sets: vec![],
        facts: FactsSource::Commit(*hash),
    })
}

/// The facts `request` needs, if it needs any: wire numbers for an envelope
/// that calls by number (`comline.call@3`), and everything `comline.handshake@2`
/// checks.
///
/// They come from the package's build history, never from the schemas
/// alone: a build numbers what it adds against the last release, so numbers
/// read off the current schemas would be positions, and a peer of another
/// version would call the wrong function. For the working tree they're
/// what its next build would record, worked out without writing anything:
/// the head build's own where nothing changed since, and provisional until
/// a release, as a build's are. `context` is the working tree's compile.
pub fn facts_for(
    work_dir: &Path,
    context: &ProjectContext,
    request: &GenerateRequest,
    source: &FactsSource,
) -> Result<Option<PackageFacts>> {
    if !comline_codegen::facts::needed_in(request) {
        return Ok(None);
    }
    let facts = match source {
        FactsSource::Commit(hash) => {
            let store = history::open_store(work_dir)?;
            comline_core::compat::facts_of_commit(&store, hash)
        }
        FactsSource::WorkingTree => comline_core::compat::facts_of_working_tree(work_dir, context),
    }
    .map_err(|e| core_err("working out the package's facts", e))?;
    let facts = request::facts_from_core(&facts)
        .map_err(|e| miette!("{e:#}"))
        .map_err(|e| e.wrap_err("the package's facts"))?;
    Ok(Some(facts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_is_the_working_tree_of_an_unbuilt_package() {
        let dir = tempfile::tempdir().unwrap();
        let provenance = BTreeMap::from([("app".to_string(), Provenance::Own)]);
        let config = [ConfigUnit::SpecificationVersion(1)];
        let live = WorkingTree {
            schemas: &[],
            dependencies: &["net".to_string()],
            provenance: &provenance,
            config: &config,
            connection_sets: &[],
        };
        let versions = expand_versions(&VersionSpec::Latest, dir.path(), &live).unwrap();
        assert_eq!(versions.len(), 1);
        let version = &versions[0];
        assert_eq!(version.package_version, "", "never built");
        assert_eq!(version.dependencies, ["net"]);
        assert_eq!(version.provenance, provenance);
        assert!(matches!(version.facts, FactsSource::WorkingTree));

        let package = version.package("acme::app", &[]);
        assert_eq!(package.name, "acme::app");
        assert_eq!(package.config, config);
    }

    #[test]
    fn every_release_of_an_unbuilt_package_is_nothing_built() {
        let dir = tempfile::tempdir().unwrap();
        let live = WorkingTree {
            schemas: &[],
            dependencies: &[],
            provenance: &BTreeMap::new(),
            config: &[],
            connection_sets: &[],
        };
        let error = expand_versions(&VersionSpec::All, dir.path(), &live)
            .err()
            .expect("nothing is built");
        assert!(matches!(
            error.downcast_ref::<crate::HistoryError>(),
            Some(crate::HistoryError::NothingBuilt(_))
        ));
    }
}

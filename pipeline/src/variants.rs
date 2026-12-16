//! Which variant of each dependency a generation links (generation#205): a
//! package's other configurations, each a file its own `comline.toml`
//! declares under `[variants]`, that file being `default`. One is chosen
//! per run, by the dependency's name, and holds across the dependency
//! graph: one name is one package in a graph (core#296), so every package
//! linking it links the same variant. A variant that chooses differently
//! for its own dependencies than the run does is refused, as its crate
//! would link another crate of them than the package's does.

use std::collections::BTreeMap;
use std::path::PathBuf;

use comline_codegen::config::{ComlineToml, Overrides, DEFAULT_VARIANT};
use comline_core::package::config::ir::context::ProjectContext;
use miette::{miette, Result, WrapErr};

/// The variant a run links of each dependency, by the name config.idp
/// gives it.
#[derive(Debug, Clone, Default)]
pub struct Variants {
    chosen: BTreeMap<String, String>,
}

impl Variants {
    /// A run's: `cfg`'s `[generate.variants]`, with `overrides`' over them.
    pub fn of_run(cfg: &ComlineToml, overrides: &Overrides) -> Self {
        let mut chosen = cfg.generate.variants.clone();
        for (dependency, variant) in &overrides.variants {
            chosen.insert(dependency.to_string(), variant.to_string());
        }
        Self { chosen }
    }

    /// The variant linked of `dependency`: the one chosen, else `default`.
    pub fn of(&self, dependency: &str) -> &str {
        self.chosen
            .get(dependency)
            .map(String::as_str)
            .unwrap_or(DEFAULT_VARIANT)
    }

    /// Check them against `context`'s dependency graph: each one chosen is
    /// a dependency in it, each variant one its package declares, and each
    /// package's variant chooses for its own dependencies what the run does.
    pub fn check(&self, context: &ProjectContext) -> Result<()> {
        let packages = &context.dependency_packages;
        let mut dirs: BTreeMap<&str, &PathBuf> = BTreeMap::new();
        for package in packages {
            dirs.entry(package.name()).or_insert(&package.dir);
        }

        if let Some(stray) = self.chosen.keys().find(|d| !dirs.contains_key(d.as_str())) {
            return Err(miette!(
                "`[generate.variants]` chooses a variant of `{stray}`, which isn't a dependency \
                 of the package or of its dependencies"
            ));
        }

        // What each package's variant chooses of its own dependencies.
        let mut chooses = BTreeMap::new();
        for (name, dir) in &dirs {
            let cfg = ComlineToml::load_variant(dir, self.of(name))
                .wrap_err_with(|| format!("dependency `{name}`"))?;
            chooses.insert(*name, cfg.map(|(_, cfg)| cfg.generate.variants).unwrap_or_default());
        }

        // Each dependency of a dependency, as the graph's chains have them.
        for package in packages {
            let [.., by, name] = package.chain.as_slice() else {
                continue;
            };
            let theirs = chooses
                .get(by.as_str())
                .and_then(|chosen| chosen.get(name))
                .map(String::as_str)
                .unwrap_or(DEFAULT_VARIANT);
            let ours = self.of(name);
            if theirs != ours {
                return Err(miette!(
                    "dependency `{by}` (variant `{}`) links `{name}` as its variant `{theirs}`, and \
                     this generation links `{ours}`: a package is linked as one variant, or `{by}`'s \
                     crate and the package's would use two crates of `{name}`. Choose \
                     `{name} = \"{theirs}\"` in `[generate.variants]`, or a variant of `{by}` that \
                     links `{ours}`",
                    self.of(by),
                ));
            }
        }
        Ok(())
    }
}

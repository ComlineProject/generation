//! How each dependency a generation links is configured: as a file the run
//! names for it says (`dependency.<name>.config` in the file the run starts
//! from, or `--dependency-config`), wherever it is; else a path
//! dependency as its own `comline.toml` says, and a fetched one with the
//! defaults. The run's choice holds across the dependency graph: one name
//! is one package in a graph (core#296), so every package linking it links
//! the same configuration, whatever a dependency's own file says of its
//! dependencies.
//!
//! A fetched dependency's own files aren't read: what's pinned of it is its
//! content (its schemas and config.idp), not its `comline.toml`, and a copy
//! of it from elsewhere needn't have one. A path dependency is in the
//! consumer's own tree, and its file is how a package beside it links the
//! crate it generates.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use comline_codegen::config::{
    self, ComlineToml, Overrides, PackageSource, ResolvedTarget, FILE_NAME,
};
use comline_core::package::config::ir::context::ProjectContext;
use comline_core::package::config::is_package_path;
use comline_core::package::deps::git_checkout;
use miette::{miette, IntoDiagnostic, Result, WrapErr};

use crate::linking::{plain, relative};

/// How a dependency is configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Configuration {
    /// As its own `comline.toml` says: a path dependency's, with none.
    Own,
    /// With the defaults: a fetched dependency's, with none.
    Defaults,
    /// As a file the run names says. The file, absolute, and as it was
    /// written.
    File { path: PathBuf, shown: String },
}

impl fmt::Display for Configuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Configuration::Own => write!(f, "its {FILE_NAME}"),
            Configuration::Defaults => f.write_str("the defaults"),
            Configuration::File { shown, .. } => write!(f, "`{shown}`"),
        }
    }
}

impl Configuration {
    /// The file `path`, as `shown`.
    pub(crate) fn file(path: &Path, shown: &str) -> Self {
        Configuration::File {
            path: plain(path),
            shown: shown.to_string(),
        }
    }

    /// The file `path`, shown as its absolute path without `.` and `..`, as
    /// a `comline.toml`'s `config` is joined onto its directory.
    pub(crate) fn at(path: &Path) -> Self {
        let path = plain(path);
        Configuration::File {
            shown: path.display().to_string(),
            path,
        }
    }

    /// Its file, configuring the package in `dir`, and the file's settings:
    /// `None` with the defaults, or for a dependency's own where it has no
    /// `comline.toml`. A named file that configures another package than
    /// the one in `dir` is an error.
    pub fn load(&self, dir: &Path) -> Result<Option<(PathBuf, ComlineToml)>> {
        match self {
            Configuration::Own => {
                Ok(ComlineToml::load_own(dir)?.map(|cfg| (dir.join(FILE_NAME), cfg)))
            }
            Configuration::Defaults => Ok(None),
            Configuration::File { path, shown } => {
                let cfg = ComlineToml::load_file(path).wrap_err_with(|| {
                    format!(
                        "{shown}, a configuration of the package in `{}`",
                        dir.display()
                    )
                })?;
                let file_dir = path.parent().unwrap_or(dir);
                let configured = match cfg.package.as_ref().map(|p| p.source()) {
                    Some(Ok(PackageSource::Git { uri, commit })) => {
                        Some(git_checkout(uri, commit).map_err(|e| miette!("{shown}: {e}"))?)
                    }
                    Some(_) => cfg.package_dir(file_dir),
                    // A file naming no package configures any it's named
                    // for, unless it's beside one of its own.
                    None => is_package_path(file_dir).then(|| file_dir.to_path_buf()),
                };
                if configured.is_some_and(|package| !config::same_dir(&package, dir)) {
                    return Err(miette!(
                        "{shown} configures another package than the one in `{}`",
                        dir.display()
                    ));
                }
                Ok(Some((path.clone(), cfg)))
            }
        }
    }

    /// What says two are one configuration of the package in `dir`: their
    /// file, canonical, or none.
    pub fn identity(&self, dir: &Path) -> Result<Option<PathBuf>> {
        Ok(self
            .load(dir)?
            .map(|(path, _)| path.canonicalize().unwrap_or(path)))
    }

    /// How to change a setting of the dependency `name`, in `dir`, worded to
    /// follow "these must be the same in both": the file it's in, or with the
    /// defaults, how to name one.
    pub(crate) fn how_to_set(&self, name: &str, dir: &Path) -> String {
        let file = match self {
            Configuration::Own => dir.join(FILE_NAME),
            Configuration::File { path, .. } => path.clone(),
            Configuration::Defaults => {
                return format!(
                    "`{name}` has the defaults, so name a file that configures it with \
                     `[generate.target.dependency.{name}] config = \"<file.toml>\"`"
                )
            }
        };
        format!("set them alike in `{}`", file.display())
    }

    /// The command that generates the crate of the package in `dir`, so
    /// configured, worded to follow "or" and ":". A named file that doesn't
    /// say which package it configures, and isn't beside it, has to say so
    /// first: a run from that file wouldn't find the package.
    pub(crate) fn how_to_generate(&self, dir: &Path) -> Result<String> {
        let Configuration::File { path, .. } = self else {
            return Ok(format!("run `comline generation` in `{}`", dir.display()));
        };
        let run = format!("run `comline generation --config {}`", path.display());
        let file_dir = path.parent().unwrap_or(dir);
        let finds_it = config::same_dir(file_dir, dir)
            || self.load(dir)?.is_some_and(|(_, cfg)| cfg.package.is_some());

        Ok(match finds_it {
            true => run,
            false => format!(
                "add `package = \"{}\"` at the top of `{}` and {run}",
                relative(file_dir, dir),
                path.display()
            ),
        })
    }
}

/// The file a run names for each dependency it configures so, by the name
/// config.idp gives it.
#[derive(Debug, Clone, Default)]
pub struct Configurations {
    named: BTreeMap<String, Configuration>,
}

impl Configurations {
    /// A run's, for its target `t`: `t`'s `dependency.<name>.config`, with
    /// `overrides`' (from the current directory) over them.
    pub fn of_run(t: &ResolvedTarget, overrides: &Overrides) -> Result<Self> {
        let mut named: BTreeMap<String, Configuration> = t
            .dependency_configs
            .iter()
            .map(|(dependency, path)| {
                (dependency.clone(), Configuration::at(path))
            })
            .collect();
        if !overrides.dependency_configs.is_empty() {
            let here = std::env::current_dir().into_diagnostic()?;
            for (dependency, value) in &overrides.dependency_configs {
                named.insert(
                    dependency.to_string(),
                    Configuration::file(&here.join(value), value),
                );
            }
        }
        Ok(Self { named })
    }

    /// Whether the run names a file for `dependency`.
    pub fn names(&self, dependency: &str) -> bool {
        self.named.contains_key(dependency)
    }

    /// How `dependency` is configured: as the file the run names, else as
    /// its own `comline.toml` for a path dependency (`is_path`), else with
    /// the defaults.
    pub fn of(&self, dependency: &str, is_path: bool) -> Configuration {
        match self.named.get(dependency) {
            Some(named) => named.clone(),
            None if is_path => Configuration::Own,
            None => Configuration::Defaults,
        }
    }

    /// Each file named is for a dependency in `context`'s graph.
    pub fn check(&self, context: &ProjectContext) -> Result<()> {
        let stray = self.named.keys().find(|d| {
            !context
                .dependency_packages
                .iter()
                .any(|p| p.name() == d.as_str())
        });
        match stray {
            Some(stray) => Err(miette!(
                "a configuration is named for `{stray}`, which isn't a dependency of the package \
                 or of its dependencies"
            )),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_a_comline_toml_names_is_shown_without_its_dots() {
        let file = Configuration::at(Path::new("/work/pkg/./../shared.toml"));
        // As the platform separates it.
        let shown = plain(Path::new("/work/shared.toml"));
        assert_eq!(file.to_string(), format!("`{}`", shown.display()));
    }

    #[test]
    fn a_setting_is_changed_in_the_file_that_configures_the_dependency() {
        let dir = Path::new("/work/shared");
        let named = Path::new("/work/shared/comline.async.toml");
        assert_eq!(
            Configuration::Own.how_to_set("shared", dir),
            format!("set them alike in `{}`", dir.join(FILE_NAME).display())
        );
        // Its path, however it was written.
        assert_eq!(
            Configuration::file(named, "../shared/comline.async.toml").how_to_set("shared", dir),
            format!("set them alike in `{}`", plain(named).display())
        );
        // No file to name, and a fetched dependency's directory isn't one to
        // write in.
        let defaults = Configuration::Defaults.how_to_set("shared", dir);
        assert!(
            defaults.contains("`[generate.target.dependency.shared] config = "),
            "{defaults}"
        );
        assert!(!defaults.contains("/work"), "{defaults}");
    }

    #[test]
    fn a_dependency_is_configured_as_named_else_by_its_own_file_when_its_a_path() {
        let file =
            Configuration::file(Path::new("/work/shared-async.toml"), "../shared-async.toml");
        let configurations = Configurations {
            named: BTreeMap::from([("shared".to_string(), file.clone())]),
        };
        assert_eq!(configurations.of("shared", true), file);
        assert_eq!(configurations.of("shared", false), file);
        assert_eq!(configurations.of("base", true), Configuration::Own);
        assert_eq!(configurations.of("base", false), Configuration::Defaults);
        assert_eq!(file.to_string(), "`../shared-async.toml`");
    }
}

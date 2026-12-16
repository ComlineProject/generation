//! Which configuration of each dependency a generation links
//! (generation#205): a variant its own `comline.toml` declares under
//! `[variants]` (that file being `default`), or a file configuring it that
//! the generation names, wherever it is. One is chosen per run, by the
//! dependency's name, and holds across the dependency graph: one name is
//! one package in a graph (core#296), so every package linking it links
//! the same configuration. One that chooses differently for its own
//! dependencies than the run does is refused, as its crate would link
//! another crate of them than the package's does.
//!
//! Which one is never left to a default where there's a choice: a linked
//! package that declares variants needs one chosen, and one with another
//! configuration beside it that it doesn't declare, and the run doesn't
//! name, is refused, as a package linking it couldn't choose that one.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use comline_codegen::config::{
    self, ComlineToml, Overrides, ResolvedTarget, VersionSpec, DEFAULT_VARIANT, FILE_NAME,
};
use comline_codegen::{targets, Mode};
use comline_core::package::config::ir::context::ProjectContext;
use miette::{miette, IntoDiagnostic, Result, WrapErr};

use crate::linking::plain;

/// A configuration of a dependency: a variant its own `comline.toml`
/// declares, by name, or a file configuring it, wherever it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Variant {
    Named(String),
    /// The file, absolute, and as it was written.
    File { path: PathBuf, shown: String },
}

impl Default for Variant {
    fn default() -> Self {
        Variant::Named(DEFAULT_VARIANT.to_string())
    }
}

impl fmt::Display for Variant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Variant::Named(name) => f.write_str(name),
            Variant::File { shown, .. } => f.write_str(shown),
        }
    }
}

impl Variant {
    /// `value` as written in `[generate.variants]` in a file in `base`, or
    /// with `--variant` from the current directory `base`: a file when it
    /// ends in `.toml` ([`config::names_a_file`]).
    pub fn written(value: &str, base: &Path) -> Self {
        match config::names_a_file(value) {
            true => Variant::File {
                path: plain(&base.join(value)),
                shown: value.to_string(),
            },
            false => Variant::Named(value.to_string()),
        }
    }

    /// Whether it's `default`: the package's own `comline.toml`.
    pub fn is_default(&self) -> bool {
        matches!(self, Variant::Named(name) if name == DEFAULT_VARIANT)
    }

    /// Its file, configuring the package in `dir`, and the file's settings:
    /// `None` for `default` where the package has no `comline.toml`.
    pub fn load(&self, dir: &Path) -> Result<Option<(PathBuf, ComlineToml)>> {
        match self {
            Variant::Named(name) => ComlineToml::load_variant(dir, name),
            Variant::File { path, .. } => ComlineToml::load_variant_file(dir, path).map(Some),
        }
    }

    /// What says two are one configuration of the package in `dir`: their
    /// file, canonical, which naming a declared variant and naming its file
    /// share.
    fn identity(&self, dir: &Path) -> Result<Option<PathBuf>> {
        Ok(self
            .load(dir)?
            .map(|(path, _)| path.canonicalize().unwrap_or(path)))
    }
}

/// The configuration a run links of each dependency, by the name
/// config.idp gives it.
#[derive(Debug, Clone, Default)]
pub struct Variants {
    chosen: BTreeMap<String, Variant>,
}

impl Variants {
    /// A run's: `cfg`'s `[generate.variants]` (a file in `config_dir`), with
    /// `overrides`' over them (from the current directory).
    pub fn of_run(cfg: &ComlineToml, config_dir: &Path, overrides: &Overrides) -> Result<Self> {
        let mut chosen: BTreeMap<String, Variant> = cfg
            .generate
            .variants
            .iter()
            .map(|(dependency, value)| (dependency.clone(), Variant::written(value, config_dir)))
            .collect();
        if !overrides.variants.is_empty() {
            let here = std::env::current_dir().into_diagnostic()?;
            for (dependency, value) in &overrides.variants {
                chosen.insert(dependency.to_string(), Variant::written(value, &here));
            }
        }
        Ok(Self { chosen })
    }

    /// The configuration linked of `dependency`: the one chosen, else
    /// `default`.
    pub fn of(&self, dependency: &str) -> Variant {
        self.chosen.get(dependency).cloned().unwrap_or_default()
    }

    /// Check them against `context`'s dependency graph, as `linking` (the
    /// run's targets that link) links it: each one chosen is a dependency in
    /// it; each linked package that declares variants has one chosen, and
    /// has no other configuration beside it a package could link that it
    /// doesn't declare and the run doesn't name; each chosen one configures
    /// its package; and each package's configuration chooses for its own
    /// dependencies what the run does.
    ///
    /// A dependency every target gives a crate of (`dependency.<name>`) is
    /// linked to that crate, so neither it nor what's under it is checked.
    pub fn check(&self, context: &ProjectContext, linking: &[&ResolvedTarget]) -> Result<()> {
        let given: BTreeSet<&str> = match linking.split_first() {
            Some((first, rest)) => first
                .dependency_packages
                .keys()
                .map(String::as_str)
                .filter(|name| rest.iter().all(|t| t.dependency_packages.contains_key(*name)))
                .collect(),
            None => BTreeSet::new(),
        };
        let languages: Vec<&str> = linking.iter().map(|t| t.language.as_str()).collect();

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

        // The packages linked: reached without passing through a given one.
        let reached = |chain: &[String]| chain.first().is_some_and(|d| !given.contains(d.as_str()));
        let linked: BTreeMap<&str, &PathBuf> = packages
            .iter()
            .filter(|package| reached(&package.chain))
            .map(|package| (package.name(), dirs[package.name()]))
            .collect();

        for (name, dir) in &linked {
            let declared = ComlineToml::load_own(dir)
                .wrap_err_with(|| format!("dependency `{name}`"))?
                .map(|cfg| cfg.variants)
                .unwrap_or_default();
            let languages_declared = context
                .dependency_configs
                .iter()
                .find(|(dependency, _)| dependency == name)
                .map(|(_, units)| targets::declared(units))
                .unwrap_or_default();
            let named = match self.chosen.get(*name) {
                Some(Variant::File { path, .. }) => Some(path.as_path()),
                _ => None,
            };
            if let Some(undeclared) =
                undeclared_configuration(dir, &declared, named, &languages_declared, &languages)
            {
                return Err(undeclared.error(name));
            }
            if !declared.is_empty() && !self.chosen.contains_key(*name) {
                let names = std::iter::once(DEFAULT_VARIANT)
                    .chain(declared.keys().map(String::as_str))
                    .map(|variant| format!("`{variant}`"))
                    .collect::<Vec<_>>();
                return Err(miette!(
                    "dependency `{name}` has variants {}, and the package's code is generated \
                     against one of them: choose one, or a configuration file of `{name}`\n\
                     in {FILE_NAME}: `[generate.variants] {name} = \"<variant | path.toml>\"`\n\
                     for one run: `--variant {name}=<variant | path.toml>`",
                    names.join(", "),
                ));
            }
        }

        // Each package's configuration, and what it chooses of its own
        // dependencies, from its file's directory.
        let mut chooses = BTreeMap::new();
        for (name, dir) in &linked {
            let loaded = self
                .of(name)
                .load(dir)
                .wrap_err_with(|| format!("dependency `{name}`"))?;
            let theirs: BTreeMap<String, Variant> = match loaded {
                Some((file, cfg)) => {
                    let base = file.parent().unwrap_or(dir);
                    cfg.generate
                        .variants
                        .iter()
                        .map(|(dependency, value)| (dependency.clone(), Variant::written(value, base)))
                        .collect()
                }
                None => BTreeMap::new(),
            };
            chooses.insert(*name, theirs);
        }

        // Each dependency of a dependency, as the graph's chains have them.
        for package in packages.iter().filter(|package| reached(&package.chain)) {
            let [.., by, name] = package.chain.as_slice() else {
                continue;
            };
            let theirs = chooses
                .get(by.as_str())
                .and_then(|chosen| chosen.get(name))
                .cloned()
                .unwrap_or_default();
            let ours = self.of(name);
            let dir = dirs[name.as_str()];
            let same = theirs == ours
                || theirs.identity(dir).wrap_err_with(|| format!("dependency `{by}`"))?
                    == ours.identity(dir)?;
            if !same {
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

/// A file configuring a package that its `comline.toml` doesn't declare as
/// a variant, with a target a package could link.
struct Undeclared {
    /// Its name, in the package's directory.
    file: String,
    /// The language of that target.
    language: String,
}

impl Undeclared {
    /// The error for the package `name`.
    fn error(&self, name: &str) -> miette::Report {
        let Undeclared { file, language } = self;
        miette!(
            "dependency `{name}`'s `{file}` configures it too, with a `{language}` target a package \
             can link, and its {FILE_NAME} doesn't declare it under `[variants]`: a package linking \
             `{name}` couldn't choose it, and would be generated against another of its \
             configurations whichever its code is used with. Declare it in `{name}`'s {FILE_NAME}, \
             `[variants] {} = \"{file}\"`, and choose a variant in `[generate.variants]`",
            suggested_name(file),
        )
    }
}

/// A file in the package's directory `dir`, other than its `comline.toml`,
/// the variants it declares (`declared`) and the file the run names
/// (`named`), that configures the package with a target a package could
/// link in one of `languages`: `mode = "lib"`, `dependencies = "link"`, the
/// latest version only. A file that isn't a `comline.toml` (a `Cargo.toml`,
/// say) or configures another package isn't one.
fn undeclared_configuration(
    dir: &Path,
    declared: &BTreeMap<String, String>,
    named: Option<&Path>,
    languages_declared: &[config::DeclaredLang],
    languages: &[&str],
) -> Option<Undeclared> {
    let canonical = |path: &Path| path.canonicalize().ok();
    let known: Vec<PathBuf> = std::iter::once(dir.join(FILE_NAME))
        .chain(declared.values().map(|file| dir.join(file)))
        .chain(named.map(Path::to_path_buf))
        .filter_map(|path| canonical(&path))
        .collect();
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_file() && path.extension().is_some_and(|e| e == "toml"))
        .filter(|path| canonical(path).is_some_and(|path| !known.contains(&path)))
        .collect();
    files.sort();

    files.into_iter().find_map(|path| {
        let cfg = ComlineToml::load_file(&path).ok()?;
        let package = cfg.package_dir(dir)?;
        if canonical(&package)? != canonical(dir)? {
            return None;
        }
        let overrides = Overrides::default();
        let target = config::resolve(&cfg, languages_declared, dir, &overrides)
            .ok()?
            .into_iter()
            .find(|t| {
                languages.iter().any(|l| l.eq_ignore_ascii_case(&t.language))
                    && t.mode == Mode::Lib
                    && t.link_dependencies
                    && t.versions == VersionSpec::Latest
            })?;
        Some(Undeclared {
            file: path.file_name()?.to_string_lossy().into_owned(),
            language: target.language,
        })
    })
}

/// A variant's name for the file `file`, to suggest: its stem without a
/// `comline` prefix (`comline.async.toml` is `async`), as a variant's name
/// is written.
fn suggested_name(file: &str) -> String {
    let stem = file.strip_suffix(".toml").unwrap_or(file);
    let stem = stem
        .strip_prefix("comline")
        .map(|rest| rest.trim_start_matches(['.', '-', '_']))
        .filter(|rest| !rest.is_empty())
        .unwrap_or(stem);
    let name: String = stem
        .chars()
        .map(|c| match c.to_ascii_lowercase() {
            c @ ('a'..='z' | '0'..='9' | '-' | '_') => c,
            _ => '-',
        })
        .collect();
    match name.starts_with(|c: char| c.is_ascii_lowercase()) && name != DEFAULT_VARIANT {
        true => name,
        false => format!("v-{name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_files_suggested_variant_name_is_its_stem_without_comline() {
        assert_eq!(suggested_name("comline.async.toml"), "async");
        assert_eq!(suggested_name("comline-b2.toml"), "b2");
        assert_eq!(suggested_name("Fast Build.toml"), "fast-build");
        assert_eq!(suggested_name("comline.2.toml"), "v-2");
        assert_eq!(suggested_name("comline.default.toml"), "v-default");
    }

    #[test]
    fn a_value_ending_in_toml_is_a_file_from_where_it_was_written() {
        let base = Path::new("/work/app");
        assert_eq!(Variant::written("async", base), Variant::Named("async".into()));
        assert_eq!(
            Variant::written("../b/comline.b2.toml", base),
            Variant::File {
                path: PathBuf::from("/work/b/comline.b2.toml"),
                shown: "../b/comline.b2.toml".into(),
            }
        );
        assert!(Variant::default().is_default());
    }
}

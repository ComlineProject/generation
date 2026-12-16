//! Which variant of each dependency a generation links (generation#205): a
//! package's other configurations, each a file its own `comline.toml`
//! declares under `[variants]`, that file being `default`. One is chosen
//! per run, by the dependency's name, and holds across the dependency
//! graph: one name is one package in a graph (core#296), so every package
//! linking it links the same variant. A variant that chooses differently
//! for its own dependencies than the run does is refused, as its crate
//! would link another crate of them than the package's does.
//!
//! Which one is never left to a default where there's a choice: a linked
//! package that declares variants needs one chosen, and one with another
//! configuration it could be linked as that it doesn't declare is refused,
//! as a package linking it couldn't choose that one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use comline_codegen::config::{
    self, ComlineToml, Overrides, ResolvedTarget, VersionSpec, DEFAULT_VARIANT, FILE_NAME,
};
use comline_codegen::{targets, Mode};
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

    /// Check them against `context`'s dependency graph, as `linking` (the
    /// run's targets that link) links it: each one chosen is a dependency in
    /// it; each linked package that declares variants has one chosen, and
    /// declares every other configuration of it a package could link; each
    /// variant is one its package declares; and each package's variant
    /// chooses for its own dependencies what the run does.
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
            if let Some(undeclared) =
                undeclared_configuration(dir, &declared, &languages_declared, &languages)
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
                     against one of them: choose it, `{name} = \"<variant>\"` in \
                     `[generate.variants]` or `--variant {name}=<variant>`",
                    names.join(", "),
                ));
            }
        }

        // What each package's variant chooses of its own dependencies.
        let mut chooses = BTreeMap::new();
        for (name, dir) in &linked {
            let cfg = ComlineToml::load_variant(dir, self.of(name))
                .wrap_err_with(|| format!("dependency `{name}`"))?;
            chooses.insert(*name, cfg.map(|(_, cfg)| cfg.generate.variants).unwrap_or_default());
        }

        // Each dependency of a dependency, as the graph's chains have them.
        for package in packages.iter().filter(|package| reached(&package.chain)) {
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

/// A file in the package's directory `dir`, other than its `comline.toml`
/// and the variants it declares (`declared`), that configures the package
/// with a target a package could link in one of `languages`: `mode =
/// "lib"`, `dependencies = "link"`, the latest version only. A file that
/// isn't a `comline.toml` (a `Cargo.toml`, say) or configures another
/// package isn't one.
fn undeclared_configuration(
    dir: &Path,
    declared: &BTreeMap<String, String>,
    languages_declared: &[config::DeclaredLang],
    languages: &[&str],
) -> Option<Undeclared> {
    let canonical = |path: &Path| path.canonicalize().ok();
    let known: Vec<PathBuf> = std::iter::once(FILE_NAME)
        .chain(declared.values().map(String::as_str))
        .filter_map(|file| canonical(&dir.join(file)))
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
}

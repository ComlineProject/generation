//! The dependencies a target links as packages of their own
//! (`dependencies = "link"` in `comline.toml`): which package each one is
//! linked to, and where the crates generated for them go.
//!
//! Generating each crate stays with the host: it's the same generation as
//! the package's own, run again for the dependency's directory with
//! [`crate_overrides`], and [`Linking`] keeps the crates of one tree from
//! being generated twice, or two packages into one directory.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use comline_codegen::config::{
    self, ComlineToml, DependencySource, Overrides, ResolvedTarget, VersionSpec,
};
use comline_codegen::request;
use comline_codegen::{LinkedPackage, PackageSource};
use comline_core::package::config::dependency::{DependencyConfig, DEPS_CACHE_DIR};
use comline_core::package::config::ir::context::ProjectContext;
use comline_core::package::deps;
use miette::{miette, IntoDiagnostic, Result, WrapErr};

use crate::error::core_err;

/// The directory a package's linked dependencies' crates are generated into,
/// beside its own output: `<crate>/deps/<package>/`.
pub const DEPS_DIR: &str = "deps";

/// The crates generated for linked dependencies under one directory: a
/// package's own, and theirs in turn, each once.
pub struct Linking {
    /// Where each crate goes, as `<dir>/<package>/`.
    pub dir: PathBuf,
    /// The generator each crate is generated with: the package's own for the
    /// target (`None`, the built-in), never a dependency's.
    pub generator: Option<PathBuf>,
    /// The package's wall-time limit for `generator`.
    pub timeout: Duration,
    /// Each package generated so far, by its crate name, with the directory
    /// it was generated from.
    generated: BTreeMap<String, PathBuf>,
}

/// A linked dependency's crate to generate.
#[derive(Debug)]
pub struct LinkedCrate {
    /// The name the package gives the dependency.
    pub name: String,
    /// The crate's name: the dependency's congregation name, as
    /// [`request::package_name`] has it.
    pub package: String,
    /// The dependency's directory: its own, or its git checkout.
    pub source: PathBuf,
}

impl Linking {
    /// Crates under `dir`, generated with the package's target `t`'s
    /// generator.
    pub fn new(dir: PathBuf, t: &ResolvedTarget) -> Self {
        Self {
            dir,
            generator: t.generator.clone(),
            timeout: t.timeout,
            generated: BTreeMap::new(),
        }
    }

    /// Claim `<dir>/<package>/` for `krate`: the directory to generate its
    /// crate into, as a string a [`crate_overrides`] can take, or `None` when
    /// the same package was generated there already. Two packages that would
    /// be generated into one directory are an error.
    pub fn claim(&mut self, krate: &LinkedCrate) -> Result<Option<String>> {
        let source = std::fs::canonicalize(&krate.source).unwrap_or_else(|_| krate.source.clone());
        match self.generated.get(&krate.package) {
            Some(done) if *done == source => return Ok(None),
            Some(done) => {
                return Err(miette!(
                    "two dependencies would be generated as `{}/{}`: the packages at `{}` and `{}` \
                     - link one of them to a package of its own with `dependency.<name>` in {}, \
                     or inline them (`dependencies = \"inline\"`)",
                    DEPS_DIR,
                    krate.package,
                    done.display(),
                    source.display(),
                    config::FILE_NAME,
                ))
            }
            None => {}
        }
        self.generated.insert(krate.package.clone(), source);

        let out = self.dir.join(&krate.package);
        out.to_str()
            .map(|out| Some(out.to_owned()))
            .ok_or_else(|| miette!("`{}` isn't a path generation can write to", out.display()))
    }
}

/// How a linked dependency's crate is generated, into `out`, for
/// `language`: a `lib` crate of its working tree, written straight into
/// `out`, that links its own dependencies beside it.
pub fn crate_overrides<'a>(language: &'a str, out: &'a str) -> Overrides<'a> {
    Overrides {
        target: Some(language),
        out: Some(out),
        mode: Some("lib"),
        dependencies: Some("link"),
        flatten: Some(true),
        package_versions: Some(VersionSpec::Latest),
        ..Default::default()
    }
}

/// Drop every `generator` a linked dependency's `comline.toml` names: they
/// aren't run. A target that names one and no `language` is dropped whole,
/// as its language would come from running it; a declared language then
/// takes the `[generate]` defaults. Returns a warning for each, to show.
pub fn drop_own_generators(cfg: &mut ComlineToml) -> Vec<String> {
    let mut warnings = Vec::new();
    cfg.generate.targets.retain_mut(|t| {
        let Some(generator) = t.generator.take() else {
            return true;
        };
        let language = match t.language.is_empty() {
            true => "its language".to_string(),
            false => format!("`{}`", t.language),
        };
        warnings.push(format!(
            "the dependency's `generator = \"{generator}\"` for {language} isn't run: a linked \
             dependency's crate is generated with the package's own generator (cli#191)"
        ));
        t.timeout = None;
        !t.language.is_empty()
    });
    warnings
}

/// For each dependency the package declares, the package it's linked to,
/// by the name the package gives it: the one the target's
/// `dependency.<name>` points at, or else the crate generated for it under
/// `dir`, which is returned to generate. Paths are written from `from`.
///
/// Resolving a dependency fetches a git one into `work_dir`'s cache; core
/// reports what it does through `tracing`.
pub fn plan_links(
    work_dir: &Path,
    context: &ProjectContext,
    t: &ResolvedTarget,
    from: &Path,
    dir: &Path,
) -> Result<(BTreeMap<String, LinkedPackage>, Vec<LinkedCrate>)> {
    let declared = DependencyConfig::parse_dependencies(&context.config.assignments)
        .map_err(|e| miette!("config.idp's dependencies: {e}"))?;
    let cache_dir = work_dir.join(DEPS_CACHE_DIR);

    let mut linked = BTreeMap::new();
    let mut to_generate = Vec::new();
    for (name, dependency) in declared.into_iter().collect::<BTreeMap<_, _>>() {
        if let Some(package) = t.dependency_packages.get(&name) {
            let source = match &package.source {
                DependencySource::Path(path) => {
                    PackageSource::Path(relative(from, &absolute(path)?))
                }
                DependencySource::Git { url, rev } => PackageSource::Git {
                    url: url.clone(),
                    rev: rev.clone(),
                },
            };
            let package = package.package.clone().unwrap_or_else(|| name.clone());
            linked.insert(name, LinkedPackage { package, source });
            continue;
        }

        let resolved = deps::resolve(&dependency, work_dir, &cache_dir)
            .map_err(|e| core_err(&format!("dependency `{name}` doesn't resolve"), e))?;
        // Its crate's name, as its own generation names it.
        let package = request::package_name(&resolved.context.config.name.value);
        let source = PackageSource::Path(relative(from, &dir.join(&package)));
        linked.insert(
            name.clone(),
            LinkedPackage {
                package: package.clone(),
                source,
            },
        );
        to_generate.push(LinkedCrate {
            name,
            package,
            source: resolved.resolved_path,
        });
    }

    Ok((linked, to_generate))
}

/// `path` made absolute against the current directory, as written.
pub fn absolute(path: &Path) -> Result<PathBuf> {
    std::path::absolute(path)
        .into_diagnostic()
        .wrap_err_with(|| format!("`{}` can't be made absolute", path.display()))
}

/// The path from the directory `from` to `to`, both absolute, `/`-separated
/// as a manifest writes it on every platform.
pub fn relative(from: &Path, to: &Path) -> String {
    let from: Vec<_> = from.components().collect();
    let to: Vec<_> = to.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let up = std::iter::repeat_n("..".to_string(), from.len() - common);
    let down = to[common..]
        .iter()
        .map(|c| c.as_os_str().to_string_lossy().into_owned());
    let path: Vec<String> = up.chain(down).collect();
    match path.is_empty() {
        true => ".".to_string(),
        false => path.join("/"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> ResolvedTarget {
        let cfg = ComlineToml::parse(
            "[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n",
        )
        .unwrap();
        config::resolve(&cfg, &[], Path::new("/x"), &Overrides::default())
            .unwrap()
            .remove(0)
    }

    #[test]
    fn a_relative_path_goes_up_then_down() {
        let root = std::path::absolute("/").unwrap();
        let app = root.join("work").join("app").join("generated");
        assert_eq!(
            relative(&app, &root.join("work").join("shared")),
            "../../shared"
        );
        assert_eq!(relative(&app, &app.join("deps").join("base")), "deps/base");
        assert_eq!(relative(&app, &app), ".");
    }

    #[test]
    fn a_crate_is_claimed_once_and_a_clash_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, other) = (dir.path().join("shared"), dir.path().join("other"));
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let krate = |source: &Path| LinkedCrate {
            name: "shared".into(),
            package: "shared".into(),
            source: source.to_path_buf(),
        };

        let mut linking = Linking::new(dir.path().join("deps"), &target());
        let out = linking
            .claim(&krate(&shared))
            .unwrap()
            .expect("first claim");
        assert!(out.ends_with("shared"), "{out}");
        assert_eq!(
            linking.claim(&krate(&shared)).unwrap(),
            None,
            "already generated"
        );
        let clash = linking.claim(&krate(&other)).unwrap_err().to_string();
        assert!(
            clash.starts_with("two dependencies would be generated as `deps/shared`"),
            "{clash}"
        );
    }

    #[test]
    fn a_dependencys_own_generators_are_dropped_with_a_warning() {
        let mut cfg = ComlineToml::parse(
            "[[generate.target]]\nlanguage = \"rust\"\ngenerator = \"./gen\"\ntimeout = 5\n\n\
             [[generate.target]]\ngenerator = \"./other\"\n\n\
             [[generate.target]]\nlanguage = \"typescript\"\n",
        )
        .unwrap();
        let warnings = drop_own_generators(&mut cfg);
        assert_eq!(warnings.len(), 2);
        assert!(
            warnings[0].contains("`generator = \"./gen\"` for `rust` isn't run"),
            "{warnings:?}"
        );
        assert!(
            warnings[1].contains("for its language isn't run"),
            "{warnings:?}"
        );
        let languages: Vec<_> = cfg
            .generate
            .targets
            .iter()
            .map(|t| t.language.as_str())
            .collect();
        assert_eq!(languages, ["rust", "typescript"]);
        assert!(cfg
            .generate
            .targets
            .iter()
            .all(|t| t.generator.is_none() && t.timeout.is_none()));
    }

    #[test]
    fn a_crate_is_a_lib_of_the_working_tree_written_straight_into_out() {
        let overrides = crate_overrides("rust", "/x/deps/shared");
        assert_eq!(overrides.mode, Some("lib"));
        assert_eq!(overrides.dependencies, Some("link"));
        assert_eq!(overrides.flatten, Some(true));
        assert_eq!(overrides.package_versions, Some(VersionSpec::Latest));
    }
}

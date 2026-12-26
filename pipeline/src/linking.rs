//! The dependencies a target links as packages of their own
//! (`dependencies = "link"` in `comline.toml`): which package each one is
//! linked to, and where the crates generated for them go.
//!
//! A path dependency that generates a crate of its own for the language is
//! linked to that crate ([`OwnOutput`]), checked against the record it was
//! generated with rather than generated again ([`check_own_output`]). Any
//! other gets a crate of its own beside the package's output. Generating
//! each such crate stays with the host: it's the same generation as the
//! package's own, run again for the dependency's directory with
//! [`crate_overrides`], and [`Linking`] keeps the crates of one tree from
//! being generated twice, or two packages into one directory.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use comline_codegen::config::{
    self, ComlineToml, DependencySource, Overrides, ResolvedTarget, VersionSpec,
};
use comline_codegen::fingerprint::{Record, RECORD_FILE};
use comline_codegen::program::Program;
use comline_codegen::{protocol, request, targets};
use comline_codegen::{LinkedPackage, Mode, PackageSource};
use comline_core::package::build::cas::objects::Commit;
use comline_core::package::build::cas::ObjectStore;
use comline_core::package::config::dependency::DependencyConfig;
use comline_core::package::config::ir::context::ProjectContext;
use comline_core::package::deps::{self, ResolvedDependency};
use comline_core::schema::ir::frozen::schema_ir_hash;
use comline_core::schema::ir::frozen::unit::schema_namespace;
use comline_core::schema::ir::provenance::Provenance;
use miette::{miette, IntoDiagnostic, Result, WrapErr};

use crate::error::core_err;
use crate::history;
use crate::dependency_config::{Configuration, Configurations};
use crate::versions::Version;

/// The directory a package's linked dependencies' crates are generated into,
/// beside its own output: `<crate>/deps/<package>/`.
pub const DEPS_DIR: &str = "deps";

/// The crates generated for linked dependencies under one directory: a
/// package's own, and theirs in turn, each once.
#[derive(Clone)]
pub struct Linking {
    /// Where each crate goes, as `<dir>/<package>/`.
    pub dir: PathBuf,
    /// The generator each crate is generated with: the package's own for the
    /// target (`None`, the built-in), never a dependency's.
    pub generator: Option<Program>,
    /// The package's wall-time limit for `generator`.
    pub timeout: Duration,
    /// Each package generated so far, by its crate name, with the directory
    /// it was generated from and the name the package gave it.
    generated: BTreeMap<String, (PathBuf, String)>,
    /// Each copy of a dependency as one of its builds had it (cli#192), by
    /// the dependency's directory and the build's commit: its crate's name.
    pub copies: BTreeMap<(PathBuf, String), String>,
}

/// What [`Linking::claim`] says of a crate.
pub enum Claim {
    /// Generate it, into this directory.
    Generate(String),
    /// It's generated already, from the same directory.
    Done,
    /// Another package was claimed under its name first: from this
    /// directory, as this dependency name. Only the same crate can share it
    /// (cli#190).
    Taken { source: PathBuf, name: String },
}

/// A linked dependency's crate to generate.
#[derive(Debug)]
pub struct LinkedCrate {
    /// The name the package gives the dependency.
    pub name: String,
    /// The crate's name: the dependency's congregation name, as
    /// [`request::package_name`] has it, whatever `package_name` its own
    /// target sets.
    pub package: String,
    /// The dependency's directory: its own, or its git checkout.
    pub source: PathBuf,
    /// How the run configures it ([`Configurations`]).
    pub config: Configuration,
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
            copies: BTreeMap::new(),
        }
    }

    /// Whether `<dir>/<package>/` is a crate this run generates.
    pub fn claimed(&self, package: &str) -> bool {
        self.generated.contains_key(package)
    }

    /// Claim `<dir>/<package>/` for `krate`.
    pub fn claim(&mut self, krate: &LinkedCrate) -> Result<Claim> {
        let source = std::fs::canonicalize(&krate.source).unwrap_or_else(|_| krate.source.clone());
        match self.generated.get(&krate.package) {
            Some((done, _)) if *done == source => return Ok(Claim::Done),
            Some((done, name)) => {
                return Ok(Claim::Taken {
                    source: done.clone(),
                    name: name.clone(),
                })
            }
            None => {}
        }
        self.generated
            .insert(krate.package.clone(), (source, krate.name.clone()));

        self.out(&krate.package).map(Claim::Generate)
    }

    /// `<dir>/<package>/`, as a string a [`crate_overrides`] can take.
    pub fn out(&self, package: &str) -> Result<String> {
        let out = self.dir.join(package);
        out.to_str()
            .map(str::to_owned)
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
            "the dependency's `generator = {}` for {language} isn't run: a linked \
             dependency's crate is generated with the package's own generator (cli#191)",
            generator.toml()
        ));
        t.timeout = None;
        !t.language.is_empty()
    });
    warnings
}

/// What [`plan_links`] decides for a target's dependencies.
#[derive(Debug, Default)]
pub struct Links {
    /// Each dependency's package, by the name the package gives it.
    pub linked: BTreeMap<String, LinkedPackage>,
    /// The crates to generate under the target's `deps/`.
    pub to_generate: Vec<LinkedCrate>,
    /// The dependencies linked to a crate they generate themselves.
    pub own: Vec<OwnOutput>,
    /// The directory of each dependency whose crate is generated, its own or
    /// one under `deps/`, by name: where an older build of it is found
    /// (cli#192), with how the run configures it. A crate `comline.toml`
    /// gives has none.
    pub dirs: BTreeMap<String, (PathBuf, Configuration)>,
    /// What the run should say: a path dependency that gets a copy.
    pub warnings: Vec<String>,
}

/// A path dependency linked to the crate its own target generates for the
/// language, rather than to a copy under `deps/`.
#[derive(Debug)]
pub struct OwnOutput {
    /// The name the package gives the dependency.
    pub name: String,
    /// The dependency's directory.
    pub dir: PathBuf,
    /// Its target that generates the crate.
    pub target: ResolvedTarget,
    /// The crate's root, absolute: the target's `lib_root`.
    pub root: PathBuf,
    /// How the run configures it ([`Configurations`]), with `target`.
    pub config: Configuration,
}

/// For each dependency the package declares, the package it's linked to,
/// by the name the package gives it: the one the target's
/// `dependency.<name>` points at; for a path dependency with a target of
/// its own that a package can link ([`own_target`]), the crate that target
/// generates; or else the crate generated for it under `dir`, which is
/// returned to generate. Each is configured as `configurations` says.
/// Paths are written from `from`.
///
/// Resolving a dependency fetches a git one into the shared cache; core
/// reports what it does through `tracing`.
pub fn plan_links(
    work_dir: &Path,
    context: &ProjectContext,
    t: &ResolvedTarget,
    from: &Path,
    dir: &Path,
    configurations: &Configurations,
) -> Result<Links> {
    let declared = DependencyConfig::parse_dependencies(&context.config.assignments)
        .map_err(|e| miette!("config.idp's dependencies: {e}"))?;

    let mut links = Links::default();
    for (name, dependency) in declared.into_iter().collect::<BTreeMap<_, _>>() {
        let linked = |package: String, source: PackageSource| LinkedPackage {
            package,
            source,
            alias: None,
            ir_hashes: dependency_schemas(context, &name),
        };
        let named = configurations.names(&name);
        if let Some(package) = t.dependency_packages.get(&name).filter(|_| !named) {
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
            let package = linked(package, source);
            links.linked.insert(name, package);
            continue;
        }

        let resolved = deps::resolve(&dependency, work_dir)
            .map_err(|e| core_err(&format!("dependency `{name}` doesn't resolve"), e))?;
        // Its crate's name, as its own generation names it.
        let package = request::package_name(&resolved.context.config.name.value);
        let is_path = matches!(
            dependency.source,
            comline_core::package::config::dependency::DependencySource::Path { .. }
        );
        let config = configurations.of(&name, is_path);

        if is_path {
            match own_target(&resolved, &t.language, &config)
                .wrap_err_with(|| format!("dependency `{name}`"))?
            {
                Err(candidates) => {
                    let dir = plain(&absolute(&resolved.resolved_path)?);
                    return Err(ambiguous_own_target(
                        &name,
                        &t.language,
                        &package,
                        &config,
                        &dir,
                        &candidates,
                    )?);
                }
                Ok(Some(target)) => {
                    check_own_links(context, t, &name, &resolved, &target, configurations)?;
                    let root = plain(&absolute(&target.lib_root())?);
                    let package = target.package_name.clone().unwrap_or(package);
                    let source = PackageSource::Path(relative(from, &root));
                    links.linked.insert(name.clone(), linked(package, source));
                    let dir = plain(&absolute(&resolved.resolved_path)?);
                    links.dirs.insert(name.clone(), (dir.clone(), config.clone()));
                    links.own.push(OwnOutput {
                        name,
                        dir,
                        target,
                        root,
                        config,
                    });
                    continue;
                }
                Ok(None) => links.warnings.push(format!(
                    "dependency `{name}` has no `{}` target a package can link (`mode = \"lib\"`, \
                     `dependencies = \"link\"`, the latest version only) in {}, so it gets a crate \
                     of its own under `{DEPS_DIR}/`, whose types won't match another package's copy",
                    t.language,
                    config,
                )),
            }
        }

        let source = PackageSource::Path(relative(from, &dir.join(&package)));
        links
            .linked
            .insert(name.clone(), linked(package.clone(), source));
        links.dirs.insert(
            name.clone(),
            (plain(&absolute(&resolved.resolved_path)?), config.clone()),
        );
        links.to_generate.push(LinkedCrate {
            name,
            package,
            source: resolved.resolved_path,
            config,
        });
    }

    Ok(links)
}

/// The target of `dependency`'s own `comline.toml` that generates a crate
/// for `language` a package can link: `mode = "lib"`, `dependencies =
/// "link"` (inlining its own dependencies would put their types under it,
/// where the package's code doesn't look), and the latest version only. Of
/// the file `config` is ([`Configuration::load`]): its own `comline.toml`
/// unless the run names one, where a file that names another package isn't
/// its own; a file named for it that configures another is an error.
///
/// More than one such target is refused, with each of them: they're
/// different packages (a Cargo workspace holds one per name), and the
/// package's code is generated against one of them, so which is never left
/// to the order they're written in. That holds in every language, whatever
/// its types make of two copies.
pub fn own_target(
    dependency: &ResolvedDependency,
    language: &str,
    config: &Configuration,
) -> Result<std::result::Result<Option<ResolvedTarget>, Vec<ResolvedTarget>>> {
    let dir = &dependency.resolved_path;
    let loaded = match config {
        Configuration::File { .. } => config.load(dir)?,
        _ => config.load(dir).ok().flatten(),
    };
    let Some((file, cfg)) = loaded else {
        return Ok(Ok(None));
    };
    // Its paths are from the file's directory.
    let file_dir = file.parent().unwrap_or(dir);
    let Some(frozen) = dependency.context.config_frozen.as_deref() else {
        return Ok(Ok(None));
    };
    let declared = targets::declared(frozen);
    let overrides = Overrides {
        target: Some(language),
        ..Overrides::default()
    };
    let Ok(resolved) = config::resolve(&cfg, &declared, file_dir, &overrides) else {
        return Ok(Ok(None));
    };
    let mut linkable: Vec<ResolvedTarget> = resolved
        .into_iter()
        .filter(|t| t.mode == Mode::Lib && t.link_dependencies && t.versions == VersionSpec::Latest)
        .collect();
    Ok(match linkable.len() {
        0 => Ok(None),
        1 => Ok(linkable.pop()),
        _ => Err(linkable),
    })
}

/// Whether the crate `target` generates of the dependency `by` (resolved
/// as `resolved`) links each of `by`'s own dependencies as the run
/// configures it (`configurations`). That crate is generated already, by a
/// run starting from `by`'s file: where it configured one otherwise, the
/// package's crate and `by`'s would use two crates of it. One linked to a
/// package that's there already, by `t` (the package's target) or by
/// `target`, isn't checked.
fn check_own_links(
    context: &ProjectContext,
    t: &ResolvedTarget,
    by: &str,
    resolved: &ResolvedDependency,
    target: &ResolvedTarget,
    configurations: &Configurations,
) -> Result<()> {
    let declared = DependencyConfig::parse_dependencies(&resolved.context.config.assignments)
        .map_err(|e| miette!("dependency `{by}`'s config.idp's dependencies: {e}"))?;
    for (name, dependency) in declared.into_iter().collect::<BTreeMap<_, _>>() {
        if t.dependency_packages.contains_key(&name) || target.dependency_packages.contains_key(&name) {
            continue;
        }
        let Some(dir) = context
            .dependency_packages
            .iter()
            .find(|package| package.name() == name)
            .map(|package| &package.dir)
        else {
            continue;
        };
        let is_path = matches!(
            dependency.source,
            comline_core::package::config::dependency::DependencySource::Path { .. }
        );
        let theirs = match target.dependency_configs.get(&name) {
            Some(path) => Configuration::at(path),
            None if is_path => Configuration::Own,
            None => Configuration::Defaults,
        };
        let ours = configurations.of(&name, is_path);
        let same = theirs == ours
            || theirs.identity(dir).wrap_err_with(|| format!("dependency `{by}`"))?
                == ours.identity(dir)?;
        if !same {
            return Err(miette!(
                "dependency `{by}`'s crate links `{name}` configured by {theirs}, and this \
                 generation links it configured by {ours}: a package is linked one way, or `{by}`'s \
                 crate and the package's would use two crates of `{name}`. Configure `{name}` as \
                 `{by}`'s file does (`[generate.target.dependency.{name}] config`), or `{by}`'s as \
                 this generation does"
            ));
        }
    }
    Ok(())
}

/// Why a dependency with several targets a package can link
/// ([`own_target`]) isn't linked to any: each one, as its crate's name
/// (`package` when the target sets no `package_name`) and where it's
/// generated, from the dependency's directory `dir`; in the file `config`
/// is.
fn ambiguous_own_target(
    name: &str,
    language: &str,
    package: &str,
    config: &Configuration,
    dir: &Path,
    candidates: &[ResolvedTarget],
) -> Result<miette::Report> {
    let mut each = Vec::new();
    for target in candidates {
        let krate = target.package_name.as_deref().unwrap_or(package);
        let root = relative(dir, &plain(&absolute(&target.lib_root())?));
        each.push(format!("`{krate}` (at `{root}`)"));
    }
    Ok(miette!(
        "dependency `{name}` has {} `{language}` targets a package can link in {}: {}. \
         Which one the package's code is generated against isn't picked for it: leave one such \
         target in that file, or name a file configuring `{name}` with \
         `[generate.target.dependency.{name}] config = \"<file.toml>\"`, or link one with \
         `[generate.target.dependency.{name}]` (`path` to its crate, `package` its name)",
        candidates.len(),
        config,
        each.join(", "),
    ))
}

/// The record of `own`'s crate, when it's current: it was generated, no file
/// has been edited since, and the IR hash of each of its schemas is that of
/// the dependency as it was compiled for `context`, the package's compile
/// ([`dependency_schemas`]). Otherwise why not, worded to follow "the crate
/// at `<root>`".
pub fn check_own_output(
    own: &OwnOutput,
    context: &ProjectContext,
) -> std::result::Result<Record, String> {
    let text = match std::fs::read_to_string(own.root.join(RECORD_FILE)) {
        Ok(text) => text,
        Err(_) => return Err(format!("hasn't been generated (it has no `{RECORD_FILE}`)")),
    };
    let record = Record::from_toml(&text)
        .map_err(|e| format!("has a `{RECORD_FILE}` that doesn't read: {e}"))?;

    let edited = record.edited(|path| std::fs::read(own.root.join(path)).ok());
    if !edited.is_empty() {
        return Err(format!(
            "has files changed since it was generated: {}",
            listed(&edited)
        ));
    }

    let changed = record.out_of_date(&dependency_schemas(context, &own.name));
    if !changed.is_empty() {
        return Err(format!(
            "is out of date: its schemas {} changed since it was generated",
            listed(&changed)
        ));
    }
    Ok(record)
}

/// The dependency `name`'s own schemas, by their namespace in its own package
/// (`geo`, not `shared::geo`): each one's IR hash, as the dependency was
/// compiled for `context`, the package's compile. It's the one its own build
/// has and its crate states.
///
/// Not worked out from the schemas `context` itself has of the dependency:
/// those name the packages it depends on as this package does, where the
/// dependency can call them something else (core#345).
pub fn dependency_schemas(context: &ProjectContext, name: &str) -> BTreeMap<String, u64> {
    let dependency = context.dependencies.iter().find(|d| d.name == name);
    dependency
        .iter()
        .flat_map(|dependency| &dependency.context.schema_contexts)
        .filter_map(|schema| {
            let schema = schema.borrow();
            let units = schema.frozen_schema.borrow();
            let own = matches!(schema.provenance, Provenance::Own);
            let hash = schema_ir_hash(units.as_ref().filter(|_| own)?);
            Some((schema.namespace_joined(), hash))
        })
        .collect()
}

/// [`dependency_schemas`] of the dependency `name` that `version` was built
/// with, as `commit`, its build, stored them.
pub fn built_dependency_schemas(
    store: &ObjectStore,
    commit: &Commit,
    version: &Version,
    name: &str,
) -> Result<BTreeMap<String, u64>> {
    // The packages it depends on are stored with it. Its own schemas are the
    // ones the version has under its name.
    let dependency = protocol::Provenance::Dependency(name.to_string());
    let own = |namespace: &str| {
        version.provenance.get(&format!("{name}::{namespace}")) == Some(&dependency)
    };
    Ok(history::load_dependency(store, commit, name)?
        .iter()
        .filter_map(|units| {
            let namespace = schema_namespace(units).filter(|namespace| own(namespace))?;
            Some((namespace.to_string(), schema_ir_hash(units)))
        })
        .collect())
}

/// The newest build in the history of the package at `dir` whose own
/// schemas are `schemas` ([`built_dependency_schemas`]), by its commit hash.
/// `None` when no build has them, or the package has no history.
pub fn matching_build(dir: &Path, schemas: &BTreeMap<String, u64>) -> Result<Option<String>> {
    let Ok(chain) = history::load(dir) else {
        return Ok(None);
    };
    let store = history::open_store(dir)?;
    for entry in &chain {
        let stored = history::load_provenance(&store, &entry.commit)?;
        let own: BTreeMap<String, u64> = history::load_schemas(&store, &entry.commit)?
            .into_iter()
            .filter(|units| matches!(stored.of_schema(units), Provenance::Own))
            .map(|units| {
                let namespace = schema_namespace(&units).unwrap_or_default().to_string();
                (namespace, schema_ir_hash(&units))
            })
            .collect();
        if own == *schemas {
            return Ok(Some(entry.hash.to_hex()));
        }
    }
    Ok(None)
}

/// A crate under `linking`'s directory that this run doesn't generate: left
/// from an earlier run, such as a copy of a dependency that now links to a
/// crate of its own.
#[derive(Debug)]
pub struct StaleCopy {
    pub dir: PathBuf,
    /// Whether its record says the CLI wrote it and nothing changed since,
    /// so removing it loses nothing.
    pub unedited: bool,
}

/// Every [`StaleCopy`] under `linking`'s directory.
pub fn stale_copies(linking: &Linking) -> Vec<StaleCopy> {
    let Ok(entries) = std::fs::read_dir(&linking.dir) else {
        return vec![];
    };
    let mut stale: Vec<StaleCopy> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .filter(|entry| !linking.claimed(&entry.file_name().to_string_lossy()))
        .map(|entry| {
            let dir = entry.path();
            let unedited = std::fs::read_to_string(dir.join(RECORD_FILE))
                .ok()
                .and_then(|text| Record::from_toml(&text).ok())
                .is_some_and(|record| {
                    record
                        .edited(|path| std::fs::read(dir.join(path)).ok())
                        .is_empty()
                });
            StaleCopy { dir, unedited }
        })
        .collect();
    stale.sort_by(|a, b| a.dir.cmp(&b.dir));
    stale
}

/// `items` as `` `a`, `b` ``.
fn listed(items: &[String]) -> String {
    items
        .iter()
        .map(|i| format!("`{i}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `path` made absolute against the current directory, as written.
pub fn absolute(path: &Path) -> Result<PathBuf> {
    std::path::absolute(path)
        .into_diagnostic()
        .wrap_err_with(|| format!("`{}` can't be made absolute", path.display()))
}

/// `path`, absolute, with its `.` and `..` taken out as written, so a
/// dependency at `../shared` gets the same path its own generation does.
pub fn plain(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                plain.pop();
            }
            other => plain.push(other),
        }
    }
    plain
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
    fn a_stale_copy_is_unedited_only_when_its_record_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let deps = dir.path().join("deps");
        let fingerprint =
            comline_codegen::fingerprint::Fingerprint::new("rust", 1, BTreeMap::new());
        for (name, record, contents) in [
            ("kept", true, "same"),
            ("edited", true, "changed"),
            ("bare", false, "same"),
        ] {
            let crate_dir = deps.join(name);
            std::fs::create_dir_all(&crate_dir).unwrap();
            std::fs::write(crate_dir.join("lib.rs"), contents).unwrap();
            if record {
                let record = Record::new(&fingerprint, name, [], [("lib.rs", b"same".as_slice())]);
                std::fs::write(crate_dir.join(RECORD_FILE), record.to_toml()).unwrap();
            }
        }

        let mut linking = Linking::new(deps.clone(), &target());
        let claimed = LinkedCrate {
            name: "claimed".into(),
            package: "claimed".into(),
            source: dir.path().to_path_buf(),
            config: Configuration::Own,
        };
        std::fs::create_dir_all(deps.join("claimed")).unwrap();
        linking.claim(&claimed).unwrap();

        let stale: Vec<(String, bool)> = stale_copies(&linking)
            .into_iter()
            .map(|s| {
                (
                    s.dir.file_name().unwrap().to_string_lossy().into_owned(),
                    s.unedited,
                )
            })
            .collect();
        assert_eq!(
            stale,
            [
                ("bare".to_string(), false),
                ("edited".to_string(), false),
                ("kept".to_string(), true),
            ]
        );
    }

    #[test]
    fn a_crate_is_claimed_once_and_a_clash_says_who_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, other) = (dir.path().join("shared"), dir.path().join("other"));
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let krate = |source: &Path| LinkedCrate {
            name: "shared".into(),
            package: "shared".into(),
            source: source.to_path_buf(),
            config: Configuration::Own,
        };

        let mut linking = Linking::new(dir.path().join("deps"), &target());
        let Claim::Generate(out) = linking.claim(&krate(&shared)).unwrap() else {
            panic!("the first claim generates");
        };
        assert!(out.ends_with("shared"), "{out}");
        assert!(
            matches!(linking.claim(&krate(&shared)).unwrap(), Claim::Done),
            "already generated"
        );
        let Claim::Taken { source, name } = linking.claim(&krate(&other)).unwrap() else {
            panic!("another directory's `shared` is taken");
        };
        assert_eq!(source, std::fs::canonicalize(&shared).unwrap());
        assert_eq!(name, "shared");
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

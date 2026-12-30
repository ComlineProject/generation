//! Generating a package: from its directory to the files each of its targets
//! writes, its linked dependencies' crates among them.
//!
//! [`generate_package`] does everything but two things, which a [`Host`]
//! does: running an external generator (a program, sandboxed as the host
//! sees fit), and showing what happens. It writes nothing: it returns a
//! [`Plan`] of every file, and only once every target and every linked
//! crate has generated, so a failure leaves nothing half written.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use comline_codegen::config::{self, Overrides, VersionSpec};
use comline_codegen::described;
use comline_codegen::docs::{self, Topic};
use comline_codegen::fingerprint::{self, Fingerprint, Record, RECORD_FILE};
use comline_codegen::protocol::{
    self, ConnectionSet, Description, FileOut, Generated, Provenance, Request, Response,
};
use comline_codegen::program::Program;
use comline_codegen::request::{self, Unmapped};
use comline_codegen::targets::{self, Proven, TargetError};
use comline_codegen::versions::LangVersion;
use comline_codegen::{
    checks, features, sets, GenerateRequest, LinkedPackage, Mode, PackageSource, Registry, Resolved,
    Unresolved,
};
use comline_core::diagnostics::{Diagnostic, Severity};
use comline_core::package::build;
use comline_core::package::build::cas::storage::Hash;
use comline_core::package::config::dependency::DependencyConfig;
use comline_core::package::config::ir::context::ProjectContext;
use comline_core::package::config::ir::frozen::ProvenGenerator;
use comline_core::schema::ir::compiler::settings::severity::resolve_diagnostic_overrides;
use comline_core::schema::ir::frozen::schema_ir_hash;
use comline_core::schema::ir::frozen::unit::FrozenUnit;
use comline_core::settings::effective::package_settings;
use comline_core::settings::SettingsSpans;
use miette::{miette, Result, WrapErr};

use crate::error::core_err;
use crate::history;
use crate::linking::{
    absolute, built_dependency_schemas, check_own_output, crate_overrides, drop_own_generators,
    matching_build, plan_links, relative, stale_copies, Claim, LinkedCrate, Linking, Links,
    DEPS_DIR,
};
use crate::locate::Located;
use crate::output;
use crate::dependency_config::{Configuration, Configurations};
use crate::versions::{expand_versions, facts_for, FactsSource, Version, WorkingTree};

/// An external generator, as its host opened and described it.
pub struct Described {
    /// What messages call it: its file name, or its name as a component.
    pub name: String,
    /// What it handles, already checked against this protocol version and
    /// IR format ([`protocol::check_description`]).
    pub description: Description,
    /// The hash of the file that runs, `blake3:<64 hex digits>`, to tell which
    /// packages it was proven with. `None` when the host can't say, and then
    /// nothing is told.
    pub hash: Option<String>,
}

/// What [`generate_package`] leaves to its caller.
pub trait Host {
    /// Open and describe an external generator (a path is absolute), each
    /// call limited to `timeout`. Asked once per target that uses it; a
    /// host keeps what it opened for [`Host::generate`].
    fn describe(&mut self, generator: &Program, timeout: Duration) -> Result<Described>;

    /// The external generator's answer to `request`, as it gave it:
    /// [`generate_package`] checks it whole.
    fn generate(
        &mut self,
        generator: &Program,
        timeout: Duration,
        request: GenerateRequest,
    ) -> Result<Response>;

    /// The installed generator for `language` when its target names none, in
    /// place of the built-in one, whose version is `builtin` (`None` without
    /// one). `None` for the built-in one.
    fn default_generator(
        &mut self,
        language: &str,
        builtin: Option<&str>,
    ) -> Result<Option<Program>> {
        let _ = (language, builtin);
        Ok(None)
    }

    /// The generator for `language` when its target names none and the packages
    /// name `proven`, the one they were proven with
    /// ([`targets::default_generator`]). An error when it should be that one
    /// and it can't be had: another in its place, unasked, would generate
    /// something else than on the next machine. `None` leaves it to
    /// [`Host::default_generator`], as a host does that can't choose.
    fn proven_generator(
        &mut self,
        language: &str,
        proven: &ProvenGenerator,
    ) -> Result<Option<Program>> {
        let _ = (language, proven);
        Ok(None)
    }

    /// Something to show.
    fn event(&mut self, event: Event);

    /// Whether to keep core's `tracing` output (an unpinned dependency,
    /// say) out while dependencies resolve for linking.
    fn quiet(&self) -> bool {
        false
    }
}

/// A host that shows nothing: for a generation run only to see what it
/// generates.
struct Muted<'h>(&'h mut dyn Host);

impl Host for Muted<'_> {
    fn describe(&mut self, generator: &Program, timeout: Duration) -> Result<Described> {
        self.0.describe(generator, timeout)
    }

    fn generate(
        &mut self,
        generator: &Program,
        timeout: Duration,
        request: GenerateRequest,
    ) -> Result<Response> {
        self.0.generate(generator, timeout, request)
    }

    fn default_generator(
        &mut self,
        language: &str,
        builtin: Option<&str>,
    ) -> Result<Option<Program>> {
        self.0.default_generator(language, builtin)
    }

    fn proven_generator(
        &mut self,
        language: &str,
        proven: &ProvenGenerator,
    ) -> Result<Option<Program>> {
        self.0.proven_generator(language, proven)
    }

    fn event(&mut self, _: Event) {}

    fn quiet(&self) -> bool {
        true
    }
}

/// What happens while a package generates, in order.
pub enum Event {
    /// Generating the package at this directory starts: the package's own,
    /// then each linked dependency's.
    Package(PathBuf),
    /// Compiling its schemas starts.
    Compiling,
    /// Compiling its schemas is done, whether or not it succeeded.
    Compiled,
    /// A warning: shown, and generation goes on.
    Warning(String),
    /// A note: something given up, or worth knowing.
    Note(String),
    /// `generator` generates `language`, and `packages` were proven with
    /// another one: what they guarantee doesn't cover what it writes. Once for
    /// each language and generator.
    ProvenWithAnother {
        language: String,
        generator: String,
        packages: Vec<Proven>,
    },
}

/// Every file a package's generation writes, by target.
#[derive(Debug, Default)]
pub struct Plan {
    /// In generation order: each of the package's targets, each followed by
    /// the crates of the dependencies it links.
    pub targets: Vec<PlannedTarget>,
    /// Directories to remove once the files are written: crates under a
    /// target's `deps/` that this run no longer generates, whose record says
    /// nothing in them changed since the CLI wrote them.
    pub removed: Vec<PathBuf>,
}

impl Plan {
    /// Every file, in order.
    pub fn files(&self) -> impl Iterator<Item = &PlannedFile> {
        self.targets
            .iter()
            .flat_map(|t| &t.versions)
            .flat_map(|v| &v.files)
    }
}

/// One target of one package.
#[derive(Debug)]
pub struct PlannedTarget {
    /// The package's directory.
    pub package: PathBuf,
    /// The directory of the `comline.toml` it was configured by, which its
    /// paths are from: the package's own, or a consumer's (docs#217).
    pub config: PathBuf,
    pub language: String,
    pub lang_version: String,
    pub mode: Mode,
    /// One per package version it generates.
    pub versions: Vec<PlannedVersion>,
    /// In `lib` mode, the package's root, absolute: what a target linking it
    /// names in [`PlannedTarget::links`].
    pub root: Option<PathBuf>,
    /// The crates of linked dependencies generated with it.
    pub links: Vec<PlannedLink>,
}

/// A linked dependency's crate generated with a target.
#[derive(Debug)]
pub struct PlannedLink {
    /// The name the package gives the dependency.
    pub name: String,
    /// The crate's root, absolute.
    pub root: PathBuf,
    /// The fingerprint the target expects the crate to have
    /// ([`Fingerprint::for_linked`]), when its generator states one.
    pub expects: Option<Fingerprint>,
    /// The fingerprint the crate's record has, for a crate that isn't in
    /// the plan: a dependency's own, generated before.
    pub on_disk: Option<Fingerprint>,
    /// The dependency's directory.
    pub dir: PathBuf,
    /// How the run configures the dependency.
    pub config: Configuration,
}

impl PlannedTarget {
    /// How it was generated, when its generator says: the first version's,
    /// as a target that links dependencies generates one version.
    pub fn fingerprint(&self) -> Option<&Fingerprint> {
        self.versions.first()?.fingerprint.as_ref()
    }
}

/// What one package version of a target writes.
#[derive(Debug)]
pub struct PlannedVersion {
    /// Empty for a working tree that was never built.
    pub package_version: String,
    pub files: Vec<PlannedFile>,
    /// How the generator says it generated them (generation#180).
    pub fingerprint: Option<Fingerprint>,
}

/// One file to write.
#[derive(Debug)]
pub struct PlannedFile {
    /// Where it goes.
    pub dest: PathBuf,
    /// Its path as the generator gave it, relative to the target's output
    /// root (`/`-separated, checked).
    pub path: String,
    /// In `code` mode, the schema it came from (`a/b`); in `lib` mode the
    /// generator lays out a package, and this is `None`.
    pub schema: Option<String>,
    pub contents: Vec<u8>,
}

/// The compiled working tree's schemas and their provenance: comline-codegen's,
/// where the playground reads them too.
pub use comline_codegen::request::{live_provenance, live_schemas};

/// `diagnostic` (a target warning, such as [`targets::UNVERIFIED_VERSION`])
/// with the package's diagnostics settings applied: `Ok(Some(_))` to show,
/// `Ok(None)` when silenced, `Err(_)` when the settings make it an error.
pub fn with_settings(
    context: &ProjectContext,
    diagnostic: Diagnostic,
) -> std::result::Result<Option<String>, String> {
    let id = diagnostic.code.id;
    let message = format!("{} ({id})", diagnostic.message);
    let (warnings, fatal) = resolve_diagnostic_overrides(
        &[],
        vec![diagnostic],
        &package_settings(context),
        &SettingsSpans::default(),
    );
    if !fatal.is_empty() {
        return Err(format!(
            "{message} - `diagnostics.\"{id}\".level` makes it an error"
        ));
    }
    Ok((!warnings.is_empty()).then_some(message))
}

/// Generate the package `located` names, as its `comline.toml` and
/// `overrides` say, with the built-in generators in `registry`: every file
/// each target writes, nothing written yet.
pub fn generate_package(
    located: Located,
    overrides: &Overrides,
    registry: &Registry,
    host: &mut dyn Host,
) -> Result<Plan> {
    let mut plan = Plan::default();
    generate_into(located, overrides, registry, host, None, None, &mut plan)?;
    check_links(&plan)?;
    Ok(plan)
}

/// Refuse a plan where a target and a dependency's crate it links were
/// generated differently (generation#180): they share types, so what shapes
/// those types has to be the same in both. Each difference is named. A
/// generator that states no fingerprint is let through.
fn check_links(plan: &Plan) -> Result<()> {
    for target in &plan.targets {
        for PlannedLink {
            name,
            root,
            expects,
            on_disk,
            dir,
            config,
        } in &target.links
        {
            let Some(expects) = expects else {
                continue;
            };
            let planned = plan.targets.iter().find(|t| t.root.as_ref() == Some(root));
            let (theirs, generated) = match (planned, on_disk) {
                (Some(linked), _) => match linked.fingerprint() {
                    Some(theirs) => (theirs, "would be"),
                    None => continue,
                },
                (None, Some(theirs)) => (theirs, "were"),
                (None, None) => continue,
            };
            let differences = expects.differences(theirs);
            if !differences.is_empty() {
                return Err(miette!(
                    "the `{}` target at `{}` and the crate of its dependency `{name}` at `{}` {generated} \
                     generated differently: {}. Linked crates share types, so these must be the same \
                     in both - {}",
                    target.language,
                    target.package.display(),
                    root.display(),
                    differences.join("; "),
                    config.how_to_set(name, dir),
                ));
            }
        }
    }
    Ok(())
}

/// Linked, each dependency's crate carries the packages it depends on
/// itself: the ones core brought in only for them (core#345), which this
/// package doesn't declare, leave the request, schemas and provenance both.
fn without_transitive(request: &mut GenerateRequest, context: &ProjectContext) -> Result<()> {
    let declared = DependencyConfig::parse_dependencies(&context.config.assignments)
        .map_err(|e| miette!("config.idp's dependencies: {e}"))?;
    let transitive = |provenance: Option<&Provenance>| {
        matches!(provenance, Some(Provenance::Dependency(name)) if !declared.contains_key(name))
    };
    let provenance = std::mem::take(&mut request.provenance);
    request.schemas.retain(|(namespace, _)| !transitive(provenance.get(namespace)));
    request.provenance = provenance.into_iter().filter(|(_, p)| !transitive(Some(p))).collect();
    Ok(())
}

/// Refuse `request` when an inlined dependency's schema imports from a
/// package that isn't in the request, before the generator fails on it
/// without saying why. Core brings the packages a dependency depends on into
/// a package's working tree (core#345), but a version from the history holds
/// only what its build stored at its root: the package's own schemas and its
/// dependencies'. Resolved as the generators resolve them: within the
/// dependency first, then as written, which finds `std` and the other
/// packages.
fn refuse_missing_imports(request: &GenerateRequest, language: &str) -> Result<()> {
    let has = |namespace: &str| request.schemas.iter().any(|(n, _)| n == namespace);
    let mut missing = Vec::new();
    for (namespace, units) in &request.schemas {
        let Some(Provenance::Dependency(dependency)) = request.provenance.get(namespace) else {
            continue;
        };
        if request.linked.contains_key(dependency) {
            continue;
        }
        for unit in units {
            let FrozenUnit::Import(import) = unit else {
                continue;
            };
            let target = match import.path.strip_suffix("::*") {
                Some(glob) => glob,
                None => match import.path.rsplit_once("::") {
                    Some((namespace, _)) => namespace,
                    None => continue,
                },
            };
            let target = target.strip_prefix("package::").unwrap_or(target);
            if !has(&format!("{dependency}::{target}")) && !has(target) {
                missing.push(format!(
                    "dependency `{dependency}` imports `{}` (in `{namespace}`)",
                    import.path
                ));
            }
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(miette!(
        "target `{language}`: {}, from a package it depends on itself, which this version of \
         the package doesn't hold: a version from the history has only its own schemas and its \
         dependencies'. Link dependencies instead (`dependencies = \"link\"`), which generates \
         each from its own package, or declare that package as a dependency of this one too, \
         under the same name",
        missing.join("; "),
    ))
}

/// Which generator a target runs.
enum Source {
    Builtin,
    External {
        program: Program,
        timeout: Duration,
        name: String,
    },
}

/// [`generate_package`], adding to `plan`. `linking` is where the crates of a
/// package's linked dependencies go, when this package is one of them: its
/// own go beside it, each package once. `configurations` are the run's,
/// when this package is generated for another; else they're each target's
/// in this file, checked.
fn generate_into(
    located: Located,
    overrides: &Overrides,
    registry: &Registry,
    host: &mut dyn Host,
    mut linking: Option<&mut Linking>,
    configurations: Option<&Configurations>,
    plan: &mut Plan,
) -> Result<()> {
    // The file's paths are from `config_dir`; the package is read from
    // `package_dir`. The same directory unless a consumer's file names the
    // package (docs#217).
    let Located {
        toml: mut cfg,
        dir: config_dir,
        package: package_dir,
        ..
    } = located;
    let (config_dir, package_dir) = (config_dir.as_path(), package_dir.as_path());
    history::ensure_readable(package_dir)?;
    host.event(Event::Package(package_dir.to_path_buf()));

    host.event(Event::Compiling);
    let context = build::compile_package(package_dir);
    host.event(Event::Compiled);

    let context = context.map_err(|e| core_err("code generation failed", e))?;
    for warning in context.rendered_warnings() {
        host.event(Event::Warning(warning));
    }

    let Some(config_units) = &context.config_frozen else {
        host.event(Event::Warning("no package config was produced".to_string()));
        return Ok(());
    };

    // Languages the congregation declared: `rust#1.85.0` -> ("rust", "1.85.0").
    let declared = targets::declared(config_units);
    // What each dependency declares, which every target is held to.
    let dependency_declarations = targets::dependency_declarations(&context.dependency_configs);

    let spec_version = request::spec_version(config_units);

    // The wire profiles the package and its dependencies declare, each with its
    // suggested mappings: what a target's `wire` in comline.toml
    // override, beside the official ones every package sees.
    let declared_wire = request::wire_declarations(
        config_units.iter().chain(
            context
                .dependency_configs
                .iter()
                .flat_map(|(_, units)| units),
        ),
    );

    // The working-tree schemas, used for `package_versions = "latest"`, and
    // which package each of them came from.
    let live_schemas = live_schemas(&context);
    let live_provenance = live_provenance(&context);
    // Its named connection sets, which only a compile of the source knows.
    let live_sets = sets::live(&context);

    // The names the package gives its dependencies, from that.
    let live_dependencies = request::dependency_names(&live_provenance);

    // A linked dependency's own generators aren't run (cli#191): they're
    // programs in its directory, which can be someone else's repository. Its
    // crate is generated with the package's generator instead, set below.
    if linking.is_some() {
        for warning in drop_own_generators(&mut cfg) {
            host.event(Event::Warning(warning));
        }
    }

    // A target that names an external generator and no `language` takes the
    // one language it offers.
    for t in &mut cfg.generate.targets {
        if let (Some(generator), true) = (&t.generator, t.language.is_empty()) {
            let timeout = t
                .timeout
                .map(Duration::from_secs)
                .unwrap_or(config::DEFAULT_TIMEOUT);
            let described = host.describe(&generator.from_dir(config_dir), timeout)?;
            t.language = protocol::only_language(&described.name, &described.description)
                .map_err(|e| miette!("{e}"))?;
        }
    }

    let mut resolved_targets = config::resolve(&cfg, &declared, config_dir, overrides)?;
    for t in &resolved_targets {
        output::check(t, config_dir, package_dir)?;
    }
    if let Some(linking) = &linking {
        for t in &mut resolved_targets {
            t.generator = linking.generator.clone();
            t.timeout = linking.timeout;
        }
    }
    // Set on the target, so the crates of its linked dependencies are
    // generated with the same one.
    // What the packages of the graph were proven with. A linked dependency
    // generated here takes the run's generator, which was told already.
    let is_linked = linking.is_some();
    let proven = |language: &str| match is_linked {
        true => vec![],
        false => {
            let own = (context.config.name.value.as_str(), config_units.as_slice());
            let dependencies = &context.dependency_configs;
            let dependencies = dependencies.iter().map(|(name, units)| (name.as_str(), units.as_slice()));
            targets::proven(std::iter::once(own).chain(dependencies), language)
        }
    };
    for t in &mut resolved_targets {
        let named = t.generator.is_some();
        if !named {
            let default = targets::default_generator(&t.language, &proven(&t.language))
                .map_err(|e| miette!("{e}"))?;
            if let Some(default) = default {
                t.generator = host.proven_generator(&t.language, &default)?;
            }
        }
        if t.generator.is_none() {
            // Whichever versions of the language it handles: one it doesn't is
            // refused below, not left to someone else's generator.
            let mut builtin = registry.generators();
            let builtin = builtin.find(|g| g.language == t.language);
            let builtin = builtin.map(|g| g.version);
            t.generator = host.default_generator(&t.language, builtin)?;
        } else if named {
            continue;
        }
        if let (Some(generator), None) = (&t.generator, &linking) {
            let language = &t.language;
            host.event(Event::Note(format!("{language}: installed generator {generator}")));
        }
    }
    let mut told: Vec<(String, String)> = vec![];

    for t in &resolved_targets {
        let mode = t.mode;
        // How each dependency the run links is configured: as the target the
        // run starts from says, checked against the whole dependency graph
        // once, and the same for every package it generates.
        let configurations = match configurations {
            Some(configurations) => configurations.clone(),
            None => {
                let configurations = Configurations::of_run(t, overrides)?;
                if t.link_dependencies {
                    configurations.check(&context)?;
                }
                configurations
            }
        };
        for ignored in t.ignored_settings() {
            host.event(Event::Warning(ignored));
        }

        // The generator by its tables, and how it runs.
        let (resolved, source) = match &t.generator {
            Some(program) => {
                let described = host.describe(program, t.timeout)?;
                if let Some(hash) = &described.hash {
                    let proven = proven(&t.language);
                    let packages = targets::proven_with_another(&proven, hash);
                    let once = (t.language.clone(), hash.clone());
                    if !packages.is_empty() && !told.contains(&once) {
                        told.push(once);
                        host.event(Event::ProvenWithAnother {
                            language: t.language.clone(),
                            generator: program.to_string(),
                            packages: packages.into_iter().cloned().collect(),
                        });
                    }
                }
                let info = protocol::select(
                    &described.name,
                    &described.description,
                    &t.language,
                    &t.lang_version,
                )
                .map_err(|e| miette!("{e}"))?;
                if let Some(below) = targets::below_dependency(
                    &dependency_declarations,
                    &t.language,
                    &t.lang_version,
                ) {
                    return Err(miette!("target `{}`: {below}", t.language));
                }

                let generator = described::generator(info)
                    .map_err(|e| miette!("generator `{}`: {e}", described.name))?;
                let version = LangVersion::parse(&t.lang_version).expect("`select` parsed it");
                let source = Source::External {
                    program: program.clone(),
                    timeout: t.timeout,
                    name: described.name,
                };
                (Resolved { generator, version }, source)
            }
            None => {
                // Reached for every language the congregation declares, not only
                // for one named by a `[[generate.target]]`, so it says what to do
                // about it: `only` is how a consumer whose binary can't produce a
                // language says so on purpose.
                let resolved: Resolved = match targets::resolve(
                    registry,
                    &dependency_declarations,
                    &t.language,
                    &t.lang_version,
                ) {
                    Ok(resolved) => resolved,
                    Err(TargetError::Unresolved(Unresolved::UnknownLanguage { .. })) => {
                        return Err(miette!(
                            "no generator for `{}` (version `{}`)\n  \
                     help: install one with `comline component add`, name one in the \
                     target's `generator`, or narrow the set in {}:\n      \
                     [generate]\n      only = [...]",
                            t.language,
                            t.lang_version,
                            config::FILE_NAME,
                        ))
                    }
                    Err(e) => return Err(miette!("target `{}`: {e}", t.language)),
                };
                (resolved, Source::Builtin)
            }
        };
        if let Some(diagnostic) = targets::unverified(&t.language, &resolved) {
            match with_settings(&context, diagnostic) {
                Ok(Some(warning)) => host.event(Event::Warning(warning)),
                Ok(None) => {}
                Err(error) => return Err(miette!("target `{}`: {error}", t.language)),
            }
        }
        let who = match &source {
            Source::Builtin => format!("`{}` generator", t.language),
            Source::External { name, .. } => format!("generator `{name}`"),
        };
        let ext = resolved.generator.ext;
        // The page the generator itself names for its connections.
        let connections_doc = docs::link(resolved.generator.docs, Topic::Connections);

        let live = WorkingTree {
            schemas: &live_schemas,
            dependencies: &live_dependencies,
            provenance: &live_provenance,
            config: config_units,
            connection_sets: &live_sets,
        };
        let versions = expand_versions(&t.versions, package_dir, &live)?;
        t.check_version_count(versions.len())?;
        if let Some(warning) = without_their_sets(&live_sets, &versions) {
            host.event(Event::Warning(format!("target `{}`: {warning}", t.language)));
        }

        // Each dependency linked as its own package (`dependencies = "link"`):
        // the ones `comline.toml` points at, and the ones generated here.
        // Those are generated once this target's own output is.
        let mut own_linking = None;
        let mut linking_here: Option<&mut Linking> =
            match (t.link_dependencies, linking.as_deref_mut()) {
                (false, _) => None,
                (true, Some(outer)) => Some(outer),
                (true, None) => {
                    let crates = absolute(&match mode {
                        Mode::Lib => t.lib_root(),
                        Mode::Code => t.out.join(&t.language),
                    })?;
                    Some(own_linking.insert(Linking::new(crates.join(DEPS_DIR), t)))
                }
            };
        // A path in a manifest is from the crate's root; in `code` mode, the
        // note's is from `comline.toml`'s directory.
        let from = absolute(&match mode {
            Mode::Lib => t.lib_root(),
            Mode::Code => config_dir.to_path_buf(),
        })?;
        let Links {
            mut linked,
            to_generate,
            own,
            dirs,
            warnings,
        } = match &linking_here {
            Some(linking) => {
                let plan_links =
                    || plan_links(package_dir, &context, t, &from, &linking.dir, &configurations);
                if host.quiet() {
                    tracing::subscriber::with_default(
                        tracing::subscriber::NoSubscriber::default(),
                        plan_links,
                    )?
                } else {
                    plan_links()?
                }
            }
            None => Default::default(),
        };
        for warning in warnings {
            host.event(Event::Warning(warning));
        }
        let mut notes: BTreeSet<String> = one_name_per_crate(&mut linked).into_iter().collect();

        // What each version links: a built one, the copy of each dependency
        // it was built against (cli#192), generated here.
        let mut links_of_versions = Vec::with_capacity(versions.len());
        for gv in &versions {
            links_of_versions.push(match (&gv.facts, linking_here.as_deref_mut()) {
                (FactsSource::Commit(commit), Some(linking)) => {
                    let (mut version_linked, copies) = version_links(
                        Copying {
                            registry,
                            host: &mut *host,
                            linking,
                            plan: &mut *plan,
                            language: &t.language,
                            from: &from,
                            configurations: &configurations,
                        },
                        &linked,
                        &dirs,
                        package_dir,
                        gv,
                        commit,
                    )?;
                    notes.extend(one_name_per_crate(&mut version_linked));
                    (version_linked, copies)
                }
                _ => (linked.clone(), vec![]),
            });
        }
        // The dependencies some version links the working tree's crate of:
        // only those are checked or generated.
        let working: BTreeSet<&String> = links_of_versions
            .iter()
            .flat_map(|(version_linked, copies)| {
                version_linked
                    .keys()
                    .filter(move |name| !copies.iter().any(|(copy, _)| copy == *name))
            })
            .collect();
        let own: Vec<_> = own
            .into_iter()
            .filter(|own| working.contains(&own.name))
            .collect();
        let to_generate: Vec<_> = to_generate
            .into_iter()
            .filter(|krate| working.contains(&krate.name))
            .collect();

        // A dependency linked to its own crate: current, it's checked against
        // its record after this target generates; else it's regenerated in
        // its directory (`--generate-deps`) or refused.
        let mut own_links = Vec::with_capacity(own.len());
        let mut to_regenerate = Vec::new();
        for own in own {
            match check_own_output(&own, &context) {
                Ok(record) => own_links.push((own, Some(record.fingerprint()))),
                Err(why) if overrides.generate_dependencies => {
                    if let Some(generator) = &own.target.generator {
                        return Err(miette!(
                            "dependency `{}`'s crate at `{}` {why}, and its target names the generator \
                             `{}`, which isn't run from a dependency (cli#191): {}",
                            own.name,
                            own.root.display(),
                            generator,
                            own.config.how_to_generate(&own.dir)?,
                        ));
                    }
                    host.event(Event::Note(format!(
                        "dependency `{}`'s crate at `{}` {why}: generating it there (`--generate-deps`)",
                        own.name,
                        own.root.display()
                    )));
                    to_regenerate.push((own.dir.clone(), own.config.clone()));
                    own_links.push((own, None));
                }
                Err(why) => {
                    return Err(miette!(
                        "dependency `{}`'s crate at `{}` {why}: {}, or pass `--generate-deps`",
                        own.name,
                        own.root.display(),
                        own.config.how_to_generate(&own.dir)?,
                    ))
                }
            }
        }

        // A given-up guarantee, shown where it's given up.
        if let Some(reason) = &t.validate_on_decode_off {
            host.event(Event::Note(format!(
                "target `{}`: decoding doesn't run `@validators` checks \
                 (`validate_on_decode` given up: \"{reason}\")",
                t.language
            )));
        }

        // A crate that's generated or checked has its dependency in `dirs`.
        let link = |name: String, root: PathBuf, on_disk: Option<Fingerprint>| {
            let (dir, config) = dirs[&name].clone();
            PlannedLink {
                name,
                root,
                expects: None,
                on_disk,
                dir,
                config,
            }
        };
        let mut planned = PlannedTarget {
            package: package_dir.to_path_buf(),
            config: config_dir.to_path_buf(),
            language: t.language.clone(),
            lang_version: t.lang_version.clone(),
            mode,
            versions: Vec::with_capacity(versions.len()),
            root: match mode {
                Mode::Lib => Some(absolute(&t.lib_root())?),
                Mode::Code => None,
            },
            links: match &linking_here {
                Some(linking) => to_generate
                    .iter()
                    .map(|krate| link(krate.name.clone(), linking.dir.join(&krate.package), None))
                    .chain(
                        own_links
                            .into_iter()
                            .map(|(own, on_disk)| link(own.name, own.root, on_disk)),
                    )
                    .collect(),
                None => vec![],
            },
        };
        // The crates the working tree links, which a version that has the
        // dependency links unless it has a copy of its own.
        let working_roots: Vec<PathBuf> = planned.links.iter().map(|l| l.root.clone()).collect();
        for (gv, (version_linked, copies)) in versions.iter().zip(links_of_versions) {
            for (name, root) in &copies {
                if !planned.links.iter().any(|l| l.root == *root) {
                    planned.links.push(link(name.clone(), root.clone(), None));
                }
            }

            let package = gv.package(&context.config.name.value, &declared_wire);
            // The type each wire profile the package uses maps to in this
            // language: comline.toml's mapping, else the declaring package's
            // suggestion. One left with neither is refused here, by name.
            let mut request = match request::request(&package, t, version_linked) {
                Ok(request) => request,
                Err(Unmapped { request, error }) => {
                    // The generator's support table is what says why it
                    // can't take this package (TypeScript has no MessagePack
                    // codec, and a tracking link for it); a wire profile it has
                    // no mapping for is that same fact, so the table's refusal
                    // comes first, worded as the generator's own.
                    // An external one may describe itself without a table.
                    if let Some(refusal) = sets::refusal(&t.language, &resolved, &request) {
                        return Err(miette!("{who}: {refusal}"));
                    }
                    if !resolved.generator.support.is_empty() {
                        let options = features::Options::of(&request);
                        if let Some(refusal) =
                            targets::unsupported(&t.language, &resolved, &request.schemas, &options)
                        {
                            return Err(miette!("{who}: {refusal}"));
                        }
                    }
                    return Err(miette!("target `{}`: {error}", t.language));
                }
            };
            // A generator from before connection sets wouldn't refuse them: it
            // would put every protocol on one connection.
            if let Some(refusal) = sets::refusal(&t.language, &resolved, &request) {
                return Err(miette!("{who}: {refusal}"));
            }
            // Wire numbers and the rest of `comline.handshake@2`'s facts, from the
            // package's history: only for a package that needs them.
            request.facts = facts_for(package_dir, &context, &request, &gv.facts)
                .map_err(|e| miette!("target `{}`: {e}", t.language))?;
            if let Some(name) = overrides.package_name.or(t.package_name.as_deref()) {
                request.package.name = name.to_string();
            }
            if t.link_dependencies {
                without_transitive(&mut request, &context)?;
            }
            refuse_missing_imports(&request, &t.language)?;
            // What there is to know about this target before it generates:
            // what its generator ignores, an `async` that does nothing, and the
            // package's connection.
            for diagnostic in checks::generation(&request, Some(&resolved), connections_doc) {
                report(host, &t.language, &diagnostic)?;
            }
            // Whether this version links `link`: its copy, or the working
            // tree's crate where it has none.
            let links_to = |link: &PlannedLink| match copies.iter().find(|(n, _)| *n == link.name) {
                Some((_, root)) => *root == link.root,
                None => {
                    request.linked.contains_key(&link.name) && working_roots.contains(&link.root)
                }
            };
            // The wire mappings each crate this version links has its protocols
            // use, from this request: what the target expects of it beside
            // its own options.
            let linked_wire: Vec<_> = planned
                .links
                .iter()
                .map(|link| links_to(link).then(|| fingerprint::linked_wire(&request, &link.name)))
                .collect();
            // What the record says it was generated from: the package's own
            // schemas, each by its IR hash, and the package's name.
            let record_package = request.package.name.clone();
            let record_schemas: Vec<(String, u64)> = request
                .schemas
                .iter()
                .filter(|(namespace, _)| {
                    matches!(request.provenance.get(namespace), Some(Provenance::Own))
                })
                .map(|(namespace, units)| (namespace.clone(), schema_ir_hash(units)))
                .collect();
            // Both kinds answer the same protocol request, and either
            // response is checked whole - every path, the total size.
            let response = match &source {
                Source::Builtin => {
                    let bytes = protocol::encode(&Request::generate(request))
                        .map_err(|e| miette!("{e}"))?;
                    protocol::respond(registry, &bytes)
                }
                Source::External {
                    program, timeout, ..
                } => host.generate(program, *timeout, request)?,
            };
            let Generated {
                files,
                diagnostics,
                fingerprint,
            } = protocol::generated_files(&who, response).map_err(|e| miette!("{e}"))?;
            for diagnostic in diagnostics {
                host.event(Event::Warning(format!("{who}: {diagnostic}")));
            }
            for (link, wire) in planned.links.iter_mut().zip(linked_wire) {
                if let Some(wire) = wire {
                    link.expects = fingerprint.as_ref().map(|own| own.with_wire(wire));
                }
            }

            let files = match mode {
                // One file per schema, placed by `layout` - whichever schemas
                // the generator actually produced a file for (it may
                // legitimately omit some, e.g. a reference to an external
                // dependency it doesn't inline).
                Mode::Code => files
                    .into_iter()
                    .map(|f| {
                        let namespace = f
                            .path_buf()
                            .with_extension("")
                            .to_string_lossy()
                            .into_owned();
                        let dest =
                            t.dest_for(&namespace, ext, &spec_version, &gv.package_version)?;
                        Ok(PlannedFile {
                            dest,
                            path: f.path,
                            schema: Some(namespace),
                            contents: f.contents,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?,
                // A crate at `<out>/<language>/` by default, or straight into
                // `out` with `flatten = true`; the generator owns the layout
                // inside it either way — `layout` itself never applies here.
                Mode::Lib => {
                    let root = t.lib_root();
                    let mut files: Vec<PlannedFile> = files
                        .into_iter()
                        .map(|f: FileOut| PlannedFile {
                            dest: root.join(f.path_buf()),
                            path: f.path,
                            schema: None,
                            contents: f.contents,
                        })
                        .collect();
                    // How the package was generated, and what, for a later
                    // run to compare against without generating it again.
                    if let Some(fingerprint) = &fingerprint {
                        let record = Record::new(
                            fingerprint,
                            record_package.as_str(),
                            record_schemas.iter().cloned(),
                            files
                                .iter()
                                .map(|f| (f.path.as_str(), f.contents.as_slice())),
                        );
                        files.push(PlannedFile {
                            dest: root.join(RECORD_FILE),
                            path: RECORD_FILE.to_string(),
                            schema: None,
                            contents: record.to_toml().into_bytes(),
                        });
                    }
                    files
                }
            };
            planned.versions.push(PlannedVersion {
                package_version: gv.package_version.clone(),
                files,
                fingerprint,
            });
        }
        plan.targets.push(planned);
        for note in notes {
            host.event(Event::Note(note));
        }

        if let Some(linking) = linking_here {
            for dependency in to_generate {
                generate_linked(
                    registry,
                    host,
                    linking,
                    dependency,
                    &t.language,
                    &configurations,
                    plan,
                )?;
            }
        }
        for (dir, config) in to_regenerate {
            let overrides = Overrides {
                target: Some(&t.language),
                ..Overrides::default()
            };
            let located = Located::configured(&dir, &config)?;
            generate_into(located, &overrides, registry, host, None, Some(&configurations), plan)
                .wrap_err_with(|| format!("generating `{}`", dir.display()))?;
        }
        // What an earlier run left under this target's `deps/` that this one
        // doesn't generate.
        if let Some(linking) = &own_linking {
            for stale in stale_copies(linking) {
                let shown = stale.dir.display();
                if stale.unedited {
                    host.event(Event::Note(format!(
                        "removing `{shown}`: this run doesn't generate it"
                    )));
                    plan.removed.push(stale.dir);
                } else {
                    host.event(Event::Warning(format!(
                        "`{shown}` is left from an earlier run, and changed since or has no \
                         `{RECORD_FILE}` to say it didn't: remove it yourself if nothing needs it"
                    )));
                }
            }
        }
    }

    Ok(())
}

/// Generate the crate of `krate`, a linked dependency, for `language` into
/// the directory `linking` claims for it, unless it's been generated already:
/// the same generation as the package's own, for the dependency's directory.
fn generate_linked(
    registry: &Registry,
    host: &mut dyn Host,
    linking: &mut Linking,
    krate: LinkedCrate,
    language: &str,
    configurations: &Configurations,
    plan: &mut Plan,
) -> Result<()> {
    let out = match linking.claim(&krate)? {
        Claim::Generate(out) => out,
        Claim::Done => return Ok(()),
        Claim::Taken { source, name } => {
            return same_crate(
                registry, host, linking, &krate, &source, &name, language, configurations, plan,
            )
        }
    };
    // Named as the package links it, whatever the dependency's own
    // `package_name`.
    let overrides = Overrides {
        package_name: Some(&krate.package),
        ..crate_overrides(language, &out)
    };
    generate_into(
        Located::configured(&krate.source, &krate.config)?,
        &overrides,
        registry,
        host,
        Some(linking),
        Some(configurations),
        plan,
    )
    .wrap_err_with(|| format!("generating the crate of dependency `{}`", krate.name))
}

/// `krate`, whose crate name another package (dependency `first`, at
/// `source`) has under `linking`'s directory already, linked to that crate
/// when it generates the same files byte for byte: the same package reached
/// two ways (cli#190). Refused otherwise: one crate name can't be two.
#[allow(clippy::too_many_arguments)]
fn same_crate(
    registry: &Registry,
    host: &mut dyn Host,
    linking: &Linking,
    krate: &LinkedCrate,
    source: &Path,
    first: &str,
    language: &str,
    configurations: &Configurations,
    plan: &Plan,
) -> Result<()> {
    let out = linking.out(&krate.package)?;
    let root = absolute(Path::new(&out))?;
    let theirs = plan
        .targets
        .iter()
        .find(|t| t.root.as_ref() == Some(&root))
        .map(crate_files);
    let mut scratch = Plan::default();
    generate_into(
        Located::configured(&krate.source, &krate.config)?,
        &crate_overrides(language, &out),
        registry,
        &mut Muted(host),
        Some(&mut linking.clone()),
        Some(configurations),
        &mut scratch,
    )
    .wrap_err_with(|| format!("generating the crate of dependency `{}`", krate.name))?;
    let ours = scratch
        .targets
        .iter()
        .find(|t| t.root.as_ref() == Some(&root))
        .map(crate_files);

    let shown = format!("{DEPS_DIR}/{}", krate.package);
    if theirs.is_some() && theirs == ours {
        host.event(Event::Note(format!(
            "dependencies `{first}` (at `{}`) and `{}` (at `{}`) generate the same crate: both link \
             `{shown}`",
            source.display(),
            krate.name,
            krate.source.display(),
        )));
        return Ok(());
    }
    Err(miette!(
        "two dependencies would be generated as `{shown}`, and they generate different crates: \
         `{first}` from `{}`, and `{}` from `{}` - link one of them to a package of its own with \
         `dependency.<name>` in {}, or inline them (`dependencies = \"inline\"`)",
        source.display(),
        krate.name,
        krate.source.display(),
        config::FILE_NAME,
    ))
}

/// What a lib target's crate is, to compare by: each file's path in the
/// crate and its contents, without the record, which says when it was
/// generated from what.
fn crate_files(target: &PlannedTarget) -> BTreeMap<&str, &[u8]> {
    target
        .versions
        .iter()
        .flat_map(|v| &v.files)
        .filter(|f| f.path != RECORD_FILE)
        .map(|f| (f.path.as_str(), f.contents.as_slice()))
        .collect()
}

/// What generating a copy of a dependency's crate needs from its target.
struct Copying<'a> {
    registry: &'a Registry,
    host: &'a mut dyn Host,
    linking: &'a mut Linking,
    plan: &'a mut Plan,
    language: &'a str,
    /// Where the manifest's paths are written from.
    from: &'a Path,
    /// The run's: how each dependency is configured.
    configurations: &'a Configurations,
}

/// The packages `gv`, the version the build `commit` of the package at
/// `package_dir` made, links its dependencies to: the working tree's crate
/// (`linked`) for each dependency whose schemas are the working tree's; else a
/// copy as the dependency's build with its schemas had it, generated under the
/// target's `deps/` once (cli#192), and called by a name of its own. Returns
/// them, and each copy's name and root.
///
/// The dependencies are the version's, not the working tree's: one the package
/// took on since is left out, and one it dropped since is refused where the
/// version's code names it, as nothing says where its crate is.
fn version_links(
    copying: Copying,
    linked: &BTreeMap<String, LinkedPackage>,
    dirs: &BTreeMap<String, (PathBuf, Configuration)>,
    package_dir: &Path,
    gv: &Version,
    commit: &Hash,
) -> Result<(BTreeMap<String, LinkedPackage>, Vec<(String, PathBuf)>)> {
    let Copying {
        registry,
        host,
        linking,
        plan,
        language,
        from,
        configurations,
    } = copying;
    let version = &gv.package_version;
    let dropped = |name: &&String| !linked.contains_key(*name) && gv.uses(name);
    if let Some(name) = gv.dependencies.iter().find(dropped) {
        return Err(miette!(
            "version `{version}` was built against `{name}`, which the package no longer has as a \
             dependency, so there's no crate of it to link: generate `{version}` with \
             `dependencies = \"inline\"`"
        ));
    }

    let store = history::open_store(package_dir)?;
    let commit = history::read_commit(&store, commit)?;
    let mut version_linked = linked.clone();
    version_linked.retain(|name, _| gv.dependencies.contains(name));
    let mut copies = Vec::new();
    for (name, package) in &mut version_linked {
        let theirs = built_dependency_schemas(&store, &commit, gv, name)?;
        if theirs == package.ir_hashes {
            continue;
        }
        let Some((dir, config)) = dirs.get(name) else {
            return Err(miette!(
                "version `{version}` was built against another `{name}` than the working tree's, and \
                 `{name}` is linked to the crate {} gives (`dependency.{name}`), which can only be \
                 one of them: generate `{version}` with `dependencies = \"inline\"`",
                config::FILE_NAME,
            ));
        };
        let Some(build) = matching_build(dir, &theirs)? else {
            return Err(miette!(
                "version `{version}` was built against a `{name}` that no build in the history of \
                 `{}` has, so its crate can't be generated as it was: build `{name}` with those \
                 schemas, or generate `{version}` with `dependencies = \"inline\"`",
                dir.display(),
            ));
        };
        let key = (dir.clone(), build.clone());
        let hash = match linking.copies.get(&key) {
            Some(hash) => hash.clone(),
            None => {
                let hash = generate_copy(
                    registry,
                    &mut *host,
                    &mut *linking,
                    &mut *plan,
                    name,
                    &package.package,
                    dir,
                    &build,
                    language,
                    version,
                    config,
                    configurations,
                )?;
                linking.copies.insert(key, hash.clone());
                hash
            }
        };
        let copy = format!("{}-{hash}", package.package);
        let root = linking.dir.join(&copy);
        *package = LinkedPackage {
            source: PackageSource::Path(relative(from, &root)),
            alias: Some(format!("{name}_{hash}")),
            package: copy,
            ir_hashes: theirs,
        };
        copies.push((name.clone(), root));
    }
    Ok((version_linked, copies))
}

/// Generate the crate of dependency `name` (crate `package`, at `dir`) as
/// its build `build` had it, under `linking`'s directory, named
/// `<package>-<hash>` by a hash of what it generates. Returns the hash.
#[allow(clippy::too_many_arguments)]
fn generate_copy(
    registry: &Registry,
    host: &mut dyn Host,
    linking: &mut Linking,
    plan: &mut Plan,
    name: &str,
    package: &str,
    dir: &Path,
    build: &str,
    language: &str,
    version: &str,
    config: &Configuration,
    configurations: &Configurations,
) -> Result<String> {
    let versions = VersionSpec::List(vec![build.to_string()]);
    let context = || format!("generating dependency `{name}` as its build {build} had it");

    // Generated once to see what it generates, into a plan of its own and
    // showing nothing, then for the plan under the name that gives it.
    let scratch_out = linking.out(&format!("{package}@{build}"))?;
    let mut scratch = Plan::default();
    generate_into(
        Located::configured(dir, config)?,
        &Overrides {
            package_versions: Some(versions.clone()),
            ..crate_overrides(language, &scratch_out)
        },
        registry,
        &mut Muted(&mut *host),
        Some(&mut linking.clone()),
        Some(configurations),
        &mut scratch,
    )
    .wrap_err_with(context)?;
    let root = absolute(Path::new(&scratch_out))?;
    let listing: String = scratch
        .targets
        .iter()
        .find(|t| t.root.as_ref() == Some(&root))
        .map(crate_files)
        .unwrap_or_default()
        .into_iter()
        .map(|(path, contents)| format!("{path} {}\n", fingerprint::file_hash(contents)))
        .collect();
    let hash = fingerprint::file_hash(listing.as_bytes())[..8].to_string();

    let copy = format!("{package}-{hash}");
    let krate = LinkedCrate {
        name: name.to_string(),
        package: copy.clone(),
        source: dir.to_path_buf(),
        config: config.clone(),
    };
    // A crate named by what it generates is the same crate whoever claimed
    // the name.
    if let Claim::Generate(out) = linking.claim(&krate)? {
        host.event(Event::Note(format!(
            "version `{version}` was built against an older `{name}`: it links a copy of `{name}` \
             as its build {} had it, `{DEPS_DIR}/{copy}`",
            &build[..build.len().min(8)],
        )));
        generate_into(
            Located::configured(dir, config)?,
            &Overrides {
                package_versions: Some(versions),
                package_name: Some(&copy),
                ..crate_overrides(language, &out)
            },
            registry,
            host,
            Some(linking),
            Some(configurations),
            plan,
        )
        .wrap_err_with(context)?;
    }
    Ok(hash)
}

/// One name for each crate `linked` links: a crate two dependency names
/// reach is called by the first name throughout, as a manifest can't depend
/// on one package under two (cli#190). Says so for each.
fn one_name_per_crate(linked: &mut BTreeMap<String, LinkedPackage>) -> Vec<String> {
    let mut named: Vec<(PackageSource, String, String)> = Vec::new();
    let mut notes = Vec::new();
    for (name, package) in linked.iter_mut() {
        let first = named.iter().find(|(source, crate_name, _)| {
            *source == package.source && *crate_name == package.package
        });
        match first {
            Some((_, _, code)) => {
                notes.push(format!(
                    "dependencies `{code}` and `{name}` are the same package: the code calls both `{code}`"
                ));
                package.alias = Some(code.clone());
            }
            None => named.push((
                package.source.clone(),
                package.package.clone(),
                package.code_name(name).to_string(),
            )),
        }
    }
    notes
}

/// One of generation's checks for the target `language`, as the severity its
/// code has: a warning, a note, or an error that stops generation.
///
/// The messages are written for a reader who has the target named beside
/// them, so this puts the language in front. The diagnostic's `unit` (where
/// in the package it is) isn't shown yet; nothing here drops it before then.
fn report(host: &mut dyn Host, language: &str, diagnostic: &Diagnostic) -> Result<()> {
    // The message of an ignored feature continues "ignores".
    let message = match diagnostic.code.id == checks::IGNORED_FEATURE.id {
        true => format!("`{language}` ignores {}", diagnostic.message),
        false => format!("`{language}`: {}", diagnostic.message),
    };

    match diagnostic.effective_severity() {
        Severity::Error => return Err(miette!("{message}")),
        Severity::Warning => host.event(Event::Warning(message)),
        Severity::Info | Severity::Hint => host.event(Event::Note(message)),
    }

    Ok(())
}

/// What to say of the built ones of `versions` when the working tree has
/// connection sets, `live`: a built version doesn't record whether it had them
/// (core#302), so its protocols are generated on one connection.
fn without_their_sets(live: &[ConnectionSet], versions: &[Version]) -> Option<String> {
    let built: Vec<_> = versions
        .iter()
        .filter(|v| matches!(v.facts, FactsSource::Commit(_)))
        .map(|v| format!("`{}`", v.package_version))
        .collect();
    if live.is_empty() || built.is_empty() {
        return None;
    }
    Some(format!(
        "a built version doesn't record its connection sets (`@connection`) yet, so {} is generated with one \
         connection for the whole package (https://github.com/ComlineProject/core/issues/302 tracks it)",
        built.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linking::plain;
    use comline_codegen::versions::Versions;
    use comline_codegen::{GeneratedFile, Generator};

    const CONFIG: &str = "congregation app\nid = \"5eed0000000000000000000000000001\"\n\
        specification_version = 1\n\ncode_generation = {\n    languages = {\n        \
        rust#1.85.0 = {}\n    }\n}\n";

    /// A package at `dir`: `config.idp`, two schemas, and `comline_toml`.
    fn package(dir: &Path, comline_toml: &str) {
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("config.idp"), CONFIG).unwrap();
        std::fs::write(dir.join("src/api.ids"), "struct Point {\n    x: u32\n}\n").unwrap();
        std::fs::write(dir.join("src/other.ids"), "enum Other {\n    One\n}\n").unwrap();
        std::fs::write(dir.join(config::FILE_NAME), comline_toml).unwrap();
    }

    /// One file per schema of the package's own, named by its namespace.
    fn per_schema(req: &GenerateRequest) -> eyre::Result<Vec<GeneratedFile>> {
        Ok(req
            .schemas
            .iter()
            .filter(|(ns, _)| !ns.starts_with("std"))
            .map(|(ns, _)| GeneratedFile {
                path: PathBuf::from(format!("{}.rs", ns.replace("::", "/"))),
                contents: format!("// {ns}\n"),
            })
            .collect())
    }

    fn failing(_: &GenerateRequest) -> eyre::Result<Vec<GeneratedFile>> {
        eyre::bail!("refused")
    }

    fn registry(generate: comline_codegen::GeneratorFn) -> Registry {
        let mut registry = Registry::new();
        registry.register(Generator {
            language: "rust",
            ext: "rs",
            version: "0.1.0",
            generate,
            support: &[],
            docs: &[],
            api_revision: 1,
            parts: comline_codegen::fingerprint::no_parts,
            versions: Versions {
                floor: "1.70.0",
                changes: &[],
                verified_up_to: "1.99.0",
                forward_compatible: true,
            },
        });
        registry
    }

    /// Records what happens; an external generator answers with one file.
    #[derive(Default)]
    struct Recorder {
        events: Vec<String>,
        generated: Vec<Program>,
        /// What is installed for a language that names none.
        default: Option<Program>,
        /// What it has of what the packages were proven with.
        proven: Option<Program>,
        /// The version of that it was asked for, if it was.
        asked_for: Vec<String>,
        /// The hash of whatever runs.
        hash: Option<String>,
        /// The built-in generators' versions it was asked against.
        asked: Vec<Option<String>>,
        /// What the external generator says of itself, if not what
        /// [`registry`]'s does.
        description: Option<Description>,
    }

    impl Host for Recorder {
        fn describe(&mut self, generator: &Program, _: Duration) -> Result<Described> {
            let usual = || protocol::describe(&registry(per_schema));
            Ok(Described {
                name: match generator {
                    Program::Path(path) => path.file_name().unwrap().to_string_lossy().into(),
                    Program::Installed(installed) => installed.name.clone(),
                },
                description: self.description.clone().unwrap_or_else(usual),
                hash: self.hash.clone(),
            })
        }

        fn generate(&mut self, it: &Program, _: Duration, _: GenerateRequest) -> Result<Response> {
            self.generated.push(it.clone());
            Ok(Response::Generate(Generated {
                files: vec![FileOut {
                    path: "external.rs".into(),
                    contents: b"// external\n".to_vec(),
                }],
                diagnostics: vec!["a note from it".into()],
                fingerprint: None,
            }))
        }

        fn default_generator(&mut self, _: &str, builtin: Option<&str>) -> Result<Option<Program>> {
            self.asked.push(builtin.map(str::to_string));
            Ok(self.default.clone())
        }

        fn proven_generator(&mut self, _: &str, it: &ProvenGenerator) -> Result<Option<Program>> {
            self.asked_for.push(it.version.clone());
            Ok(self.proven.clone())
        }

        fn event(&mut self, event: Event) {
            self.events.push(match event {
                Event::Package(dir) => format!("package {}", dir.display()),
                Event::Compiling => "compiling".into(),
                Event::Compiled => "compiled".into(),
                Event::Warning(w) => format!("warning {w}"),
                Event::Note(n) => format!("note {n}"),
                Event::ProvenWithAnother { language, generator, packages } => {
                    let packages: Vec<_> = packages.iter().map(|p| p.package.as_str()).collect();
                    format!("{language} by {generator}, not proven: {}", packages.join(" "))
                }
            });
        }
    }

    #[test]
    fn a_package_plans_a_file_per_schema_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        package(&app, "");
        let mut host = Recorder::default();

        let plan = generate_package(
            Located::find(&app).unwrap(),
            &Overrides::default(),
            &registry(per_schema),
            &mut host,
        )
        .unwrap();

        assert_eq!(plan.targets.len(), 1);
        let target = &plan.targets[0];
        assert_eq!(
            (target.language.as_str(), target.mode),
            ("rust", Mode::Code)
        );
        assert_eq!(target.versions.len(), 1);
        let mut files: Vec<_> = plan
            .files()
            .map(|f| {
                (
                    f.dest.strip_prefix(&app).unwrap().to_path_buf(),
                    f.schema.clone(),
                )
            })
            .collect();
        files.sort();
        assert_eq!(
            files,
            [
                (
                    PathBuf::from("generated/rust/api.rs"),
                    Some("api".to_string())
                ),
                (
                    PathBuf::from("generated/rust/other.rs"),
                    Some("other".to_string())
                ),
            ]
        );
        assert!(!app.join("generated").exists(), "nothing is written");
        assert_eq!(
            host.events[..3],
            [
                format!("package {}", app.display()),
                "compiling".into(),
                "compiled".into()
            ]
        );
    }

    #[test]
    fn an_external_generator_runs_through_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        package(
            &app,
            "[[generate.target]]\nlanguage = \"rust\"\ngenerator = \"gen\"\nmode = \"lib\"\n",
        );
        let mut host = Recorder::default();

        let plan = generate_package(
            Located::find(&app).unwrap(),
            &Overrides::default(),
            &Registry::new(),
            &mut host,
        )
        .unwrap();

        assert_eq!(host.generated, [Program::Path(app.join("gen"))]);
        assert!(host.asked.is_empty(), "the target names one");
        let files: Vec<_> = plan.files().map(|f| f.dest.clone()).collect();
        assert_eq!(files, [app.join("generated/rust/external.rs")]);
        assert!(
            host.events
                .contains(&"warning generator `gen`: a note from it".to_string()),
            "{:?}",
            host.events
        );
    }

    /// `config` with Rust proven with `name` `version`, its hash of `digit`s.
    fn proven_with(config: &str, name: &str, version: &str, digit: &str) -> String {
        let named = format!(
            "rust#1.85.0 = {{ generator = {{ name = \"{name}\" version = \"{version}\" hash = \"blake3:{}\" }} }}",
            digit.repeat(64)
        );
        assert!(config.contains("rust#1.85.0 = {}"), "{config}");
        config.replace("rust#1.85.0 = {}", &named)
    }

    #[test]
    fn without_one_named_the_newest_the_packages_were_proven_with_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (app, shared) = (dir.path().join("app"), dir.path().join("shared"));
        let installed = |version: &str| {
            Some(Program::Installed(comline_codegen::program::Installed {
                name: "comline/rust".into(),
                version: Some(version.into()),
            }))
        };
        let own = format!("{CONFIG}\ndependencies = {{\n    shared = {{ path = \"../shared\" }}\n}}\n");
        let run = |comline_toml: &str, host: &mut Recorder| {
            std::fs::write(app.join(config::FILE_NAME), comline_toml).unwrap();
            let found = Located::find(&app).unwrap();
            generate_package(found, &Overrides::default(), &Registry::new(), host)
        };
        let unproven = |host: &Recorder| -> Vec<String> {
            host.events.iter().filter(|e| e.contains("not proven")).cloned().collect()
        };

        package(&shared, "");
        package(&app, "");
        std::fs::write(app.join("config.idp"), proven_with(&own, "comline/rust", "0.9.0", "a")).unwrap();
        std::fs::write(shared.join("config.idp"), proven_with(CONFIG, "comline/rust", "0.10.0", "b")).unwrap();

        // The newest named, and who else was proven with another.
        let mut host = Recorder {
            proven: installed("0.10.0"),
            default: installed("0.1.0"),
            hash: Some(format!("blake3:{}", "b".repeat(64))),
            ..Default::default()
        };
        run("", &mut host).unwrap();
        assert_eq!(host.asked_for, ["0.10.0"]);
        assert!(host.asked.is_empty(), "the default isn't asked for");
        assert_eq!(host.generated.first(), installed("0.10.0").as_ref());
        assert_eq!(unproven(&host), ["rust by comline/rust 0.10.0, not proven: app"]);

        // Named in comline.toml, that one runs, and it's told all the same.
        let mut host = Recorder { hash: Some("blake3:c".into()), ..Default::default() };
        run("[[generate.target]]\nlanguage = \"rust\"\ngenerator = { name = \"comline/rust\" }\n", &mut host).unwrap();
        assert!(host.asked_for.is_empty());
        assert_eq!(unproven(&host), ["rust by comline/rust, not proven: app shared"]);

        // Different generators: only a consumer's choice settles it.
        std::fs::write(shared.join("config.idp"), proven_with(CONFIG, "acme/rust", "0.1.0", "b")).unwrap();
        let mut host = Recorder { proven: installed("0.10.0"), ..Default::default() };
        let error = run("", &mut host).unwrap_err().to_string();
        assert!(error.contains("different rust generators"), "{error}");
        assert!(error.contains("`shared`: acme/rust 0.1.0"), "{error}");
        assert!(host.generated.is_empty());
        run("[[generate.target]]\nlanguage = \"rust\"\ngenerator = { name = \"acme/rust\" }\n", &mut host).unwrap();
    }

    #[test]
    fn a_target_that_names_no_generator_takes_the_installed_one() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        package(&app, "");
        let installed = Program::Installed(comline_codegen::program::Installed {
            name: "comline/rust".into(),
            version: Some("0.2.0".into()),
        });
        // With a built-in one or without, the host decides, told its version.
        let mut too_new = Registry::new();
        let handles = *registry(failing).generators().next().unwrap();
        too_new.register(Generator {
            versions: Versions {
                floor: "99.0.0",
                ..handles.versions
            },
            ..handles
        });
        for (registry, builtin) in [
            (registry(failing), Some("0.1.0")),
            (too_new, Some("0.1.0")),
            (Registry::new(), None),
        ] {
            let mut host = Recorder {
                default: Some(installed.clone()),
                ..Default::default()
            };
            let located = Located::find(&app).unwrap();
            generate_package(located, &Overrides::default(), &registry, &mut host).unwrap();
            assert_eq!(host.generated, [installed.clone()]);
            assert_eq!(host.asked, [builtin.map(str::to_string)]);
            let note = "note rust: installed generator comline/rust 0.2.0".to_string();
            assert!(host.events.contains(&note), "{:?}", host.events);
        }
    }

    /// Its description is read for the same warnings a built-in one's tables
    /// give.
    #[test]
    fn an_external_generator_is_checked_by_its_description() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        package(
            &app,
            "[[generate.target]]\nlanguage = \"rust\"\ngenerator = \"gen\"\n",
        );
        let generate = |change: fn(&mut protocol::LanguageInfo)| {
            let mut description = protocol::describe(&registry(per_schema));
            change(&mut description.languages[0]);
            let mut host = Recorder {
                description: Some(description),
                ..Default::default()
            };
            let located = Located::find(&app).unwrap();
            let done = generate_package(located, &Overrides::default(), &Registry::new(), &mut host);
            (done.map(|_| ()).map_err(|e| e.to_string()), host.events)
        };
        let warned = |events: &[String], text: &str| {
            events
                .iter()
                .any(|e| e.starts_with("warning") && e.contains(text))
        };

        let (done, events) = generate(|_| {});
        assert_eq!(done, Ok(()));
        assert!(!warned(&events, "has verified"), "{events:?}");

        let (done, events) = generate(|info| {
            info.versions.verified_up_to = "1.70.0".into();
            info.versions.forward_compatible = false;
            info.support = features::Feature::ALL
                .iter()
                .map(|f| protocol::SupportInfo {
                    feature: f.id().into(),
                    state: "ignored".into(),
                    note: Some("does nothing here".into()),
                    tracking: None,
                    since: None,
                })
                .collect();
        });
        assert_eq!(done, Ok(()));
        assert!(warned(&events, "past what the rust generator has verified"), "{events:?}");
        assert!(warned(&events, "does nothing here"), "{events:?}");

        let (done, _) = generate(|info| info.versions.verified_up_to = "new".into());
        let refused = done.unwrap_err();
        assert!(refused.contains("generator `gen`: its description"), "{refused}");
    }

    /// [`package`], with a protocol in two connection sets and one in `admin`
    /// alone, whose wire is its own.
    fn package_with_sets(dir: &Path, comline_toml: &str) {
        package(dir, comline_toml);
        let config = format!(
            "{CONFIG}wire = {{\n    format = \"comline.packed@1\"\n}}\n\
             connections = {{ admin = {{ wire = {{ format = \"json@1\" }} }} }}\n"
        );
        std::fs::write(dir.join("config.idp"), config).unwrap();
        std::fs::write(
            dir.join("src/api.ids"),
            "@connection = [admin, public]\nprotocol Chat {\n    function send(text: char[max 64]) -> bool;\n}\n\n\
             @connection = admin\nprotocol Admin {\n    function kick(user: u32);\n}\n",
        )
        .unwrap();
    }

    /// A line per connection of the package: its set, its format, and each
    /// protocol on it with the start of its shape hash.
    fn per_connection(req: &GenerateRequest) -> eyre::Result<Vec<GeneratedFile>> {
        comline_codegen::facts::check(req)?;
        let connections = sets::of(req).map_err(|d| eyre::eyre!("{}", d.reason))?;
        let line = |c: &sets::Connection| {
            let facts = c.request.facts.as_ref().unwrap();
            let on: Vec<_> =
                facts.protocols.iter().map(|p| format!("{} {}", p.name, &p.shape_hash[..8])).collect();
            let set = c.set.map_or("-", |s| s.name.as_str());
            format!("{set} on {}: {}\n", c.request.wire_format, on.join(", "))
        };
        let contents = connections.iter().map(line).collect();
        Ok(vec![GeneratedFile { path: "connections.rs".into(), contents }])
    }

    const SETS_SUPPORTED: features::SupportTable =
        &[(features::Feature::ConnectionSets, features::Support::supported())];

    /// `registry(generate)`, whose generator claims `support`.
    fn claiming(generate: comline_codegen::GeneratorFn, support: features::SupportTable) -> Registry {
        let mut claimed = Registry::new();
        claimed.register(Generator {
            language: "rust",
            ext: "rs",
            version: "0.1.0",
            generate,
            support,
            docs: &[],
            api_revision: 1,
            parts: comline_codegen::fingerprint::no_parts,
            versions: Versions {
                floor: "1.70.0",
                changes: &[],
                verified_up_to: "1.99.0",
                forward_compatible: true,
            },
        });
        claimed
    }

    #[test]
    fn a_generator_gets_the_packages_connection_sets_with_their_facts() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        package_with_sets(&app, "");
        // Every other feature is claimed too: what isn't is refused.
        let table: Vec<_> =
            features::Feature::ALL.iter().map(|f| (*f, features::Support::supported())).collect();
        let plan = generate_package(
            Located::find(&app).unwrap(),
            &Overrides::default(),
            &claiming(per_connection, table.leak()),
            &mut Recorder::default(),
        )
        .unwrap();
        let file = plan.files().find(|f| f.dest.ends_with("connections.rs")).unwrap();
        let text = String::from_utf8(file.contents.clone()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        let admin = lines[0].strip_prefix("admin on json@1: Chat ").expect(&text);
        let public = lines[1].strip_prefix("public on comline.packed@1: Chat ").expect(&text);
        assert!(admin.contains(", Admin "), "{text}");
        assert!(!public.contains(", "), "{text}");
        assert_ne!(admin[..8], public[..8], "`Chat` is compared on each connection's own format");
    }

    /// Built in or installed, one that doesn't say it knows of sets is never
    /// sent them: it would put every protocol on one connection.
    #[test]
    fn a_generator_from_before_connection_sets_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        package_with_sets(&app, "");
        let error = generate_package(
            Located::find(&app).unwrap(),
            &Overrides::default(),
            &registry(per_connection),
            &mut Recorder::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("doesn't support connection sets (connection-sets)"), "{error}");
        assert!(error.contains("connection set `admin`") && error.contains("a newer version"), "{error}");

        package_with_sets(&app, "[[generate.target]]\nlanguage = \"rust\"\ngenerator = \"gen\"\n");
        let mut host = Recorder::default();
        let error = generate_package(
            Located::find(&app).unwrap(),
            &Overrides::default(),
            &Registry::new(),
            &mut host,
        )
        .unwrap_err()
        .to_string();
        assert!(error.starts_with("generator `gen`: "), "{error}");
        assert_eq!(host.generated, [], "it isn't run");
    }

    /// A package's build checks the languages it declares the same way.
    #[test]
    fn a_declared_language_has_to_support_the_packages_connection_sets() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        package_with_sets(&app, "");
        let context = build::compile_package(&app).unwrap();
        let config = context.config_frozen.as_ref().unwrap();
        let (schemas, provenance) = (live_schemas(&context), live_provenance(&context));
        let live = sets::live(&context);
        let problems = |table: features::SupportTable, connection_sets: &[ConnectionSet]| {
            let package = targets::Package {
                config,
                dependency_configs: &context.dependency_configs,
                schemas: &schemas,
                provenance: &provenance,
                connection_sets,
            };
            targets::check_declared(&claiming(per_schema, table), &package).problems
        };
        let all = |without: Option<features::Feature>| -> features::SupportTable {
            let claimed = features::Feature::ALL.iter().filter(|f| Some(**f) != without);
            claimed.map(|f| (*f, features::Support::supported())).collect::<Vec<_>>().leak()
        };
        assert_eq!(problems(all(None), &live), [""; 0]);
        let without = all(Some(features::Feature::ConnectionSets));
        let [problem] = &problems(without, &live)[..] else { panic!("one problem") };
        assert!(problem.contains("(connection-sets)") && problem.contains("connection set `admin`"), "{problem}");
        assert_eq!(problems(without, &[]), [""; 0], "without sets it isn't asked for");
    }

    #[test]
    fn a_built_version_is_said_to_be_without_its_sets() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        package_with_sets(&app, "[generate]\npackage_versions = \"all\"\n");
        build(&app);
        comline_core::package::build::release(&app, &Default::default()).unwrap();
        let mut host = Recorder::default();
        generate_package(
            Located::find(&app).unwrap(),
            &Overrides::default(),
            &claiming(per_schema, SETS_SUPPORTED),
            &mut host,
        )
        .unwrap();
        let warned = |host: &Recorder| host.events.iter().any(|e| e.contains("doesn't record its connection sets"));
        assert!(warned(&host), "{:?}", host.events);

        // The working tree has them.
        package_with_sets(&app, "");
        let mut host = Recorder::default();
        generate_package(
            Located::find(&app).unwrap(),
            &Overrides::default(),
            &claiming(per_schema, SETS_SUPPORTED),
            &mut host,
        )
        .unwrap();
        assert!(!warned(&host), "{:?}", host.events);
    }

    #[test]
    fn a_generator_that_fails_leaves_no_plan() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        package(&app, "");

        let error = generate_package(
            Located::find(&app).unwrap(),
            &Overrides::default(),
            &registry(failing),
            &mut Recorder::default(),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(error, "`rust` generator: refused");
        assert!(!app.join("generated").exists());
    }

    #[test]
    fn a_lib_target_records_how_it_was_generated() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        package(&app, "[generate]\nmode = \"lib\"\n");

        let plan = generate_package(
            Located::find(&app).unwrap(),
            &Overrides::default(),
            &registry(per_schema),
            &mut Recorder::default(),
        )
        .unwrap();

        let target = &plan.targets[0];
        let fingerprint = target.fingerprint().expect("a built-in states one");
        assert_eq!(fingerprint.generator, "rust");
        assert_eq!(fingerprint.parts["boundary"], "1.70.0");
        let record = plan
            .files()
            .find(|f| f.path == RECORD_FILE)
            .expect("a record beside the files");
        let record = Record::from_toml(std::str::from_utf8(&record.contents).unwrap()).unwrap();
        assert_eq!(&record.fingerprint(), fingerprint);
        let mut generated: Vec<&str> = plan
            .files()
            .filter(|f| f.path != RECORD_FILE)
            .map(|f| f.path.as_str())
            .collect();
        generated.sort();
        assert_eq!(
            record.files.keys().map(String::as_str).collect::<Vec<_>>(),
            generated
        );
    }

    fn planned(root: &str, links: &[(&str, &str)], external_std: &str) -> PlannedTarget {
        PlannedTarget {
            package: PathBuf::from(root),
            config: PathBuf::from(root),
            language: "rust".into(),
            lang_version: "1.85.0".into(),
            mode: Mode::Lib,
            versions: vec![PlannedVersion {
                package_version: String::new(),
                files: vec![],
                fingerprint: Some(Fingerprint::new(
                    "rust",
                    1,
                    BTreeMap::from([("external_std".to_string(), external_std.to_string())]),
                )),
            }],
            root: Some(PathBuf::from(root)),
            links: links
                .iter()
                .map(|(name, root)| PlannedLink {
                    name: name.to_string(),
                    root: PathBuf::from(root),
                    expects: Some(Fingerprint::new(
                        "rust",
                        1,
                        BTreeMap::from([("external_std".to_string(), "true".to_string())]),
                    )),
                    on_disk: None,
                    dir: PathBuf::from("/shared"),
                    config: Configuration::Own,
                })
                .collect(),
        }
    }

    #[test]
    fn a_linked_crate_generated_differently_is_refused_by_what_differs() {
        let alike = Plan {
            targets: vec![
                planned("/app", &[("shared", "/app/deps/shared")], "true"),
                planned("/app/deps/shared", &[], "true"),
            ],
            removed: vec![],
        };
        check_links(&alike).unwrap();

        let unlike = Plan {
            targets: vec![
                planned("/app", &[("shared", "/app/deps/shared")], "true"),
                planned("/app/deps/shared", &[], "false"),
            ],
            removed: vec![],
        };
        let error = check_links(&unlike).unwrap_err().to_string();
        assert!(error.contains("dependency `shared`"), "{error}");
        assert!(
            error.contains("`external_std`: `true` and `false`"),
            "{error}"
        );
    }

    /// The file to change is the one that configures the dependency, whether
    /// its crate is there already or generated in the run.
    #[test]
    fn a_crate_generated_differently_is_refused_naming_the_file_that_configures_it() {
        let temp = tempfile::tempdir().unwrap();
        let (app, shared) = app_and_shared(temp.path());
        let async_file = shared_async(&shared);
        // What `app` and `shared` differ in.
        let app_file = |naming: &str| {
            std::fs::write(
                app.join(config::FILE_NAME),
                format!("{LINKED}async = true\n{naming}"),
            )
            .unwrap();
        };
        let refused = |generate_dependencies: bool| {
            let overrides = Overrides {
                generate_dependencies,
                ..Overrides::default()
            };
            chain(plan(&app, &overrides).unwrap_err())
        };
        let own_file = plain(&absolute(&shared.join(config::FILE_NAME)).unwrap());
        let set_in = |file: &Path| format!("set them alike in `{}`", file.display());

        app_file("");
        let error = refused(true);
        assert!(error.contains("would be generated differently"), "{error}");
        assert!(error.ends_with(&set_in(&own_file)), "{error}");

        write(&plan(&shared, &Overrides::default()).unwrap());
        let error = refused(false);
        assert!(error.contains("were generated differently"), "{error}");
        assert!(error.ends_with(&set_in(&own_file)), "{error}");

        app_file("\n[generate.target.dependency.shared]\nconfig = \"../shared/comline.async.toml\"\n");
        let named_file = plain(&absolute(&async_file).unwrap());
        let error = refused(true);
        assert!(error.contains("would be generated differently"), "{error}");
        assert!(error.ends_with(&set_in(&named_file)), "{error}");

        write(
            &generate_package(
                Located::file(&async_file).unwrap(),
                &Overrides::default(),
                &registry(per_schema),
                &mut Recorder::default(),
            )
            .unwrap(),
        );
        let error = refused(false);
        assert!(error.contains("were generated differently"), "{error}");
        assert!(error.ends_with(&set_in(&named_file)), "{error}");
    }

    /// The command an error gives generates the crate it's about: with the
    /// file that configures it, which says its package unless it's beside it.
    #[test]
    fn a_crate_that_isnt_generated_is_refused_with_the_command_that_generates_it() {
        let temp = tempfile::tempdir().unwrap();
        let (app, shared) = app_and_shared(temp.path());
        let refused = |naming: &str| {
            std::fs::write(app.join(config::FILE_NAME), format!("{LINKED}\n{naming}")).unwrap();
            chain(plan(&app, &Overrides::default()).unwrap_err())
        };
        let shown = |path: &Path| plain(&absolute(path).unwrap()).display().to_string();

        let error = refused("");
        let run = format!("run `comline generation` in `{}`, or pass", shown(&shared));
        assert!(error.contains(&run), "{error}");

        let run = |file: &Path| format!("run `comline generation --config {}`, or pass", shown(file));
        let async_file = shared_async(&shared);
        let error = refused(
            "[generate.target.dependency.shared]\nconfig = \"../shared/comline.async.toml\"\n",
        );
        assert!(error.contains(&run(&async_file)), "{error}");
        assert!(!error.contains("at the top of"), "{error}");

        // Away from the package, saying which it is or not.
        let away = temp.path().join("elsewhere/comline.shared.toml");
        std::fs::create_dir_all(away.parent().unwrap()).unwrap();
        let naming_away =
            "[generate.target.dependency.shared]\nconfig = \"../elsewhere/comline.shared.toml\"\n";
        std::fs::write(&away, LINKED).unwrap();
        let error = refused(naming_away);
        let add = format!("add `package = \"../shared\"` at the top of `{}` and ", shown(&away));
        assert!(error.contains(&(add + &run(&away))), "{error}");

        // As the error says, and the command then finds the package.
        std::fs::write(&away, format!("package = \"../shared\"\n{LINKED}")).unwrap();
        let error = refused(naming_away);
        assert!(error.contains(&run(&away)), "{error}");
        assert!(!error.contains("at the top of"), "{error}");
        write(
            &generate_package(
                Located::file(&away).unwrap(),
                &Overrides::default(),
                &registry(per_schema),
                &mut Recorder::default(),
            )
            .unwrap(),
        );
        plan(&app, &Overrides::default()).unwrap();
    }

    /// Every file of `plan` written, and its removals made, as the CLI does.
    fn write(plan: &Plan) {
        for file in plan.files() {
            std::fs::create_dir_all(file.dest.parent().unwrap()).unwrap();
            std::fs::write(&file.dest, &file.contents).unwrap();
        }
        for dir in &plan.removed {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    const LINKED: &str =
        "[[generate.target]]\nlanguage = \"rust\"\nmode = \"lib\"\ndependencies = \"link\"\n";

    /// `shared`, generating a crate of its own, and `app` depending on it by
    /// path, both linking. Returns their directories.
    fn app_and_shared(dir: &Path) -> (PathBuf, PathBuf) {
        let (app, shared) = (dir.join("app"), dir.join("shared"));
        package(&shared, LINKED);
        std::fs::write(
            shared.join("config.idp"),
            CONFIG
                .replace("congregation app", "congregation shared")
                .replace("0001", "0002"),
        )
        .unwrap();
        package(&app, LINKED);
        std::fs::write(
            app.join("config.idp"),
            format!("{CONFIG}\ndependencies = {{\n    shared = {{ path = \"../shared\" }}\n}}\n"),
        )
        .unwrap();
        (app, shared)
    }

    fn plan(dir: &Path, overrides: &Overrides) -> Result<Plan> {
        generate_package(
            Located::find(dir).unwrap(),
            overrides,
            &registry(per_schema),
            &mut Recorder::default(),
        )
    }

    #[test]
    fn a_path_dependency_links_to_its_own_current_crate() {
        let temp = tempfile::tempdir().unwrap();
        let (app, shared) = app_and_shared(temp.path());
        // Not generated yet: refused, saying where to generate it.
        let error = plan(&app, &Overrides::default()).unwrap_err().to_string();
        assert!(error.contains("hasn't been generated"), "{error}");
        assert!(error.contains("--generate-deps"), "{error}");

        write(&plan(&shared, &Overrides::default()).unwrap());
        let linked = plan(&app, &Overrides::default()).unwrap();
        assert_eq!(linked.targets.len(), 1, "no copy of `shared` is planned");
        let link = &linked.targets[0].links[0];
        assert_eq!(link.name, "shared");
        assert_eq!(link.root, absolute(&shared.join("generated/rust")).unwrap());
        assert!(link.on_disk.is_some(), "checked against its record");

        // A file edited since: refused, naming it.
        let lib = shared.join("generated/rust/api.rs");
        std::fs::write(&lib, "// edited\n").unwrap();
        let error = plan(&app, &Overrides::default()).unwrap_err().to_string();
        assert!(
            error.contains("changed since it was generated: `api.rs`"),
            "{error}"
        );

        // With `--generate-deps` it's generated again, in place, with the rest.
        let overrides = Overrides {
            generate_dependencies: true,
            ..Overrides::default()
        };
        let regenerated = plan(&app, &overrides).unwrap();
        assert_eq!(regenerated.targets.len(), 2);
        assert!(regenerated.files().any(|f| f.dest == lib));
        write(&regenerated);

        // A schema changed since: out of date, naming it.
        std::fs::write(
            shared.join("src/api.ids"),
            "struct Point {\n    y: u32\n}\n",
        )
        .unwrap();
        let error = plan(&app, &Overrides::default()).unwrap_err().to_string();
        assert!(
            error.contains("out of date: its schemas `api` changed"),
            "{error}"
        );
    }

    /// [`per_schema`]'s files and a `names` file: the package's name and
    /// the package each dependency it links is found as.
    fn with_names(req: &GenerateRequest) -> eyre::Result<Vec<GeneratedFile>> {
        let mut names = format!("package {}\n", req.package.name);
        for (name, linked) in &req.linked {
            names += &format!("links {name} = {}\n", linked.package);
        }
        let mut files = per_schema(req)?;
        files.push(GeneratedFile {
            path: PathBuf::from("names"),
            contents: names,
        });
        Ok(files)
    }

    /// The `names` file [`with_names`] wrote into `root`, in `plan`.
    fn names(plan: &Plan, root: &Path) -> String {
        let dest = absolute(root).unwrap().join("names");
        let file = plan
            .files()
            .find(|f| f.dest == dest)
            .expect("a `names` file");
        String::from_utf8(file.contents.clone()).unwrap()
    }

    #[test]
    fn a_target_names_its_package_and_a_package_linking_it_finds_it_so() {
        let temp = tempfile::tempdir().unwrap();
        let (app, shared) = app_and_shared(temp.path());
        let renamed = format!("{LINKED}package_name = \"shared-async\"\n");
        std::fs::write(shared.join(config::FILE_NAME), &renamed).unwrap();
        let plan = |dir: &Path| {
            generate_package(
                Located::find(dir).unwrap(),
                &Overrides::default(),
                &registry(with_names),
                &mut Recorder::default(),
            )
            .unwrap()
        };

        let own = plan(&shared);
        assert_eq!(
            names(&own, &shared.join("generated/rust")),
            "package shared-async\n"
        );
        write(&own);
        let linking = plan(&app);
        assert_eq!(
            names(&linking, &app.join("generated/rust")),
            "package app\nlinks shared = shared-async\n"
        );

        // A crate of its own under `deps/` is named as the package links it.
        let code_mode = renamed.replace("mode = \"lib\"", "mode = \"code\"");
        std::fs::write(shared.join(config::FILE_NAME), code_mode).unwrap();
        let copied = plan(&app);
        assert_eq!(
            names(&copied, &app.join("generated/rust")),
            "package app\nlinks shared = shared\n"
        );
        assert_eq!(
            names(&copied, &app.join("generated/rust/deps/shared")),
            "package shared\n"
        );
    }

    /// Two targets of a dependency's that a package could link are two
    /// packages, and which one the package's code is generated against isn't
    /// the order they're written in: it's refused, naming both.
    #[test]
    fn a_dependency_with_two_targets_a_package_can_link_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let (app, shared) = app_and_shared(temp.path());
        let two = format!(
            "{LINKED}out = \"generated/one\"\npackage_name = \"shared-one\"\n\n\
             {LINKED}out = \"generated/two\"\npackage_name = \"shared-two\"\n"
        );
        std::fs::write(shared.join(config::FILE_NAME), &two).unwrap();
        let error = plan(&app, &Overrides::default()).unwrap_err().to_string();
        assert!(
            error.contains("dependency `shared` has 2 `rust` targets a package can link"),
            "{error}"
        );
        assert!(
            error.contains(
                "`shared-one` (at `generated/one/rust`), `shared-two` (at `generated/two/rust`)"
            ),
            "{error}"
        );
        assert!(error.contains("`[generate.target.dependency.shared]`"), "{error}");

        // Only the targets a package can link count: with the other in `code`
        // mode, the one left is linked (and, not generated yet, refused so).
        let one = two.replacen("mode = \"lib\"", "mode = \"code\"", 1);
        std::fs::write(shared.join(config::FILE_NAME), one).unwrap();
        let error = plan(&app, &Overrides::default()).unwrap_err().to_string();
        assert!(error.contains("hasn't been generated"), "{error}");
    }

    /// The error and each cause under it, as one line.
    fn chain(error: miette::Report) -> String {
        error.chain().map(ToString::to_string).collect::<Vec<_>>().join(": ")
    }

    /// `shared`'s `comline.async.toml`: another configuration of it,
    /// generating `shared-async` into `generated/async/`.
    fn shared_async(shared: &Path) -> PathBuf {
        let file = shared.join("comline.async.toml");
        std::fs::write(
            &file,
            format!("{LINKED}out = \"generated/async\"\npackage_name = \"shared-async\"\n"),
        )
        .unwrap();
        file
    }

    /// A package linking a dependency links it as the file its generation
    /// names for it configures it (`dependency.<name>.config`, or
    /// `--dependency-config`), and a path dependency as its own
    /// `comline.toml` does otherwise. Another file beside it is nothing to
    /// choose between: only a file the run names is read.
    #[test]
    fn a_dependency_is_linked_as_the_file_the_run_names_configures_it() {
        let temp = tempfile::tempdir().unwrap();
        let (app, shared) = app_and_shared(temp.path());
        let async_file = shared_async(&shared);
        write(
            &generate_package(
                Located::file(&async_file).unwrap(),
                &Overrides::default(),
                &registry(with_names),
                &mut Recorder::default(),
            )
            .unwrap(),
        );

        // Named by nothing: its own file's crate (not generated yet).
        let error = plan(&app, &Overrides::default()).unwrap_err().to_string();
        assert!(error.contains("hasn't been generated"), "{error}");

        let async_root = absolute(&shared.join("generated/async/rust")).unwrap();
        let generate = |overrides: &Overrides| {
            generate_package(
                Located::find(&app).unwrap(),
                overrides,
                &registry(with_names),
                &mut Recorder::default(),
            )
            .unwrap()
        };
        std::fs::write(
            app.join(config::FILE_NAME),
            format!(
                "{LINKED}\n[generate.target.dependency.shared]\nconfig = \"../shared/comline.async.toml\"\n"
            ),
        )
        .unwrap();
        let linked = generate(&Overrides::default());
        assert_eq!(linked.targets[0].links[0].root, async_root);
        assert_eq!(
            names(&linked, &app.join("generated/rust")),
            "package app\nlinks shared = shared-async\n"
        );

        std::fs::write(app.join(config::FILE_NAME), LINKED).unwrap();
        let named = async_file.to_string_lossy().into_owned();
        let flagged = generate(&Overrides {
            dependency_configs: vec![("shared", &named)],
            ..Overrides::default()
        });
        assert_eq!(flagged.targets[0].links[0].root, async_root);

        // `--generate-deps` generates its crate, from that file.
        std::fs::remove_dir_all(&async_root).unwrap();
        let regenerated = generate(&Overrides {
            dependency_configs: vec![("shared", &named)],
            generate_dependencies: true,
            ..Overrides::default()
        });
        assert!(regenerated.files().any(|f| f.dest == async_root.join("names")));
        assert_eq!(names(&regenerated, &async_root), "package shared-async\n");
    }

    /// A file configuring a dependency can be anywhere. It configures the
    /// package its `package` names, or with none, any it's named for unless
    /// it's beside a package of its own; and it's named for a dependency
    /// in the graph.
    #[test]
    fn a_file_configuring_a_dependency_is_anywhere_and_configures_it_only() {
        let temp = tempfile::tempdir().unwrap();
        let (app, _shared) = app_and_shared(temp.path());
        let elsewhere = temp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let b2 = elsewhere.join("comline.b2.toml");
        std::fs::write(
            &b2,
            format!(
                "package = \"../shared\"\n{LINKED}out = \"generated/b2\"\n\
                 package_name = \"shared-b2\"\n"
            ),
        )
        .unwrap();
        write(
            &generate_package(
                Located::file(&b2).unwrap(),
                &Overrides::default(),
                &registry(with_names),
                &mut Recorder::default(),
            )
            .unwrap(),
        );
        let naming = |dependency: &str, file: &str| {
            std::fs::write(
                app.join(config::FILE_NAME),
                format!("{LINKED}\n[generate.target.dependency.{dependency}]\nconfig = \"{file}\"\n"),
            )
            .unwrap();
            generate_package(
                Located::find(&app).unwrap(),
                &Overrides::default(),
                &registry(with_names),
                &mut Recorder::default(),
            )
        };

        let linked = naming("shared", "../elsewhere/comline.b2.toml").unwrap();
        assert_eq!(
            linked.targets[0].links[0].root,
            absolute(&elsewhere.join("generated/b2/rust")).unwrap()
        );

        // Naming no package, away from one: `shared`'s, once generated.
        std::fs::write(
            elsewhere.join("comline.bare.toml"),
            format!("{LINKED}out = \"generated/bare\"\n"),
        )
        .unwrap();
        let error = chain(naming("shared", "../elsewhere/comline.bare.toml").unwrap_err());
        assert!(error.contains("hasn't been generated"), "{error}");

        // Another package's, by `package` or by being beside it.
        std::fs::write(elsewhere.join("comline.other.toml"), format!("package = \"../app\"\n{LINKED}"))
            .unwrap();
        let error = chain(naming("shared", "../elsewhere/comline.other.toml").unwrap_err());
        assert!(error.contains("configures another package"), "{error}");
        std::fs::write(app.join("comline.mine.toml"), LINKED).unwrap();
        let error = chain(naming("shared", "comline.mine.toml").unwrap_err());
        assert!(error.contains("configures another package"), "{error}");

        let error = chain(naming("nope", "../elsewhere/comline.b2.toml").unwrap_err());
        assert!(
            error.contains("a configuration is named for `nope`, which isn't a dependency"),
            "{error}"
        );
    }

    /// `base`, `shared` depending on it, and `app` depending on both, by
    /// path, each generating a crate of its own: `base` reached two ways.
    /// `base` has another configuration, `comline.async.toml`.
    fn diamond(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let (app, shared) = app_and_shared(dir);
        let base = dir.join("base");
        package(&base, LINKED);
        let named = |name: &str, id: &str| {
            CONFIG
                .replace("congregation app", &format!("congregation {name}"))
                .replace("0001", id)
        };
        std::fs::write(base.join("config.idp"), named("base", "0003")).unwrap();
        std::fs::write(
            shared.join("config.idp"),
            format!(
                "{}\ndependencies = {{\n    base = {{ path = \"../base\" }}\n}}\n",
                named("shared", "0002")
            ),
        )
        .unwrap();
        std::fs::write(
            app.join("config.idp"),
            format!(
                "{CONFIG}\ndependencies = {{\n    shared = {{ path = \"../shared\" }}\n    \
                 base = {{ path = \"../base\" }}\n}}\n"
            ),
        )
        .unwrap();
        std::fs::write(
            base.join("comline.async.toml"),
            format!("{LINKED}out = \"generated/async\"\npackage_name = \"base-async\"\n"),
        )
        .unwrap();
        (app, shared, base)
    }

    /// A dependency's crate that's generated already links its own
    /// dependencies as its file configured them: a generation configuring
    /// one of them otherwise is refused before anything is linked, as the
    /// package would use two crates of it. Naming the same file, it goes on.
    #[test]
    fn an_existing_crate_of_a_dependency_links_as_the_run_does() {
        let temp = tempfile::tempdir().unwrap();
        let (app, shared, _base) = diamond(temp.path());
        std::fs::write(
            shared.join(config::FILE_NAME),
            format!("{LINKED}\n[generate.target.dependency.base]\nconfig = \"../base/comline.async.toml\"\n"),
        )
        .unwrap();
        let app_naming = |naming: &str| {
            std::fs::write(app.join(config::FILE_NAME), format!("{LINKED}\n{naming}")).unwrap();
            chain(plan(&app, &Overrides::default()).unwrap_err())
        };

        let error = app_naming("");
        assert!(
            error.contains("dependency `shared`'s crate links `base` configured by `"),
            "{error}"
        );
        assert!(
            error.contains("and this generation links it configured by its comline.toml"),
            "{error}"
        );

        let error = app_naming(
            "[generate.target.dependency.base]\nconfig = \"../base/comline.async.toml\"\n",
        );
        assert!(error.contains("hasn't been generated"), "{error}");
        assert!(!error.contains("crate links `base`"), "{error}");
    }

    #[test]
    fn a_copy_an_earlier_run_left_is_removed_when_unedited() {
        let temp = tempfile::tempdir().unwrap();
        let (app, shared) = app_and_shared(temp.path());
        // An earlier run linked `shared` as a copy under `deps/`.
        std::fs::write(shared.join(config::FILE_NAME), "").unwrap();
        let copied = plan(&app, &Overrides::default()).unwrap();
        let copy = absolute(&app.join("generated/rust/deps/shared")).unwrap();
        assert!(copied
            .targets
            .iter()
            .any(|t| t.root.as_ref() == Some(&copy)));
        write(&copied);

        // Now `shared` generates a crate of its own, and `app` links to it.
        std::fs::write(shared.join(config::FILE_NAME), LINKED).unwrap();
        write(&plan(&shared, &Overrides::default()).unwrap());
        let linked = plan(&app, &Overrides::default()).unwrap();
        assert_eq!(linked.removed, [copy.clone()]);

        // Edited, the copy is left, with a warning.
        std::fs::write(copy.join("api.rs"), "// mine\n").unwrap();
        let mut host = Recorder::default();
        let left = generate_package(
            Located::find(&app).unwrap(),
            &Overrides::default(),
            &registry(per_schema),
            &mut host,
        )
        .unwrap();
        assert!(left.removed.is_empty());
        assert!(
            host.events
                .iter()
                .any(|e| e.starts_with("warning") && e.contains("left from an earlier run")),
            "{:?}",
            host.events
        );
    }

    #[test]
    fn a_consumer_file_generates_its_package_into_its_own_tree() {
        let temp = tempfile::tempdir().unwrap();
        let (api, client) = (temp.path().join("api"), temp.path().join("client"));
        // The package's own file, which the consumer's doesn't read.
        package(&api, "[generate]\nout = \"theirs\"\n");
        std::fs::create_dir_all(&client).unwrap();
        std::fs::write(
            client.join(config::FILE_NAME),
            "package = \"../api\"\n\n[generate]\nout = \"src/generated\"\n",
        )
        .unwrap();

        let generated = plan(&client, &Overrides::default()).unwrap();
        let target = &generated.targets[0];
        assert_eq!(target.package, plain(&absolute(&api).unwrap()));
        assert_eq!(target.config, plain(&absolute(&client).unwrap()));
        let dests: Vec<_> = generated.files().map(|f| f.dest.clone()).collect();
        assert!(!dests.is_empty());
        for dest in &dests {
            assert!(
                dest.starts_with(client.join("src/generated")),
                "{}",
                dest.display()
            );
        }
    }

    #[test]
    fn a_consumer_file_in_a_dependencys_directory_is_not_its_own() {
        let temp = tempfile::tempdir().unwrap();
        let (app, shared) = app_and_shared(temp.path());
        // `shared/comline.toml` configures another package, for a consumer
        // living there: `shared` has no target of its own, so `app` gets a
        // copy of it under `deps/` rather than linking another's crate.
        let other = temp.path().join("other");
        package(&other, LINKED);
        std::fs::write(
            shared.join(config::FILE_NAME),
            format!("package = \"../other\"\n\n{LINKED}"),
        )
        .unwrap();

        let linked = plan(&app, &Overrides::default()).unwrap();
        let copy = absolute(&app.join("generated/rust/deps/shared")).unwrap();
        assert!(
            linked
                .targets
                .iter()
                .any(|t| t.root.as_ref() == Some(&copy)),
            "{:?}",
            linked.targets.iter().map(|t| &t.root).collect::<Vec<_>>()
        );
    }

    /// A package named `name` (its id ending in `id`) at `dir`, depending by
    /// path on each of `dependencies`, with `comline_toml`.
    fn named(dir: &Path, name: &str, id: &str, dependencies: &[(&str, &str)], comline_toml: &str) {
        package(dir, comline_toml);
        let mut config = CONFIG
            .replace("congregation app", &format!("congregation {name}"))
            .replace("0001", id);
        if !dependencies.is_empty() {
            let entries: String = dependencies
                .iter()
                .map(|(name, path)| format!("    {name} = {{ path = \"{path}\" }}\n"))
                .collect();
            config.push_str(&format!("\ndependencies = {{\n{entries}}}\n"));
        }
        std::fs::write(dir.join("config.idp"), config).unwrap();
    }

    /// Build the package at `dir`: its new version.
    fn build(dir: &Path) -> String {
        comline_core::package::build::build(dir)
            .unwrap()
            .current_version
    }

    /// `code` mode, linking, a directory per version.
    const VERSIONS_LINKED: &str = "[[generate.target]]\nlanguage = \"rust\"\n\
        dependencies = \"link\"\nlayout = \"{{package_version}}/{{namespace}}.{{ext}}\"\n";

    /// `app` built against `shared`, then both changed and built again.
    /// Returns `app`'s versions, old and new, and `shared`'s first.
    fn built_twice(dir: &Path, build_shared_first: bool) -> (PathBuf, [String; 2], Option<String>) {
        let (app, shared) = (dir.join("app"), dir.join("shared"));
        named(&shared, "shared", "0002", &[], "");
        named(
            &app,
            "app",
            "0001",
            &[("shared", "../shared")],
            VERSIONS_LINKED,
        );
        let shared_first = build_shared_first.then(|| build(&shared));
        let old = build(&app);
        std::fs::write(
            shared.join("src/api.ids"),
            "struct Point {\n    x: u32\n    y: u32\n}\n",
        )
        .unwrap();
        std::fs::write(
            app.join("src/other.ids"),
            "enum Other {\n    One\n    Two\n}\n",
        )
        .unwrap();
        build(&shared);
        let new = build(&app);
        assert_ne!(old, new);
        (app, [old, new], shared_first)
    }

    /// cli#192: each built version links the `shared` it was built against:
    /// the newest, the working tree's crate; the older, a copy of `shared` as
    /// its build then had it, named by what it generates.
    #[test]
    fn an_older_version_links_a_copy_of_its_dependency_as_it_was() {
        let temp = tempfile::tempdir().unwrap();
        let (app, versions, shared_first) = built_twice(temp.path(), true);
        let overrides = Overrides {
            package_versions: Some(VersionSpec::List(versions.to_vec())),
            ..Overrides::default()
        };
        let plan = plan(&app, &overrides).unwrap();

        let deps = absolute(&app.join("generated/rust/deps")).unwrap();
        let under_deps = |root: &PathBuf| root.strip_prefix(&deps).unwrap().display().to_string();
        let crates: Vec<String> = plan
            .targets
            .iter()
            .filter_map(|t| t.root.as_ref())
            .map(under_deps)
            .collect();
        assert_eq!(crates.len(), 2, "{crates:?}");
        assert!(crates.contains(&"shared".to_string()), "{crates:?}");
        let copy = crates
            .iter()
            .find(|c| c.starts_with("shared-"))
            .expect("a copy of `shared`");
        let copied = plan
            .targets
            .iter()
            .find(|t| t.root.as_ref() == Some(&deps.join(copy)))
            .unwrap();
        assert_eq!(
            Some(&copied.versions[0].package_version),
            shared_first.as_ref()
        );

        let target = plan.targets.iter().find(|t| t.package == app).unwrap();
        let mut links: Vec<(&str, String)> = target
            .links
            .iter()
            .map(|l| (l.name.as_str(), under_deps(&l.root)))
            .collect();
        links.sort();
        assert_eq!(
            links,
            [("shared", "shared".to_string()), ("shared", copy.clone())]
        );
    }

    /// An older version's dependency as no build of it has it can't be
    /// generated as it was: refused, saying what to do.
    #[test]
    fn an_older_version_whose_dependency_was_never_built_so_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let (app, versions, _) = built_twice(temp.path(), false);
        let overrides = Overrides {
            package_versions: Some(VersionSpec::List(versions.to_vec())),
            ..Overrides::default()
        };
        let error = plan(&app, &overrides).unwrap_err().to_string();
        assert!(
            error.contains(&format!(
                "version `{}` was built against a `shared` that no build in the history of",
                versions[0]
            )),
            "{error}"
        );
        assert!(error.contains("dependencies = \"inline\""), "{error}");
    }

    /// The plan of the built `versions` of `app`.
    fn plan_versions(app: &Path, versions: &[&String]) -> Result<Plan> {
        let versions = versions.iter().map(|v| v.to_string()).collect();
        let overrides = Overrides {
            package_versions: Some(VersionSpec::List(versions)),
            ..Overrides::default()
        };
        plan(app, &overrides)
    }

    /// A version from before the package had a dependency has nothing of it to
    /// link, and no say in how the crate the other versions link is generated.
    #[test]
    fn a_version_from_before_a_dependency_links_nothing_for_it() {
        let temp = tempfile::tempdir().unwrap();
        let (app, shared) = (temp.path().join("app"), temp.path().join("shared"));
        named(&shared, "shared", "0002", &[], "");
        // With a protocol, a wire mapping is part of how its crate is generated.
        let ping = "protocol Ping {\n    function ping() -> u32;\n}\n";
        std::fs::write(shared.join("src/api.ids"), ping).unwrap();
        named(&app, "app", "0001", &[], VERSIONS_LINKED);
        let before = build(&app);
        let dependencies = [("shared", "../shared")];
        named(&app, "app", "0001", &dependencies, VERSIONS_LINKED);
        let after = build(&app);
        assert_ne!(before, after);

        let alone = plan_versions(&app, &[&before]).unwrap();
        assert_eq!(alone.targets.len(), 1, "no crate of `shared`");
        assert!(alone.targets[0].links.is_empty());

        for versions in [[&before, &after], [&after, &before]] {
            let plan = plan_versions(&app, &versions).unwrap();
            let target = plan.targets.iter().find(|t| t.package == app).unwrap();
            assert_eq!(target.versions.len(), 2);
            let [link] = &target.links[..] else {
                panic!("one crate of `shared`")
            };
            let expects = link.expects.as_ref().unwrap();
            assert!(
                expects.parts.keys().any(|part| part.starts_with("wire")),
                "{expects:?}"
            );
        }
    }

    /// A dependency the package has dropped or renamed since is nowhere to be
    /// linked: a version whose code names it is refused. One that only
    /// declared it doesn't need it.
    #[test]
    fn a_version_using_a_dependency_the_package_dropped_is_refused() {
        let plan_with = |api: &str| {
            let temp = tempfile::tempdir().unwrap();
            let app = temp.path().join("app");
            named(&temp.path().join("shared"), "shared", "0002", &[], "");
            let dependencies = [("shared", "../shared")];
            named(&app, "app", "0001", &dependencies, VERSIONS_LINKED);
            std::fs::write(app.join("src/api.ids"), api).unwrap();
            let version = build(&app);
            let dependencies = [("common", "../shared")];
            named(&app, "app", "0001", &dependencies, VERSIONS_LINKED);
            plan_versions(&app, &[&version])
        };

        let used = "use shared::api::Point\n\nstruct Line {\n    to: Point\n}\n";
        let by_path = "struct Line {\n    points: shared::api::Point[max 9]\n}\n";
        for api in [used, by_path] {
            let error = plan_with(api).unwrap_err().to_string();
            let why = "was built against `shared`, which the package no longer has as a dependency";
            assert!(error.contains(why), "{error}");
            assert!(error.contains("dependencies = \"inline\""), "{error}");
        }
        // A type of its own that's called like the dependency isn't the
        // dependency.
        let unused = "struct shared {\n    x: u32\n}\n\nstruct Line {\n    to: shared\n}\n";
        assert_eq!(plan_with(unused).unwrap().targets.len(), 1);
    }

    /// [`per_schema`]'s files and a `hashes` file: the IR hash the code expects
    /// of each schema of a linked dependency.
    fn with_hashes(req: &GenerateRequest) -> eyre::Result<Vec<GeneratedFile>> {
        let mut hashes = String::new();
        for (namespace, units) in &req.schemas {
            if let Some(linked) = comline_codegen::linking::linked_namespace(req, namespace) {
                let hash = linked.ir_hash(units);
                hashes += &format!("{}::{} {hash:#018x}\n", linked.name, linked.namespace);
            }
        }
        let mut files = per_schema(req)?;
        files.push(GeneratedFile {
            path: PathBuf::from("hashes.rs"),
            contents: hashes,
        });
        Ok(files)
    }

    /// The file of `version` that ends in `path`.
    fn text<'v>(version: &'v PlannedVersion, path: &str) -> &'v str {
        let file = version.files.iter().find(|f| f.path.ends_with(path));
        std::str::from_utf8(&file.unwrap_or_else(|| panic!("no `{path}`")).contents).unwrap()
    }

    /// `app`, which depends on `shared` and on `base`, which it calls `units`;
    /// `shared` depends on it too, as `base`. `app` has `comline_toml`, the
    /// others `theirs`.
    fn app_calling_base_units(dir: &Path, comline_toml: &str, theirs: &str) -> PathBuf {
        let app = dir.join("app");
        named(&dir.join("base"), "base", "0003", &[], theirs);
        let shared = dir.join("shared");
        named(&shared, "shared", "0002", &[("base", "../base")], theirs);
        let line = "use base::api::Point\n\nstruct Line {\n    to: Point\n}\n";
        std::fs::write(shared.join("src/api.ids"), line).unwrap();
        let dependencies = [("shared", "../shared"), ("units", "../base")];
        named(&app, "app", "0001", &dependencies, comline_toml);
        app
    }

    /// A dependency's crate is known by the dependency's own compile. The
    /// package's copy of its schemas says `units::api::Point`, as the package
    /// calls `base`: hashed, it's no crate's of `shared`.
    #[test]
    fn a_dependency_is_linked_whatever_the_package_calls_its_dependencies() {
        let temp = tempfile::tempdir().unwrap();
        let app = app_calling_base_units(temp.path(), LINKED, LINKED);
        let generate = |dir: &Path| {
            generate_package(
                Located::find(dir).unwrap(),
                &Overrides::default(),
                &registry(with_hashes),
                &mut Recorder::default(),
            )
        };
        for package in ["base", "shared"] {
            write(&generate(&temp.path().join(package)).unwrap());
        }
        let plan = generate(&app).unwrap();

        let record = temp.path().join("shared/generated/rust").join(RECORD_FILE);
        let record = Record::from_toml(&std::fs::read_to_string(record).unwrap()).unwrap();
        let hashes = text(&plan.targets[0].versions[0], "hashes.rs");
        let expected = format!("shared::api {}\n", record.schemas["api"]);
        assert!(hashes.contains(&expected), "{hashes}");
    }

    /// The same for an older version, whose `shared` is looked for among the
    /// builds of `shared`.
    #[test]
    fn an_older_version_finds_a_dependency_whatever_it_calls_its_dependencies() {
        let temp = tempfile::tempdir().unwrap();
        let app = app_calling_base_units(temp.path(), VERSIONS_LINKED, "");
        let shared = temp.path().join("shared");
        build(&temp.path().join("base"));
        build(&shared);
        let old = build(&app);
        std::fs::write(shared.join("src/other.ids"), "enum Other {\n    Two\n}\n").unwrap();
        build(&shared);
        let new = build(&app);

        let overrides = Overrides {
            package_versions: Some(VersionSpec::List(vec![old, new])),
            ..Overrides::default()
        };
        let plan = generate_package(
            Located::find(&app).unwrap(),
            &overrides,
            &registry(with_hashes),
            &mut Recorder::default(),
        )
        .unwrap();

        // Each version's code expects the crate it links.
        let target = plan.targets.iter().find(|t| t.package == app).unwrap();
        let deps = absolute(&app.join("generated/rust/deps")).unwrap();
        let mut expected = Vec::new();
        for of in &plan.targets {
            let root = of
                .root
                .as_ref()
                .and_then(|root| root.strip_prefix(&deps).ok());
            let Some(name) = root.map(|root| root.display().to_string()) else {
                continue;
            };
            if name.starts_with("shared") {
                let record = Record::from_toml(text(&of.versions[0], RECORD_FILE)).unwrap();
                expected.push((name, format!("shared::other {}\n", record.schemas["other"])));
            }
        }
        expected.sort();
        assert_eq!(expected.len(), 2, "{expected:?}");
        assert_eq!(expected[0].0, "shared");
        let [old, new] = &target.versions[..] else {
            panic!("two versions")
        };
        assert!(
            text(old, "hashes.rs").contains(&expected[1].1),
            "{expected:?}"
        );
        assert!(
            text(new, "hashes.rs").contains(&expected[0].1),
            "{expected:?}"
        );
    }

    /// cli#190: one package reached from two directories is linked once when
    /// both generate the same crate, and refused when they don't.
    #[test]
    fn the_same_package_from_two_directories_is_linked_once_if_its_crate_is_the_same() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        named(&dir.join("shared"), "shared", "0002", &[], "");
        named(&dir.join("vendored"), "shared", "0002", &[], "");
        named(
            &dir.join("middle"),
            "middle",
            "0003",
            &[("shared", "../vendored")],
            "",
        );
        let app = dir.join("app");
        named(
            &app,
            "app",
            "0001",
            &[("middle", "../middle"), ("shared", "../shared")],
            LINKED,
        );

        let mut host = Recorder::default();
        let linked = generate_package(
            Located::find(&app).unwrap(),
            &Overrides::default(),
            &registry(per_schema),
            &mut host,
        )
        .unwrap();
        assert!(
            host.events
                .iter()
                .any(|e| e.starts_with("note") && e.contains("generate the same crate")),
            "{:?}",
            host.events
        );
        let shared = absolute(&app.join("generated/rust/deps/shared")).unwrap();
        assert_eq!(
            linked
                .targets
                .iter()
                .filter(|t| t.root.as_ref() == Some(&shared))
                .count(),
            1
        );

        std::fs::write(
            dir.join("vendored/src/extra.ids"),
            "enum Extra {\n    A\n}\n",
        )
        .unwrap();
        // Different content is a different package: core refuses the name
        // standing for both (core#296) before any crate is compared.
        let error = plan(&app, &Overrides::default()).unwrap_err().to_string();
        assert!(error.contains("two different packages are named `shared`"), "{error}");
    }

    /// A crate two dependency names reach is called by the first throughout.
    #[test]
    fn a_crate_two_names_reach_is_called_by_the_first() {
        let at = |path: &str| LinkedPackage {
            package: "shared".into(),
            source: PackageSource::Path(path.into()),
            alias: None,
            ir_hashes: BTreeMap::new(),
        };
        let mut linked = BTreeMap::from([
            ("common".to_string(), at("deps/shared")),
            ("other".to_string(), at("../elsewhere")),
            ("shared".to_string(), at("deps/shared")),
        ]);
        let notes = one_name_per_crate(&mut linked);
        assert_eq!(linked["common"].alias, None);
        assert_eq!(linked["other"].alias, None);
        assert_eq!(linked["shared"].alias.as_deref(), Some("common"));
        assert_eq!(
            notes,
            ["dependencies `common` and `shared` are the same package: the code calls both `common`"]
        );
    }

    /// core#345: inlined, `shared`'s import from its own dependency `base`
    /// is generated with it, as a module of its own; linked, `base` is
    /// `shared`'s crate's to carry.
    #[test]
    fn an_inlined_dependencys_own_dependency_is_generated_with_it() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        named(&dir.join("base"), "base", "0003", &[], "");
        std::fs::write(
            dir.join("base/src/units.ids"),
            "struct Coord {\n    v: u32\n}\n",
        )
        .unwrap();
        named(
            &dir.join("shared"),
            "shared",
            "0002",
            &[("base", "../base")],
            "",
        );
        std::fs::write(
            dir.join("shared/src/geo.ids"),
            "use base::units::Coord\n\nstruct Place {\n    c: Coord\n}\n",
        )
        .unwrap();
        let app = dir.join("app");
        named(&app, "app", "0001", &[("shared", "../shared")], "");

        let inlined = plan(&app, &Overrides::default()).unwrap();
        // (`\`-separated on Windows.)
        let schemas: BTreeSet<_> = inlined
            .files()
            .filter_map(|file| file.schema.as_ref().map(|schema| schema.replace('\\', "/")))
            .collect();
        assert!(schemas.contains("shared/geo"), "{schemas:?}");
        assert!(schemas.contains("base/units"), "{schemas:?}");

        // Linked: `base` is generated for `shared`'s crate, not `app`'s.
        for (dir, name, id, dependencies) in [
            (dir.join("base"), "base", "0003", vec![]),
            (dir.join("shared"), "shared", "0002", vec![("base", "../base")]),
            (app.clone(), "app", "0001", vec![("shared", "../shared")]),
        ] {
            named(&dir, name, id, &dependencies, LINKED);
            if name != "app" {
                write(&plan(&dir, &Overrides::default()).unwrap());
            }
        }
        let linked = plan(&app, &Overrides::default()).unwrap();
        let own: BTreeSet<_> = linked.targets[0]
            .versions
            .iter()
            .flat_map(|version| &version.files)
            .filter_map(|file| file.schema.clone())
            .collect();
        assert!(!own.iter().any(|schema| schema.starts_with("base")), "{own:?}");
    }
}

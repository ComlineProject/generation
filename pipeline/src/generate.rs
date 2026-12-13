//! Generating a package: from its directory to the files each of its targets
//! writes, its linked dependencies' crates among them.
//!
//! [`generate_package`] does everything but two things, which a [`Host`]
//! does: running an external generator (a program, sandboxed as the host
//! sees fit), and showing what happens. It writes nothing: it returns a
//! [`Plan`] of every file, and only once every target and every linked
//! crate has generated, so a failure leaves nothing half written.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use comline_codegen::config::{self, ComlineToml, Overrides};
use comline_codegen::docs::{self, Topic};
use comline_codegen::fingerprint::{self, Fingerprint, Record, RECORD_FILE};
use comline_codegen::protocol::{
    self, Description, FileOut, Generated, Provenance, Request, Response,
};
use comline_codegen::request::{self, Unmapped};
use comline_codegen::targets::{self, TargetError};
use comline_codegen::{checks, features, GenerateRequest, Mode, Registry, Resolved, Unresolved};
use comline_core::diagnostics::{Diagnostic, Severity};
use comline_core::package::build;
use comline_core::package::config::ir::context::ProjectContext;
use comline_core::schema::ir::compiler::settings::severity::resolve_diagnostic_overrides;
use comline_core::schema::ir::frozen::schema_ir_hash;
use comline_core::schema::ir::frozen::unit::FrozenUnit;
use comline_core::settings::effective::package_settings;
use comline_core::settings::SettingsSpans;
use miette::{miette, Result, WrapErr};

use crate::error::core_err;
use crate::history;
use crate::linking::{
    absolute, check_own_output, crate_overrides, drop_own_generators, plan_links, stale_copies,
    LinkedCrate, Linking, Links, DEPS_DIR,
};
use crate::versions::{expand_versions, facts_for, WorkingTree};

/// An external generator, as its host opened and described it.
pub struct Described {
    /// What messages call it: its file name.
    pub name: String,
    /// What it handles, already checked against this protocol version and
    /// IR format ([`protocol::check_description`]).
    pub description: Description,
}

/// What [`generate_package`] leaves to its caller.
pub trait Host {
    /// Open and describe the external generator at `path` (absolute), each
    /// call limited to `timeout`. Asked once per target that names it; a
    /// host keeps what it opened for [`Host::generate`].
    fn describe(&mut self, path: &Path, timeout: Duration) -> Result<Described>;

    /// The external generator at `path`'s answer to `request`, as it gave
    /// it: [`generate_package`] checks it whole.
    fn generate(
        &mut self,
        path: &Path,
        timeout: Duration,
        request: GenerateRequest,
    ) -> Result<Response>;

    /// Something to show.
    fn event(&mut self, event: Event);

    /// Whether to keep core's `tracing` output (an unpinned dependency,
    /// say) out while dependencies resolve for linking.
    fn quiet(&self) -> bool {
        false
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

/// The compiled working-tree schemas, by their canonical namespace (`a::b`,
/// as the IR and the facts have it).
pub fn live_schemas(context: &ProjectContext) -> Vec<(String, Vec<FrozenUnit>)> {
    context
        .schema_contexts
        .iter()
        .filter_map(|sc| {
            let sc = sc.borrow();
            let units = sc.frozen_schema.borrow().clone()?;
            Some((sc.namespace_joined(), units))
        })
        .collect()
}

/// Which package each working-tree schema came from, as the compile stamped
/// it, by the same namespace.
pub fn live_provenance(context: &ProjectContext) -> BTreeMap<String, Provenance> {
    context
        .schema_contexts
        .iter()
        .map(|sc| {
            let sc = sc.borrow();
            (sc.namespace_joined(), sc.provenance.clone().into())
        })
        .collect()
}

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

/// Generate the package at `work_dir`, as `comline.toml` and `overrides`
/// say, with the built-in generators in `registry`: every file each target
/// writes, nothing written yet.
pub fn generate_package(
    work_dir: &Path,
    overrides: &Overrides,
    registry: &Registry,
    host: &mut dyn Host,
) -> Result<Plan> {
    let mut plan = Plan::default();
    generate_into(work_dir, overrides, registry, host, None, &mut plan)?;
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
        } in &target.links
        {
            let Some(expects) = expects else {
                continue;
            };
            let planned = plan.targets.iter().find(|t| t.root.as_ref() == Some(root));
            let (theirs, generated) = match (planned, on_disk) {
                (Some(linked), _) => match linked.fingerprint() {
                    Some(theirs) => (theirs, "would be generated"),
                    None => continue,
                },
                (None, Some(theirs)) => (theirs, "was generated"),
                (None, None) => continue,
            };
            let differences = expects.differences(theirs);
            if !differences.is_empty() {
                let dependency_dir = planned.map_or(root, |linked| &linked.package);
                return Err(miette!(
                    "the `{}` target at `{}` and the crate of its dependency `{name}` at `{}` {generated} \
                     differently: {}. Linked crates share types, so these must be the same in both - \
                     set them alike in `{}`'s {}",
                    target.language,
                    target.package.display(),
                    root.display(),
                    differences.join("; "),
                    dependency_dir.display(),
                    config::FILE_NAME,
                ));
            }
        }
    }
    Ok(())
}

/// Which generator a target runs.
enum Source {
    Builtin(Resolved),
    External {
        path: PathBuf,
        timeout: Duration,
        name: String,
    },
}

/// [`generate_package`], adding to `plan`. `linking` is where the crates of a
/// package's linked dependencies go, when this package is one of them: its
/// own go beside it, each package once.
fn generate_into(
    work_dir: &Path,
    overrides: &Overrides,
    registry: &Registry,
    host: &mut dyn Host,
    mut linking: Option<&mut Linking>,
    plan: &mut Plan,
) -> Result<()> {
    history::ensure_readable(work_dir)?;
    host.event(Event::Package(work_dir.to_path_buf()));

    let mut cfg = ComlineToml::load(work_dir)?;

    host.event(Event::Compiling);
    let context = build::compile_package(work_dir);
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
            let described = host.describe(&work_dir.join(generator), timeout)?;
            t.language = protocol::only_language(&described.name, &described.description)
                .map_err(|e| miette!("{e}"))?;
        }
    }

    let mut resolved_targets = config::resolve(&cfg, &declared, work_dir, overrides)?;
    if let Some(linking) = &linking {
        for t in &mut resolved_targets {
            t.generator = linking.generator.clone();
            t.timeout = linking.timeout;
        }
    }

    for t in &resolved_targets {
        let mode = t.mode;
        for ignored in t.ignored_settings() {
            host.event(Event::Warning(ignored));
        }

        let (source, ext, connections_doc) = match &t.generator {
            Some(path) => {
                let described = host.describe(path, t.timeout)?;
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

                let ext = info.ext.clone();

                // The page the generator itself names for its connections.
                let connections_doc = info.doc(Topic::Connections).map(str::to_owned);
                let source = Source::External {
                    path: path.clone(),
                    timeout: t.timeout,
                    name: described.name,
                };
                (source, ext, connections_doc)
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
                     help: this build of comline has no {} generator. Install one that \
                     does, or narrow the set in {}:\n      \
                     [generate]\n      only = [...]",
                            t.language,
                            t.lang_version,
                            t.language,
                            config::FILE_NAME,
                        ))
                    }
                    Err(e) => return Err(miette!("target `{}`: {e}", t.language)),
                };
                if let Some(diagnostic) = targets::unverified(&t.language, &resolved) {
                    match with_settings(&context, diagnostic) {
                        Ok(Some(warning)) => host.event(Event::Warning(warning)),
                        Ok(None) => {}
                        Err(error) => return Err(miette!("target `{}`: {error}", t.language)),
                    }
                }
                let ext = resolved.generator.ext.to_string();
                let connections_doc =
                    docs::link(resolved.generator.docs, Topic::Connections).map(str::to_owned);
                (Source::Builtin(resolved), ext, connections_doc)
            }
        };

        let live = WorkingTree {
            schemas: &live_schemas,
            dependencies: &live_dependencies,
            provenance: &live_provenance,
            config: config_units,
        };
        let versions = expand_versions(&t.versions, work_dir, &live)?;
        t.check_version_count(
            versions.len(),
            versions.iter().any(|v| !v.dependencies.is_empty()),
        )?;

        // Each dependency linked as its own package (`dependencies = "link"`):
        // the ones `comline.toml` points at, and the ones generated here.
        // Those are generated once this target's own output is.
        let mut own_linking = None;
        let linking_here: Option<&mut Linking> = match (t.link_dependencies, linking.as_deref_mut())
        {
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
        let Links {
            linked,
            to_generate,
            own,
            warnings,
        } = match &linking_here {
            Some(linking) => {
                // A path in a manifest is from the crate's root; in `code`
                // mode, the note's is from `comline.toml`'s directory.
                let from = absolute(&match mode {
                    Mode::Lib => t.lib_root(),
                    Mode::Code => work_dir.to_path_buf(),
                })?;
                let plan_links = || plan_links(work_dir, &context, t, &from, &linking.dir);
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
                             `{}`, which isn't run from a dependency (cli#191): run `comline generation` \
                             in `{}`",
                            own.name,
                            own.root.display(),
                            generator.display(),
                            own.dir.display(),
                        ));
                    }
                    host.event(Event::Note(format!(
                        "dependency `{}`'s crate at `{}` {why}: generating it there (`--generate-deps`)",
                        own.name,
                        own.root.display()
                    )));
                    to_regenerate.push(own.dir.clone());
                    own_links.push((own, None));
                }
                Err(why) => {
                    return Err(miette!(
                        "dependency `{}`'s crate at `{}` {why}: run `comline generation` in `{}`, \
                         or pass `--generate-deps`",
                        own.name,
                        own.root.display(),
                        own.dir.display(),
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

        let mut planned = PlannedTarget {
            package: work_dir.to_path_buf(),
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
                    .map(|krate| PlannedLink {
                        name: krate.name.clone(),
                        root: linking.dir.join(&krate.package),
                        expects: None,
                        on_disk: None,
                    })
                    .chain(own_links.into_iter().map(|(own, on_disk)| PlannedLink {
                        name: own.name,
                        root: own.root,
                        expects: None,
                        on_disk,
                    }))
                    .collect(),
                None => vec![],
            },
        };
        for gv in &versions {
            let package = gv.package(&context.config.name.value, &declared_wire);
            // The type each wire profile the package uses maps to in this
            // language: comline.toml's mapping, else the declaring package's
            // suggestion. One left with neither is refused here, by name.
            let mut request = match request::request(&package, t, linked.clone()) {
                Ok(request) => request,
                Err(Unmapped { request, error }) => {
                    // A built-in generator's support table is what says why it
                    // can't take this package (TypeScript has no MessagePack
                    // codec, and a tracking link for it); a wire profile it has
                    // no mapping for is that same fact, so the table's refusal
                    // comes first, worded as the generator's own.
                    if let Source::Builtin(resolved) = &source {
                        let options = features::Options::of(&request);
                        if let Some(refusal) =
                            targets::unsupported(&t.language, resolved, &request.schemas, &options)
                        {
                            return Err(miette!("`{}` generator: {refusal}", t.language));
                        }
                    }
                    return Err(miette!("target `{}`: {error}", t.language));
                }
            };
            // Wire numbers and the rest of `comline.handshake@2`'s facts, from the
            // package's history: only for a package that needs them.
            request.facts = facts_for(work_dir, &context, &request, &gv.facts)
                .map_err(|e| miette!("target `{}`: {e}", t.language))?;
            // What there is to know about this target before it generates:
            // what its generator ignores (a built-in one's table is the only
            // one known here), an `async` that does nothing, and the
            // package's connection.
            let resolved = match &source {
                Source::Builtin(resolved) => Some(resolved),
                Source::External { .. } => None,
            };
            for diagnostic in checks::generation(&request, resolved, connections_doc.as_deref()) {
                report(host, &t.language, &diagnostic)?;
            }
            // The wire mappings each linked crate's protocols use, from this
            // request: what the target expects of it beside its own options.
            let linked_wire: Vec<_> = planned
                .links
                .iter()
                .map(|link| fingerprint::linked_wire(&request, &link.name))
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
            let (who, response) = match &source {
                Source::Builtin(_) => {
                    let bytes = protocol::encode(&Request::generate(request))
                        .map_err(|e| miette!("{e}"))?;
                    (
                        format!("`{}` generator", t.language),
                        protocol::respond(registry, &bytes),
                    )
                }
                Source::External {
                    path,
                    timeout,
                    name,
                } => {
                    let response = host.generate(path, *timeout, request)?;
                    (format!("generator `{name}`"), response)
                }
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
                link.expects = fingerprint.as_ref().map(|own| own.with_wire(wire));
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
                            t.dest_for(&namespace, &ext, &spec_version, &gv.package_version)?;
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

        if let Some(linking) = linking_here {
            for dependency in to_generate {
                generate_linked(registry, host, linking, dependency, &t.language, plan)?;
            }
        }
        for dir in to_regenerate {
            let overrides = Overrides {
                target: Some(&t.language),
                ..Overrides::default()
            };
            generate_into(&dir, &overrides, registry, host, None, plan)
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
    plan: &mut Plan,
) -> Result<()> {
    let Some(out) = linking.claim(&krate)? else {
        return Ok(());
    };
    let overrides = crate_overrides(language, &out);
    generate_into(
        &krate.source,
        &overrides,
        registry,
        host,
        Some(linking),
        plan,
    )
    .wrap_err_with(|| format!("generating the crate of dependency `{}`", krate.name))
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

#[cfg(test)]
mod tests {
    use super::*;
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
        generated: Vec<PathBuf>,
    }

    impl Host for Recorder {
        fn describe(&mut self, path: &Path, _: Duration) -> Result<Described> {
            let registry = registry(per_schema);
            Ok(Described {
                name: path.file_name().unwrap().to_string_lossy().into_owned(),
                description: protocol::describe(&registry),
            })
        }

        fn generate(&mut self, path: &Path, _: Duration, _: GenerateRequest) -> Result<Response> {
            self.generated.push(path.to_path_buf());
            Ok(Response::Generate(Generated {
                files: vec![FileOut {
                    path: "external.rs".into(),
                    contents: b"// external\n".to_vec(),
                }],
                diagnostics: vec!["a note from it".into()],
                fingerprint: None,
            }))
        }

        fn event(&mut self, event: Event) {
            self.events.push(match event {
                Event::Package(dir) => format!("package {}", dir.display()),
                Event::Compiling => "compiling".into(),
                Event::Compiled => "compiled".into(),
                Event::Warning(w) => format!("warning {w}"),
                Event::Note(n) => format!("note {n}"),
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
            &app,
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

        let plan =
            generate_package(&app, &Overrides::default(), &Registry::new(), &mut host).unwrap();

        assert_eq!(host.generated, [app.join("gen")]);
        let files: Vec<_> = plan.files().map(|f| f.dest.clone()).collect();
        assert_eq!(files, [app.join("generated/rust/external.rs")]);
        assert!(
            host.events
                .contains(&"warning generator `gen`: a note from it".to_string()),
            "{:?}",
            host.events
        );
    }

    #[test]
    fn a_generator_that_fails_leaves_no_plan() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        package(&app, "");

        let error = generate_package(
            &app,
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
            &app,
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
            dir,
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
            &app,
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
}

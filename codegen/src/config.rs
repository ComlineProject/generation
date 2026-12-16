//! `comline.toml` — the consumer-owned code-generation config.
//!
//! `config.idp` (the congregation) declares *what* a package can be generated as
//! (`code_generation.languages`); it is frozen into the package and must not
//! carry output paths. `comline.toml` is the other half: it belongs to whoever
//! *consumes* the package and says where generated code lands, in what layout,
//! and in what form. It is plain committed source — never frozen, never in CAS.
//!
//! Field precedence, lowest to highest: built-in defaults → `[generate]` →
//! `[[generate.target]]` → `COMLINE_GENERATE_*` env → CLI flags.
//!
//! The types here are the one definition of the file: the CLI parses and
//! resolves with them, and [`json_schema`] derives the JSON Schema editors
//! validate it with (`schemas/comline-toml.json`, checked against these types
//! by a test). A new key goes here, with a doc comment - that comment is the
//! description an editor shows.
//!
//! A target's `layout` is rendered here too ([`ResolvedTarget::dest_for`]):
//! it takes `{{variable}}` placeholders and nothing else, so it needs no
//! template engine and works wherever this crate does.

use std::path::{Path, PathBuf};

use crate::validation::ValidateOnDecode;
use crate::versions::LangVersion;
use crate::Mode;
use comline_core::schema::idl::annotations;
use miette::{miette, IntoDiagnostic, Result, WrapErr};
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::Deserialize;

/// File looked for in the project directory.
pub const FILE_NAME: &str = "comline.toml";

/// Default output root, relative to `comline.toml`.
pub const DEFAULT_OUT: &str = "generated";
/// Default on-disk layout under a target's root.
pub const DEFAULT_LAYOUT: &str = "{{language}}/{{namespace}}.{{ext}}";
/// Default emit form. `"code"` and `"lib"` are implemented; `"dylib"` is not.
pub const DEFAULT_MODE: &str = "code";
/// The emit forms `mode` accepts.
pub const MODES: [&str; 2] = ["code", "lib"];
/// How dependencies are generated when nothing says: inlined.
pub const DEFAULT_DEPENDENCIES: &str = "inline";
/// The ways `dependencies` takes: inlined into the package's own output, or
/// each linked as its own package.
pub const DEPENDENCIES: [&str; 2] = ["inline", "link"];
/// The wall-time limit for each call to an external `generator`, when its
/// target sets no `timeout`.
pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Where the JSON Schema for `comline.toml` is published. Versioned by the
/// file's compatibility line: `0.x` until the 1.0 announcement.
pub const SCHEMA_ID: &str = "https://comlineproject.github.io/docs/schemas/comline-toml/0.x.json";

/// Whether `std` is referenced as its own package rather than inlined, when
/// nothing says either way.
///
/// It follows the mode, because the two modes differ in whether there is
/// anywhere to put the dependency. `lib` writes the package manifest, so the
/// generator adds `comline_std` to it and the crate links one shared std.
/// `code` emits loose source files with no manifest to add anything to - all
/// a generator can do there is leave a comment naming the dependency line to
/// write by hand, so inlining stays the honest default.
///
/// Except when it links its dependencies (`link`): their crates are `lib`
/// crates, referencing `comline_std`, and the package shares their types,
/// `std`'s among them, so it references it too. Its files name each linked
/// crate in a comment already; `comline_std` is one more.
fn default_external_std(mode: Mode, link: bool) -> bool {
    mode == Mode::Lib || link
}

/// Which package versions to generate bindings for.
///
/// TOML: `package_versions = "latest"` (default) | `"all"` | `"0.3.0"` |
/// `["0.3.0", "0.4.0"]`. `latest` is the working tree; anything else reads
/// committed versions from the CAS chain: `all` every release, a list any
/// version named, a build (`0.3.0-dev.2`) included.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum VersionSpec {
    /// The working tree (no CAS read).
    #[default]
    Latest,
    /// Every committed version in the chain.
    All,
    /// Specific committed versions (each a version string or commit hash).
    List(Vec<String>),
}

impl JsonSchema for VersionSpec {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "VersionSpec".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "Which package versions to generate bindings for: `latest` (the \
                working tree, the default), `all` (every committed version), or one version \
                or a list of them, each a version string or commit hash.",
            "anyOf": [
                { "type": "string", "examples": ["latest", "all", "0.3.0"] },
                { "type": "array", "items": { "type": "string" } }
            ]
        })
    }
}

impl<'de> Deserialize<'de> for VersionSpec {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            One(String),
            Many(Vec<String>),
        }
        Ok(match Raw::deserialize(d)? {
            Raw::One(s) if s.eq_ignore_ascii_case("latest") => VersionSpec::Latest,
            Raw::One(s) if s.eq_ignore_ascii_case("all") => VersionSpec::All,
            Raw::One(s) => VersionSpec::List(vec![s]),
            Raw::Many(v) => VersionSpec::List(v),
        })
    }
}

/// `comline.toml`: where `comline generation` writes code, and how. Which
/// languages are generated comes from `config.idp`'s
/// `code_generation.languages`; this file says where each one lands.
// An absent file parses as `Self::default`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ComlineToml {
    /// The package this file configures: its directory, relative to this
    /// file. Unset, it's the directory this file is in. A file that names
    /// another package belongs to a consumer of it, and keeps its own
    /// settings in its own tree (docs#217).
    pub package: Option<PackageRef>,
    /// Code-generation settings: defaults shared by every target, and
    /// `[[generate.target]]` blocks configuring one language each.
    #[serde(default)]
    pub generate: Generate,
    /// Documentation settings: where `comline doc` writes, in what format,
    /// with which renderer.
    #[serde(default)]
    pub doc: Doc,
    /// The package's other configurations, by name: `[variants] async =
    /// "comline.async.toml"`, each a file configuring this same package,
    /// relative to this one. This file is the `default` variant. A package
    /// linking this one is generated against the variant its generation
    /// chooses (`[generate.variants]`), else `default`. Read in the
    /// package's own file only.
    #[serde(default)]
    pub variants: std::collections::BTreeMap<String, String>,
}

/// Where the package a `comline.toml` configures is: `package = "../api"`,
/// `package = { path = "../api" }`, or a commit of a git repository holding
/// it at its root, `package = { git = "<uri>", commit = "<sha>" }`. A
/// registry source will be added to the table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum PackageRef {
    /// Its directory, relative to `comline.toml`.
    Path(String),
    Table(PackageTable),
}

/// `package = { ... }`: `path`, or `git` with `commit`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackageTable {
    /// Its directory, relative to `comline.toml`.
    #[serde(default)]
    pub path: Option<String>,
    /// A git repository holding the package at its root, fetched into the
    /// shared cache at `commit`.
    #[serde(default)]
    pub git: Option<String>,
    /// The commit of `git`: its full SHA.
    #[serde(default)]
    pub commit: Option<String>,
}

/// Where a [`PackageRef`] says the package is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageSource<'a> {
    /// A directory, relative to `comline.toml`.
    Path(&'a str),
    /// A commit of a git repository.
    Git { uri: &'a str, commit: &'a str },
}

impl PackageRef {
    /// Where it says the package is, or why the table doesn't say.
    pub fn source(&self) -> std::result::Result<PackageSource<'_>, String> {
        match self {
            PackageRef::Path(path) => Ok(PackageSource::Path(path)),
            PackageRef::Table(PackageTable { path: Some(path), git: None, commit: None }) => {
                Ok(PackageSource::Path(path))
            }
            PackageRef::Table(PackageTable { path: None, git: Some(uri), commit: Some(commit) }) => {
                Ok(PackageSource::Git { uri, commit })
            }
            PackageRef::Table(PackageTable { path: None, git: Some(_), commit: None }) => {
                Err("`package`'s `git` needs the `commit` to use".to_string())
            }
            PackageRef::Table(PackageTable { path: None, git: None, commit: Some(_) }) => {
                Err("`package`'s `commit` is a commit of a `git` repository, which isn't given".to_string())
            }
            PackageRef::Table(PackageTable { path: None, git: None, commit: None }) => {
                Err("`package` takes `path`, or `git` with `commit`".to_string())
            }
            PackageRef::Table(PackageTable { path: Some(_), .. }) => {
                Err("`package` is a `path` or a `git` repository, not both".to_string())
            }
        }
    }

    /// The path as written, for a directory.
    pub fn path(&self) -> Option<&str> {
        match self.source() {
            Ok(PackageSource::Path(path)) => Some(path),
            _ => None,
        }
    }
}

/// Default output root for `comline doc`, relative to `comline.toml`.
pub const DEFAULT_DOC_OUT: &str = "docs/api";
/// Default `comline doc` formats.
pub const DEFAULT_DOC_FORMATS: &[&str] = &["markdown"];

/// The `[doc]` table: `comline doc`'s settings. Each key has a flag that
/// overrides it.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Doc {
    /// Output directory, relative to `comline.toml`. Default `docs/api`.
    /// `--out` overrides it.
    #[schemars(extend("default" = DEFAULT_DOC_OUT))]
    pub out: Option<String>,
    /// What to write, each into `<out>/<format>/` in one run: `markdown`
    /// (pages, from the official renderer or `renderer`), `html` (a static
    /// site, from the official HTML renderer or `renderer`), `json` (the
    /// documentation model itself, `model.json`), or another renderer id
    /// `renderer` offers. Default `["markdown"]`. `--format` overrides it.
    #[schemars(extend("default" = DEFAULT_DOC_FORMATS, "examples" = [["html", "markdown", "json"]]))]
    pub formats: Option<Vec<String>>,
    /// Which versions to document. Default `"all"`: every release, every
    /// dev build and the unreleased working state. A table trims the list:
    /// `{ last = 5 }` keeps the newest five, `{ since = "0.3.0" }` keeps that
    /// version and newer, `{ releases_only = true }` keeps releases alone
    /// (no dev builds, no unreleased state); they combine. `--version`
    /// documents one version instead.
    #[schemars(extend("default" = "all"))]
    pub versions: Option<DocVersions>,
    /// A renderer outside this binary: a path to a `.wasm` (run sandboxed
    /// under wasmtime) or to an executable, relative to `comline.toml`'s
    /// directory, run exactly like an external `generator`. Unset, the
    /// built-in renderer for `format` is used.
    pub renderer: Option<String>,
    /// The wall-time limit for each call to `renderer`, in seconds.
    /// Default 60.
    #[schemars(range(min = 1))]
    pub timeout: Option<u64>,
    /// Where each dependency's documentation lives, by the name the package
    /// gives the dependency (or `std`): `links = { std = "https://..." }`. A
    /// type from a dependency listed here links into its docs; one that
    /// isn't links to the pages renderers write for it under `deps/`.
    pub links: std::collections::BTreeMap<String, String>,
    /// Add a changelog from this built version (a version or commit hash) to
    /// the documented one. `--changelog-from` overrides it.
    pub changelog_from: Option<String>,
}

/// `[doc] versions`: every version, or a trimmed list.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum DocVersions {
    /// `"all"`: every release, dev build and the unreleased state.
    All(AllVersions),
    /// A trimmed list.
    Select(DocVersionSelect),
}

/// The keyword `"all"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
pub enum AllVersions {
    #[serde(rename = "all")]
    All,
}

/// `[doc] versions` as a table: each key trims the list, and they combine
/// (`releases_only` first, then `since`, then `last`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DocVersionSelect {
    /// Keep the newest N (the unreleased state counts as one).
    #[schemars(range(min = 1))]
    pub last: Option<usize>,
    /// Keep this built version (a version string) and every newer one.
    pub since: Option<String>,
    /// Keep releases only: no dev builds and no unreleased state.
    pub releases_only: bool,
}

/// The `[generate]` table.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Generate {
    /// Narrow generation to these languages, out of the ones `config.idp`
    /// declares. Empty (the default) means every declared language.
    ///
    /// The consumer's half of the split: `config.idp` says which languages
    /// the *package* is for, and this says which of them *this checkout*
    /// wants built. A name the congregation doesn't declare is an error
    /// rather than a silent no-op, so a typo here can't quietly stop
    /// generating something.
    pub only: Vec<String>,
    /// Output root, relative to `comline.toml`, shared by every target unless
    /// overridden. Default `generated`.
    #[schemars(extend("default" = DEFAULT_OUT))]
    pub out: Option<String>,
    /// Where each file lands under the output root, as a template over
    /// `{{language}}`, `{{namespace}}`, `{{ext}}`, `{{lang_version}}`,
    /// `{{spec_version}}` and `{{package_version}}`. Shared by every target
    /// unless overridden. Has no effect in `lib` mode.
    #[schemars(extend("default" = DEFAULT_LAYOUT))]
    pub layout: Option<String>,
    /// Emit form shared by every target unless overridden: `code` (loose
    /// source files, the default) or `lib` (a buildable package).
    #[schemars(schema_with = "mode_schema", extend("default" = DEFAULT_MODE))]
    pub mode: Option<String>,
    /// Version selection shared by every target unless overridden.
    pub package_versions: Option<VersionSpec>,
    /// Moved to config.idp's `wire = { envelope = "..." }`: the envelope is part
    /// of the schema, which both ends must agree on. Read only to say so, and
    /// left out of the JSON Schema, so an editor flags it.
    #[schemars(skip)]
    pub default_envelope: Option<String>,
    /// `true`: reference `comline_std` as its own package instead of inlining
    /// it, shared by every target unless overridden. Only a generator that
    /// knows how (today, Rust's) acts on it. Defaults on in `lib` mode, off in
    /// `code` mode.
    pub external_std: Option<bool>,
    /// How the package's dependencies are generated: `inline` (the default:
    /// their schemas become modules of the package's own output) or `link`
    /// (each is its own package, which the output depends on: generated
    /// under `deps/<package>/` next to it, unless the target's
    /// `dependency.<name>` names one). Shared by every target unless
    /// overridden. Only a generator that knows how (today, Rust's) links.
    #[schemars(schema_with = "dependencies_schema", extend("default" = DEFAULT_DEPENDENCIES))]
    pub dependencies: Option<String>,
    /// Whether decoding a value runs its `@validators` checks: `collect`
    /// (the default: fail with every failure) or `first` (fail with the
    /// first). Not running them is a give-up that carries its reason:
    /// `{ off = "why" }`. Shared by every target unless overridden.
    #[schemars(schema_with = "validate_on_decode_schema", extend("default" = "collect"))]
    pub validate_on_decode: Option<ValidateOnDecodeSetting>,
    /// `true`: protocols on a connection get async handlers and senders
    /// (Rust's `AsyncConnection`), shared by every target unless overridden.
    /// A generator whose output is async anyway ignores it. Default `false`.
    #[serde(rename = "async")]
    #[schemars(extend("default" = false))]
    pub async_api: Option<bool>,
    /// Which type implements each wire entry (format, envelope, handshake) in
    /// the generated code, by wire entry name:
    /// `wire = { "com.acme.lines@1" = "acme::LinesEnvelope" }`, or with
    /// the package it comes from, `{ type = "...", package = "...", version
    /// = "..." }`. Overrides the declaring package's suggested mapping, and
    /// maps a wire entry that has none. A target's own `wire` override
    /// these, name by name.
    pub wire: WireMap,
    /// `[[generate.target]]` blocks.
    #[serde(rename = "target")]
    pub targets: Vec<Target>,
    /// Which variant of each dependency is linked, by the name config.idp
    /// gives it: one its own file declares under `[variants]`
    /// (`[generate.variants] shared = "async"`), or a file configuring it,
    /// wherever it is, relative to this one (`shared =
    /// "../elsewhere/comline.async.toml"`): a value ending in `.toml`. One
    /// per generation, across the dependency graph: every package linking
    /// `shared` links that configuration, and one that chooses differently
    /// for its own dependencies is refused. A dependency declaring variants
    /// needs one chosen; one without is linked as its own `comline.toml`.
    pub variants: std::collections::BTreeMap<String, String>,
}

/// `wire = { ... }`, by wire entry name as written.
pub type WireMap = std::collections::BTreeMap<String, WireEntry>;

/// One entry of `wire`: the type alone, or with its package.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum WireEntry {
    /// The type implementing the wire entry, e.g. `"acme::LinesEnvelope"`.
    Type(String),
    /// The type and the package it comes from, e.g.
    /// `{ type = "LinesEnvelope", package = "acme-wire", version = "^0.2" }`.
    Full(WireTable),
}

/// The table form of an `wire` entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WireTable {
    /// The type implementing the wire entry, as the generated code names it.
    #[serde(rename = "type")]
    pub ty: String,
    /// The package the type comes from.
    pub package: Option<String>,
    /// The version requirement on that package.
    pub version: Option<String>,
}

impl WireEntry {
    pub fn mapping(&self) -> crate::protocol::WireMapping {
        match self {
            WireEntry::Type(ty) => crate::protocol::WireMapping {
                type_path: ty.clone(),
                ..Default::default()
            },
            WireEntry::Full(t) => crate::protocol::WireMapping {
                type_path: t.ty.clone(),
                package: t.package.clone(),
                version: t.version.clone(),
                ..Default::default()
            },
        }
    }
}

/// `[generate]`'s `wire` with a target's over them, by canonical
/// name, so `jsonrpc@1` in one and `json-rpc` in the other are the same
/// entry and the target's wins.
fn merge_wire(
    section: &WireMap,
    target: &WireMap,
) -> std::collections::BTreeMap<String, crate::protocol::WireMapping> {
    let mut merged = std::collections::BTreeMap::new();
    for (name, entry) in section.iter().chain(target) {
        merged.insert(crate::wire::canonical(name), entry.mapping());
    }
    merged
}

/// One `[[generate.target]]` block: the settings for one language the
/// package declares. It does not decide which languages are generated, and
/// naming one `config.idp` doesn't declare is an error.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// The language this block configures. Must match a language the
    /// package declares under `code_generation.languages` in `config.idp`.
    /// With `generator`, it also picks among the languages that generator
    /// offers, and may be left out when it offers one.
    // `comline generation` fills it in from the generator before [`resolve`].
    #[serde(default)]
    #[schemars(transform = no_default)]
    pub language: String,
    /// A generator outside this binary: a path to a `.wasm` (run sandboxed
    /// under wasmtime) or to an executable, relative to `comline.toml`'s
    /// directory. Unset, the built-in generator for `language` is used.
    pub generator: Option<String>,
    /// The wall-time limit for each call to `generator`, in seconds.
    /// Default 60.
    #[schemars(range(min = 1))]
    pub timeout: Option<u64>,
    /// Language/toolchain version selecting the generator (e.g. `1.88.0`).
    /// Falls back to the version the congregation declared for this language,
    /// and may raise it but never lower it.
    pub lang_version: Option<String>,
    /// This target's output root, relative to `comline.toml`. Overrides
    /// `[generate] out`.
    pub out: Option<String>,
    /// This target's layout template. Overrides `[generate] layout`.
    pub layout: Option<String>,
    /// This target's emit form: `code` or `lib`. Overrides `[generate] mode`.
    // `default` only so the schema knows the key is optional: an
    // `Option` is already `None` when left out.
    #[serde(default)]
    #[schemars(schema_with = "mode_schema")]
    pub mode: Option<String>,
    /// This target's version selection. Overrides
    /// `[generate] package_versions`.
    pub package_versions: Option<VersionSpec>,
    /// Moved to config.idp; see [`Generate::default_envelope`].
    #[schemars(skip)]
    pub default_envelope: Option<String>,
    /// Whether this target references `comline_std` as its own package.
    /// Overrides `[generate] external_std`.
    pub external_std: Option<bool>,
    /// How this target generates the package's dependencies: `inline` or
    /// `link`. Overrides `[generate] dependencies`.
    // `default` only so the schema knows the key is optional: an
    // `Option` is already `None` when left out.
    #[serde(default)]
    #[schemars(schema_with = "dependencies_schema")]
    pub dependencies: Option<String>,
    /// An existing package to link a dependency to, instead of generating
    /// one, by the name config.idp gives the dependency:
    /// `[generate.target.dependency.shared] path = "../shared-rs"`. Only
    /// read when the target links its dependencies.
    #[serde(default, rename = "dependency")]
    pub dependency_packages: std::collections::BTreeMap<String, DependencyPackage>,
    /// Whether this target's decoding runs `@validators` checks: `collect`,
    /// `first`, or `{ off = "why" }`. Overrides `[generate]
    /// validate_on_decode`.
    // `default` only so the schema knows the key is optional: an
    // `Option` is already `None` when left out.
    #[serde(default)]
    #[schemars(schema_with = "validate_on_decode_schema")]
    pub validate_on_decode: Option<ValidateOnDecodeSetting>,
    /// Whether this target's protocols on a connection get async handlers and
    /// senders. Overrides `[generate] async`.
    #[serde(rename = "async")]
    pub async_api: Option<bool>,
    /// Which type implements each wire entry, by wire entry name, for this
    /// target. Overrides `[generate] wire entries`, name by name.
    #[serde(default)]
    pub wire: WireMap,
    /// `lib` mode only: write the crate straight into `out` instead of
    /// `<out>/<language>/`. Target-only (no `[generate]` default, no flag/env)
    /// — a shared `out` across several `lib` targets needs the per-language
    /// split to avoid two crates colliding in one directory, so flattening
    /// only makes sense once a target already has `out` to itself.
    #[serde(default)]
    pub flatten: bool,
    /// `lib` mode only: the generated package's name (a crate's `name`, a
    /// `package.json`'s `name`), instead of the package's own with `::` as
    /// `-`. Target-only, as one name across several languages is rarely
    /// what's meant. Two configurations of one package that are built
    /// together need different names: a Cargo workspace or lockfile holds
    /// one package per name and version.
    pub package_name: Option<String>,
}

/// `mode`: one of [`MODES`].
fn mode_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({ "type": "string", "enum": MODES })
}

/// `dependencies`: one of [`DEPENDENCIES`].
fn dependencies_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({ "type": "string", "enum": DEPENDENCIES })
}

/// A package a linked dependency is found in, rather than one generated for
/// it: a directory, or a git repository at a revision.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DependencyPackage {
    /// The package's name in its own manifest (a crate's `name`). Default:
    /// the dependency's name.
    pub package: Option<String>,
    /// Its directory, relative to `comline.toml`.
    pub path: Option<String>,
    /// Its git repository; needs `rev`.
    pub git: Option<String>,
    /// The revision of `git` to use.
    pub rev: Option<String>,
}

/// Where a [`DependencyPackage`] is, checked: a directory (made absolute)
/// or a repository at a revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DependencySource {
    Path(PathBuf),
    Git { url: String, rev: String },
}

/// A [`DependencyPackage`], checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDependencyPackage {
    /// See [`DependencyPackage::package`]; `None` is the dependency's name.
    pub package: Option<String>,
    pub source: DependencySource,
}

impl DependencyPackage {
    /// Exactly one of `path` and `git`, `rev` with `git` only; `path` made
    /// absolute against `work_dir`.
    fn resolve(&self, work_dir: &Path, language: &str, name: &str) -> Result<ResolvedDependencyPackage> {
        let source = match (&self.path, &self.git, &self.rev) {
            (Some(path), None, None) => DependencySource::Path(work_dir.join(path)),
            (None, Some(url), Some(rev)) => DependencySource::Git { url: url.clone(), rev: rev.clone() },
            (None, Some(_), None) => {
                return Err(miette!(
                    "target `{language}`: `dependency.{name}` sets `git` without `rev` - pin the revision \
                     the package was generated at"
                ))
            }
            (None, None, Some(_)) => {
                return Err(miette!("target `{language}`: `dependency.{name}` sets `rev` without `git`"))
            }
            (None, None, None) => {
                return Err(miette!(
                    "target `{language}`: `dependency.{name}` says where the package is with `path`, \
                     or `git` and `rev`"
                ))
            }
            (Some(_), Some(_), _) | (Some(_), None, Some(_)) => {
                return Err(miette!(
                    "target `{language}`: `dependency.{name}` sets both `path` and `git` - it's one or the other"
                ))
            }
        };
        Ok(ResolvedDependencyPackage { package: self.package.clone(), source })
    }
}

/// `validate_on_decode` as written in `comline.toml`: a mode that checks
/// (`"collect"`, `"first"`), or not checking, given up with a reason
/// (`{ off = "why" }`). A bare `"off"` is refused: turning validators off is
/// a give-up, and a give-up says why (core#98).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum ValidateOnDecodeSetting {
    Mode(String),
    GiveUp(ValidateOnDecodeOff),
}

/// `{ off = "why" }`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidateOnDecodeOff {
    pub off: String,
}

/// The modes `validate_on_decode` takes by name.
pub const VALIDATE_ON_DECODE_MODES: [&str; 2] = ["collect", "first"];

/// `validate_on_decode`: one of [`VALIDATE_ON_DECODE_MODES`], or `{ off = "why" }`.
fn validate_on_decode_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "oneOf": [
            { "type": "string", "enum": VALIDATE_ON_DECODE_MODES },
            {
                "type": "object",
                "description": "Decoding doesn't run the checks: a give-up, with its reason.",
                "properties": { "off": { "type": "string", "minLength": 1 } },
                "required": ["off"],
                "additionalProperties": false
            }
        ]
    })
}

/// Resolve one `validate_on_decode`: the mode, and the reason when it's
/// given up. `from` says where it was written, for the error.
fn validate_on_decode(
    setting: &ValidateOnDecodeSetting,
    language: &str,
    from: &str,
) -> Result<(ValidateOnDecode, Option<String>)> {
    match setting {
        ValidateOnDecodeSetting::GiveUp(ValidateOnDecodeOff { off }) => {
            if off.trim().is_empty() {
                return Err(miette!(
                    "`validate_on_decode = {{ off = \"\" }}` for target `{language}` ({from}) - \
                     turning validators off needs a reason: `{{ off = \"why\" }}`"
                ));
            }
            Ok((ValidateOnDecode::Off, Some(off.clone())))
        }
        ValidateOnDecodeSetting::Mode(name) if name == "off" => Err(miette!(
            "`validate_on_decode = \"off\"` for target `{language}` ({from}) - not running \
             validators is a give-up and needs its reason: write \
             `validate_on_decode = {{ off = \"why\" }}` in {FILE_NAME}"
        )),
        ValidateOnDecodeSetting::Mode(name) => match name.as_str() {
            "collect" => Ok((ValidateOnDecode::Collect, None)),
            "first" => Ok((ValidateOnDecode::First, None)),
            _ => Err(miette!(
                "`validate_on_decode = \"{name}\"` for target `{language}` ({from}) - expected \
                 `collect`, `first` or `{{ off = \"why\" }}`"
            )),
        },
    }
}

/// An empty `language` is "left out", not a value to suggest.
fn no_default(schema: &mut Schema) {
    schema.remove("default");
}

/// TOML has no null - an optional key is one left out - so the `null` a
/// schema for an `Option` admits is taken back out.
fn drop_null(value: &mut serde_json::Value) {
    use serde_json::Value;
    let is_null = |v: &Value| v.get("type").and_then(Value::as_str) == Some("null");
    match value {
        Value::Object(object) => {
            if let Some(Value::Array(types)) = object.get_mut("type") {
                types.retain(|t| t != "null");
                if let [only] = types.as_slice() {
                    let only = only.clone();
                    object.insert("type".into(), only);
                }
            }
            for key in ["anyOf", "oneOf"] {
                if let Some(Value::Array(branches)) = object.get_mut(key) {
                    branches.retain(|b| !is_null(b));
                    if let [only] = branches.as_slice() {
                        let Value::Object(mut only) = only.clone() else {
                            continue;
                        };
                        object.remove(key);
                        // Draft-07 ignores a `$ref`'s siblings, such as the
                        // field's description: keep it under `allOf`.
                        if let Some(reference) = only.remove("$ref") {
                            let all_of = vec![serde_json::json!({ "$ref": reference })];
                            object.insert("allOf".into(), all_of.into());
                        }
                        object.extend(only);
                    }
                }
            }
            // A default of "unset" is no default at all.
            if object.get("default").is_some_and(Value::is_null) {
                object.remove("default");
            }
            object.values_mut().for_each(drop_null);
        }
        Value::Array(items) => items.iter_mut().for_each(drop_null),
        _ => {}
    }
}

/// The JSON Schema for `comline.toml`, derived from [`ComlineToml`]: draft-07,
/// the newest draft Taplo (Even Better TOML) validates against.
pub fn json_schema() -> serde_json::Value {
    let schema = schemars::generate::SchemaSettings::draft07()
        .into_generator()
        .into_root_schema_for::<ComlineToml>();
    let mut value = schema.to_value();
    drop_null(&mut value);
    let object = value.as_object_mut().expect("a root schema is an object");
    object.insert("$id".into(), SCHEMA_ID.into());
    object.insert("title".into(), "comline.toml".into());
    value
}

/// A non-empty `COMLINE_GENERATE_*` env var, if set.
fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

/// Same as [`env_var`], parsed as a bool (`"true"`/`"1"` ⇒ on,
/// `"false"`/`"0"` ⇒ off; anything else unset, same as absent).
fn env_var_bool(name: &str) -> Option<bool> {
    match env_var(name)?.as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

impl ComlineToml {
    /// Parse the text of a `comline.toml`.
    pub fn parse(text: &str) -> std::result::Result<Self, toml::de::Error> {
        toml::from_str(text)
    }

    /// Load `<work_dir>/comline.toml`; a missing file yields defaults.
    pub fn load(work_dir: &Path) -> Result<Self> {
        let path = work_dir.join(FILE_NAME);
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse_file(&text, &path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e)
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to read `{}`", path.display())),
        }
    }

    /// Load the file at `path`, whatever it's named (`--config`).
    pub fn load_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to read `{}`", path.display()))?;
        Self::parse_file(&text, path)
    }

    fn parse_file(text: &str, path: &Path) -> Result<Self> {
        let cfg = Self::parse(text)
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to parse `{}`", path.display()))?;
        if let Some(Err(why)) = cfg.package.as_ref().map(PackageRef::source) {
            return Err(miette!("failed to parse `{}`: {why}", path.display()));
        }
        Ok(cfg)
    }

    /// The directory of the package this file configures, for a file in
    /// `dir`: `package` joined to it, else `dir` itself. `None` for a package
    /// in a git repository, which is wherever fetching it puts it.
    pub fn package_dir(&self, dir: &Path) -> Option<PathBuf> {
        match &self.package {
            Some(package) => package.path().map(|path| dir.join(path)),
            None => Some(dir.to_path_buf()),
        }
    }

    /// `<dir>/comline.toml`, when it configures the package in `dir` itself:
    /// what linking reads of a dependency's own file. `None` with no file, or
    /// with one that names another package: that file configures the other
    /// package, for a consumer that lives in `dir`, so it's none of the
    /// dependency's.
    pub fn load_own(dir: &Path) -> Result<Option<Self>> {
        if !dir.join(FILE_NAME).is_file() {
            return Ok(None);
        }
        let cfg = Self::load(dir)?;
        let own = cfg.package_dir(dir).is_some_and(|package| same_dir(&package, dir));
        Ok(own.then_some(cfg))
    }

    /// The file configuring the package in `dir` as its variant `variant`
    /// ([`ComlineToml::variants`]), and its settings: its own `comline.toml`
    /// for `default`, `None` when it has none. A variant its own file
    /// doesn't declare is an error, as is a variant's file that configures
    /// another package or declares variants of its own.
    pub fn load_variant(dir: &Path, variant: &str) -> Result<Option<(PathBuf, Self)>> {
        let own = Self::load_own(dir)?;
        if variant == DEFAULT_VARIANT {
            return Ok(own.map(|cfg| (dir.join(FILE_NAME), cfg)));
        }
        let declared = own.as_ref().map(|cfg| &cfg.variants);
        let Some(file) = declared.and_then(|variants| variants.get(variant)) else {
            let names = std::iter::once(DEFAULT_VARIANT)
                .chain(declared.into_iter().flat_map(|v| v.keys().map(String::as_str)))
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>();
            return Err(miette!(
                "the package in `{}` has no variant `{variant}`: it has {}",
                dir.display(),
                names.join(", ")
            ));
        };
        let shown = format!("variant `{variant}`'s `{file}`");
        Self::load_configuration(dir, &dir.join(file), &shown).map(Some)
    }

    /// The file at `path`, wherever it is, as a configuration of the
    /// package in `dir` that a package linking it names (`[generate.variants]
    /// shared = "../elsewhere/comline.async.toml"`), and its settings. As a
    /// declared variant's, the file configures that package and declares no
    /// variants of its own.
    pub fn load_variant_file(dir: &Path, path: &Path) -> Result<(PathBuf, Self)> {
        let shown = format!("`{}`", path.display());
        Self::load_configuration(dir, path, &shown)
    }

    /// The file at `path` as a configuration of the package in `dir`, that
    /// messages call `shown`: it configures that package, and declares no
    /// variants of its own.
    fn load_configuration(dir: &Path, path: &Path, shown: &str) -> Result<(PathBuf, Self)> {
        let cfg = Self::load_file(path)
            .wrap_err_with(|| format!("{shown}, a configuration of the package in `{}`", dir.display()))?;
        let file_dir = path.parent().unwrap_or(dir);
        if !cfg.package_dir(file_dir).is_some_and(|package| same_dir(&package, dir)) {
            return Err(miette!(
                "{shown} configures another package than the one in `{}`",
                dir.display()
            ));
        }
        if !cfg.variants.is_empty() {
            return Err(miette!(
                "{shown} declares variants of its own: a package's variants are declared in its \
                 {FILE_NAME}"
            ));
        }
        Ok((path.to_path_buf(), cfg))
    }
}

/// Whether a `[generate.variants]` (or `--variant`) value names a
/// configuration file rather than a variant: it ends in `.toml`, which no
/// variant's name can.
pub fn names_a_file(value: &str) -> bool {
    value.ends_with(".toml")
}

/// The variant every package has: its own `comline.toml`
/// ([`ComlineToml::variants`]).
pub const DEFAULT_VARIANT: &str = "default";

/// A variant's name, as `[variants]` declares it: lowercase ASCII letters,
/// digits, `-` and `_`, starting with a letter, and not `default`, which is
/// the package's own file.
fn check_variant_name(name: &str) -> std::result::Result<(), String> {
    if name == DEFAULT_VARIANT {
        return Err(format!(
            "`[variants]` declares `{DEFAULT_VARIANT}`, which is the package's own {FILE_NAME}"
        ));
    }
    let starts_with_letter = name.starts_with(|c: char| c.is_ascii_lowercase());
    let valid = name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if starts_with_letter && valid {
        Ok(())
    } else {
        Err(format!(
            "`[variants]` declares `{name}` - a variant's name is lowercase letters, digits, `-` \
             and `_`, starting with a letter"
        ))
    }
}

/// Whether `a` and `b` are one directory, however they're written.
fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// A language the congregation declared, `name#version` already split.
#[derive(Debug, Clone)]
pub struct DeclaredLang {
    pub language: String,
    pub lang_version: String,
}

/// CLI flag overrides for `comline generation`.
#[derive(Debug, Default)]
pub struct Overrides<'a> {
    pub target: Option<&'a str>,
    pub out: Option<&'a str>,
    pub layout: Option<&'a str>,
    pub mode: Option<&'a str>,
    /// `Some(true)` from `--external-std`, `Some(false)` from
    /// `--no-external-std`, `None` when neither was passed. Both spellings
    /// exist because the default is no longer a fixed `false` - it follows
    /// the mode and `dependencies` (see [`default_external_std`]), so either
    /// direction can be the one a given run needs to override.
    pub external_std: Option<bool>,
    /// `--validate-on-decode`.
    pub validate_on_decode: Option<&'a str>,
    /// `--dependencies`: `inline` or `link`.
    pub dependencies: Option<&'a str>,
    /// Overrides a target's `flatten`. No flag sets it: it's how
    /// `comline generation` writes a linked dependency's crate straight into
    /// the directory it chose for it.
    pub flatten: Option<bool>,
    /// Overrides `package_versions`. No flag sets it: a linked dependency's
    /// crate is generated from its working tree, the version the package
    /// resolved it at.
    pub package_versions: Option<VersionSpec>,
    /// `--generate-deps`: regenerate a linked path dependency's own crate in
    /// its directory when it's missing or not current, rather than refusing.
    pub generate_dependencies: bool,
    /// The generated package's name (a crate's `name`), when it isn't the
    /// package's own. No flag sets it: it names a second copy of a linked
    /// dependency's crate, for an older version of the package (cli#192).
    pub package_name: Option<&'a str>,
    /// `--variant <dependency>=<variant>`: over `[generate.variants]`, by
    /// dependency. A value ending in `.toml` is a file configuring it,
    /// relative to the current directory.
    pub variants: Vec<(&'a str, &'a str)>,
}

/// A fully-resolved target: every field decided, `out` made absolute.
#[derive(Debug)]
pub struct ResolvedTarget {
    pub language: String,
    /// See [`Target::generator`], made absolute.
    pub generator: Option<PathBuf>,
    /// See [`Target::timeout`].
    pub timeout: std::time::Duration,
    pub lang_version: String,
    pub out: PathBuf,
    /// Checked: only [`LAYOUT_VARIABLES`] in `{{variable}}` placeholders.
    pub layout: String,
    pub mode: Mode,
    pub versions: VersionSpec,
    /// `lib` mode only — see [`Target::flatten`].
    pub flatten: bool,
    /// `lib` mode only — see [`Target::package_name`], checked.
    pub package_name: Option<String>,
    /// See [`Generate::external_std`].
    pub external_std: bool,
    /// `dependencies = "link"`: see [`Generate::dependencies`].
    pub link_dependencies: bool,
    /// See [`Target::dependency_packages`], checked, by the dependency's name.
    pub dependency_packages: std::collections::BTreeMap<String, ResolvedDependencyPackage>,
    /// See [`Generate::validate_on_decode`].
    pub validate_on_decode: ValidateOnDecode,
    /// Why `validate_on_decode` is off: set exactly when it is, from
    /// `{ off = "why" }`. A given-up guarantee, for the CLI to show.
    pub validate_on_decode_off: Option<String>,
    /// See [`Generate::async_api`].
    pub async_api: bool,
    /// [`Generate::wire`] with the target's over them, by canonical
    /// wire entry name.
    pub wire: std::collections::BTreeMap<String, crate::protocol::WireMapping>,
}

impl ResolvedTarget {
    /// Where one schema namespace's file goes in `code` mode: `layout`
    /// rendered, under `out`. `ext` is the generator's file extension (e.g.
    /// `rs`); `package_version` is the version being generated (empty for an
    /// unbuilt working tree).
    pub fn dest_for(
        &self,
        namespace: &str,
        ext: &str,
        spec_version: &str,
        package_version: &str,
    ) -> Result<PathBuf> {
        let rel = render_layout(&self.layout, |variable| match variable {
            "language" => &self.language,
            "namespace" => namespace,
            "ext" => ext,
            "lang_version" => &self.lang_version,
            "spec_version" => spec_version,
            _ => package_version,
        })?;
        Ok(self.out.join(rel))
    }

    /// Where a `lib` target's crate lands: `<out>/<language>/`, or `out`
    /// itself with `flatten = true`. The generator owns the layout inside it.
    pub fn lib_root(&self) -> PathBuf {
        if self.flatten {
            self.out.clone()
        } else {
            self.out.join(&self.language)
        }
    }

    /// Settings that have no effect in this target's mode: a `layout` in
    /// `lib` mode, `flatten` or `package_name` in `code` mode. One message
    /// each.
    pub fn ignored_settings(&self) -> Vec<String> {
        let mut ignored = Vec::new();
        if self.mode == Mode::Lib && self.layout != DEFAULT_LAYOUT {
            let lands_at = if self.flatten {
                "<out>/".to_string()
            } else {
                format!("<out>/{}/", self.language)
            };
            ignored.push(format!(
                "target `{}`: `layout` (`{}`) has no effect in `lib` mode — the \
                 crate lands at `{lands_at}`",
                self.language, self.layout,
            ));
        }
        if self.mode == Mode::Code && self.flatten {
            ignored.push(format!(
                "target `{}`: `flatten` has no effect in `code` mode — it only \
                 changes where a `lib`-mode crate lands",
                self.language
            ));
        }
        if self.mode == Mode::Code && self.package_name.is_some() {
            ignored.push(format!(
                "target `{}`: `package_name` has no effect in `code` mode — it names \
                 the package a `lib`-mode target writes",
                self.language
            ));
        }
        ignored
    }

    /// Whether this target can generate `count` package versions at once:
    /// `lib` mode generates one, and in `code` mode each needs its own paths,
    /// so `layout` has to use `{{package_version}}`. With `dependencies =
    /// "link"`, each version links the copy of a dependency it was built
    /// against (cli#192).
    pub fn check_version_count(&self, count: usize) -> Result<()> {
        if count <= 1 {
            return Ok(());
        }
        match self.mode {
            Mode::Lib => Err(miette!(
                "target `{}`: `lib` mode does not support multiple package versions yet",
                self.language
            )),
            Mode::Code if !layout_uses(&self.layout, "package_version") => Err(miette!(
                "target `{}` selects {count} versions but its `layout` has no \
                 `{{{{package_version}}}}` — every version would write to the same paths",
                self.language,
            )),
            Mode::Code => Ok(()),
        }
    }
}

/// The variables a `layout` can use, each as `{{variable}}`.
pub const LAYOUT_VARIABLES: [&str; 6] = [
    "language",
    "namespace",
    "ext",
    "lang_version",
    "spec_version",
    "package_version",
];

/// A piece of a `layout`: text as written, or one of [`LAYOUT_VARIABLES`].
enum LayoutPiece<'a> {
    Text(&'a str),
    Variable(&'static str),
}

/// `layout` split into its text and its `{{variable}}` placeholders.
///
/// `layout` isn't a template language: a placeholder is one of
/// [`LAYOUT_VARIABLES`], with optional spaces inside the braces, and
/// anything else between `{{` and `}}` (`{{#if x}}`, `{{> x}}`,
/// `{{{x}}}`) is an error, as is an unknown name or a `{{` never closed. A
/// lone `{` or `}` is text.
fn parse_layout(layout: &str) -> Result<Vec<LayoutPiece<'_>>> {
    let mut pieces = Vec::new();
    let mut rest = layout;
    while let Some(start) = rest.find("{{") {
        if start > 0 {
            pieces.push(LayoutPiece::Text(&rest[..start]));
        }
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            return Err(miette!("bad `layout` `{layout}`: a `{{{{` is never closed"));
        };
        let inner = &after[..end];
        let name = inner.trim();
        let Some(variable) = LAYOUT_VARIABLES.iter().find(|v| **v == name) else {
            let is_name = !name.is_empty()
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            return Err(if is_name {
                let variables: Vec<String> = LAYOUT_VARIABLES
                    .iter()
                    .map(|v| format!("`{{{{{v}}}}}`"))
                    .collect();
                miette!(
                    "bad `layout` `{layout}`: no variable `{name}` - it can use {}",
                    variables.join(", ")
                )
            } else {
                miette!(
                    "bad `layout` `{layout}`: `{{{{{inner}}}}}` isn't a placeholder - `layout` only \
                     takes `{{{{variable}}}}`"
                )
            });
        };
        pieces.push(LayoutPiece::Variable(variable));
        rest = &after[end + 2..];
    }
    if !rest.is_empty() {
        pieces.push(LayoutPiece::Text(rest));
    }
    Ok(pieces)
}

/// Check a `layout` as [`resolve`] does, without rendering it: for an editor
/// checking `comline.toml` as it's typed.
pub fn check_layout(layout: &str) -> Result<()> {
    parse_layout(layout).map(|_| ())
}

/// `layout` with each placeholder replaced by `value(variable)`, in one
/// pass: a value is written as it is, even one holding `{{`.
fn render_layout<'v>(layout: &str, value: impl Fn(&str) -> &'v str) -> Result<String> {
    Ok(parse_layout(layout)?
        .into_iter()
        .map(|piece| match piece {
            LayoutPiece::Text(text) => text,
            LayoutPiece::Variable(variable) => value(variable),
        })
        .collect())
}

/// Whether `layout` uses `variable`. A bad `layout` uses nothing.
fn layout_uses(layout: &str, variable: &str) -> bool {
    parse_layout(layout).is_ok_and(|pieces| {
        pieces
            .iter()
            .any(|p| matches!(p, LayoutPiece::Variable(v) if *v == variable))
    })
}

/// Merge `comline.toml`, the congregation's declared languages and CLI flags
/// into the concrete set of targets `comline generation` should emit.
///
/// **The declared languages are the set.** `config.idp`'s
/// `code_generation.languages` says which languages this package is generated
/// for - that is the package's own contract, committed alongside it - and a
/// `[[generate.target]]` block says where and how one of them lands. A block
/// used to *replace* the list outright, so adding one to redirect `rust`'s
/// output silently stopped generating every other declared language; the
/// docs described the block as settings all along ("one block per target you
/// want to pin or override"), and this is the code catching up.
///
/// A language with no block takes the `[generate]` defaults. Several blocks
/// for one language give several targets - two `rust` blocks writing to
/// different `out` is a real thing to want. A block naming a language the
/// congregation doesn't declare is an error, not a silent no-op: that would
/// be the same footgun inverted.
///
/// With no declared languages at all, the blocks are the set - a
/// `comline.toml`-only project with no `code_generation` in its congregation
/// still works.
///
/// `[generate] only` narrows the declared set persistently; `--target`
/// narrows it for one run (case-insensitive). The `--out` / `--layout` /
/// `--mode` flags apply to the single remaining target, or to the
/// `--target`-named one; using them with several targets and no `--target` is an
/// error. `COMLINE_GENERATE_{OUT,LAYOUT,MODE}` sit just below the flags but apply
/// to every target regardless (a deliberate global for CI).
pub fn resolve(
    cfg: &ComlineToml,
    declared: &[DeclaredLang],
    work_dir: &Path,
    ov: &Overrides,
) -> Result<Vec<ResolvedTarget>> {
    let moved = std::iter::once(&cfg.generate.default_envelope)
        .chain(cfg.generate.targets.iter().map(|t| &t.default_envelope));
    if let Some(written) = moved.flatten().next() {
        return Err(moved_default_envelope(written));
    }
    for name in cfg.variants.keys() {
        check_variant_name(name).map_err(|e| miette!("{e}"))?;
    }

    if let Some(t) = cfg.generate.targets.iter().find(|t| t.language.is_empty()) {
        return Err(match &t.generator {
            Some(g) => miette!("`[[generate.target]]` with `generator = \"{g}\"` needs `language`"),
            None => miette!("a `[[generate.target]]` sets no `language`"),
        });
    }

    let declares = |language: &str| {
        declared
            .iter()
            .any(|d| d.language.eq_ignore_ascii_case(language))
    };

    // A block for a language nobody declared is a mistake worth naming -
    // it would otherwise configure a target that is never built.
    if !declared.is_empty() {
        if let Some(stray) = cfg.generate.targets.iter().find(|t| !declares(&t.language)) {
            return Err(miette!(
                "`[[generate.target]]` names `{}`, which config.idp does not declare \
                 - add `{}#<version> = {{}}` to `code_generation.languages`, or drop \
                 the block",
                stray.language,
                stray.language,
            ));
        }
    }
    if let Some(stray) = cfg
        .generate
        .only
        .iter()
        .find(|l| !declared.is_empty() && !declares(l))
    {
        return Err(miette!(
            "`[generate] only` names `{stray}`, which config.idp does not declare",
        ));
    }

    let base: Vec<Target> = if declared.is_empty() {
        // No congregation-declared languages: the blocks are all there is.
        cfg.generate.targets.clone()
    } else {
        declared
            .iter()
            .filter(|d| {
                cfg.generate.only.is_empty()
                    || cfg
                        .generate
                        .only
                        .iter()
                        .any(|l| l.eq_ignore_ascii_case(&d.language))
            })
            .flat_map(|d| {
                let blocks: Vec<Target> = cfg
                    .generate
                    .targets
                    .iter()
                    .filter(|t| t.language.eq_ignore_ascii_case(&d.language))
                    .cloned()
                    .collect();
                if blocks.is_empty() {
                    // Declared but unconfigured: the `[generate]` defaults.
                    vec![Target {
                        language: d.language.clone(),
                        generator: None,
                        timeout: None,
                        lang_version: Some(d.lang_version.clone()),
                        out: None,
                        layout: None,
                        mode: None,
                        package_versions: None,
                        default_envelope: None,
                        external_std: None,
                        dependencies: None,
                        dependency_packages: Default::default(),
                        validate_on_decode: None,
                        async_api: None,
                        wire: Default::default(),
                        flatten: false,
                        package_name: None,
                    }]
                } else {
                    blocks
                }
            })
            .collect()
    };

    let selected: Vec<&Target> = base
        .iter()
        .filter(|t| match ov.target {
            Some(want) => want.eq_ignore_ascii_case(&t.language),
            None => true,
        })
        .collect();

    if selected.is_empty() {
        return match ov.target {
            Some(want) => Err(miette!("no code-generation target matches `{want}`")),
            None if !cfg.generate.only.is_empty() => {
                Err(miette!("`[generate] only` leaves nothing to generate",))
            }
            None => Err(miette!(
                "nothing to generate: add `[[generate.target]]` to {} \
                 or `code_generation.languages` to config.idp",
                FILE_NAME
            )),
        };
    }

    let field_override = ov.out.is_some()
        || ov.layout.is_some()
        || ov.mode.is_some()
        || ov.external_std.is_some()
        || ov.validate_on_decode.is_some()
        || ov.dependencies.is_some()
        || ov.flatten.is_some()
        || ov.package_versions.is_some();
    if field_override && selected.len() > 1 && ov.target.is_none() {
        return Err(miette!(
            "`--out` / `--layout` / `--mode` / `--external-std` / `--validate-on-decode` / \
             `--dependencies` need `--target <lang>` when more than one target is configured ({} here)",
            selected.len()
        ));
    }
    // A flag binds to a target when it was explicitly named, or when it is the
    // only one left. `COMLINE_*` env vars are a deliberate global — they apply to
    // every target regardless.
    let apply_flag = ov.target.is_some() || selected.len() == 1;
    let env_out = env_var("COMLINE_GENERATE_OUT");
    let env_layout = env_var("COMLINE_GENERATE_LAYOUT");
    let env_mode = env_var("COMLINE_GENERATE_MODE");
    let env_external_std = env_var_bool("COMLINE_GENERATE_EXTERNAL_STD");
    let env_validate_on_decode = env_var("COMLINE_GENERATE_VALIDATE_ON_DECODE");
    let env_dependencies = env_var("COMLINE_GENERATE_DEPENDENCIES");

    let mut resolved = Vec::with_capacity(selected.len());
    for t in selected {
        // Precedence, highest first: flag → env → [[target]] → [generate] → default.
        let pick = |flag: Option<&str>,
                    env: &Option<String>,
                    target: &Option<String>,
                    section: &Option<String>,
                    default: &str| {
            flag.filter(|_| apply_flag)
                .map(str::to_owned)
                .or_else(|| env.clone())
                .or_else(|| target.clone())
                .or_else(|| section.clone())
                .unwrap_or_else(|| default.to_owned())
        };

        // Same precedence, for a bool field.
        let pick_bool = |flag: Option<bool>,
                         env: Option<bool>,
                         target: Option<bool>,
                         section: Option<bool>,
                         default: bool| {
            flag.filter(|_| apply_flag)
                .or(env)
                .or(target)
                .or(section)
                .unwrap_or(default)
        };

        let out = pick(ov.out, &env_out, &t.out, &cfg.generate.out, DEFAULT_OUT);
        let layout = pick(
            ov.layout,
            &env_layout,
            &t.layout,
            &cfg.generate.layout,
            DEFAULT_LAYOUT,
        );
        parse_layout(&layout).map_err(|e| miette!("target `{}`: {e}", t.language))?;
        let mode = match pick(
            ov.mode,
            &env_mode,
            &t.mode,
            &cfg.generate.mode,
            DEFAULT_MODE,
        )
        .as_str()
        {
            "code" => Mode::Code,
            "lib" => Mode::Lib,
            other => {
                return Err(miette!(
                    "target `{}`: mode `{other}` is not supported (available: `code`, `lib`)",
                    t.language
                ))
            }
        };
        let dependencies = pick(
            ov.dependencies,
            &env_dependencies,
            &t.dependencies,
            &cfg.generate.dependencies,
            DEFAULT_DEPENDENCIES,
        );
        if !DEPENDENCIES.contains(&dependencies.as_str()) {
            return Err(miette!(
                "target `{}`: `dependencies = \"{dependencies}\"` - expected `inline` or `link`",
                t.language
            ));
        }
        let external_std = pick_bool(
            ov.external_std,
            env_external_std,
            t.external_std,
            cfg.generate.external_std,
            default_external_std(mode, dependencies == "link"),
        );
        let dependency_packages = t
            .dependency_packages
            .iter()
            .map(|(name, package)| Ok((name.clone(), package.resolve(work_dir, &t.language, name)?)))
            .collect::<Result<_>>()?;
        // Same precedence; a flag or env var is one of the checking modes
        // (a give-up's reason is written in comline.toml).
        let (validate_on_decode, validate_on_decode_off) = match (
            ov.validate_on_decode.filter(|_| apply_flag),
            &env_validate_on_decode,
            &t.validate_on_decode,
            &cfg.generate.validate_on_decode,
        ) {
            (Some(flag), _, _, _) => validate_on_decode(
                &ValidateOnDecodeSetting::Mode(flag.to_string()),
                &t.language,
                "`--validate-on-decode`",
            )?,
            (None, Some(env), _, _) => validate_on_decode(
                &ValidateOnDecodeSetting::Mode(env.clone()),
                &t.language,
                "`COMLINE_GENERATE_VALIDATE_ON_DECODE`",
            )?,
            (None, None, Some(target), _) => {
                validate_on_decode(target, &t.language, "its `[[generate.target]]`")?
            }
            (None, None, None, Some(section)) => {
                validate_on_decode(section, &t.language, "`[generate]`")?
            }
            (None, None, None, None) => (ValidateOnDecode::default(), None),
        };

        let declared_version = declared
            .iter()
            .find(|d| d.language.eq_ignore_ascii_case(&t.language))
            .map(|d| d.lang_version.clone());
        // `comline.toml` may raise the version, never lower it: config.idp's
        // is the oldest toolchain the package was proven against. A version
        // that doesn't parse is left for the registry to name.
        if let (Some(raised), Some(declared_version)) = (&t.lang_version, &declared_version) {
            if let (Some(r), Some(d)) = (
                LangVersion::parse(raised),
                LangVersion::parse(declared_version),
            ) {
                if r < d {
                    return Err(miette!(
                        "target `{}` sets `lang_version = \"{raised}\"`, below config.idp's `{}#{declared_version}` \
                         - {} can raise a target's version, never lower it: the package is only proven \
                         from `{declared_version}` on",
                        t.language,
                        t.language,
                        FILE_NAME
                    ));
                }
            }
        }
        let lang_version = t.lang_version.clone().or(declared_version).ok_or_else(|| {
            miette!(
                "target `{}` sets no `lang_version` and config.idp does not \
                     declare that language under `code_generation.languages`",
                t.language
            )
        })?;

        let versions = ov
            .package_versions
            .clone()
            .filter(|_| apply_flag)
            .or_else(|| t.package_versions.clone())
            .or_else(|| cfg.generate.package_versions.clone())
            .unwrap_or_default();

        if let Some(name) = &t.package_name {
            check_package_name(name).map_err(|e| miette!("target `{}`: {e}", t.language))?;
        }
        if t.timeout == Some(0) {
            return Err(miette!(
                "target `{}`: `timeout = 0` - it's in seconds, and must be at least 1",
                t.language
            ));
        }
        if t.timeout.is_some() && t.generator.is_none() {
            return Err(miette!(
                "target `{}`: `timeout` limits an external `generator`, and this target uses the \
                 built-in one",
                t.language
            ));
        }
        resolved.push(ResolvedTarget {
            language: t.language.clone(),
            generator: t.generator.as_ref().map(|g| work_dir.join(g)),
            timeout: t
                .timeout
                .map(std::time::Duration::from_secs)
                .unwrap_or(DEFAULT_TIMEOUT),
            lang_version,
            out: work_dir.join(out),
            layout,
            mode,
            versions,
            flatten: ov.flatten.filter(|_| apply_flag).unwrap_or(t.flatten),
            package_name: t.package_name.clone(),
            external_std,
            link_dependencies: dependencies == "link",
            dependency_packages,
            validate_on_decode,
            validate_on_decode_off,
            async_api: t.async_api.or(cfg.generate.async_api).unwrap_or(false),
            wire: merge_wire(&cfg.generate.wire, &t.wire),
        });
    }

    Ok(resolved)
}

/// A `package_name` every generator can use: lowercase ASCII letters,
/// digits, `-` and `_`, starting with a letter. A crate's name and an
/// unscoped npm name both take it.
fn check_package_name(name: &str) -> std::result::Result<(), String> {
    let starts_with_letter = name.starts_with(|c: char| c.is_ascii_lowercase());
    let valid = name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if starts_with_letter && valid {
        Ok(())
    } else {
        Err(format!(
            "`package_name = \"{name}\"` - a package name is lowercase letters, digits, `-` and \
             `_`, starting with a letter"
        ))
    }
}

/// `default_envelope` left `comline.toml`: the envelope is part of the schema,
/// which both ends of a connection must agree on, so the package declares it.
fn moved_default_envelope(written: &str) -> miette::Report {
    let envelope = annotations::canonical_value("envelope", written).unwrap_or(written);
    miette!(
        "`default_envelope` moved from {FILE_NAME} to config.idp\n  \
         help: drop it here, and declare the package's envelope in config.idp:\n      \
         wire = {{ envelope = \"{envelope}\" }}\n  \
         Protocols with no `@envelope` default to `comline.call@3` without it."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml_src: &str) -> ComlineToml {
        toml::from_str(toml_src).unwrap()
    }

    #[test]
    fn version_spec_forms() {
        assert_eq!(
            parse("[generate]\npackage_versions = \"latest\"")
                .generate
                .package_versions,
            Some(VersionSpec::Latest)
        );
        assert_eq!(
            parse("[generate]\npackage_versions = \"ALL\"")
                .generate
                .package_versions,
            Some(VersionSpec::All)
        );
        assert_eq!(
            parse("[generate]\npackage_versions = \"0.3.0\"")
                .generate
                .package_versions,
            Some(VersionSpec::List(vec!["0.3.0".into()]))
        );
        assert_eq!(
            parse("[generate]\npackage_versions = [\"0.3.0\", \"0.4.0\"]")
                .generate
                .package_versions,
            Some(VersionSpec::List(vec!["0.3.0".into(), "0.4.0".into()]))
        );
        assert_eq!(parse("[generate]").generate.package_versions, None);
    }

    #[test]
    fn target_package_versions_wins_over_section() {
        let cfg = parse(
            "[generate]\npackage_versions = \"all\"\n\n\
             [[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n\
             package_versions = \"latest\"\n",
        );
        let declared = [];
        let resolved = resolve(&cfg, &declared, Path::new("/x"), &Overrides::default()).unwrap();
        assert_eq!(resolved[0].versions, VersionSpec::Latest);
    }

    fn two_langs() -> [DeclaredLang; 2] {
        [
            DeclaredLang {
                language: "rust".into(),
                lang_version: "1.85.0".into(),
            },
            DeclaredLang {
                language: "typescript".into(),
                lang_version: "5.0".into(),
            },
        ]
    }

    /// The bug this rule replaced: one block existed only to redirect
    /// `rust`'s output, and every other declared language silently stopped
    /// being generated.
    #[test]
    fn a_block_configures_its_language_without_dropping_the_others() {
        let cfg = parse("[[generate.target]]\nlanguage = \"rust\"\nout = \"../test-cl-rs/\"\n");
        let resolved = resolve(&cfg, &two_langs(), Path::new("/x"), &Overrides::default()).unwrap();

        let langs: Vec<&str> = resolved.iter().map(|t| t.language.as_str()).collect();
        assert_eq!(langs, vec!["rust", "typescript"]);
        assert_eq!(
            resolved[0].out,
            Path::new("/x/../test-cl-rs/"),
            "the block's out"
        );
        assert_eq!(
            resolved[1].out,
            Path::new("/x/generated"),
            "the [generate] default"
        );
        // A language with no block still gets the version its congregation declared.
        assert_eq!(resolved[1].lang_version, "5.0");
    }

    #[test]
    fn a_block_may_be_matched_case_insensitively() {
        let cfg = parse("[[generate.target]]\nlanguage = \"Rust\"\nout = \"elsewhere\"\n");
        let resolved = resolve(&cfg, &two_langs(), Path::new("/x"), &Overrides::default()).unwrap();
        assert_eq!(resolved[0].out, Path::new("/x/elsewhere"));
    }

    /// Two outputs for one language is a real thing to want, and survives
    /// the declared set becoming the base.
    #[test]
    fn several_blocks_for_one_language_give_several_targets() {
        let cfg = parse(
            "[[generate.target]]\nlanguage = \"rust\"\nout = \"a\"\n\n\
             [[generate.target]]\nlanguage = \"rust\"\nout = \"b\"\n",
        );
        let declared = [DeclaredLang {
            language: "rust".into(),
            lang_version: "1.85.0".into(),
        }];
        let resolved = resolve(&cfg, &declared, Path::new("/x"), &Overrides::default()).unwrap();
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].out, Path::new("/x/a"));
        assert_eq!(resolved[1].out, Path::new("/x/b"));
    }

    /// Silently ignoring a block someone wrote would be the same footgun
    /// inverted, so it names the fix instead.
    #[test]
    fn a_block_for_an_undeclared_language_is_an_error() {
        let cfg = parse("[[generate.target]]\nlanguage = \"python\"\nlang_version = \"3.11\"\n");
        let declared = [DeclaredLang {
            language: "rust".into(),
            lang_version: "1.85.0".into(),
        }];
        let err = resolve(&cfg, &declared, Path::new("/x"), &Overrides::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("config.idp does not declare"), "{err}");
        assert!(err.contains("code_generation.languages"), "{err}");
    }

    /// A congregation with no `code_generation` at all: the blocks are all
    /// there is, as they always were.
    #[test]
    fn blocks_stand_alone_when_nothing_is_declared() {
        let cfg = parse("[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n");
        let resolved = resolve(&cfg, &[], Path::new("/x"), &Overrides::default()).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].language, "rust");
    }

    #[test]
    fn a_file_names_its_package_as_a_path_or_a_table() {
        let dir = Path::new("client");
        assert_eq!(parse("").package_dir(dir), Some(dir.to_path_buf()));
        for written in ["package = \"../api\"", "package = { path = \"../api\" }"] {
            let cfg = parse(written);
            assert_eq!(cfg.package.as_ref().and_then(PackageRef::path), Some("../api"));
            assert_eq!(cfg.package_dir(dir), Some(dir.join("../api")));
        }

        let cfg = parse("package = { git = \"https://example.test/api\", commit = \"4f2c9e1\" }");
        assert_eq!(
            cfg.package.as_ref().map(PackageRef::source),
            Some(Ok(PackageSource::Git { uri: "https://example.test/api", commit: "4f2c9e1" }))
        );
        assert_eq!(cfg.package_dir(dir), None, "wherever fetching puts it");

        for (written, why) in [
            ("package = { path = \"a\", git = \"b\", commit = \"c\" }", "not both"),
            ("package = { git = \"b\" }", "needs the `commit`"),
            ("package = { commit = \"c\" }", "which isn't given"),
            ("package = {}", "takes `path`, or `git` with `commit`"),
        ] {
            let error = format!("{:?}", ComlineToml::parse_file(written, Path::new("comline.toml")).unwrap_err());
            assert!(error.contains(why), "{written}: {error}");
        }
        assert!(toml::from_str::<ComlineToml>("package = { rev = \"c\" }").is_err(), "unknown keys");
    }

    #[test]
    fn the_doc_section_parses_and_refuses_unknown_keys() {
        let cfg = parse(
            "[doc]\nout = \"site/api\"\nformats = [\"json\", \"html\"]\nrenderer = \"r.wasm\"\ntimeout = 5\n\
             changelog_from = \"0.1.0\"\nlinks = { std = \"https://x/std\" }\nversions = { last = 3 }\n",
        );
        assert_eq!(cfg.doc.out.as_deref(), Some("site/api"));
        assert_eq!(
            cfg.doc.formats,
            Some(vec!["json".to_string(), "html".to_string()])
        );
        assert_eq!(
            cfg.doc.versions,
            Some(DocVersions::Select(DocVersionSelect {
                last: Some(3),
                ..Default::default()
            }))
        );
        assert_eq!(
            parse("[doc]\nversions = \"all\"\n").doc.versions,
            Some(DocVersions::All(AllVersions::All))
        );
        assert_eq!(
            parse("[doc]\nversions = { since = \"0.3.0\", releases_only = true }\n")
                .doc
                .versions,
            Some(DocVersions::Select(DocVersionSelect {
                since: Some("0.3.0".into()),
                releases_only: true,
                ..Default::default()
            }))
        );
        assert!(toml::from_str::<ComlineToml>("[doc]\nversions = \"some\"\n").is_err());
        assert!(toml::from_str::<ComlineToml>("[doc]\nversions = { first = 2 }\n").is_err());
        assert!(toml::from_str::<ComlineToml>("[doc]\nformat = \"json\"\n").is_err());
        assert_eq!(cfg.doc.renderer.as_deref(), Some("r.wasm"));
        assert_eq!(cfg.doc.timeout, Some(5));
        assert_eq!(cfg.doc.changelog_from.as_deref(), Some("0.1.0"));
        assert_eq!(cfg.doc.links["std"], "https://x/std");
        assert!(parse("").doc.out.is_none());
        assert!(toml::from_str::<ComlineToml>("[doc]\nouts = \"x\"\n").is_err());
    }

    #[test]
    fn only_narrows_the_declared_set() {
        let cfg = parse("[generate]\nonly = [\"rust\"]\n");
        let resolved = resolve(&cfg, &two_langs(), Path::new("/x"), &Overrides::default()).unwrap();
        let langs: Vec<&str> = resolved.iter().map(|t| t.language.as_str()).collect();
        assert_eq!(langs, vec!["rust"]);
    }

    /// A typo in `only` would otherwise quietly stop generating something.
    #[test]
    fn only_naming_an_undeclared_language_is_an_error() {
        let cfg = parse("[generate]\nonly = [\"rustt\"]\n");
        let err = resolve(&cfg, &two_langs(), Path::new("/x"), &Overrides::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not declare"), "{err}");
    }

    #[test]
    fn only_still_lets_a_block_configure_what_survives() {
        let cfg = parse(
            "[generate]\nonly = [\"rust\"]\n\n\
             [[generate.target]]\nlanguage = \"rust\"\nout = \"here\"\n\n\
             [[generate.target]]\nlanguage = \"typescript\"\nout = \"there\"\n",
        );
        let resolved = resolve(&cfg, &two_langs(), Path::new("/x"), &Overrides::default()).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].out, Path::new("/x/here"));
    }

    /// `lib` writes the package manifest, so the generator can add
    /// `comline_std` to it; `code` emits loose files with nowhere to put a
    /// dependency, so inlining stays the honest default there.
    /// Linked, `code` mode references it too, as the linked crates do: the
    /// package shares their types.
    #[test]
    fn external_std_is_on_in_code_mode_when_dependencies_link() {
        assert!(target("dependencies = \"link\"\n").unwrap().external_std);
        assert!(!target("dependencies = \"link\"\nexternal_std = false\n").unwrap().external_std);
        assert!(!target("dependencies = \"inline\"\n").unwrap().external_std);
    }

    #[test]
    fn external_std_follows_the_mode() {
        for (mode, expected) in [("code", false), ("lib", true)] {
            let cfg = parse(&format!(
                "[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n\
                 mode = \"{mode}\"\n",
            ));
            let resolved = resolve(&cfg, &[], Path::new("/x"), &Overrides::default()).unwrap();
            assert_eq!(resolved[0].external_std, expected, "mode {mode}");
        }
    }

    /// Following the mode is a *default*, not a rule: a crate that wants a
    /// self-contained copy of std can still say so.
    #[test]
    fn an_explicit_false_still_inlines_std_in_lib_mode() {
        let cfg = parse(
            "[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n\
             mode = \"lib\"\nexternal_std = false\n",
        );
        let resolved = resolve(&cfg, &[], Path::new("/x"), &Overrides::default()).unwrap();
        assert!(!resolved[0].external_std);
    }

    #[test]
    fn the_section_default_applies_to_a_code_target_too() {
        let cfg = parse(
            "[generate]\nexternal_std = true\n\n\
             [[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n",
        );
        let resolved = resolve(&cfg, &[], Path::new("/x"), &Overrides::default()).unwrap();
        assert!(resolved[0].external_std, "`code`, but asked for explicitly");
    }

    /// Both flag spellings exist because the default is no longer a fixed
    /// `false` - either direction can be the one a run needs to override.
    #[test]
    fn either_flag_spelling_overrides_the_mode_default() {
        let cfg = parse(
            "[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n\
             mode = \"lib\"\n",
        );
        let off = Overrides {
            external_std: Some(false),
            ..Default::default()
        };
        let resolved = resolve(&cfg, &[], Path::new("/x"), &off).unwrap();
        assert!(!resolved[0].external_std, "--no-external-std");

        let cfg = parse("[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n");
        let on = Overrides {
            external_std: Some(true),
            ..Default::default()
        };
        let resolved = resolve(&cfg, &[], Path::new("/x"), &on).unwrap();
        assert!(resolved[0].external_std, "--external-std");
    }

    #[test]
    fn a_target_may_raise_the_declared_version_but_not_lower_it() {
        let declared = [DeclaredLang {
            language: "rust".into(),
            lang_version: "1.88.0".into(),
        }];
        let raised = parse("[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.90\"\n");
        let resolved = resolve(&raised, &declared, Path::new("/x"), &Overrides::default()).unwrap();
        assert_eq!(resolved[0].lang_version, "1.90");

        let lowered =
            parse("[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n");
        let err = resolve(&lowered, &declared, Path::new("/x"), &Overrides::default()).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("below config.idp's `rust#1.88.0`"),
            "{message}"
        );
        assert!(message.contains("never lower it"), "{message}");
    }

    #[test]
    fn flatten_defaults_to_false_and_is_target_only() {
        let cfg = parse(
            "[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n\
             mode = \"lib\"\nflatten = true\n",
        );
        let declared = [];
        let resolved = resolve(&cfg, &declared, Path::new("/x"), &Overrides::default()).unwrap();
        assert!(resolved[0].flatten);

        let cfg = parse(
            "[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\nmode = \"lib\"\n",
        );
        let resolved = resolve(&cfg, &declared, Path::new("/x"), &Overrides::default()).unwrap();
        assert!(!resolved[0].flatten);
    }

    #[test]
    fn async_is_off_unless_asked_for_and_a_target_overrides_the_section() {
        let declared = [DeclaredLang {
            language: "rust".into(),
            lang_version: "1.85.0".into(),
        }];
        let off = resolve(
            &parse("[generate]\n"),
            &declared,
            Path::new("/x"),
            &Overrides::default(),
        )
        .unwrap();
        assert!(!off[0].async_api);

        let on = resolve(
            &parse("[generate]\nasync = true\n"),
            &declared,
            Path::new("/x"),
            &Overrides::default(),
        )
        .unwrap();
        assert!(on[0].async_api);

        let overridden = parse(
            "[generate]\nasync = true\n\n[[generate.target]]\nlanguage = \"rust\"\nasync = false\n",
        );
        let resolved = resolve(
            &overridden,
            &declared,
            Path::new("/x"),
            &Overrides::default(),
        )
        .unwrap();
        assert!(!resolved[0].async_api);
    }

    #[test]
    fn external_std_defaults_to_false() {
        let cfg = parse("[generate]\n");
        let declared = [DeclaredLang {
            language: "rust".into(),
            lang_version: "1.80".into(),
        }];
        let resolved = resolve(&cfg, &declared, Path::new("/x"), &Overrides::default()).unwrap();
        assert!(!resolved[0].external_std);
    }

    #[test]
    fn external_std_section_applies_to_every_target() {
        let cfg = parse("[generate]\nexternal_std = true\n");
        let declared = [DeclaredLang {
            language: "rust".into(),
            lang_version: "1.80".into(),
        }];
        let resolved = resolve(&cfg, &declared, Path::new("/x"), &Overrides::default()).unwrap();
        assert!(resolved[0].external_std);
    }

    #[test]
    fn target_external_std_wins_over_section() {
        let cfg = parse(
            "[generate]\nexternal_std = true\n\n\
             [[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n\
             external_std = false\n",
        );
        let declared = [];
        let resolved = resolve(&cfg, &declared, Path::new("/x"), &Overrides::default()).unwrap();
        assert!(!resolved[0].external_std);
    }

    #[test]
    fn flag_wins_over_everything_for_external_std() {
        let cfg = parse("[generate]\nexternal_std = false\n");
        let declared = [DeclaredLang {
            language: "rust".into(),
            lang_version: "1.80".into(),
        }];
        let ov = Overrides {
            external_std: Some(true),
            ..Default::default()
        };
        let resolved = resolve(&cfg, &declared, Path::new("/x"), &ov).unwrap();
        assert!(resolved[0].external_std);
    }

    fn rust() -> [DeclaredLang; 1] {
        [DeclaredLang {
            language: "rust".into(),
            lang_version: "1.85.0".into(),
        }]
    }

    #[test]
    fn dependencies_are_inlined_unless_linked() {
        let resolved = resolve(&parse(""), &rust(), Path::new("/x"), &Overrides::default()).unwrap();
        assert!(!resolved[0].link_dependencies);

        let cfg = parse("[generate]\ndependencies = \"link\"\n");
        let resolved = resolve(&cfg, &rust(), Path::new("/x"), &Overrides::default()).unwrap();
        assert!(resolved[0].link_dependencies);
    }

    #[test]
    fn target_and_flag_dependencies_win_in_turn() {
        let cfg = parse(
            "[generate]\ndependencies = \"link\"\n\n\
             [[generate.target]]\nlanguage = \"rust\"\ndependencies = \"inline\"\n",
        );
        let resolved = resolve(&cfg, &rust(), Path::new("/x"), &Overrides::default()).unwrap();
        assert!(!resolved[0].link_dependencies);

        let ov = Overrides { dependencies: Some("link"), ..Default::default() };
        let resolved = resolve(&cfg, &rust(), Path::new("/x"), &ov).unwrap();
        assert!(resolved[0].link_dependencies);
    }

    #[test]
    fn a_linked_dependencys_generation_overrides_flatten_and_versions() {
        let cfg = parse(
            "[generate]\npackage_versions = \"all\"\n\n\
             [[generate.target]]\nlanguage = \"rust\"\nmode = \"lib\"\n",
        );
        let ov = Overrides {
            target: Some("rust"),
            flatten: Some(true),
            package_versions: Some(VersionSpec::Latest),
            ..Default::default()
        };
        let resolved = resolve(&cfg, &rust(), Path::new("/x"), &ov).unwrap();
        assert!(resolved[0].flatten);
        assert_eq!(resolved[0].versions, VersionSpec::Latest);

        let resolved = resolve(&cfg, &rust(), Path::new("/x"), &Overrides::default()).unwrap();
        assert!(!resolved[0].flatten);
        assert_eq!(resolved[0].versions, VersionSpec::All);
    }

    #[test]
    fn an_unknown_dependencies_value_is_refused() {
        let cfg = parse("[generate]\ndependencies = \"vendor\"\n");
        let err = resolve(&cfg, &rust(), Path::new("/x"), &Overrides::default()).unwrap_err();
        assert!(err.to_string().contains("expected `inline` or `link`"), "{err}");
    }

    #[test]
    fn a_dependency_package_is_a_path_or_a_pinned_repository() {
        let cfg = parse(
            "[[generate.target]]\nlanguage = \"rust\"\ndependencies = \"link\"\n\n\
             [generate.target.dependency.shared]\npath = \"../shared-rs\"\n\n\
             [generate.target.dependency.base]\npackage = \"acme-base\"\n\
             git = \"https://example.com/base\"\nrev = \"abc123\"\n",
        );
        let resolved = resolve(&cfg, &rust(), Path::new("/x"), &Overrides::default()).unwrap();
        let packages = &resolved[0].dependency_packages;
        assert_eq!(
            packages["shared"],
            ResolvedDependencyPackage {
                package: None,
                source: DependencySource::Path(Path::new("/x").join("../shared-rs")),
            }
        );
        assert_eq!(
            packages["base"],
            ResolvedDependencyPackage {
                package: Some("acme-base".into()),
                source: DependencySource::Git {
                    url: "https://example.com/base".into(),
                    rev: "abc123".into(),
                },
            }
        );
    }

    #[test]
    fn a_dependency_package_says_where_it_is_once() {
        for (body, says) in [
            ("git = \"https://example.com/base\"\n", "without `rev`"),
            ("rev = \"abc123\"\n", "without `git`"),
            ("package = \"acme-base\"\n", "with `path`, or `git` and `rev`"),
            ("path = \"../base\"\ngit = \"https://example.com/base\"\nrev = \"abc\"\n", "both `path` and `git`"),
        ] {
            let cfg = parse(&format!(
                "[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n\n[generate.target.dependency.base]\n{body}"
            ));
            let err = resolve(&cfg, &rust(), Path::new("/x"), &Overrides::default()).unwrap_err();
            assert!(err.to_string().contains(says), "{body}: {err}");
        }
    }

    #[test]
    fn validate_on_decode_defaults_to_collect() {
        let cfg = parse("[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n");
        let resolved = resolve(&cfg, &[], Path::new("/x"), &Overrides::default()).unwrap();
        assert_eq!(resolved[0].validate_on_decode, ValidateOnDecode::Collect);
        assert_eq!(resolved[0].validate_on_decode_off, None);
    }

    #[test]
    fn validate_on_decode_target_wins_over_section_and_the_flag_over_both() {
        let cfg = parse(
            "[generate]\nvalidate_on_decode = { off = \"a hot path\" }\n\n\
             [[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n\
             validate_on_decode = \"first\"\n",
        );
        let resolved = resolve(&cfg, &[], Path::new("/x"), &Overrides::default()).unwrap();
        assert_eq!(resolved[0].validate_on_decode, ValidateOnDecode::First);

        let ov = Overrides {
            validate_on_decode: Some("collect"),
            ..Default::default()
        };
        let resolved = resolve(&cfg, &[], Path::new("/x"), &ov).unwrap();
        assert_eq!(resolved[0].validate_on_decode, ValidateOnDecode::Collect);
    }

    #[test]
    fn validate_on_decode_off_carries_its_reason() {
        let cfg = parse(
            "[generate]\nvalidate_on_decode = { off = \"checked upstream\" }\n\n\
             [[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n",
        );
        let resolved = resolve(&cfg, &[], Path::new("/x"), &Overrides::default()).unwrap();
        assert_eq!(resolved[0].validate_on_decode, ValidateOnDecode::Off);
        assert_eq!(
            resolved[0].validate_on_decode_off.as_deref(),
            Some("checked upstream")
        );
    }

    #[test]
    fn a_bare_off_or_an_empty_reason_is_refused_with_the_fix() {
        for (written, expected) in [
            (
                "\"off\"",
                "write `validate_on_decode = { off = \"why\" }` in comline.toml",
            ),
            ("{ off = \" \" }", "turning validators off needs a reason"),
        ] {
            let cfg = parse(&format!(
                "[generate]\nvalidate_on_decode = {written}\n\n\
                 [[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n"
            ));
            let error = resolve(&cfg, &[], Path::new("/x"), &Overrides::default()).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
        let cfg = parse("[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n");
        let ov = Overrides {
            validate_on_decode: Some("off"),
            ..Default::default()
        };
        let error = resolve(&cfg, &[], Path::new("/x"), &ov).unwrap_err();
        assert!(
            error.to_string().contains("`--validate-on-decode`"),
            "{error}"
        );
    }

    #[test]
    fn default_envelope_says_it_moved_to_config_idp() {
        let cfg = parse("[generate]\ndefault_envelope = \"json-rpc\"\n");
        let declared = [DeclaredLang {
            language: "rust".into(),
            lang_version: "1.80".into(),
        }];
        let error = resolve(&cfg, &declared, Path::new("/x"), &Overrides::default()).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("moved from comline.toml to config.idp"),
            "{message}"
        );
        // The hint is ready to paste, in the canonical spelling.
        assert!(
            message.contains("wire = { envelope = \"jsonrpc@1\" }"),
            "{message}"
        );
    }

    #[test]
    fn a_target_default_envelope_says_it_moved_too() {
        let cfg = parse(
            "[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n\
             default_envelope = \"comline.call@1\"\n",
        );
        let error = resolve(&cfg, &[], Path::new("/x"), &Overrides::default()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("wire = { envelope = \"comline.call@1\" }"),
            "{error}"
        );
    }

    #[test]
    fn an_unknown_validate_on_decode_names_the_accepted_values() {
        let cfg = parse(
            "[generate]\nvalidate_on_decode = \"always\"\n\n\
                         [[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n",
        );
        let error = resolve(&cfg, &[], Path::new("/x"), &Overrides::default()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "`validate_on_decode = \"always\"` for target `rust` (`[generate]`) - expected `collect`, \
             `first` or `{ off = \"why\" }`"
        );
    }

    #[test]
    fn a_targets_wire_overrides_the_sections_by_canonical_name() {
        let cfg: ComlineToml = toml::from_str(
            "[generate]\n\
             wire = { \"jsonrpc@1\" = \"section::Rpc\", \"com.acme.cbor@1\" = \"section::Cbor\" }\n\
             [[generate.target]]\n\
             language = \"rust\"\n\
             wire = { \"json-rpc\" = { type = \"mine::Rpc\", package = \"mine\", version = \"1\" } }\n",
        )
        .unwrap();
        let merged = merge_wire(&cfg.generate.wire, &cfg.generate.targets[0].wire);
        let keys: Vec<&str> = merged.keys().map(String::as_str).collect();
        assert_eq!(keys, ["com.acme.cbor@1", "jsonrpc@1"]);
        assert_eq!(merged["jsonrpc@1"].type_path, "mine::Rpc");
        assert_eq!(merged["jsonrpc@1"].package.as_deref(), Some("mine"));
        assert_eq!(merged["com.acme.cbor@1"].type_path, "section::Cbor");
        assert_eq!(merged["com.acme.cbor@1"].package, None);
    }

    fn target(fields: &str) -> Result<ResolvedTarget> {
        let cfg = parse(&format!(
            "[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n{fields}"
        ));
        resolve(&cfg, &[], Path::new("/x"), &Overrides::default()).map(|mut t| t.remove(0))
    }

    #[test]
    fn the_default_layout_renders_every_variable_it_uses() {
        let t = target("").unwrap();
        assert_eq!(
            t.dest_for("app::chat", "rs", "1", "").unwrap(),
            Path::new("/x/generated/rust/app::chat.rs")
        );
    }

    #[test]
    fn a_layout_takes_all_six_variables_with_or_without_spaces() {
        let t = target(
            "layout = \"{{ language }}-{{lang_version}}/{{spec_version}}/{{package_version}}/\
             {{namespace}}.{{ext}}\"\n",
        )
        .unwrap();
        assert_eq!(
            t.dest_for("app/chat", "rs", "2", "0.3.0").unwrap(),
            Path::new("/x/generated/rust-1.85.0/2/0.3.0/app/chat.rs")
        );
    }

    /// One pass: a value is never rendered again, and nothing is escaped.
    #[test]
    fn a_value_is_written_as_it_is() {
        let t = target("layout = \"{{namespace}}\"\n").unwrap();
        assert_eq!(
            t.dest_for("{{ext}}&<x>", "rs", "", "").unwrap(),
            Path::new("/x/generated/{{ext}}&<x>")
        );
    }

    #[test]
    fn an_unknown_variable_is_an_error_that_lists_them() {
        let error = target("layout = \"{{lang}}/{{namespace}}\"\n")
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "target `rust`: bad `layout` `{{lang}}/{{namespace}}`: no variable `lang` - it can use \
             `{{language}}`, `{{namespace}}`, `{{ext}}`, `{{lang_version}}`, `{{spec_version}}`, \
             `{{package_version}}`"
        );
    }

    /// `layout` used to be rendered with Handlebars; its blocks, partials,
    /// raw output and comments aren't placeholders.
    #[test]
    fn handlebars_beyond_a_variable_is_an_error() {
        for layout in [
            "{{#if ext}}x{{/if}}",
            "{{> partial}}",
            "{{{namespace}}}",
            "{{! comment }}",
            "{{namespace.0}}",
            "{{}}",
        ] {
            let error = check_layout(layout).unwrap_err().to_string();
            assert!(
                error.ends_with("isn't a placeholder - `layout` only takes `{{variable}}`"),
                "{layout}: {error}"
            );
        }
    }

    #[test]
    fn an_unclosed_placeholder_is_an_error_and_lone_braces_are_text() {
        assert_eq!(
            check_layout("{{namespace").unwrap_err().to_string(),
            "bad `layout` `{{namespace`: a `{{` is never closed"
        );
        let t = target("layout = \"{a}/}}{{namespace}}{\"\n").unwrap();
        assert_eq!(
            t.dest_for("n", "rs", "", "").unwrap(),
            Path::new("/x/generated/{a}/}}n{")
        );
    }

    #[test]
    fn the_mode_is_parsed_and_an_unknown_one_named() {
        assert_eq!(target("mode = \"lib\"\n").unwrap().mode, Mode::Lib);
        assert_eq!(target("").unwrap().mode, Mode::Code);
        assert_eq!(
            target("mode = \"dylib\"\n").unwrap_err().to_string(),
            "target `rust`: mode `dylib` is not supported (available: `code`, `lib`)"
        );
    }

    #[test]
    fn a_lib_crate_lands_under_the_language_unless_flattened() {
        let t = target("mode = \"lib\"\n").unwrap();
        assert_eq!(t.lib_root(), Path::new("/x/generated/rust"));
        assert!(t.ignored_settings().is_empty());
        let t = target("mode = \"lib\"\nflatten = true\n").unwrap();
        assert_eq!(t.lib_root(), Path::new("/x/generated"));
    }

    #[test]
    fn settings_the_mode_ignores_are_named() {
        let t = target("mode = \"lib\"\nlayout = \"{{namespace}}\"\n").unwrap();
        assert_eq!(
            t.ignored_settings(),
            ["target `rust`: `layout` (`{{namespace}}`) has no effect in `lib` mode — the crate \
              lands at `<out>/rust/`"]
        );
        let t = target("flatten = true\n").unwrap();
        assert_eq!(
            t.ignored_settings(),
            ["target `rust`: `flatten` has no effect in `code` mode — it only changes where a \
              `lib`-mode crate lands"]
        );
    }

    #[test]
    fn a_target_names_its_package() {
        let t = target("mode = \"lib\"\npackage_name = \"shared-types_async2\"\n").unwrap();
        assert_eq!(t.package_name.as_deref(), Some("shared-types_async2"));
        assert!(t.ignored_settings().is_empty());
        assert_eq!(target("mode = \"lib\"\n").unwrap().package_name, None);

        let t = target("package_name = \"shared-async\"\n").unwrap();
        assert_eq!(
            t.ignored_settings(),
            ["target `rust`: `package_name` has no effect in `code` mode — it names the package \
              a `lib`-mode target writes"]
        );

        for bad in [
            "", "Shared", "2shared", "-shared", "a::b", "@scope/a", "a b",
        ] {
            let err = target(&format!("package_name = \"{bad}\"\n"))
                .unwrap_err()
                .to_string();
            assert_eq!(
                err,
                format!(
                    "target `rust`: `package_name = \"{bad}\"` - a package name is lowercase \
                     letters, digits, `-` and `_`, starting with a letter"
                )
            );
        }
    }

    #[test]
    fn several_versions_need_code_mode_and_a_package_version_in_the_layout() {
        let lib = target("mode = \"lib\"\n").unwrap();
        assert!(lib.check_version_count(1).is_ok());
        assert_eq!(
            lib.check_version_count(2).unwrap_err().to_string(),
            "target `rust`: `lib` mode does not support multiple package versions yet"
        );
        assert_eq!(
            target("").unwrap().check_version_count(3).unwrap_err().to_string(),
            "target `rust` selects 3 versions but its `layout` has no `{{package_version}}` — every \
             version would write to the same paths"
        );
        let versioned = target("layout = \"{{ package_version }}/{{namespace}}.{{ext}}\"\n").unwrap();
        assert!(versioned.check_version_count(3).is_ok());
    }

    /// cli#192: with `dependencies = "link"` too, each version linking the
    /// copy of a dependency it was built against.
    #[test]
    fn several_versions_can_link_their_dependencies() {
        let linked = target(
            "layout = \"{{package_version}}/{{namespace}}.{{ext}}\"\ndependencies = \"link\"\n",
        )
        .unwrap();
        assert!(linked.check_version_count(2).is_ok());
    }

    /// `[variants]` names each of a package's other files, and the choice
    /// of one, `[generate.variants]`, parses beside the targets.
    #[test]
    fn variants_are_declared_by_name_and_chosen_by_dependency() {
        let cfg = parse(
            "[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n\n\
             [generate.variants]\nshared = \"async\"\n\n\
             [variants]\nasync = \"comline.async.toml\"\n",
        );
        assert_eq!(cfg.variants["async"], "comline.async.toml");
        assert_eq!(cfg.generate.variants["shared"], "async");
        assert!(resolve(&cfg, &[], Path::new("/x"), &Overrides::default()).is_ok());

        let declaring = |name: &str| {
            let cfg = parse(&format!(
                "[[generate.target]]\nlanguage = \"rust\"\nlang_version = \"1.85.0\"\n\n[variants]\n\"{name}\" = \"other.toml\"\n"
            ));
            resolve(&cfg, &[], Path::new("/x"), &Overrides::default())
                .err()
                .map(|e| e.to_string())
        };
        assert_eq!(
            declaring("default").as_deref(),
            Some("`[variants]` declares `default`, which is the package's own comline.toml")
        );
        for bad in ["Async", "2fast", "a b", ""] {
            assert_eq!(
                declaring(bad),
                Some(format!(
                    "`[variants]` declares `{bad}` - a variant's name is lowercase letters, digits, \
                     `-` and `_`, starting with a letter"
                ))
            );
        }
        assert_eq!(declaring("async-2_x"), None);
    }
}

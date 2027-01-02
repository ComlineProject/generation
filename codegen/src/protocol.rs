//! The generator protocol: what a generator receives and answers, for the
//! built-ins linked into the CLI and for a generator running as its own
//! process alike.
//!
//! An external generator reads one CBOR-encoded [`Request`] from stdin and
//! writes one CBOR-encoded [`Response`] to stdout. CBOR here is the same
//! encoding `comline-core` stores its IR with (`.comline/`'s CAS), so the
//! [`FrozenUnit`]s in a request are exactly what a build froze. A Rust
//! generator binary is [`serve_stdio`] over its [`Registry`].
//!
//! The same programs can render documentation: a [`RenderRequest`] carries
//! a package's documentation model (`comline_core::doc`, as JSON) and the
//! renderer's options, and the answer is files, like [`GenerateRequest`]'s.
//! [`Description::renderers`] lists the renderers a program offers.
//!
//! **Several versions.** `comline doc` documents every version of a package
//! (generation#101) with one `Render` call per version, then one for the
//! site's index. A per-version call sets [`RenderOptions::version`], the
//! folder it lands in, so its pages can reach the site's shared files at
//! `../`; it carries that one version's model, exactly like a single-version
//! render, so a renderer that ignores the option still works. The index call
//! sets [`RenderOptions::versions`] (every version, each with its model, and
//! the changelog from the one before it) and is only sent to a renderer whose
//! [`RendererInfo::sites`] is true. Both are additive: the protocol version
//! stays.
//!
//! A [`Request`] states the protocol version and the IR format it was built
//! with; a generator refuses either one it doesn't accept, and says so in a
//! [`Response::Error`] naming both sides. Both start their header fields
//! first, and [`handle`] reads them before the body, so a mismatch is
//! reported even when the body has a shape this side doesn't know. `Describe`
//! and `Render` carry no IR, so they're answered whatever their IR format:
//! that's how a host learns which one a generator reads, and why a renderer
//! outlives a change of it. What a renderer reads is the documentation model,
//! which has its own version ([`RenderRequest::model_version`]).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::process::ExitCode;

use comline_core::package::build::cas::object_store::CURRENT_IR_FORMAT_VERSION;
use comline_core::package::build::cas::storage::{from_cbor, to_cbor};
use comline_core::schema::ir::frozen::unit::FrozenUnit;
use comline_core::schema::ir::frozen::unit_items;
use eyre::{eyre, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::docs;
use crate::features::{Support, SupportTable};
use crate::validation::ValidateOnDecode;
use crate::versions::{LangVersion, Versions};
use crate::{GeneratedFile, Generator, Mode, PackageMeta, Registry, Renderer};

/// This protocol's version. `0` while Comline is in its early days: until
/// 1.0 it may change incompatibly, and the number moves when it does.
///
/// An additive change keeps it: a new field with a default, or a new request
/// a program is only sent once its [`Description`] says it handles it
/// (`Render`, which only goes to a program listing renderers).
pub const PROTOCOL_VERSION: u32 = 0;

/// The IR format this build of `comline-core` freezes and reads: the
/// `.comline/` stamp. A request carries it in [`Request::ir_format`].
pub const IR_FORMAT: u32 = CURRENT_IR_FORMAT_VERSION;

/// What the CLI sends a generator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// The protocol version the sender speaks: [`PROTOCOL_VERSION`].
    pub protocol: u32,
    /// The IR format of every [`FrozenUnit`] in the body: [`IR_FORMAT`].
    /// [`RequestBody::Describe`] and [`RequestBody::Render`] have none, and are
    /// answered whatever this is.
    pub ir_format: u32,
    pub body: RequestBody,
}

impl Request {
    /// `body`, stamped with this build's protocol and IR format.
    pub fn new(body: RequestBody) -> Self {
        Request {
            protocol: PROTOCOL_VERSION,
            ir_format: IR_FORMAT,
            body,
        }
    }

    pub fn describe() -> Self {
        Self::new(RequestBody::Describe)
    }

    pub fn generate(request: GenerateRequest) -> Self {
        Self::new(RequestBody::Generate(request))
    }

    pub fn render(request: RenderRequest) -> Self {
        Self::new(RequestBody::Render(request))
    }
}

/// What a [`Request`] asks for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RequestBody {
    /// Which languages, versions, protocol versions and IR formats the
    /// generator handles: [`Response::Describe`].
    Describe,
    /// Generate one target: [`Response::Generate`].
    Generate(GenerateRequest),
    /// Render a package's documentation: [`Response::Render`]. Only sent to
    /// a program whose [`Description::renderers`] lists the renderer.
    Render(RenderRequest),
}

/// Render a package's documentation with one renderer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenderRequest {
    /// The renderer's id, from [`Description::renderers`]: `markdown`.
    pub renderer: String,
    /// The model's version (`comline_core::doc::DOC_MODEL_VERSION`), readable
    /// without parsing `model`: a renderer refuses one it doesn't list.
    pub model_version: u32,
    /// The documentation model as JSON text, in the shape of its JSON
    /// Schema (`schemas/doc-model.json` in core).
    pub model: String,
    pub options: RenderOptions,
}

/// What a renderer is told besides the model. Every renderer accepts every
/// option and ignores the ones it has no use for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderOptions {
    /// Where each dependency's documentation lives: a dependency's name (as
    /// the package names it, or `std`) to the base URL of its rendered docs.
    /// A type from a dependency listed here links to it; one that isn't is
    /// plain text.
    #[serde(default)]
    pub links: BTreeMap<String, String>,

    /// Set when this render is one version of a multi-version site: the
    /// version's folder name (`0.2.0`, `0.3.0-dev.2`, `unreleased`). The
    /// output lands in `<site>/<version>/`, so the site's shared files are
    /// at `../` (for the HTML renderer, `../versions.js` feeds the version
    /// picker). Unset, the render is a site of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    
    /// Set for a site's index render: every documented version, oldest
    /// first. The output lands at the site's root, next to the version
    /// folders. The request's own `model` is the newest version's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub versions: Vec<SiteVersion>,
    
    /// Plain-text notes for every page of this version: what its
    /// documentation lacks (a version built before headers were frozen has
    /// none, and built versions have no wire tables yet).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// One version of a multi-version site, for its index render.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteVersion {
    /// Its folder name: the full version (`0.2.0`, `0.3.0-dev.2`), or
    /// `unreleased` for the working tree's changes since the last build.
    pub id: String,
    
    /// The release it belongs to: itself for a release, the release a dev
    /// build leads to (`0.3.0` for `0.3.0-dev.2`), `unreleased` for the
    /// working tree. A picker groups by it.
    pub release: String,
    
    pub kind: VersionKind,
    
    /// Its documentation model as JSON, like [`RenderRequest::model`]. Its
    /// `changelog` holds what changed since the version before it in the
    /// list (none for the first), computed by core's rules.
    pub model: String,
}

/// What kind of version a [`SiteVersion`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionKind {
    Release,
    Dev,
    Unreleased,
}

impl VersionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            VersionKind::Release => "release",
            VersionKind::Dev => "dev",
            VersionKind::Unreleased => "unreleased",
        }
    }
}

/// The language and version a target declared: `rust#1.85.0` is
/// `{ language: "rust", version: "1.85.0" }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetLanguage {
    pub language: String,
    pub version: String,
}

/// Everything a generator needs for one target: every schema in the package
/// (namespace + IR), the mode, the package identity and the target's
/// options. Built-ins receive this directly, external generators inside a
/// [`Request`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GenerateRequest {
    pub mode: Mode,
    /// Every schema in the package: its namespace, and its frozen IR.
    pub schemas: Vec<(String, Vec<FrozenUnit>)>,
    pub package: PackageMeta,
    /// The language and version the target declared, which is also what
    /// selected this generator. A generator records the version in whatever
    /// its own ecosystem's manifest calls that (`rust-version` in a
    /// `Cargo.toml`), and ignores it otherwise - `Mode::Code` has no
    /// manifest to put it in.
    pub target: TargetLanguage,
    /// The package's wire format (`config.idp`'s `wire.format`), canonical:
    /// `comline.packed@1` (the default), `json@1` or `msgpack@1`. What the generated
    /// code encodes with, except for JSON-RPC protocols, which carry JSON.
    ///
    /// There's no envelope here: core writes the package's `wire.envelope`
    /// into each protocol's IR, where [`crate::connections::envelope`] reads
    /// it.
    pub wire_format: String,
    /// `comline.toml`'s `[generate] external_std` - `true` means `std`
    /// should be referenced as its own crate instead of inlined into this
    /// package's own generated output. Only a generator that knows how to
    /// do that (today, Rust's) acts on it; others ignore it.
    pub external_std: bool,
    /// `comline.toml`'s `[generate] validate_on_decode` - whether decoding a
    /// value runs its `@validators` checks. A generator that emits no checks
    /// ignores it.
    pub validate_on_decode: ValidateOnDecode,
    /// `comline.toml`'s `[generate] async` - whether protocols on a
    /// connection get async handlers and senders instead of blocking ones. A
    /// generator whose output is async anyway, or that has no connections,
    /// ignores it.
    pub async_api: bool,
    /// The implementation each wire entry the package uses maps to in this
    /// target's language, by wire entry name (`comline.call@2`). Empty until
    /// wire entries are declared in `config.idp` (core#120).
    #[serde(default)]
    pub wire: BTreeMap<String, WireMapping>,
    /// The package version's facts (`comline_core::compat`): wire numbers,
    /// lines, shape and parameter hashes, the package id. Only for a
    /// package with a protocol that needs them (`comline.call@3`, which calls
    /// by wire number, or `comline.handshake@2`: [`crate::facts::needed_in`]), and `None`
    /// otherwise, which leaves the request as it was before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facts: Option<crate::facts::PackageFacts>,
    /// The names the package gives its dependencies (`std` is always one).
    /// Their schemas are in [`schemas`](Self::schemas), prefixed with the
    /// name, and generated as the package's own are; but their protocols
    /// aren't the package's to put on its connection (see
    /// [`crate::connections::reached`]), so none is addressed, checked or
    /// put on it. Empty for a package without dependencies, and from a
    /// sender that predates the field, which leaves only `std` out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<String>,
    /// Which package each schema came from, by its namespace in the canonical
    /// `::` form (`greeting::hello`): the package's own, a dependency's, or
    /// `std`'s. This is what [`connections::is_dependency`] and
    /// [`connections::reached`] read; [`dependencies`](Self::dependencies) is
    /// what they fall back to for a schema it has no entry for, which is a
    /// sender that predates it. Empty from such a sender.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provenance: BTreeMap<String, Provenance>,
    /// The dependencies referenced as their own package instead of inlined,
    /// by the name the package gives them (`comline.toml`'s
    /// `[generate] dependencies = "link"`). Their schemas stay in
    /// [`schemas`](Self::schemas), for references to resolve against, but
    /// aren't emitted: [`crate::linking::split`]. Only a generator that
    /// supports [`crate::features::Feature::LinkedDependencies`] takes it.
    /// Empty when every dependency is inlined, and from a sender that
    /// predates the field.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub linked: BTreeMap<String, LinkedPackage>,
    /// The package's named connection sets (`@connection`), by name: each runs
    /// on a connection of its own, and there's none for the whole package
    /// ([`crate::sets`]). Only a generator that supports
    /// [`crate::features::Feature::ConnectionSets`] is sent them
    /// ([`crate::sets::refusal`]). Empty for a package without any, and from a
    /// sender that predates the field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connection_sets: Vec<ConnectionSet>,
}

/// A named set of protocols that runs on a connection of its own (core's
/// `connection_sets::ConnectionSet`, on the wire). Each wire entry is the set's
/// own, else the package's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionSet {
    /// As `@connection` names it: lowercase `snake_case`. What's generated for
    /// it is named `<name>_connection`, in the language's casing.
    pub name: String,
    /// Canonical, as [`GenerateRequest::wire_format`].
    pub format: String,
    /// Canonical.
    pub envelope: String,
    /// Its protocols, in schema and declaration order.
    pub members: Vec<SetMember>,
}

/// A protocol of a [`ConnectionSet`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetMember {
    /// The schema it's declared in, canonical (`chat::admin`).
    pub namespace: String,
    pub name: String,
    /// The handshake it runs in the set. Its name and wire parameters are the
    /// same for every member; its policies may not be.
    pub handshake: SetHandshake,
}

/// A handshake with its parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetHandshake {
    /// Canonical.
    pub name: String,
    /// Those that aren't at their default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, String>,
}

/// A dependency generated as its own package, which the generated code
/// references and its manifest depends on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedPackage {
    /// The package's name in its own manifest (a crate's `name`), which the
    /// manifest entry names; the code refers to it by the dependency's name,
    /// or by `alias`.
    pub package: String,
    /// Where the manifest finds it.
    pub source: PackageSource,
    /// The name the code and the manifest entry call it by, when it isn't
    /// the dependency's: a second copy of one dependency, for an older
    /// version of the package (cli#192), or one crate two dependency names
    /// reach (cli#190). `None` from a sender that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// The IR hash of each of its own schemas, by the schema's namespace in it
    /// (`geo`, not `shared::geo`), as its own compile froze them: what its
    /// package states of itself. What the request's schemas hash to can
    /// differ, as they name the dependency's own dependencies the way the
    /// package being generated does ([`crate::linking::Linked::ir_hash`]).
    /// Empty from a sender that predates the field.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ir_hashes: BTreeMap<String, u64>,
}

impl LinkedPackage {
    /// The name the code calls the package by: `alias`, else `dependency`,
    /// the name the package gives the dependency.
    pub fn code_name<'a>(&'a self, dependency: &'a str) -> &'a str {
        self.alias.as_deref().unwrap_or(dependency)
    }
}

/// Where a [`LinkedPackage`] is found, as a manifest entry says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageSource {
    /// A directory, relative to the generated package's root.
    Path(String),
    /// A git repository at a revision.
    Git { url: String, rev: String },
}

/// Which package a schema of a request came from (core's
/// `schema::ir::provenance::Provenance`, on the wire).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    /// The package being generated.
    Own,
    /// A dependency, by the name the package gives it.
    Dependency(String),
    /// The standard library.
    Std,
}

impl From<comline_core::schema::ir::provenance::Provenance> for Provenance {
    fn from(provenance: comline_core::schema::ir::provenance::Provenance) -> Self {
        use comline_core::schema::ir::provenance::Provenance as Core;
        match provenance {
            Core::Own => Provenance::Own,
            Core::Dependency(name) => Provenance::Dependency(name),
            Core::Std => Provenance::Std,
        }
    }
}

/// Where a request's schemas came from, as the functions that tell the
/// package's own protocols from its dependencies' read it: the request's
/// provenance, and the names it falls back to without one. Cheap to copy; made
/// by [`GenerateRequest::packages`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Packages<'a> {
    provenance: Option<&'a BTreeMap<String, Provenance>>,
    dependencies: &'a [String],
}

impl<'a> Packages<'a> {
    /// Only the names a package gives its dependencies: what a request from a
    /// sender that predates provenance has. `std` is always one.
    pub fn named(dependencies: &'a [String]) -> Self {
        Packages { provenance: None, dependencies }
    }

    /// A request's provenance, and the names it falls back to for a schema
    /// the provenance has no entry for.
    pub fn of(dependencies: &'a [String], provenance: &'a BTreeMap<String, Provenance>) -> Self {
        Packages { provenance: Some(provenance), dependencies }
    }

    /// Whether the schema `namespace` (in either spelling) is a dependency's
    /// or `std`'s, rather than the package's own.
    pub fn is_dependency(&self, namespace: &str) -> bool {
        let namespace = crate::facts::canonical_namespace(namespace);
        if let Some(provenance) = self.provenance.and_then(|all| all.get(&namespace)) {
            return *provenance != Provenance::Own;
        }
        if crate::stdlib::is_std_namespace(&namespace) {
            return true;
        }
        namespace
            .split_once("::")
            .is_some_and(|(first, _)| self.dependencies.iter().any(|d| d == first))
    }

    /// The name the package gives the dependency the schema `namespace` (in
    /// either spelling) is from; `None` for its own schemas and `std`'s.
    pub fn dependency_of(&self, namespace: &str) -> Option<&'a str> {
        let namespace = crate::facts::canonical_namespace(namespace);
        if let Some(provenance) = self.provenance.and_then(|all| all.get(&namespace)) {
            return match provenance {
                Provenance::Dependency(name) => Some(name.as_str()),
                _ => None,
            };
        }
        let (first, _) = namespace.split_once("::")?;
        self.dependencies
            .iter()
            .find(|d| *d == first && !crate::stdlib::is_std_namespace(d))
            .map(String::as_str)
    }
}

impl GenerateRequest {
    /// Where the request's schemas came from.
    pub fn packages(&self) -> Packages<'_> {
        Packages { provenance: Some(&self.provenance), dependencies: &self.dependencies }
    }

    /// The request with each schema's namespace in the form a generator
    /// works with, as a path (`chat/admin`), made from its segments; borrowed
    /// when they all are already. The request itself carries the canonical
    /// form, `::`-joined (`chat::admin`), as the frozen IR and the facts do;
    /// a generator that needs a path for a file makes it from the segments,
    /// and this is where that is done once for all of them.
    pub fn in_path_form(&self) -> std::borrow::Cow<'_, GenerateRequest> {
        if !self.schemas.iter().any(|(namespace, _)| namespace.contains("::")) {
            return std::borrow::Cow::Borrowed(self);
        }
        let mut request = self.clone();
        for (namespace, _) in &mut request.schemas {
            *namespace = crate::facts::namespace_segments(namespace).collect::<Vec<_>>().join("/");
        }
        std::borrow::Cow::Owned(request)
    }

    /// The target's version, parsed.
    pub fn version(&self) -> Result<LangVersion> {
        LangVersion::parse(&self.target.version).ok_or_else(|| {
            eyre!(
                "`{}` isn't a version: expected dotted numbers, like `1.70.0`",
                self.target.version
            )
        })
    }

    /// Whether the target's version is at least `boundary`, one of the
    /// generator's own [`Versions`] boundaries: how a generator picks output
    /// that needs a newer toolchain. An unparsable version counts as the
    /// floor; [`crate::features::refuse_unsupported`] has already refused it.
    pub fn at_least(&self, boundary: &str) -> bool {
        match (
            LangVersion::parse(&self.target.version),
            LangVersion::parse(boundary),
        ) {
            (Some(version), Some(boundary)) => version >= boundary,
            _ => false,
        }
    }
}

/// Where one wire entry's implementation lives in the target's language, and
/// what an envelope's profile states that decides what's generated for it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireMapping {
    /// The type implementing it: `comline_runtime::contract::Call2Envelope`.
    pub type_path: String,
    /// The package it comes from, for a `lib` build's manifest.
    #[serde(default)]
    pub package: Option<String>,
    /// That package's version requirement.
    #[serde(default)]
    pub version: Option<String>,
    /// The grammar an envelope writes a payload into (`json`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grammar: Option<String>,
    /// How an envelope's frames say what they call (`by_name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<String>,
    /// Whether it's a format, an envelope or a handshake, as its declaration
    /// says. `None` for a consumer's override of something nothing declares,
    /// and from a sender that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<comline_core::wire::WireKind>,
    /// Every fact its profile states, by name (`calls = by_name`,
    /// `protocol = named`), as its declaration froze them: what a generator
    /// asks of any wire entry, official or not ([`crate::wire::fact`]).
    /// Empty from a sender that predates it, which still sends `grammar` and
    /// `calls`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facts: BTreeMap<String, String>,
}

/// What a generator answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Describe(Description),
    Generate(Generated),
    /// The rendered documentation, as files.
    Render(Generated),
    /// The request was refused or generation failed.
    Error {
        message: String,
    },
}

/// A generator's answer to [`RequestBody::Describe`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Description {
    /// One entry per generator: a language with several floors has several.
    pub languages: Vec<LanguageInfo>,
    /// The protocol versions it accepts, `(min, max)` inclusive.
    pub protocols: (u32, u32),
    /// The IR formats it accepts. They say nothing of its renderers, which are
    /// sent no IR.
    pub ir_formats: Vec<u32>,
    /// The documentation renderers it offers; empty for a program that only
    /// generates code (and for one that predates renderers).
    #[serde(default)]
    pub renderers: Vec<RendererInfo>,
}

/// One documentation renderer, as [`Description`] lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RendererInfo {
    /// Its id: `markdown`.
    pub id: String,
    /// The documentation model versions it reads.
    pub model_versions: Vec<u32>,
    /// Its version, part of `comline doc`'s cache key; empty when the
    /// program doesn't say.
    #[serde(default)]
    pub version: String,
    /// Whether it renders a multi-version site's index
    /// ([`RenderOptions::versions`]).
    #[serde(default)]
    pub sites: bool,
}

impl From<&Renderer> for RendererInfo {
    fn from(r: &Renderer) -> Self {
        RendererInfo {
            id: r.id.to_string(),
            model_versions: r.model_versions.to_vec(),
            version: r.version.to_string(),
            sites: r.sites,
        }
    }
}

/// One generator, as [`Description`] lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanguageInfo {
    /// `rust`, `typescript`: the name a congregation declares.
    pub id: String,
    /// The source file extension: `rs`, `ts`.
    pub ext: String,
    /// The generator's own version, not the language's; empty when the
    /// program doesn't say.
    #[serde(default)]
    pub version: String,
    pub versions: VersionsInfo,
    /// Its support, one entry per feature it states.
    pub support: Vec<SupportInfo>,
    /// Its documentation pages, by [`crate::docs::Topic::id`] to URL; empty
    /// for none (and for a generator that predates them).
    #[serde(default)]
    pub docs: BTreeMap<String, String>,
}

impl LanguageInfo {
    /// This generator's page for `topic`, if it has one.
    pub fn doc(&self, topic: docs::Topic) -> Option<&str> {
        self.docs.get(topic.id()).map(String::as_str)
    }
}

/// [`Versions`], owned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionsInfo {
    pub floor: String,
    pub changes: Vec<String>,
    pub verified_up_to: String,
    pub forward_compatible: bool,
}

impl From<Versions> for VersionsInfo {
    fn from(v: Versions) -> Self {
        VersionsInfo {
            floor: v.floor.to_string(),
            changes: v.changes.iter().map(|c| c.to_string()).collect(),
            verified_up_to: v.verified_up_to.to_string(),
            forward_compatible: v.forward_compatible,
        }
    }
}

/// One [`SupportTable`] entry, owned, by the stable ids
/// ([`crate::features::Feature::id`], [`crate::features::State::id`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupportInfo {
    pub feature: String,
    pub state: String,
    pub note: Option<String>,
    pub tracking: Option<String>,
    /// `(version, why)`: the version support starts at, if not the floor.
    pub since: Option<(String, String)>,
}

impl SupportInfo {
    pub fn table(table: SupportTable) -> Vec<SupportInfo> {
        table
            .iter()
            .map(|(feature, support)| SupportInfo::new(feature.id(), support))
            .collect()
    }

    fn new(feature: &str, s: &Support) -> Self {
        SupportInfo {
            feature: feature.to_string(),
            state: s.state.id().to_string(),
            note: s.note.map(str::to_string),
            tracking: s.tracking.map(str::to_string),
            since: s
                .since
                .map(|since| (since.version.to_string(), since.why.to_string())),
        }
    }
}

impl From<&Generator> for LanguageInfo {
    fn from(g: &Generator) -> Self {
        LanguageInfo {
            id: g.language.to_string(),
            ext: g.ext.to_string(),
            version: g.version.to_string(),
            versions: g.versions.into(),
            support: SupportInfo::table(g.support),
            docs: g
                .docs
                .iter()
                .map(|(topic, url)| (topic.id().to_string(), url.to_string()))
                .collect(),
        }
    }
}

/// A generator's answer to [`RequestBody::Generate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Generated {
    pub files: Vec<FileOut>,
    /// Anything worth telling the user that didn't stop generation.
    pub diagnostics: Vec<String>,
    /// How the files were generated (generation#180): a generator answering
    /// `Generate` states it, and a host compares it with the packages the
    /// output links. Absent from a renderer's answer, and from a generator
    /// that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<crate::fingerprint::Fingerprint>,
}

/// One generated file, relative to the target's output root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileOut {
    /// `/`-separated, relative, no `..`.
    pub path: String,
    pub contents: Vec<u8>,
}

impl From<GeneratedFile> for FileOut {
    fn from(f: GeneratedFile) -> Self {
        FileOut {
            path: path_string(&f.path),
            contents: f.contents.into_bytes(),
        }
    }
}

/// `path` with `/` separators on every platform.
fn path_string(path: &std::path::Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

impl FileOut {
    /// The path, as a relative [`PathBuf`].
    pub fn path_buf(&self) -> PathBuf {
        self.path.split('/').collect()
    }
}

/// `value` as one CBOR document, the CAS's encoding.
pub fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>> {
    to_cbor(value)
}

/// One CBOR document from `bytes`.
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    from_cbor(bytes)
}

/// A request's version fields alone, readable whatever its body is.
#[derive(Deserialize)]
struct Header {
    protocol: u32,
    ir_format: u32,
}

/// A request that decodes only if its body carries no IR.
#[derive(Deserialize)]
struct RequestWithoutIr {
    body: BodyWithoutIr,
}

#[derive(Deserialize)]
enum BodyWithoutIr {
    Describe,
    Render(RenderRequest),
}

/// What [`Registry`] answers to [`RequestBody::Describe`].
pub fn describe(registry: &Registry) -> Description {
    Description {
        languages: registry.generators().map(LanguageInfo::from).collect(),
        protocols: (PROTOCOL_VERSION, PROTOCOL_VERSION),
        ir_formats: vec![IR_FORMAT],
        renderers: registry.renderers().map(RendererInfo::from).collect(),
    }
}

/// Answers one request with `registry`'s generators. Never panics: a request
/// that doesn't decode, a version mismatch, an unknown target, a failed or
/// panicking generator all come back as [`Response::Error`].
pub fn respond(registry: &Registry, request: &[u8]) -> Response {
    let header: Header = match decode(request) {
        Ok(header) => header,
        Err(e) => {
            return error(format!(
                "the request isn't a generator protocol request: {e}"
            ))
        }
    };
    if header.protocol != PROTOCOL_VERSION {
        return error(format!(
            "the request speaks generator protocol {}, and this generator speaks protocol {PROTOCOL_VERSION}",
            header.protocol
        ));
    }
    if header.ir_format != IR_FORMAT {
        return match decode(request) {
            Ok(RequestWithoutIr { body: BodyWithoutIr::Describe }) => {
                Response::Describe(describe(registry))
            }
            Ok(RequestWithoutIr { body: BodyWithoutIr::Render(req) }) => render(registry, &req),
            Err(_) => error(format!(
                "the request carries IR format {}, and this generator reads IR format {IR_FORMAT}",
                header.ir_format
            )),
        };
    }
    let request: Request = match decode(request) {
        Ok(request) => request,
        Err(e) => return error(format!("the request doesn't decode: {e}")),
    };
    match request.body {
        RequestBody::Describe => Response::Describe(describe(registry)),
        RequestBody::Generate(req) => generate(registry, &req),
        RequestBody::Render(req) => render(registry, &req),
    }
}

fn render(registry: &Registry, req: &RenderRequest) -> Response {
    let Some(renderer) = registry.renderer(&req.renderer) else {
        let offered: Vec<&str> = registry.renderers().map(|r| r.id).collect();
        return error(format!(
            "no renderer `{}` here (offered: {})",
            req.renderer,
            if offered.is_empty() {
                "none".to_string()
            } else {
                offered.join(", ")
            }
        ));
    };
    if !renderer.model_versions.contains(&req.model_version) {
        return error(format!(
            "the request carries documentation model {}, and the `{}` renderer reads {:?}",
            req.model_version, renderer.id, renderer.model_versions
        ));
    }
    match catch_unwind(AssertUnwindSafe(|| (renderer.render)(req))) {
        Ok(Ok(files)) => Response::Render(Generated {
            files: files.into_iter().map(FileOut::from).collect(),
            diagnostics: vec![],
            fingerprint: None,
        }),
        Ok(Err(e)) => error(format!("{e:#}")),
        Err(panic) => error(format!(
            "the `{}` renderer panicked: {}",
            renderer.id,
            panic_message(&*panic)
        )),
    }
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "no message".to_string())
}

fn generate(registry: &Registry, req: &GenerateRequest) -> Response {
    let resolved = match registry.resolve(&req.target.language, &req.target.version) {
        Ok(resolved) => resolved,
        Err(e) => return error(e.to_string()),
    };
    let req = req.in_path_form();
    match catch_unwind(AssertUnwindSafe(|| (resolved.generator.generate)(&req))) {
        Ok(Ok(files)) => Response::Generate(Generated {
            files: files.into_iter().map(FileOut::from).collect(),
            diagnostics: vec![],
            fingerprint: Some(resolved.generator.fingerprint(&req)),
        }),
        Ok(Err(e)) => error(format!("{e:#}")),
        Err(panic) => error(format!(
            "the {} generator panicked: {}",
            req.target.language,
            panic_message(&*panic)
        )),
    }
}

fn error(message: String) -> Response {
    Response::Error { message }
}

/// [`respond`], encoded: request bytes in, response bytes out.
pub fn handle(registry: &Registry, request: &[u8]) -> Vec<u8> {
    let response = respond(registry, request);
    encode(&response)
        .or_else(|e| encode(&error(format!("the response doesn't encode: {e}"))))
        .unwrap_or_default()
}

/// A generator process's whole `main`: reads one [`Request`] from stdin,
/// answers it with `registry`, and writes the [`Response`] to stdout.
///
/// Exits successfully whenever a response was written, an error response
/// included; failing means stdin or stdout failed.
pub fn serve_stdio(registry: &Registry) -> ExitCode {
    let mut request = Vec::new();
    let response = match std::io::stdin().lock().read_to_end(&mut request) {
        Ok(_) => handle(registry, &request),
        Err(e) => {
            encode(&error(format!("couldn't read the request from stdin: {e}"))).unwrap_or_default()
        }
    };
    let mut stdout = std::io::stdout().lock();
    match stdout.write_all(&response).and_then(|()| stdout.flush()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("couldn't write the response to stdout: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The most a generator's files may add up to, in bytes: a response over it
/// is refused whole.
pub const GENERATED_CAP: usize = 256 * 1024 * 1024;

/// `items` as `a, b, c`, or `none`.
fn listed<T: std::fmt::Display>(items: impl Iterator<Item = T>) -> String {
    let all: Vec<String> = items.map(|i| i.to_string()).collect();
    if all.is_empty() {
        "none".to_string()
    } else {
        all.join(", ")
    }
}

/// Whether `description`, from the generator `name`, speaks this protocol
/// version and reads this IR format: the checks a host makes before sending
/// it anything else. A program that generates no language is sent no IR, so
/// its IR formats don't matter.
pub fn check_description(name: &str, description: &Description) -> std::result::Result<(), String> {
    let (min, max) = description.protocols;
    if !(min..=max).contains(&PROTOCOL_VERSION) {
        return Err(format!(
            "generator `{name}` speaks generator protocol {}, and this comline speaks protocol \
             {PROTOCOL_VERSION}",
            if min == max {
                min.to_string()
            } else {
                format!("{min} to {max}")
            },
        ));
    }
    if !description.languages.is_empty() && !description.ir_formats.contains(&IR_FORMAT) {
        return Err(format!(
            "generator `{name}` reads IR format {}, and this comline writes IR format {IR_FORMAT}",
            listed(description.ir_formats.iter()),
        ));
    }
    Ok(())
}

/// What the generator `name` answered a `Describe` request with, after the
/// checks [`check_description`] makes: an error response or another kind of
/// answer is refused. The counterpart of [`generated_files`] for `Generate`.
pub fn description(name: &str, response: Response) -> std::result::Result<Description, String> {
    let description = match response {
        Response::Describe(description) => description,
        Response::Error { message } => {
            return Err(format!("generator `{name}` refused to describe itself: {message}"))
        }
        Response::Generate(_) | Response::Render(_) => {
            return Err(format!("generator `{name}` answered `Describe` with generated files"))
        }
    };
    check_description(name, &description)?;
    Ok(description)
}

/// The one language `description`, from the generator `name`, offers: what
/// a target that names the generator and no language takes.
pub fn only_language(name: &str, description: &Description) -> std::result::Result<String, String> {
    let mut ids: Vec<&str> = description
        .languages
        .iter()
        .map(|l| l.id.as_str())
        .collect();
    ids.sort();
    ids.dedup();
    match ids.as_slice() {
        [one] => Ok(one.to_string()),
        [] => Err(format!("generator `{name}` describes no languages")),
        many => Err(format!(
            "generator `{name}` offers {}: set `language` on its `[[generate.target]]` to pick one",
            listed(many.iter().map(|l| format!("`{l}`")))
        )),
    }
}

/// The entry of `description`, from the generator `name`, for
/// `language#version`: the newest floor at or below the version, as the
/// registry picks among built-ins.
pub fn select<'d>(
    name: &str,
    description: &'d Description,
    language: &str,
    version: &str,
) -> std::result::Result<&'d LanguageInfo, String> {
    let offered: Vec<&LanguageInfo> = description
        .languages
        .iter()
        .filter(|l| l.id.eq_ignore_ascii_case(language))
        .collect();
    if offered.is_empty() {
        return Err(format!(
            "generator `{name}` doesn't generate `{language}`; it offers {}",
            listed(description.languages.iter().map(|l| format!("`{}`", l.id)))
        ));
    }
    let declared = LangVersion::parse(version).ok_or_else(|| {
        format!("`{language}#{version}`: `{version}` isn't a version - expected dotted numbers, like `1.70.0`")
    })?;
    offered
        .iter()
        .filter_map(|l| LangVersion::parse(&l.versions.floor).map(|floor| (floor, *l)))
        .filter(|(floor, _)| *floor <= declared)
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, l)| l)
        .ok_or_else(|| {
            format!(
                "generator `{name}` handles `{language}` from {} on, not `{version}`",
                listed(offered.iter().map(|l| format!("`{}`", l.versions.floor)))
            )
        })
}

/// Why `path` can't be a generated file's path, if it can't: it must be
/// relative, `/`-separated and normalized, so it stays under the target's
/// output directory on every platform.
pub fn check_path(path: &str) -> std::result::Result<(), &'static str> {
    if path.is_empty() {
        return Err("is empty");
    }
    if path.contains('\0') {
        return Err("contains a NUL");
    }
    if path.contains('\\') {
        return Err("contains a `\\` (a generated path is `/`-separated)");
    }
    if path.starts_with('/') {
        return Err("is absolute");
    }
    for component in path.split('/') {
        match component {
            "" => return Err("has an empty component"),
            "." | ".." => return Err("isn't normalized (it has a `.` or `..` component)"),
            c if c.contains(':') => return Err("has a `:` (a drive or stream prefix on Windows)"),
            _ => {}
        }
    }
    Ok(())
}

/// What `who` (`` generator `x` ``) answered a `Generate` request with, after
/// every check: an error response, a wrong answer, a bad path or more than
/// [`GENERATED_CAP`] is refused whole. Its `diagnostics` are for the host to
/// show.
pub fn generated_files(who: &str, response: Response) -> std::result::Result<Generated, String> {
    let generated = match response {
        Response::Generate(g) => g,
        Response::Error { message } => return Err(format!("{who}: {message}")),
        Response::Describe(_) => {
            return Err(format!("{who} answered `Generate` with a description"))
        }
        Response::Render(_) => {
            return Err(format!(
                "{who} answered `Generate` with rendered documentation"
            ))
        }
    };
    let mut total = 0usize;
    for file in &generated.files {
        check_path(&file.path).map_err(|why| {
            format!(
                "{who} returned the path `{}`, which {why}; nothing was written",
                file.path.escape_debug()
            )
        })?;
        total = total.saturating_add(file.contents.len());
    }
    if total > GENERATED_CAP {
        return Err(format!(
            "{who} generated {total} bytes, over the {GENERATED_CAP}-byte limit; nothing was written"
        ));
    }
    Ok(generated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use comline_core::schema::ir::frozen::unit::ConfigValue;

    #[test]
    fn paths_must_be_relative_and_normalized() {
        for good in ["a.rs", "a/b.rs", "src/lib.rs", "Cargo.toml", "a-b_c/d.e.ts"] {
            assert_eq!(check_path(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../x",
            "a/./b",
            "./a",
            "a//b",
            "a/",
            "C:/x",
            "C:x",
            "\\\\server\\share\\x",
            "a\\b",
            "a\0b",
            "..",
            ".",
        ] {
            assert!(check_path(bad).is_err(), "{bad:?}");
        }
    }

    fn two_floors() -> Description {
        let mut registry = Registry::new();
        for floor in ["1.60.0", "1.70.0"] {
            registry.register(Generator {
                language: "rust",
                ext: "rs",
                version: "0.1.0",
                generate: |_| Ok(vec![]),
                support: &[],
                docs: &[],
                api_revision: 1,
                parts: crate::fingerprint::no_parts,
                versions: Versions {
                    floor,
                    changes: &[],
                    verified_up_to: floor,
                    forward_compatible: true,
                },
            });
        }
        describe(&registry)
    }

    #[test]
    fn a_description_is_selected_from_by_the_newest_floor_at_or_below() {
        let description = two_floors();
        assert_eq!(check_description("gen", &description), Ok(()));
        assert_eq!(only_language("gen", &description), Ok("rust".to_string()));
        let picked = select("gen", &description, "Rust", "1.75.0").unwrap();
        assert_eq!(picked.versions.floor, "1.70.0");
        assert_eq!(
            select("gen", &description, "rust", "1.50").unwrap_err(),
            "generator `gen` handles `rust` from `1.60.0`, `1.70.0` on, not `1.50`"
        );
        assert_eq!(
            select("gen", &description, "go", "1.21").unwrap_err(),
            "generator `gen` doesn't generate `go`; it offers `rust`, `rust`"
        );
    }

    /// A `Describe` answer: the description, checked; anything else refused.
    #[test]
    fn a_description_is_taken_from_a_describe_answer_only() {
        let description = two_floors();
        assert_eq!(
            super::description("gen", Response::Describe(description.clone())),
            Ok(description.clone())
        );
        assert_eq!(
            super::description(
                "gen",
                Response::Error {
                    message: "no".into()
                }
            ),
            Err("generator `gen` refused to describe itself: no".to_string())
        );
        let generated = Response::Generate(Generated {
            files: vec![],
            diagnostics: vec![],
            fingerprint: None,
        });
        assert_eq!(
            super::description("gen", generated),
            Err("generator `gen` answered `Describe` with generated files".to_string())
        );
        let mut old = description;
        old.protocols = (PROTOCOL_VERSION + 1, PROTOCOL_VERSION + 1);
        assert!(super::description("gen", Response::Describe(old))
            .unwrap_err()
            .contains("speaks generator protocol"));
    }

    #[test]
    fn a_response_is_refused_whole() {
        let file = |path: &str| FileOut {
            path: path.into(),
            contents: vec![],
        };
        let ok = generated_files(
            "generator `gen`",
            Response::Generate(Generated {
                files: vec![file("a.rs")],
                diagnostics: vec!["note".into()],
                fingerprint: None,
            }),
        )
        .unwrap();
        assert_eq!(ok.diagnostics, ["note"]);
        assert_eq!(
            generated_files(
                "generator `gen`",
                Response::Generate(Generated {
                    files: vec![file("a.rs"), file("../x")],
                    diagnostics: vec![],
                    fingerprint: None,
                }),
            )
            .unwrap_err(),
            "generator `gen` returned the path `../x`, which isn't normalized (it has a `.` or `..` \
             component); nothing was written"
        );
        assert_eq!(
            generated_files("generator `gen`", Response::Error { message: "no".into() }).unwrap_err(),
            "generator `gen`: no"
        );
    }

    fn units() -> Vec<FrozenUnit> {
        vec![
            FrozenUnit::Namespace("demo".into()),
            FrozenUnit::Import(unit_items::Import { path: "std::Str".into(), alias: Some("S".into()), span: (3, 9) }),
            FrozenUnit::Property {
                name: "envelope".into(),
                value: ConfigValue::Str("comline.call@2".into()),
            },
        ]
    }

    #[test]
    fn a_requests_namespaces_are_made_paths_from_their_segments() {
        use std::borrow::Cow;
        let mut r = gen_request();
        r.schemas = vec![("api".into(), vec![]), ("chat::admin".into(), vec![]), ("chat/user".into(), vec![])];
        let paths = r.in_path_form();
        let names: Vec<_> = paths.schemas.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["api", "chat/admin", "chat/user"]);
        // The request itself is untouched, and one already in path form is
        // not copied.
        assert_eq!(r.schemas[1].0, "chat::admin");
        r.schemas.remove(1);
        assert!(matches!(r.in_path_form(), Cow::Borrowed(_)));
    }

    fn gen_request() -> GenerateRequest {
        GenerateRequest {
            mode: Mode::Lib,
            schemas: vec![("demo".into(), units()), ("other::nested".into(), vec![])],
            package: PackageMeta {
                name: "demo".into(),
                version: "1.2.3".into(),
            },
            target: TargetLanguage {
                language: "toy".into(),
                version: "2.1".into(),
            },
            wire_format: "comline.packed@1".into(),
            external_std: true,
            validate_on_decode: ValidateOnDecode::Collect,
            async_api: true,
            wire: BTreeMap::from([(
                "comline.call@2".into(),
                WireMapping {
                    type_path: "x::Call2".into(),
                    package: Some("x".into()),
                    version: None,
                    ..Default::default()
                },
            )]),
            facts: None,
            dependencies: vec!["localdeps".into()],
            provenance: Default::default(),
            linked: BTreeMap::from([(
                "localdeps".into(),
                LinkedPackage {
                    package: "localdeps".into(),
                    source: PackageSource::Path("deps/localdeps".into()),
                    alias: None,
                    ir_hashes: BTreeMap::from([("geo".into(), u64::MAX)]),
                },
            )]),
            connection_sets: vec![],
        }
    }

    /// A generator whose output depends on every request field.
    fn toy(req: &GenerateRequest) -> Result<Vec<GeneratedFile>> {
        if req.package.name == "fail" {
            return Err(eyre!("refused: {}", req.package.name));
        }
        if req.package.name == "panic" {
            panic!("toy panicked");
        }
        let mut files: Vec<GeneratedFile> = req
            .schemas
            .iter()
            .map(|(ns, units)| GeneratedFile {
                path: ns.split("::").collect::<PathBuf>().with_extension("toy"),
                contents: format!("{units:?}"),
            })
            .collect();
        files.push(GeneratedFile {
            path: "manifest".into(),
            contents: format!(
                "{:?} {:?} {:?} {} {} {:?} {} {:?} {:?}",
                req.mode,
                req.package,
                req.target,
                req.wire_format,
                req.external_std,
                req.validate_on_decode,
                req.async_api,
                req.wire,
                req.linked
            ),
        });
        Ok(files)
    }

    const TOY_SUPPORT: SupportTable = &[(crate::features::Feature::Structs, Support::supported())];

    const TOY_DOCS: crate::docs::DocsTable = &[(
        crate::docs::Topic::Connections,
        "https://toy.example/connections#generated",
    )];

    fn registry() -> Registry {
        let mut registry = Registry::new();
        registry.register(Generator {
            language: "toy",
            ext: "toy",
            version: "0.3.0",
            generate: toy,
            support: TOY_SUPPORT,
            docs: TOY_DOCS,
            api_revision: 1,
            parts: crate::fingerprint::no_parts,
            versions: Versions {
                floor: "2.0",
                changes: &[],
                verified_up_to: "2.0",
                forward_compatible: true,
            },
        });
        registry.register_renderer(Renderer {
            id: "toydoc",
            model_versions: &[1],
            version: "1",
            sites: false,
            render: toydoc,
        });
        registry
    }

    fn toydoc(req: &RenderRequest) -> Result<Vec<GeneratedFile>> {
        if req.model == "panic" {
            panic!("toydoc panicked");
        }
        Ok(vec![GeneratedFile {
            path: "index.md".into(),
            contents: format!("{} {:?}", req.model, req.options.links),
        }])
    }

    fn render_request(model: &str) -> RenderRequest {
        RenderRequest {
            renderer: "toydoc".into(),
            model_version: 1,
            model: model.into(),
            options: RenderOptions {
                links: BTreeMap::from([("std".into(), "https://x/std".into())]),
                ..Default::default()
            },
        }
    }

    #[test]
    fn render_answers_with_files() {
        round_trip(Request::render(render_request("{}")));
        round_trip(Response::Render(Generated {
            files: vec![],
            diagnostics: vec![],
            fingerprint: None,
        }));
        let Response::Render(out) = answer(&Request::render(render_request("{}"))) else {
            panic!()
        };
        assert_eq!(
            out.files,
            [FileOut {
                path: "index.md".into(),
                contents: b"{} {\"std\": \"https://x/std\"}".to_vec()
            }]
        );
    }

    #[test]
    fn render_refusals_are_errors() {
        let mut unknown = render_request("{}");
        unknown.renderer = "html".into();
        assert!(message(answer(&Request::render(unknown)))
            .contains("no renderer `html` here (offered: toydoc)"));
        let mut newer = render_request("{}");
        newer.model_version = 9;
        assert!(message(answer(&Request::render(newer))).contains("documentation model 9"));
        assert!(
            message(answer(&Request::render(render_request("panic")))).contains("toydoc panicked")
        );
    }

    #[test]
    fn an_older_description_has_no_renderers() {
        #[derive(Serialize)]
        struct Old {
            languages: Vec<LanguageInfo>,
            protocols: (u32, u32),
            ir_formats: Vec<u32>,
        }
        let bytes = encode(&Old {
            languages: vec![],
            protocols: (0, 0),
            ir_formats: vec![3],
        })
        .unwrap();
        assert_eq!(decode::<Description>(&bytes).unwrap().renderers, vec![]);
    }

    #[test]
    fn an_older_language_has_no_docs_and_no_version() {
        #[derive(Serialize)]
        struct OldLanguage {
            id: String,
            ext: String,
            versions: VersionsInfo,
            support: Vec<SupportInfo>,
        }
        #[derive(Serialize)]
        struct Old {
            languages: Vec<OldLanguage>,
            protocols: (u32, u32),
            ir_formats: Vec<u32>,
        }
        let bytes = encode(&Old {
            languages: vec![OldLanguage {
                id: "toy".into(),
                ext: "toy".into(),
                versions: Versions {
                    floor: "2.0",
                    changes: &[],
                    verified_up_to: "2.0",
                    forward_compatible: true,
                }
                .into(),
                support: vec![],
            }],
            protocols: (0, 0),
            ir_formats: vec![3],
        })
        .unwrap();
        let language = &decode::<Description>(&bytes).unwrap().languages[0];
        assert!(language.docs.is_empty());
        assert_eq!(language.version, "");
        assert_eq!(language.doc(docs::Topic::Connections), None);
    }

    #[test]
    fn a_generators_docs_travel_by_topic() {
        let description = describe(&registry());
        assert_eq!(
            description.languages[0].doc(docs::Topic::Connections),
            Some("https://toy.example/connections#generated")
        );
        round_trip(Response::Describe(description));
    }

    fn round_trip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(value: T) {
        let bytes = encode(&value).unwrap();
        assert_eq!(decode::<T>(&bytes).unwrap(), value);
    }

    #[test]
    fn requests_round_trip() {
        round_trip(Request::describe());
        round_trip(Request::generate(gen_request()));
        let mut bare = gen_request();
        bare.schemas.clear();
        bare.wire.clear();
        bare.mode = Mode::Code;
        bare.validate_on_decode = ValidateOnDecode::Off;
        round_trip(Request::generate(bare));
    }

    #[test]
    fn responses_round_trip() {
        round_trip(Response::Describe(describe(&registry())));
        round_trip(Response::Describe(Description {
            languages: vec![],
            protocols: (0, 3),
            ir_formats: vec![],
            renderers: vec![],
        }));
        round_trip(Response::Generate(Generated {
            files: vec![FileOut {
                path: "a/b.rs".into(),
                contents: vec![0, 159, 255],
            }],
            diagnostics: vec!["careful".into()],
            fingerprint: None,
        }));
        round_trip(Response::Generate(Generated {
            files: vec![],
            diagnostics: vec![],
            fingerprint: None,
        }));
        round_trip(Response::Error {
            message: "no".into(),
        });
    }

    #[test]
    fn wire_defaults_to_empty() {
        #[derive(Serialize)]
        struct Old {
            mode: Mode,
            schemas: Vec<(String, Vec<FrozenUnit>)>,
            package: PackageMeta,
            target: TargetLanguage,
            wire_format: String,
            external_std: bool,
            validate_on_decode: ValidateOnDecode,
            async_api: bool,
        }
        let r = gen_request();
        let old = Old {
            mode: r.mode,
            schemas: r.schemas.clone(),
            package: r.package.clone(),
            target: r.target.clone(),
            wire_format: r.wire_format.clone(),
            external_std: r.external_std,
            validate_on_decode: r.validate_on_decode,
            async_api: r.async_api,
        };
        let decoded: GenerateRequest = decode(&encode(&old).unwrap()).unwrap();
        assert_eq!(
            decoded,
            GenerateRequest {
                wire: BTreeMap::new(),
                facts: None,
                dependencies: vec![],
                provenance: Default::default(),
                linked: BTreeMap::new(),
                ..r
            }
        );
    }

    fn answer(request: &Request) -> Response {
        decode(&handle(&registry(), &encode(request).unwrap())).unwrap()
    }

    fn message(response: Response) -> String {
        match response {
            Response::Error { message } => message,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn a_protocol_mismatch_names_both_sides() {
        let request = Request {
            protocol: 7,
            ..Request::describe()
        };
        assert_eq!(
            message(answer(&request)),
            "the request speaks generator protocol 7, and this generator speaks protocol 0"
        );
    }

    #[test]
    fn an_ir_format_mismatch_names_both_sides() {
        let request = Request {
            ir_format: 999,
            ..Request::generate(gen_request())
        };
        assert_eq!(
            message(answer(&request)),
            format!(
                "the request carries IR format 999, and this generator reads IR format {IR_FORMAT}"
            )
        );
    }

    #[test]
    fn describe_is_answered_whatever_the_ir_format() {
        for ir_format in [0, IR_FORMAT + 1] {
            let request = Request {
                ir_format,
                ..Request::describe()
            };
            assert_eq!(answer(&request), Response::Describe(describe(&registry())));
        }
    }

    /// Neither the renderer nor the host minds: a render carries no IR.
    #[test]
    fn a_renderer_outlives_a_change_of_ir_format() {
        for ir_format in [0, IR_FORMAT + 1] {
            let request = Request {
                ir_format,
                ..Request::render(render_request("{}"))
            };
            let Response::Render(out) = answer(&request) else {
                panic!("refused at IR format {ir_format}")
            };
            assert_eq!(out.files.len(), 1);
        }
        // The documentation model's version is still checked.
        let mut newer = render_request("{}");
        newer.model_version = 9;
        let request = Request {
            ir_format: IR_FORMAT + 1,
            ..Request::render(newer)
        };
        assert!(message(answer(&request)).contains("documentation model 9"));

        let mut other = describe(&registry());
        other.ir_formats = vec![IR_FORMAT + 1];
        assert!(check_description("gen", &other)
            .unwrap_err()
            .contains("reads IR format"));
        other.languages.clear();
        assert_eq!(check_description("gen", &other), Ok(()));
        other.protocols = (PROTOCOL_VERSION + 1, PROTOCOL_VERSION + 1);
        assert!(check_description("gen", &other).is_err());
    }

    #[test]
    fn a_mismatch_is_reported_before_an_unknown_body() {
        #[derive(Serialize)]
        struct Future {
            protocol: u32,
            ir_format: u32,
            body: (u8, String),
        }
        let bytes = encode(&Future {
            protocol: 1,
            ir_format: IR_FORMAT,
            body: (9, "?".into()),
        })
        .unwrap();
        let response: Response = decode(&handle(&registry(), &bytes)).unwrap();
        assert!(message(response).starts_with("the request speaks generator protocol 1,"));
    }

    #[test]
    fn bad_input_is_an_error_not_a_panic() {
        for bytes in [&b""[..], b"\xff\x00garbage", b"\xa0"] {
            let response: Response = decode(&handle(&registry(), bytes)).unwrap();
            assert!(
                matches!(response, Response::Error { .. }),
                "{bytes:?}: {response:?}"
            );
        }
    }

    #[test]
    fn describe_lists_the_registry() {
        let Response::Describe(d) = answer(&Request::describe()) else {
            panic!()
        };
        assert_eq!(d.protocols, (PROTOCOL_VERSION, PROTOCOL_VERSION));
        assert_eq!(d.ir_formats, vec![IR_FORMAT]);
        assert_eq!(d.languages.len(), 1);
        assert_eq!(d.languages[0].id, "toy");
        assert_eq!(d.languages[0].version, "0.3.0");
        assert_eq!(d.languages[0].versions.floor, "2.0");
        assert_eq!(d.languages[0].support[0].feature, "structs");
        assert_eq!(d.languages[0].support[0].state, "supported");
        assert_eq!(
            d.renderers,
            [RendererInfo {
                id: "toydoc".into(),
                model_versions: vec![1],
                version: "1".into(),
                sites: false
            }]
        );
    }

    #[test]
    fn handle_generates_what_the_generator_does() {
        let req = gen_request();
        let direct: Vec<FileOut> = toy(&req).unwrap().into_iter().map(FileOut::from).collect();
        let Response::Generate(generated) = answer(&Request::generate(req)) else {
            panic!()
        };
        assert_eq!(generated.files, direct);
        assert_eq!(generated.files[1].path, "other/nested.toy");
        assert_eq!(
            generated.files[1].path_buf(),
            PathBuf::from("other").join("nested.toy")
        );
    }

    #[test]
    fn generator_failures_are_errors() {
        let mut req = gen_request();
        req.package.name = "fail".into();
        assert_eq!(
            message(answer(&Request::generate(req.clone()))),
            "refused: fail"
        );
        req.package.name = "panic".into();
        assert_eq!(
            message(answer(&Request::generate(req.clone()))),
            "the toy generator panicked: toy panicked"
        );
        req.target.version = "1.0".into();
        assert!(message(answer(&Request::generate(req.clone())))
            .contains("older than the toy generator handles"));
        req.target.language = "go".into();
        assert_eq!(
            message(answer(&Request::generate(req))),
            "there's no go generator"
        );
    }
}

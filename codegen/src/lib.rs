//! `comline-codegen` — the language-neutral contract every code generator is
//! built against, plus the [`Registry`] the CLI composes them into.
//!
//! Per-language generators live in their own crates (`comline-codegen-rust`,
//! `comline-codegen-typescript`, …), each contributing through its own
//! `register(&mut Registry)`. See `design/generation.md`.

pub mod bounds;
pub mod builder;
pub mod checks;
pub mod collisions;
pub mod config;
pub mod connections;
pub mod doc_model;
pub mod described;
pub mod docs;
pub mod wire;
pub mod facts;
pub mod linking;
pub mod features;
pub mod fingerprint;
pub mod modules;
pub mod program;
pub mod naming;
pub mod opening;
pub mod protocol;
pub mod request;
pub mod sets;
pub mod stdlib;
pub mod symbols;
pub mod targets;
pub mod utils;
pub mod validation;
pub mod versions;

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use eyre::Result;
use serde::{Deserialize, Serialize};

use versions::{LangVersion, Versions};

pub use protocol::{GenerateRequest, LinkedPackage, PackageSource, TargetLanguage};

/// One file a generator wants written, relative to the target's output root.
#[derive(Debug, Clone)]
pub struct GeneratedFile {
    pub path: PathBuf,
    pub contents: String,
}

/// How far generation goes: `Code` = bare source files; `Lib` = a buildable
/// package (manifest + module tree).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Code,
    Lib,
}

/// Package identity, for the manifest a `Lib` build emits. Unused by `Code`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageMeta {
    pub name: String,
    pub version: String,
}

/// A code generator: frozen IR in, generated files out.
pub type GeneratorFn = fn(&GenerateRequest) -> Result<Vec<GeneratedFile>>;

/// One generator, as it registers: its language, what it generates with,
/// what it supports, and which versions of the language it handles.
#[derive(Debug, Clone, Copy)]
pub struct Generator {
    /// `rust`, `typescript`: the name a congregation declares.
    pub language: &'static str,
    /// The source file extension: `rs`, `ts`.
    pub ext: &'static str,
    /// Its own version, not the language's: `env!("CARGO_PKG_VERSION")`.
    pub version: &'static str,
    pub generate: GeneratorFn,
    pub support: features::SupportTable,
    pub versions: Versions,
    /// Its own documentation pages, by topic; empty for none.
    pub docs: docs::DocsTable,
    /// What it bumps when its output for the same request changes shape
    /// (see [`fingerprint`]).
    pub api_revision: u32,
    /// The parts of its [`fingerprint::Fingerprint`] beyond the request's
    /// options ([`fingerprint::options`]): the revisions of the runtime
    /// packages it pins, say. [`fingerprint::no_parts`] for none.
    pub parts: fn(&GenerateRequest) -> std::collections::BTreeMap<String, String>,
}

impl Generator {
    /// How it generates `req`, as it states in its response and emits: the
    /// request's options, the wire mappings the protocols it emits use, and
    /// its own parts.
    pub fn fingerprint(&self, req: &GenerateRequest) -> fingerprint::Fingerprint {
        let mut parts = fingerprint::options(req, &self.versions);
        parts.extend(fingerprint::wire(req, &linking::split(req).emitted));
        parts.extend((self.parts)(req));
        fingerprint::Fingerprint::new(self.language, self.api_revision, parts)
    }
}

/// A documentation renderer: a documentation model in, files out
/// ([`protocol::RenderRequest`]).
pub type RendererFn = fn(&protocol::RenderRequest) -> Result<Vec<GeneratedFile>>;

/// One documentation renderer, as it registers.
#[derive(Debug, Clone, Copy)]
pub struct Renderer {
    /// What `comline doc --format` names it by: `markdown`.
    pub id: &'static str,
    /// The documentation model versions (`comline_core::doc::DOC_MODEL_VERSION`)
    /// it reads.
    pub model_versions: &'static [u32],
    /// Its own version, part of `comline doc`'s cache key, so one that's
    /// linked must change it whenever its output can. The official renderers
    /// use their crate version plus a content hash of their sources and assets
    /// (`0.1.0+<16 hex digits>`), computed by their `build.rs`, since the
    /// crate version doesn't move between commits. A component states the
    /// version it's released as, and its file's hash is in the key too.
    pub version: &'static str,
    /// Whether it renders a multi-version site's index
    /// ([`protocol::RenderOptions::versions`]). One that doesn't still
    /// renders each version on its own.
    pub sites: bool,
    pub render: RendererFn,
}

/// Maps a declared `(language, version)` to a generator. The CLI builds one
/// at startup from the generator crates it was compiled with.
///
/// A generator registers at its floor, and handles every version from there
/// up: a declared version gets the one with the newest floor at or below it.
#[derive(Default)]
pub struct Registry {
    /// Per language, by floor.
    langs: BTreeMap<&'static str, Vec<Generator>>,
    /// Documentation renderers, by id.
    renderers: BTreeMap<&'static str, Renderer>,
}

/// A declared target, matched to its generator.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub generator: Generator,
    /// The declared version, which the generator receives.
    pub version: LangVersion,
}

impl Resolved {
    /// The boundary this target generates as.
    pub fn boundary(&self) -> &'static str {
        self.generator
            .versions
            .boundary_for(&self.version)
            .expect("resolved at or above the floor")
    }

    /// Whether generating for this version is verified (see
    /// [`Versions::is_verified`]).
    pub fn is_verified(&self) -> bool {
        self.generator.versions.is_verified(&self.version)
    }

    /// `feature`'s support at this version.
    pub fn support(&self, feature: features::Feature) -> features::Support {
        features::support_at(self.generator.support, feature, &self.version)
    }
}

/// Why a declared target has no generator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unresolved {
    /// No generator for the language at all, built in or installed.
    UnknownLanguage { language: String },
    /// The version isn't dotted numbers.
    BadVersion { language: String, version: String },
    /// The version is older than every generator's floor.
    BelowFloor {
        language: String,
        version: String,
        floor: &'static str,
    },
}

impl fmt::Display for Unresolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unresolved::UnknownLanguage { language } => write!(f, "there's no {language} generator"),
            Unresolved::BadVersion { language, version } => {
                write!(f, "`{language}#{version}`: `{version}` isn't a version - expected dotted numbers, like `1.70.0`")
            }
            Unresolved::BelowFloor { language, version, floor } => write!(
                f,
                "`{language}#{version}` is older than the {language} generator handles: it needs `{language}#{floor}` or later"
            ),
        }
    }
}

impl std::error::Error for Unresolved {}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a documentation renderer. One with the same id is replaced.
    pub fn register_renderer(&mut self, renderer: Renderer) {
        self.renderers.insert(renderer.id, renderer);
    }

    /// The renderer `id`, if registered.
    pub fn renderer(&self, id: &str) -> Option<&Renderer> {
        self.renderers.get(id)
    }

    /// Every registered renderer, by id.
    pub fn renderers(&self) -> impl Iterator<Item = &Renderer> {
        self.renderers.values()
    }

    /// Register `generator` at its floor. One at the same floor is replaced.
    pub fn register(&mut self, generator: Generator) {
        let floor = LangVersion::parse(generator.versions.floor);
        let same = self.langs.entry(generator.language).or_default();
        same.retain(|g| LangVersion::parse(g.versions.floor) != floor);
        same.push(generator);
        same.sort_by_key(|g| LangVersion::parse(g.versions.floor));
    }

    /// The generator for a declared `language#version`.
    pub fn resolve(
        &self,
        language: &str,
        version: &str,
    ) -> std::result::Result<Resolved, Unresolved> {
        let generators = self
            .langs
            .get(language)
            .ok_or_else(|| Unresolved::UnknownLanguage {
                language: language.to_string(),
            })?;
        let declared = LangVersion::parse(version).ok_or_else(|| Unresolved::BadVersion {
            language: language.to_string(),
            version: version.to_string(),
        })?;
        generators
            .iter()
            .rev()
            .find(|g| LangVersion::parse(g.versions.floor).is_some_and(|floor| floor <= declared))
            .map(|g| Resolved {
                generator: *g,
                version: declared,
            })
            .ok_or_else(|| Unresolved::BelowFloor {
                language: language.to_string(),
                version: version.to_string(),
                floor: generators[0].versions.floor,
            })
    }

    /// The generator for `(name, version)` and its file extension, if one
    /// handles that version.
    pub fn find(&self, name: &str, version: &str) -> Option<(GeneratorFn, &'static str)> {
        self.resolve(name, version)
            .ok()
            .map(|r| (r.generator.generate, r.generator.ext))
    }

    /// Every generator this registry has, sorted by language and floor.
    pub fn generators(&self) -> impl Iterator<Item = &Generator> {
        self.langs.values().flatten()
    }

    /// Every generator this registry has, sorted by language and floor.
    pub fn targets(&self) -> Vec<Target> {
        self.langs
            .values()
            .flatten()
            .map(|g| Target {
                name: g.language,
                ext: g.ext,
                version: g.versions.floor,
                versions: g.versions,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noop(_req: &GenerateRequest) -> Result<Vec<GeneratedFile>> {
        Ok(vec![])
    }

    fn generator(language: &'static str, ext: &'static str, floor: &'static str) -> Generator {
        Generator {
            language,
            ext,
            version: "0.1.0",
            generate: noop,
            support: &[],
            docs: &[],
            api_revision: 1,
            parts: fingerprint::no_parts,
            versions: Versions {
                floor,
                changes: &[],
                verified_up_to: floor,
                forward_compatible: true,
            },
        }
    }

    fn registry() -> Registry {
        let mut registry = Registry::new();
        registry.register(generator("typescript", "ts", "5.0"));
        registry.register(generator("rust", "rs", "1.70.0"));
        registry.register(generator("rust", "rs", "1.60.0"));
        registry
    }

    #[test]
    fn targets_is_flattened_and_sorted() {
        let targets: Vec<(&str, &str)> = registry()
            .targets()
            .iter()
            .map(|t| (t.name, t.version))
            .collect();
        assert_eq!(
            targets,
            [
                ("rust", "1.60.0"),
                ("rust", "1.70.0"),
                ("typescript", "5.0")
            ]
        );
    }

    #[test]
    fn targets_is_empty_for_an_empty_registry() {
        assert_eq!(Registry::new().targets(), vec![]);
    }

    #[test]
    fn a_declared_version_gets_the_newest_floor_at_or_below_it() {
        let registry = registry();
        let floor = |v| {
            registry
                .resolve("rust", v)
                .map(|r| r.generator.versions.floor)
        };
        assert_eq!(floor("1.70.0"), Ok("1.70.0"));
        assert_eq!(floor("1.70"), Ok("1.70.0"));
        assert_eq!(floor("1.82.1"), Ok("1.70.0"));
        assert_eq!(floor("1.65"), Ok("1.60.0"));
        assert_eq!(
            registry
                .resolve("rust", "1.82.1")
                .unwrap()
                .version
                .to_string(),
            "1.82.1"
        );
        assert_eq!(
            registry.resolve("typescript", "5.4").unwrap().generator.ext,
            "ts"
        );
    }

    #[test]
    fn a_miss_says_why() {
        let registry = registry();
        assert_eq!(
            registry.resolve("rust", "1.50").unwrap_err().to_string(),
            "`rust#1.50` is older than the rust generator handles: it needs `rust#1.60.0` or later"
        );
        assert_eq!(
            registry.resolve("rust", "latest").unwrap_err().to_string(),
            "`rust#latest`: `latest` isn't a version - expected dotted numbers, like `1.70.0`"
        );
        assert_eq!(
            registry.resolve("go", "1.21").unwrap_err().to_string(),
            "there's no go generator"
        );
    }

    #[test]
    fn at_least_compares_the_declared_version() {
        let req = |v: &str| GenerateRequest {
            mode: Mode::Code,
            schemas: vec![],
            package: PackageMeta {
                name: "p".into(),
                version: "0.0.0".into(),
            },
            target: TargetLanguage {
                language: "rust".into(),
                version: v.into(),
            },
            wire_format: comline_core::schema::idl::annotations::DEFAULT_FORMAT.into(),
            external_std: false,
            validate_on_decode: Default::default(),
            async_api: false,
            wire: Default::default(),
            facts: None,
            dependencies: vec![],
            provenance: Default::default(),
            linked: Default::default(),
            connection_sets: vec![],
        };
        assert!(req("1.81").at_least("1.81.0"));
        assert!(req("1.90.0").at_least("1.81.0"));
        assert!(!req("1.80.9").at_least("1.81.0"));
        assert!(req("1.70.0").version().is_ok());
        assert!(req("nightly").version().is_err());
    }
}

/// One compiled-in generator a [`Registry`] has: `name#version` (its floor)
/// is exactly the token `.idp`'s `ItemVersionMeta` grammar rule expects, and
/// every later version of the language reaches it too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub name: &'static str,
    pub ext: &'static str,
    /// The floor.
    pub version: &'static str,
    pub versions: Versions,
}

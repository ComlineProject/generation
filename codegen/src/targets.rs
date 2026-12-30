//! What a package's declared targets promise, and the rules that hold it to
//! them.
//!
//! `config.idp` declares each language a package generates for, with the
//! oldest toolchain its generated code must build on: `rust#1.85.0`. That
//! declaration is a promise consumers rely on, so `comline package build` proves
//! every one before a version is frozen ([`check_declared`]), `comline
//! generation` holds each target to the same rules ([`resolve`]), and the
//! language server shows them as they're typed:
//!
//! - A generator in the registry handles the version: not below its floor,
//!   and dotted numbers.
//! - It's no lower than any dependency's declaration for the language. A
//!   dependency's generated code needs at least its own toolchain.
//! - Every feature the schemas use is supported at that version.
//! - Past what the generator has verified, it warns under
//!   [`UNVERIFIED_VERSION`], which a package's settings can raise to an
//!   error (`diagnostics."generation::unverified-version".level`). Applying
//!   those settings needs core's compiler, so [`unverified`] returns the
//!   diagnostic and the caller applies them.
//!
//! Everything here takes frozen config and schemas, so it builds without
//! core's compiler, for wasm too. See the *Language target versions*
//! proposal in the docs.

use std::collections::BTreeMap;

use comline_core::diagnostics::{Diagnostic, DiagnosticCode};
use comline_core::package::config::ir::frozen::{self, FrozenUnit as ConfigUnit, ProvenGenerator};
use comline_core::schema::ir::frozen::unit::FrozenUnit;

use crate::config::DeclaredLang;
use crate::features::{self, Options};
use crate::protocol::{ConnectionSet, Packages, Provenance, WireMapping};
use crate::versions::LangVersion;
use crate::{Registry, Resolved, Unresolved};

/// A target declared or raised past the newest version its generator has
/// verified. A warning: the wire isn't affected, only whoever compiles the
/// output, so there's nothing to accept.
pub const UNVERIFIED_VERSION: DiagnosticCode =
    DiagnosticCode::warning("generation::unverified-version");

/// The languages a package's config declares: `rust#1.85.0` -> (`rust`,
/// `1.85.0`).
pub fn declared(config: &[ConfigUnit]) -> Vec<DeclaredLang> {
    config
        .iter()
        .filter_map(|u| match u {
            ConfigUnit::CodeGeneration(g) => {
                g.name.split_once('#').map(|(lang, ver)| DeclaredLang {
                    language: lang.to_owned(),
                    lang_version: ver.to_owned(),
                })
            }
            _ => None,
        })
        .collect()
}

/// What every dependency, direct or not, declares: (the name the package
/// gives the dependency, one of its declarations).
pub fn dependency_declarations(
    dependency_configs: &[(String, Vec<ConfigUnit>)],
) -> Vec<(String, DeclaredLang)> {
    dependency_configs
        .iter()
        .flat_map(|(dependency, config)| {
            declared(config)
                .into_iter()
                .map(move |d| (dependency.clone(), d))
        })
        .collect()
}

/// A package that names the generator it was proven with for a language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proven {
    /// The package, as the caller names it.
    pub package: String,
    pub generator: ProvenGenerator,
}

/// The packages among `packages`, each with its frozen config, that name the
/// generator they were proven with for `language`, whichever version of the
/// language it was. One that names none says nothing, so it isn't in it.
pub fn proven<'a>(
    packages: impl IntoIterator<Item = (&'a str, &'a [ConfigUnit])>,
    language: &str,
) -> Vec<Proven> {
    let mut found = vec![];
    for (package, config) in packages {
        for unit in config {
            let ConfigUnit::CodeGeneration(details) = unit else {
                continue;
            };
            let declares = details
                .name
                .split_once('#')
                .is_some_and(|(declared, _)| declared.eq_ignore_ascii_case(language));
            if let (true, Some(generator)) = (declares, &details.generator) {
                let one = Proven {
                    package: package.to_owned(),
                    generator: generator.clone(),
                };
                if !found.contains(&one) {
                    found.push(one);
                }
            }
        }
    }
    found
}

/// The generator to use for a language when the consumer chooses none: the
/// one its packages were proven with, and the newest version of it where they
/// name several. `None` when none of them names one.
///
/// One generator generates the whole graph, so packages proven with different
/// generators have no default, nor do those that name two files as the same
/// version of one: the consumer has to choose.
pub fn default_generator(
    language: &str,
    proven: &[Proven],
) -> Result<Option<ProvenGenerator>, NoDefaultGenerator> {
    // A version core froze parses; one that doesn't sorts first.
    let version = |p: &Proven| semver::Version::parse(&p.generator.version).ok();
    let Some(newest) = proven.iter().max_by_key(|p| version(p)) else {
        return Ok(None);
    };
    let agree = proven.iter().all(|p| {
        p.generator.name == newest.generator.name
            && (p.generator.version != newest.generator.version
                || p.generator.hash == newest.generator.hash)
    });
    if !agree {
        return Err(NoDefaultGenerator {
            language: language.to_owned(),
            proven: proven.to_vec(),
        });
    }
    Ok(Some(newest.generator.clone()))
}

/// Those of `proven` that weren't proven with the generator file whose hash is
/// `hash` (`blake3:...`): what they guarantee doesn't cover its output.
pub fn proven_with_another<'a>(proven: &'a [Proven], hash: &str) -> Vec<&'a Proven> {
    proven.iter().filter(|p| p.generator.hash != hash).collect()
}

/// The packages of a graph were proven with generators that differ, so none is
/// the one to use unasked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoDefaultGenerator {
    pub language: String,
    pub proven: Vec<Proven>,
}

impl std::fmt::Display for NoDefaultGenerator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the packages were proven with different {} generators, and one has to generate them all:",
            self.language
        )?;
        for Proven { package, generator } in &self.proven {
            write!(
                f,
                "\n  `{package}`: {} {} ({})",
                generator.name, generator.version, generator.hash
            )?;
        }
        write!(f, "\nchoose one in `comline.toml`, with the {} target's `generator`", self.language)
    }
}

impl std::error::Error for NoDefaultGenerator {}

/// What each wire entry `configs` declare states, by canonical name: the
/// package's `config.idp` and its dependencies', as the checks read them.
pub fn declared_wire<'a>(
    configs: impl IntoIterator<Item = &'a ConfigUnit>,
) -> BTreeMap<String, WireMapping> {
    configs
        .into_iter()
        .filter_map(|unit| match unit {
            ConfigUnit::WireDeclaration {
                name,
                grammar,
                calls,
                ..
            } => Some((
                crate::wire::canonical(name),
                WireMapping {
                    grammar: grammar.clone(),
                    calls: calls.clone(),
                    ..Default::default()
                },
            )),
            _ => None,
        })
        .collect()
}

/// [`TargetError::BelowDependency`] when `language#version` is older than
/// the highest declaration any of `dependencies` makes for the language.
/// `None` when it isn't, or when `version` isn't one: an unparsable version
/// is the registry's to name, and an unparsable declaration that
/// dependency's own build's.
pub fn below_dependency(
    dependencies: &[(String, DeclaredLang)],
    language: &str,
    version: &str,
) -> Option<TargetError> {
    let parsed = LangVersion::parse(version)?;
    let (dependency, declared, minimum) = dependencies
        .iter()
        .filter(|(_, d)| d.language.eq_ignore_ascii_case(language))
        .filter_map(|(name, d)| Some((name, d, LangVersion::parse(&d.lang_version)?)))
        .max_by(|a, b| a.2.cmp(&b.2))?;
    (parsed < minimum).then(|| TargetError::BelowDependency {
        language: language.to_owned(),
        version: version.to_owned(),
        dependency: dependency.clone(),
        declared: declared.lang_version.clone(),
    })
}

/// `language#version`'s generator, held to the package's dependencies: an
/// error below the generator's floor, for a version that isn't one, for a
/// language the registry can't generate, or below a dependency's declaration.
pub fn resolve(
    registry: &Registry,
    dependencies: &[(String, DeclaredLang)],
    language: &str,
    version: &str,
) -> Result<Resolved, TargetError> {
    let resolved = registry
        .resolve(language, version)
        .map_err(TargetError::Unresolved)?;
    match below_dependency(dependencies, language, version) {
        Some(below) => Err(below),
        None => Ok(resolved),
    }
}

/// Why a target can't be generated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetError {
    Unresolved(Unresolved),
    /// `language#version` is older than `dependency` declares
    /// (`language#declared`).
    BelowDependency {
        language: String,
        version: String,
        dependency: String,
        declared: String,
    },
}

impl std::fmt::Display for TargetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TargetError::Unresolved(unresolved) => unresolved.fmt(f),
            TargetError::BelowDependency {
                language,
                version,
                dependency,
                declared,
            } => write!(
                f,
                "`{language}#{version}` is older than dependency `{dependency}` allows: it declares \
                 `{language}#{declared}`, and its generated code needs that toolchain - declare \
                 `{language}#{declared}` or later"
            ),
        }
    }
}

impl std::error::Error for TargetError {}

/// What `schemas` use that `resolved` doesn't support at its version, as the
/// generator's own refusal would put it. `None` when there's nothing.
pub fn unsupported(
    language: &str,
    resolved: &Resolved,
    schemas: &[(String, Vec<FrozenUnit>)],
    options: &Options,
) -> Option<String> {
    let support = resolved.generator.support;
    let uses = features::used(schemas, options);
    let unsupported = features::unsupported_uses(&uses, support, &resolved.version);
    (!unsupported.is_empty())
        .then(|| features::refusal(language, &unsupported, support, &resolved.version))
}

/// The [`UNVERIFIED_VERSION`] warning for `resolved`, when it's past what its
/// generator has verified. The package's diagnostics settings aren't applied:
/// that's the caller's, with core's compiler.
pub fn unverified(language: &str, resolved: &Resolved) -> Option<Diagnostic> {
    if resolved.is_verified() {
        return None;
    }
    let versions = resolved.generator.versions;
    let message = format!(
        "`{language}#{}` is past what the {language} generator has verified (up to {}): it generates \
         as for {}, and the output may not build on that toolchain",
        resolved.version,
        versions.verified_up_to,
        resolved.boundary(),
    );
    Some(Diagnostic::new(UNVERIFIED_VERSION, message))
}

/// A compiled package, as [`check_declared`] reads it.
pub struct Package<'a> {
    /// The package's frozen `config.idp`.
    pub config: &'a [ConfigUnit],
    /// Each dependency's, direct or not, by the name the package gives it.
    pub dependency_configs: &'a [(String, Vec<ConfigUnit>)],
    /// The schemas, by canonical namespace (`a::b`).
    pub schemas: &'a [(String, Vec<FrozenUnit>)],
    /// Which package each schema came from, by the same namespace.
    pub provenance: &'a BTreeMap<String, Provenance>,
    /// Its connection sets ([`crate::sets::live`]).
    pub connection_sets: &'a [ConnectionSet],
}

/// What [`check_declared`] found.
#[derive(Debug, Default)]
pub struct Findings {
    /// Each way a declaration doesn't hold, one message each.
    pub problems: Vec<String>,
    /// [`UNVERIFIED_VERSION`] for each declaration past what its generator
    /// has verified, for the caller to apply the package's settings to.
    pub unverified: Vec<Diagnostic>,
}

/// `comline package build`'s check: every language `package` declares, proven at its
/// declared version. Every problem is gathered, so a package with several
/// sees them all at once.
pub fn check_declared(registry: &Registry, package: &Package) -> Findings {
    let wire = declared_wire(
        package
            .config
            .iter()
            .chain(package.dependency_configs.iter().flat_map(|(_, units)| units)),
    );
    let dependencies = dependency_declarations(package.dependency_configs);

    let mut findings = Findings::default();
    for d in declared(package.config) {
        let resolved = match resolve(registry, &dependencies, &d.language, &d.lang_version) {
            Ok(resolved) => resolved,
            Err(TargetError::Unresolved(Unresolved::UnknownLanguage { language })) => {
                findings.problems.push(format!(
                    "`{language}#{}` can't be checked: there's no {language} generator \
                     - install one with `comline component add`, or remove the declaration",
                    d.lang_version
                ));
                continue;
            }
            Err(e) => {
                findings.problems.push(e.to_string());
                continue;
            }
        };
        // Options a consumer picks in `comline.toml` aren't the package's
        // promise, so only what the schemas and config.idp use is checked.
        let options = Options {
            wire_format: Some(frozen::wire_format(package.config).to_string()),
            wire: wire.clone(),
            connection_sets: package.connection_sets.to_vec(),
            ..Options::default()
        };
        if let Some(refusal) = unsupported(&d.language, &resolved, package.schemas, &options) {
            findings
                .problems
                .push(format!("`{}#{}`: {refusal}", d.language, d.lang_version));
        }
        findings
            .unverified
            .extend(unverified(&d.language, &resolved));
    }

    // JSON-RPC protocols on one connection whose bare method names a side
    // couldn't tell apart: no generator can emit them. A dependency's
    // protocols aren't on the package's connection.
    for clash in crate::checks::method_name_clashes_with(
        package.schemas,
        Packages::of(&[], package.provenance),
        package.connection_sets,
        &wire,
    ) {
        findings
            .problems
            .push(format!("every target: {}", clash.message));
    }

    findings
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lang(language: &str, version: &str) -> DeclaredLang {
        DeclaredLang {
            language: language.into(),
            lang_version: version.into(),
        }
    }

    fn dependencies() -> Vec<(String, DeclaredLang)> {
        vec![
            ("net".into(), lang("rust", "1.88.0")),
            ("auth".into(), lang("Rust", "1.90.0")),
            ("auth".into(), lang("typescript", "5.0")),
            ("odd".into(), lang("rust", "not-a-version")),
        ]
    }

    #[test]
    fn below_the_highest_dependency_declaration_is_named() {
        let below = below_dependency(&dependencies(), "rust", "1.89.0").unwrap();
        assert_eq!(
            below,
            TargetError::BelowDependency {
                language: "rust".into(),
                version: "1.89.0".into(),
                dependency: "auth".into(),
                declared: "1.90.0".into(),
            }
        );
        assert!(below.to_string().contains("declare `rust#1.90.0` or later"));
    }

    #[test]
    fn at_or_past_it_or_unparsable_says_nothing() {
        assert_eq!(below_dependency(&dependencies(), "rust", "1.90.0"), None);
        assert_eq!(below_dependency(&dependencies(), "RUST", "1.91"), None);
        assert_eq!(below_dependency(&dependencies(), "rust", "latest"), None);
        assert_eq!(below_dependency(&dependencies(), "python", "3.12"), None);
    }

    #[test]
    fn declarations_split_at_the_hash() {
        use comline_core::package::config::ir::frozen::LanguageDetails;
        let config = vec![ConfigUnit::CodeGeneration(LanguageDetails {
            name: "rust#1.85.0".into(),
            generator: None,
        })];
        let found = declared(&config);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].language.as_str(), found[0].lang_version.as_str()), ("rust", "1.85.0"));

        let found = dependency_declarations(&[("net".into(), config)]);
        assert_eq!(found[0].0, "net");
    }

    /// A generator's name, its version and a digit for its hash.
    type Named<'a> = (&'a str, &'a str, char);

    /// A config declaring `languages`, each with the generator it was proven with.
    fn config(languages: &[(&str, Option<Named>)]) -> Vec<ConfigUnit> {
        use comline_core::package::config::ir::frozen::LanguageDetails;
        languages
            .iter()
            .map(|(name, generator)| {
                ConfigUnit::CodeGeneration(LanguageDetails {
                    name: name.to_string(),
                    generator: generator.map(|(name, version, digit)| ProvenGenerator {
                        name: name.into(),
                        version: version.into(),
                        hash: hash(digit),
                    }),
                })
            })
            .collect()
    }

    fn hash(digit: char) -> String {
        format!("blake3:{}", digit.to_string().repeat(64))
    }

    fn proven_in(packages: &[(&str, Vec<ConfigUnit>)]) -> Vec<Proven> {
        proven(packages.iter().map(|(name, config)| (*name, config.as_slice())), "rust")
    }

    #[test]
    fn without_a_generator_named_there_is_no_default() {
        let named = proven_in(&[
            ("app", config(&[("rust#1.85.0", None)])),
            ("net", config(&[("typescript#5.0", Some(("comline/typescript", "0.3.0", 'a')))])),
        ]);
        assert_eq!(named, []);
        assert_eq!(default_generator("rust", &named), Ok(None));
    }

    #[test]
    fn the_newest_version_named_is_the_default_and_the_rest_are_told() {
        let named = proven_in(&[
            ("app", config(&[("rust#1.85.0", Some(("comline/rust", "0.9.0", 'a')))])),
            ("net", config(&[("rust#1.70.0", Some(("comline/rust", "0.10.0", 'b')))])),
            ("log", config(&[("rust#1.70.0", Some(("comline/rust", "0.10.0-rc.1", 'c')))])),
            ("ids", config(&[("rust#1.70.0", None)])),
        ]);
        let default = default_generator("rust", &named).unwrap().unwrap();
        assert_eq!((default.version.as_str(), default.hash), ("0.10.0", hash('b')));

        let others = |digit: char| -> Vec<&str> {
            proven_with_another(&named, &hash(digit)).iter().map(|p| p.package.as_str()).collect()
        };
        assert_eq!(others('b'), ["app", "log"]);
        assert_eq!(others('d'), ["app", "net", "log"]);
    }

    #[test]
    fn different_generators_or_files_have_no_default() {
        for (name, version) in [("acme/rust", "0.1.0"), ("comline/rust", "0.3.0")] {
            let named = proven_in(&[
                ("app", config(&[("rust#1.85.0", Some(("comline/rust", "0.3.0", 'a')))])),
                ("net", config(&[("rust#1.85.0", Some((name, version, 'b')))])),
            ]);
            let differ = default_generator("rust", &named).unwrap_err();
            let text = differ.to_string();
            assert!(text.contains(&format!("`net`: {name} {version} ({})", hash('b'))), "{text}");
            assert!(text.contains("`app`: comline/rust 0.3.0"), "{text}");
        }
    }

    #[test]
    fn two_files_for_an_older_version_dont_matter() {
        let named = proven_in(&[
            ("app", config(&[("rust#1.85.0", Some(("comline/rust", "0.3.0", 'a')))])),
            ("net", config(&[("rust#1.85.0", Some(("comline/rust", "0.3.0", 'b')))])),
            ("log", config(&[("rust#1.85.0", Some(("comline/rust", "0.4.0", 'c')))])),
        ]);
        assert_eq!(default_generator("rust", &named).unwrap().unwrap().version, "0.4.0");
    }

    #[test]
    fn a_package_that_names_one_twice_is_listed_once() {
        let one = Some(("comline/rust", "0.3.0", 'a'));
        let named = proven_in(&[("app", config(&[("rust#1.70.0", one), ("rust#1.85.0", one)]))]);
        assert_eq!(named.len(), 1);
    }
}

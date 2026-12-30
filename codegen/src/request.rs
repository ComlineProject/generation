//! Building the [`GenerateRequest`] for one version of a package and one
//! target: what `comline generation` sends a generator, and what the
//! playground generates its preview from, so that both agree on what a
//! package generates as.
//!
//! What needs core's compiler or the package's history stays with the
//! caller: compiling the schemas and stamping their provenance, and working
//! out the package's facts, which [`facts_from_core`] then converts.
//! Everything here builds without it, for wasm too, except reading a compiled
//! package's schemas and provenance ([`live_schemas`], [`live_provenance`]),
//! behind the `compiler` feature.

use std::collections::{BTreeMap, BTreeSet};

use comline_core::package::config::ir::frozen::{self, FrozenUnit as ConfigUnit};
use comline_core::schema::ir::frozen::unit::FrozenUnit;
use serde::Serialize;

use crate::config::ResolvedTarget;
use crate::facts::PackageFacts;
use crate::protocol::{ConnectionSet, LinkedPackage, Provenance};
use crate::{GenerateRequest, PackageMeta, TargetLanguage};

/// The name a package's generated code goes by - a crate's, an npm
/// package's: its `config.idp` name, `::` flattened to `-`. A linked
/// dependency's crate is named the same way, so a manifest entry finds it.
pub fn package_name(name: &str) -> String {
    name.replace("::", "-")
}

/// `config.idp`'s `specification_version`, empty when it declares none.
pub fn spec_version(config: &[ConfigUnit]) -> String {
    config
        .iter()
        .find_map(|u| match u {
            ConfigUnit::SpecificationVersion(v) => Some(v.to_string()),
            _ => None,
        })
        .unwrap_or_default()
}

/// A compiled package's schemas, by their canonical namespace (`a::b`, as
/// the IR and the facts have it): what a request for its working tree
/// generates.
#[cfg(feature = "compiler")]
pub fn live_schemas(
    context: &comline_core::package::config::ir::context::ProjectContext,
) -> Vec<(String, Vec<FrozenUnit>)> {
    context
        .schema_contexts
        .iter()
        .filter_map(|schema| {
            let schema = schema.borrow();
            let units = schema.frozen_schema.borrow().clone()?;
            Some((schema.namespace_joined(), units))
        })
        .collect()
}

/// Which package each of a compiled package's schemas came from, as the
/// compile stamped it, by the same namespace as [`live_schemas`].
#[cfg(feature = "compiler")]
pub fn live_provenance(
    context: &comline_core::package::config::ir::context::ProjectContext,
) -> BTreeMap<String, Provenance> {
    context
        .schema_contexts
        .iter()
        .map(|schema| {
            let schema = schema.borrow();
            (schema.namespace_joined(), schema.provenance.clone().into())
        })
        .collect()
}

/// The names a package gives the dependencies its schemas come from, by
/// `provenance`: sorted, each once.
pub fn dependency_names(provenance: &BTreeMap<String, Provenance>) -> Vec<String> {
    provenance
        .values()
        .filter_map(|p| match p {
            Provenance::Dependency(name) => Some(name.clone()),
            _ => None,
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The wire entries `configs` declare: the package's `config.idp` and its
/// dependencies'. With each one's suggested mappings, they're what
/// [`crate::wire::fill`] reads beside the official ones, and what a target's
/// `wire` in `comline.toml` overrides.
pub fn wire_declarations<'a>(configs: impl IntoIterator<Item = &'a ConfigUnit>) -> Vec<ConfigUnit> {
    configs
        .into_iter()
        .filter(|u| matches!(u, ConfigUnit::WireDeclaration { .. }))
        .cloned()
        .collect()
}

/// One version of a package, as [`request`] generates it.
pub struct PackageVersion<'a> {
    /// The package's name as `config.idp` declares it (`acme::chat`).
    pub name: &'a str,
    /// The version being generated; empty for an unbuilt working tree.
    pub version: &'a str,
    /// Every schema, by canonical namespace (`a::b`), the dependencies'
    /// among them.
    pub schemas: &'a [(String, Vec<FrozenUnit>)],
    /// Which package each schema came from, by the same namespace.
    pub provenance: &'a BTreeMap<String, Provenance>,
    /// The names the version gives its dependencies ([`dependency_names`]
    /// of `provenance` for a compiled one).
    pub dependencies: &'a [String],
    /// The version's frozen `config.idp`, which says its wire format.
    pub config: &'a [ConfigUnit],
    /// The wire entries the package and its dependencies declare
    /// ([`wire_declarations`]).
    pub declared_wire: &'a [ConfigUnit],
    /// Its connection sets: a compiled package's ([`crate::sets::live`]). None
    /// for a built version, which doesn't record them (core#302).
    pub connection_sets: &'a [ConnectionSet],
}

/// A request [`crate::wire::fill`] refused: a wire entry the package uses
/// has no mapping in the target's language. The request is as built, with
/// no wire mappings, for a caller that words the refusal from it.
#[derive(Debug)]
pub struct Unmapped {
    pub request: Box<GenerateRequest>,
    pub error: eyre::Report,
}

impl std::fmt::Display for Unmapped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.error)
    }
}

impl std::error::Error for Unmapped {}

/// The request generating `package` for `target`, with every wire entry the
/// package uses mapped in the target's language: `target`'s `wire`, else
/// the declaring package's suggestion, else the official mapping. `linked`
/// holds the dependencies linked as their own packages, by name; empty when
/// every one is inlined.
///
/// Its facts are left out: they come from the package's history, which the
/// caller has. Ask [`crate::facts::needed_in`] whether it needs them.
pub fn request(
    package: &PackageVersion,
    target: &ResolvedTarget,
    linked: BTreeMap<String, LinkedPackage>,
) -> Result<GenerateRequest, Unmapped> {
    let mut request = GenerateRequest {
        mode: target.mode,
        schemas: package.schemas.to_vec(),
        package: PackageMeta {
            name: package_name(package.name),
            // An unbuilt working tree has no version yet; `0.0.0` keeps a
            // generated manifest valid.
            version: if package.version.is_empty() {
                "0.0.0".to_string()
            } else {
                package.version.to_string()
            },
        },
        target: TargetLanguage {
            language: target.language.clone(),
            version: target.lang_version.clone(),
        },
        wire_format: frozen::wire_format(package.config).to_string(),
        external_std: target.external_std,
        async_api: target.async_api,
        validate_on_decode: target.validate_on_decode,
        wire: Default::default(),
        facts: None,
        dependencies: package.dependencies.to_vec(),
        provenance: package.provenance.clone(),
        linked,
        connection_sets: package.connection_sets.to_vec(),
    };
    match crate::wire::fill(
        &mut request,
        comline_core::wire::official::units(),
        package.declared_wire,
        &target.wire,
    ) {
        Ok(()) => Ok(request),
        Err(error) => Err(Unmapped {
            request: Box::new(request),
            error,
        }),
    }
}

/// Core's facts of a package (`comline_core::compat::PackageFacts`, from its
/// history or a context) in the generator protocol's form: the same fields
/// under the same names.
pub fn facts_from_core(facts: &impl Serialize) -> eyre::Result<PackageFacts> {
    let value = serde_json::to_value(facts)?;
    Ok(serde_json::from_value(value)?)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::config::{resolve, ComlineToml, DeclaredLang, Overrides};
    use crate::Mode;

    fn target(toml: &str) -> ResolvedTarget {
        let declared = [DeclaredLang {
            language: "rust".into(),
            lang_version: "1.85.0".into(),
        }];
        let cfg = ComlineToml::parse(toml).unwrap();
        resolve(&cfg, &declared, Path::new("/x"), &Overrides::default())
            .unwrap()
            .remove(0)
    }

    #[test]
    fn the_request_takes_the_package_and_the_target() {
        let provenance = BTreeMap::from([
            ("app::chat".to_string(), Provenance::Own),
            ("net::tcp".to_string(), Provenance::Dependency("net".into())),
            ("net::udp".to_string(), Provenance::Dependency("net".into())),
            ("std::time".to_string(), Provenance::Std),
        ]);
        let dependencies = dependency_names(&provenance);
        assert_eq!(dependencies, ["net"]);
        let config = [ConfigUnit::SpecificationVersion(1)];
        let package = PackageVersion {
            name: "acme::chat",
            version: "",
            schemas: &[],
            provenance: &provenance,
            dependencies: &dependencies,
            config: &config,
            declared_wire: &[],
            connection_sets: &[],
        };

        let request = request(
            &package,
            &target("[generate]\nmode = \"lib\"\nasync = true\n"),
            BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(request.mode, Mode::Lib);
        assert_eq!(request.package.name, "acme-chat");
        assert_eq!(request.package.version, "0.0.0");
        assert_eq!(request.target.language, "rust");
        assert_eq!(request.target.version, "1.85.0");
        assert_eq!(request.wire_format, frozen::wire_format(&config));
        assert!(request.external_std, "it follows `lib` mode");
        assert!(request.async_api);
        assert_eq!(request.dependencies, ["net"]);
        assert_eq!(request.provenance, provenance);
        assert_eq!(request.facts, None);
        assert_eq!(spec_version(&config), "1");
        assert_eq!(spec_version(&[]), "");
    }

    #[test]
    fn a_built_version_keeps_its_own() {
        let package = PackageVersion {
            name: "app",
            version: "0.3.0",
            schemas: &[],
            provenance: &BTreeMap::new(),
            dependencies: &[],
            config: &[],
            declared_wire: &[],
            connection_sets: &[],
        };
        let request = request(&package, &target(""), BTreeMap::new()).unwrap();
        assert_eq!(request.package.version, "0.3.0");
        assert_eq!(request.mode, Mode::Code);
        assert!(!request.external_std);
    }

    #[test]
    fn core_facts_convert_field_for_field() {
        let core = serde_json::json!({
            "id": "a",
            "version": "0.3.0",
            "protocols": [],
            "wire_entries": [],
        });
        let converted = facts_from_core(&core).unwrap();
        assert_eq!(converted.id.as_deref(), Some("a"));
        assert_eq!(converted.version, "0.3.0");
        assert!(facts_from_core(&serde_json::json!({"id": 1})).is_err());
    }
}

//! Dependencies referenced as their own package instead of inlined
//! ([`GenerateRequest::linked`]), from a generator's point of view.
//!
//! The same move [`crate::stdlib`] makes for `std` under `external_std`,
//! keyed by the dependency's name: a linked dependency's schemas stay in the
//! request, for references to resolve against, but aren't emitted, and a
//! reference to one is written into the dependency's own package, where its
//! namespaces sit at the root (`shared::geo` is `geo` there).
//!
//! What the dependency *is* stays with the target: a crate the manifest
//! names, for Rust.

use std::borrow::Cow;

use comline_core::schema::ir::frozen::schema_ir_hash;
use comline_core::schema::ir::frozen::unit::FrozenUnit;

use crate::facts;
use crate::protocol::{GenerateRequest, LinkedPackage};
use crate::stdlib;

/// What a generator emits, and what it hashes the package's connection over.
pub struct Split<'a> {
    /// The schemas to generate files for: without `std`'s under
    /// `external_std`, and without the linked dependencies'.
    pub emitted: Cow<'a, [(String, Vec<FrozenUnit>)]>,
    /// The schemas the package's connection hash covers: `emitted` with the
    /// linked dependencies' put back, so linking one doesn't change what the
    /// two ends of a connection compare.
    pub hashed: Cow<'a, [(String, Vec<FrozenUnit>)]>,
    /// See [`stdlib::StdSplit::needs_std_dependency`].
    pub needs_std_dependency: bool,
}

/// Split `std` (under `external_std`) and the linked dependencies out of
/// what gets emitted. Like [`stdlib::split`], it never narrows what a
/// reference resolves against: that stays `req.schemas`.
pub fn split(req: &GenerateRequest) -> Split<'_> {
    let std = stdlib::split(&req.schemas, req.external_std);
    if req.linked.is_empty() {
        return Split {
            hashed: std.emitted.clone(),
            emitted: std.emitted,
            needs_std_dependency: std.needs_std_dependency,
        };
    }

    let emitted = std
        .emitted
        .iter()
        .filter(|(namespace, _)| linked_namespace(req, namespace).is_none())
        .cloned()
        .collect::<Vec<_>>();

    Split {
        emitted: Cow::Owned(emitted),
        hashed: std.emitted,
        needs_std_dependency: std.needs_std_dependency,
    }
}

/// A schema of a linked dependency: which one, and the schema's namespace in
/// the dependency's own package, in its canonical form (`geo` for
/// `shared::geo` or `shared/geo`).
pub struct Linked<'r> {
    /// The name the package gives the dependency.
    pub name: &'r str,
    pub package: &'r LinkedPackage,
    /// The namespace in the dependency's own package, canonical.
    pub namespace: String,
}

impl Linked<'_> {
    /// The name the code calls the dependency's package by
    /// ([`LinkedPackage::code_name`]).
    pub fn code_name(&self) -> &str {
        self.package.code_name(self.name)
    }

    /// The IR hash the dependency's own package has for the schema, whose
    /// `units` the request carries: what code that's generated against that
    /// package checks it by. It's the one the request states
    /// ([`LinkedPackage::ir_hashes`]), or [`linked_ir_hash`] of `units` from a
    /// sender that states none.
    pub fn ir_hash(&self, units: &[FrozenUnit]) -> u64 {
        match self.package.ir_hashes.get(&self.namespace) {
            Some(hash) => *hash,
            None => linked_ir_hash(units, &self.namespace),
        }
    }
}

/// Whether the schema `namespace` (in either spelling) is a linked
/// dependency's, and where it is in that dependency's package.
pub fn linked_namespace<'r>(req: &'r GenerateRequest, namespace: &str) -> Option<Linked<'r>> {
    let name = req.packages().dependency_of(namespace)?;
    let (name, package) = req.linked.get_key_value(name)?;
    let namespace = facts::namespace_segments(namespace).skip(1).collect::<Vec<_>>().join("::");

    Some(Linked { name, package, namespace })
}

/// The IR hash the dependency's own package has for its schema `units`,
/// whose namespace there is `namespace` (canonical), as far as the request's
/// schemas tell: it carries the dependency's IR as its own compile froze it,
/// except for the namespace unit, which names it under the dependency
/// (`shared::geo`), so that is put back before hashing.
///
/// Another package `units` name is not: where the dependency calls its
/// `base` by another name than the package being generated does, the paths
/// into it are the package's (core#345), and this is not the hash.
/// [`Linked::ir_hash`] is.
pub fn linked_ir_hash(units: &[FrozenUnit], namespace: &str) -> u64 {
    let own: Vec<FrozenUnit> = units
        .iter()
        .map(|unit| match unit {
            FrozenUnit::Namespace(_) => FrozenUnit::Namespace(namespace.to_string()),
            other => other.clone(),
        })
        .collect();
    schema_ir_hash(&own)
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{PackageSource, Provenance};
    use comline_core::schema::ir::frozen::unit_items;
    use std::collections::BTreeMap;

    fn request(linked: &[&str]) -> GenerateRequest {
        let schema = |namespace: &str| (namespace.to_string(), vec![FrozenUnit::Namespace(namespace.replace('/', "::"))]);
        GenerateRequest {
            mode: crate::Mode::Lib,
            schemas: vec![schema("api"), schema("shared::geo"), schema("other::thing"), schema("std::http")],
            package: crate::PackageMeta { name: "app".into(), version: "0.0.0".into() },
            target: crate::TargetLanguage { language: "rust".into(), version: "1.85.0".into() },
            wire_format: "comline.packed@1".into(),
            external_std: true,
            validate_on_decode: Default::default(),
            async_api: false,
            wire: Default::default(),
            facts: None,
            dependencies: vec!["shared".into(), "other".into()],
            provenance: BTreeMap::from([
                ("api".into(), Provenance::Own),
                ("shared::geo".into(), Provenance::Dependency("shared".into())),
                ("other::thing".into(), Provenance::Dependency("other".into())),
                ("std::http".into(), Provenance::Std),
            ]),
            linked: linked
                .iter()
                .map(|name| {
                    let package = LinkedPackage {
                        package: format!("{name}-crate"),
                        source: PackageSource::Path(format!("deps/{name}")),
                        alias: None,
                        ir_hashes: BTreeMap::new(),
                    };
                    (name.to_string(), package)
                })
                .collect(),
            connection_sets: vec![],
        }
    }

    fn names(schemas: &[(String, Vec<FrozenUnit>)]) -> Vec<&str> {
        schemas.iter().map(|(namespace, _)| namespace.as_str()).collect()
    }

    #[test]
    fn nothing_linked_emits_what_std_leaves() {
        let req = request(&[]);
        let split = split(&req);
        assert_eq!(names(&split.emitted), ["api", "shared::geo", "other::thing"]);
        assert_eq!(names(&split.hashed), names(&split.emitted));
        assert!(split.needs_std_dependency);
    }

    #[test]
    fn a_linked_dependency_is_left_out_of_the_output_but_not_the_hash() {
        let req = request(&["shared"]);
        let split = split(&req);
        assert_eq!(names(&split.emitted), ["api", "other::thing"]);
        assert_eq!(names(&split.hashed), ["api", "shared::geo", "other::thing"]);
    }

    #[test]
    fn a_linked_schema_is_named_as_its_own_package_names_it() {
        let req = request(&["shared"]);
        let linked = linked_namespace(&req, "shared/geo").unwrap();
        assert_eq!(linked.name, "shared");
        assert_eq!(linked.package.package, "shared-crate");
        assert_eq!(linked.namespace, "geo");
        assert!(linked_namespace(&req, "other::thing").is_none());
        assert!(linked_namespace(&req, "api").is_none());
        assert!(linked_namespace(&req, "std::http").is_none());
    }

    #[test]
    fn the_hash_is_the_one_the_dependency_has_for_itself() {
        let prefixed = vec![FrozenUnit::Namespace("shared::geo".into())];
        let own = vec![FrozenUnit::Namespace("geo".into())];
        assert_eq!(linked_ir_hash(&prefixed, "geo"), schema_ir_hash(&own));
        assert_ne!(schema_ir_hash(&prefixed), schema_ir_hash(&own));
    }

    #[test]
    fn the_hash_the_request_states_is_the_dependencys() {
        // `shared` calls the package `base` what this one calls `units`.
        let importing = |namespace: &str, path: &str| {
            let import = unit_items::Import {
                path: path.into(),
                alias: None,
                span: (0, 0),
            };
            vec![
                FrozenUnit::Namespace(namespace.into()),
                FrozenUnit::Import(import),
            ]
        };
        let here = importing("shared::geo", "units::coords::Coord");
        let own = schema_ir_hash(&importing("geo", "base::coords::Coord"));
        assert_ne!(linked_ir_hash(&here, "geo"), own);

        let mut req = request(&["shared"]);
        let hash =
            |req: &GenerateRequest| linked_namespace(req, "shared::geo").unwrap().ir_hash(&here);
        assert_eq!(
            hash(&req),
            linked_ir_hash(&here, "geo"),
            "from a sender that states none"
        );
        req.linked
            .get_mut("shared")
            .unwrap()
            .ir_hashes
            .insert("geo".into(), own);
        assert_eq!(hash(&req), own);
    }
}

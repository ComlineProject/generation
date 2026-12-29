//! How a package was generated, beside what it was generated from
//! (generation#180).
//!
//! `IR_HASH` proves a linked package was generated from the schemas its
//! consumer expects. It doesn't prove it was generated the same way: two
//! crates of the same schemas differ when one inlines `std` and the other
//! references `comline_std`, when one validates on decode and the other
//! doesn't, or when they pin different runtimes (comline-rust#168). A
//! [`Fingerprint`] is what shapes a generated package's public API, or the
//! packages it pulls in: the generator, the API revision it states, and
//! named parts. A consumer expects a package it links to have its own
//! fingerprint, with the wire mappings that package's protocols use in
//! place of its own ([`Fingerprint::for_linked`]).
//!
//! A generator states its fingerprint in its response
//! ([`protocol::Generated::fingerprint`](crate::protocol::Generated)), and
//! emits [`Fingerprint::hash`] as a constant a consumer checks at compile
//! time. The CLI writes it into the output, as a [`Record`], with the IR hash
//! of each of the package's schemas and a hash of every file it wrote, so a
//! package linking it can check it's current without generating it again.
//!
//! It only says that two packages differ, and in what. Which of them is
//! right is the package's and its consumers' (core#348).

use std::collections::{BTreeMap, BTreeSet};

use comline_core::schema::idl::annotations::HANDSHAKE_NONE;
use comline_core::schema::ir::frozen::unit::FrozenUnit;
use serde::{Deserialize, Serialize};

use crate::protocol::{self, GenerateRequest};
use crate::versions::{LangVersion, Versions};
use crate::{connections, linking};

/// The prefix of a wire mapping's part: `wire.<name>`.
const WIRE: &str = "wire.";

/// What a generated package was generated with that shapes its API or the
/// packages it pulls in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    /// The generator: a built-in one's language (`rust`), or an external
    /// one's own name for itself.
    pub generator: String,
    /// What the generator bumps when its output for the same request
    /// changes shape. A release that leaves the output alone keeps it, so
    /// packages it generated before stay linkable.
    pub api_revision: u32,
    /// Everything else, by name: [`options`] and what the generator adds
    /// (the revisions of the runtime packages it pins, say).
    pub parts: BTreeMap<String, String>,
}

impl Fingerprint {
    pub fn new(
        generator: impl Into<String>,
        api_revision: u32,
        parts: BTreeMap<String, String>,
    ) -> Self {
        Self {
            generator: generator.into(),
            api_revision,
            parts,
        }
    }

    /// The fingerprint as one number, as core hashes a schema's IR: the
    /// first 8 bytes of the BLAKE3 digest of its CBOR, little-endian. What a
    /// generated package's constant holds.
    pub fn hash(&self) -> u64 {
        let bytes = protocol::encode(self)
            .expect("a fingerprint is strings and numbers; encoding it can't fail");
        first_u64(&bytes)
    }

    /// [`Fingerprint::hash`] as a generator writes it: `0x` and 16 hex digits.
    pub fn hex(&self) -> String {
        format!("{:#018x}", self.hash())
    }

    /// What a consumer generated with `self` expects of the package of its
    /// linked dependency `dependency`: the same, with the wire mappings that
    /// dependency's protocols use ([`linked_wire`]) in place of its own. The
    /// consumer's own protocols may use other wire entries, and declare
    /// some, which the dependency's package never sees.
    pub fn for_linked(&self, req: &GenerateRequest, dependency: &str) -> Fingerprint {
        self.with_wire(linked_wire(req, dependency))
    }

    /// `self`, with `wire` (as [`wire`] gives it) for its wire mappings.
    pub fn with_wire(&self, wire: BTreeMap<String, String>) -> Fingerprint {
        let mut parts: BTreeMap<String, String> = self
            .parts
            .iter()
            .filter(|(name, _)| !name.starts_with(WIRE))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        parts.extend(wire);
        Fingerprint::new(self.generator.clone(), self.api_revision, parts)
    }

    /// What differs between `self` and `other`, one phrase each, `self`'s
    /// value first: `` `external_std`: `false` and `true` ``. Empty when they
    /// are the same.
    pub fn differences(&self, other: &Fingerprint) -> Vec<String> {
        let mut differences = Vec::new();
        if self.generator != other.generator {
            differences.push(format!(
                "the generator: `{}` and `{}`",
                self.generator, other.generator
            ));
        }
        if self.api_revision != other.api_revision {
            differences.push(format!(
                "the generator's API revision: {} and {}",
                self.api_revision, other.api_revision
            ));
        }
        let names: std::collections::BTreeSet<&String> =
            self.parts.keys().chain(other.parts.keys()).collect();
        for name in names {
            let shown = |value: Option<&String>| match value {
                Some(value) => format!("`{value}`"),
                None => "unset".to_string(),
            };
            let (ours, theirs) = (self.parts.get(name), other.parts.get(name));
            if ours != theirs {
                differences.push(format!("`{name}`: {} and {}", shown(ours), shown(theirs)));
            }
        }
        differences
    }
}

/// The parts every generator's fingerprint has from the request's options:
/// the version boundary it generates for (not the declared version, as the
/// output is the same between two boundaries), `external_std`,
/// `validate_on_decode` and `async_api`. With the wire mappings its own
/// protocols use ([`wire`]), it's what [`Generator::fingerprint`] states.
///
/// [`Generator::fingerprint`]: crate::Generator::fingerprint
pub fn options(req: &GenerateRequest, versions: &Versions) -> BTreeMap<String, String> {
    let boundary = LangVersion::parse(&req.target.version)
        .and_then(|version| versions.boundary_for(&version))
        .unwrap_or(versions.floor);
    BTreeMap::from([
        ("boundary".to_string(), boundary.to_string()),
        ("external_std".to_string(), req.external_std.to_string()),
        (
            "validate_on_decode".to_string(),
            req.validate_on_decode.name().to_string(),
        ),
        ("async_api".to_string(), req.async_api.to_string()),
    ])
}

/// The mapping of each wire entry the protocols of `schemas` use (their
/// envelopes and handshakes), as `wire.<name>` parts: the wire types those
/// protocols are generated against. A package of types alone has none.
pub fn wire(
    req: &GenerateRequest,
    schemas: &[(String, Vec<FrozenUnit>)],
) -> BTreeMap<String, String> {
    let mut used = BTreeSet::new();
    for (_, _, parameters, _) in connections::protocols(schemas) {
        used.insert(connections::envelope_name(parameters));
        let handshake = connections::handshake_name(parameters);
        if handshake != HANDSHAKE_NONE {
            used.insert(handshake);
        }
    }
    used.into_iter()
        .filter_map(|name| {
            let mapping = req.wire.get(&name)?;
            let mapping = serde_json::to_string(mapping)
                .expect("a wire mapping is strings; encoding it can't fail");
            Some((format!("{WIRE}{name}"), mapping))
        })
        .collect()
}

/// [`wire`] over the schemas of the linked dependency `dependency`: what
/// its package's own fingerprint has, with the consumer's mappings.
pub fn linked_wire(req: &GenerateRequest, dependency: &str) -> BTreeMap<String, String> {
    let schemas: Vec<(String, Vec<FrozenUnit>)> = req
        .schemas
        .iter()
        .filter(|(namespace, _)| {
            linking::linked_namespace(req, namespace).is_some_and(|l| l.name == dependency)
        })
        .cloned()
        .collect();
    wire(req, &schemas)
}

/// A generator's [`Generator::parts`](crate::Generator) when it adds none.
pub fn no_parts(_: &GenerateRequest) -> BTreeMap<String, String> {
    BTreeMap::new()
}

/// The file the CLI writes into a generated package's root: its
/// fingerprint, and a hash of each file it wrote there.
pub const RECORD_FILE: &str = ".comline-generated.toml";

/// Which generator wrote a package, for whoever reads its [`Record`].
///
/// It isn't in the [`Fingerprint`]: a release that writes the same output keeps
/// its API revision, and the packages an earlier one generated stay linkable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedBy {
    /// A component's name (`comline/rust`), the file name of one that
    /// `comline.toml` names by path, or a built-in one's language.
    pub name: String,
    /// Its own version, if it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The hash of the file that ran, `blake3:<64 hex digits>`: it tells two
    /// builds of one version apart. `None` for a built-in one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// Whether `comline.toml` names it by path. The path itself isn't recorded:
    /// it's of one machine, and the record goes wherever the package does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local: bool,
}

/// What [`RECORD_FILE`] holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub generator: String,
    pub api_revision: u32,
    /// The generated package's name, as its manifest has it (a crate's
    /// `name`): what a package linking it names it by.
    pub package: String,
    /// [`Fingerprint::hex`], for reading at a glance; [`Record::fingerprint`]
    /// is what's compared.
    pub hash: String,
    /// Only to be read: nothing compares it. `None` in a record written
    /// before it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_by: Option<GeneratedBy>,
    pub parts: BTreeMap<String, String>,
    /// The IR hash of each of the package's own schemas, by its canonical
    /// namespace in the package (`geo`, not `shared::geo`), as `0x` and 16
    /// hex digits: the `IR_HASH` each generated module has. A schema changed
    /// since generation no longer matches.
    pub schemas: BTreeMap<String, String>,
    /// Each file written, by its path in the package, `/`-separated: the
    /// first 8 bytes of its BLAKE3 digest, as hex. A file edited since
    /// generation no longer matches.
    pub files: BTreeMap<String, String>,
}

impl Record {
    /// The record of the package `package` generated with `fingerprint`
    /// from schemas with the IR hashes `schemas` (by namespace), whose files
    /// are `files`: each path in the package and its contents.
    pub fn new<'a>(
        fingerprint: &Fingerprint,
        package: impl Into<String>,
        schemas: impl IntoIterator<Item = (String, u64)>,
        files: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    ) -> Self {
        Self {
            generator: fingerprint.generator.clone(),
            api_revision: fingerprint.api_revision,
            package: package.into(),
            hash: fingerprint.hex(),
            generated_by: None,
            parts: fingerprint.parts.clone(),
            schemas: schemas
                .into_iter()
                .map(|(namespace, hash)| (namespace, format!("{hash:#018x}")))
                .collect(),
            files: files
                .into_iter()
                .map(|(path, contents)| (path.to_string(), file_hash(contents)))
                .collect(),
        }
    }

    /// The fingerprint it records.
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::new(
            self.generator.clone(),
            self.api_revision,
            self.parts.clone(),
        )
    }

    /// As [`RECORD_FILE`] has it.
    pub fn to_toml(&self) -> String {
        let body =
            toml::to_string(self).expect("a record is strings and numbers; encoding it can't fail");
        format!(
            "# Written by `comline generation`: how this package was generated. A package\n\
             # linking it is checked against this. Don't edit it.\n\n{body}"
        )
    }

    pub fn from_toml(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }

    /// Each recorded file that's missing or no longer has the hash it was
    /// written with, by its path in the package. `read` gives a file's
    /// contents by that path, `None` when it can't.
    pub fn edited(&self, read: impl Fn(&str) -> Option<Vec<u8>>) -> Vec<String> {
        self.files
            .iter()
            .filter(|(path, hash)| {
                read(path).map(|contents| file_hash(&contents)).as_ref() != Some(*hash)
            })
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Each schema whose IR hash differs from the one recorded, or that only
    /// one side has, by namespace: what changed since the package was
    /// generated. `current` is each schema's IR hash now.
    pub fn out_of_date(&self, current: &BTreeMap<String, u64>) -> Vec<String> {
        let current: BTreeMap<&String, String> = current
            .iter()
            .map(|(namespace, hash)| (namespace, format!("{hash:#018x}")))
            .collect();
        let namespaces: BTreeSet<&String> =
            self.schemas.keys().chain(current.keys().copied()).collect();
        namespaces
            .into_iter()
            .filter(|namespace| self.schemas.get(*namespace) != current.get(namespace))
            .cloned()
            .collect()
    }
}

/// A [`Record`]'s hash of one file's contents.
pub fn file_hash(contents: &[u8]) -> String {
    format!("{:016x}", first_u64(contents))
}

fn first_u64(bytes: &[u8]) -> u64 {
    let digest = blake3::hash(bytes);
    u64::from_le_bytes(
        digest.as_bytes()[..8]
            .try_into()
            .expect("a BLAKE3 digest is 32 bytes"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fingerprint(parts: &[(&str, &str)]) -> Fingerprint {
        Fingerprint::new(
            "rust",
            1,
            parts
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn the_hash_follows_every_part_and_nothing_else() {
        let a = fingerprint(&[("external_std", "true"), ("runtime", "abc")]);
        let same = fingerprint(&[("runtime", "abc"), ("external_std", "true")]);
        assert_eq!(a.hash(), same.hash(), "order doesn't matter");
        assert_ne!(
            a.hash(),
            fingerprint(&[("external_std", "false"), ("runtime", "abc")]).hash()
        );
        let mut bumped = a.clone();
        bumped.api_revision = 2;
        assert_ne!(a.hash(), bumped.hash());
        assert!(
            a.hex().starts_with("0x") && a.hex().len() == 18,
            "{}",
            a.hex()
        );
    }

    #[test]
    fn differences_name_each_part_that_differs() {
        let ours = fingerprint(&[
            ("external_std", "true"),
            ("runtime", "abc"),
            ("wire.x", "1"),
        ]);
        let mut theirs = fingerprint(&[
            ("external_std", "false"),
            ("runtime", "abc"),
            ("async_api", "true"),
        ]);
        theirs.api_revision = 2;
        assert_eq!(
            ours.differences(&theirs),
            [
                "the generator's API revision: 1 and 2",
                "`async_api`: unset and `true`",
                "`external_std`: `true` and `false`",
                "`wire.x`: `1` and unset",
            ]
        );
        assert!(ours.differences(&ours).is_empty());
    }

    fn request(version: &str) -> GenerateRequest {
        GenerateRequest {
            mode: crate::Mode::Lib,
            schemas: vec![],
            package: crate::PackageMeta {
                name: "app".into(),
                version: "0.1.0".into(),
            },
            target: protocol::TargetLanguage {
                language: "rust".into(),
                version: version.into(),
            },
            wire_format: "comline.packed@1".into(),
            external_std: false,
            validate_on_decode: Default::default(),
            async_api: false,
            wire: BTreeMap::new(),
            facts: None,
            dependencies: vec![],
            provenance: BTreeMap::new(),
            linked: BTreeMap::new(),
        }
    }

    #[test]
    fn options_are_the_request_not_the_declared_version() {
        const VERSIONS: Versions = Versions {
            floor: "1.70.0",
            changes: &["1.80.0"],
            verified_up_to: "1.99",
            forward_compatible: true,
        };
        let mut req = request("1.85.2");
        let parts = options(&req, &VERSIONS);
        assert_eq!(parts["boundary"], "1.80.0");
        req.target.version = "1.89.0".into();
        assert_eq!(
            options(&req, &VERSIONS),
            parts,
            "the same boundary, the same parts"
        );
        req.validate_on_decode = crate::validation::ValidateOnDecode::Off;
        assert_ne!(
            options(&req, &VERSIONS)["validate_on_decode"],
            parts["validate_on_decode"]
        );
    }

    #[test]
    fn a_record_round_trips_and_hashes_its_files() {
        let fp = fingerprint(&[("external_std", "true")]);
        let record = Record::new(
            &fp,
            "app",
            [("geo".to_string(), 7u64)],
            [
                ("Cargo.toml", b"[package]".as_slice()),
                ("src/lib.rs", b"".as_slice()),
            ],
        );
        let text = record.to_toml();
        assert!(
            text.starts_with("# Written by `comline generation`"),
            "{text}"
        );
        let read = Record::from_toml(&text).unwrap();
        assert_eq!(read, record);
        assert_eq!(read.fingerprint(), fp);
        assert_eq!(read.hash, fp.hex());
        assert_eq!(read.files["Cargo.toml"], file_hash(b"[package]"));
        assert_eq!(read.package, "app");
        assert_eq!(read.schemas["geo"], "0x0000000000000007");
    }

    #[test]
    fn what_generated_a_package_is_recorded_and_not_compared() {
        let fp = fingerprint(&[("external_std", "true")]);
        let unnamed = Record::new(&fp, "app", [], []);
        assert!(!unnamed.to_toml().contains("generated_by"));
        assert_eq!(Record::from_toml(&unnamed.to_toml()).unwrap(), unnamed);

        let by = |version: &str, local| Record {
            generated_by: Some(GeneratedBy {
                name: "comline/rust".into(),
                version: Some(version.into()),
                hash: None,
                local,
            }),
            ..unnamed.clone()
        };
        let record = by("0.3.0", false);
        let text = record.to_toml();
        let table = "[generated_by]\nname = \"comline/rust\"\nversion = \"0.3.0\"\n\n";
        assert!(text.contains(table), "{text}");
        assert_eq!(Record::from_toml(&text).unwrap(), record);
        assert!(by("0.3.0", true).to_toml().contains("\nlocal = true\n"));

        assert_eq!(record.fingerprint(), by("0.4.0", false).fingerprint());
        assert_eq!(record.hash, by("0.4.0", false).hash);
    }

    #[test]
    fn a_record_says_which_files_were_edited_and_which_schemas_changed() {
        let record = Record::new(
            &fingerprint(&[]),
            "app",
            [("geo".to_string(), 1u64), ("time".to_string(), 2u64)],
            [("a.rs", b"a".as_slice()), ("b.rs", b"b".as_slice())],
        );
        let on_disk = |path: &str| match path {
            "a.rs" => Some(b"a".to_vec()),
            "b.rs" => Some(b"edited".to_vec()),
            _ => None,
        };
        assert_eq!(record.edited(on_disk), ["b.rs"]);
        assert_eq!(record.edited(|_| None), ["a.rs", "b.rs"], "missing counts");

        let now = BTreeMap::from([("geo".to_string(), 1u64), ("units".to_string(), 3u64)]);
        assert_eq!(record.out_of_date(&now), ["time", "units"]);
        let same = BTreeMap::from([("geo".to_string(), 1u64), ("time".to_string(), 2u64)]);
        assert!(record.out_of_date(&same).is_empty());
    }

    fn protocol(name: &str, envelope: &str) -> FrozenUnit {
        use comline_core::schema::ir::frozen::unit::ConfigValue;
        use comline_core::schema::ir::frozen::unit_items;
        FrozenUnit::Protocol(unit_items::Protocol {
            docstring: String::new(),
            parameters: vec![
                FrozenUnit::Property {
                    name: "envelope".to_string(),
                    value: ConfigValue::Str(envelope.to_string()),
                },
                FrozenUnit::Property {
                    name: "handshake".to_string(),
                    value: ConfigValue::Str("none".to_string()),
                },
            ],
            name: name.to_string(),
            functions: vec![],
            span: (0, 0),
        })
    }

    fn mapped(type_path: &str) -> protocol::WireMapping {
        protocol::WireMapping {
            type_path: type_path.into(),
            ..Default::default()
        }
    }

    /// `app`'s own protocol on JSON-RPC, a linked `shared`'s on
    /// comline.call@1, and a mapping for a third entry neither uses.
    fn linking_request() -> GenerateRequest {
        let mut req = request("1.85.0");
        req.schemas = vec![
            ("api".into(), vec![protocol("Api", "jsonrpc@1")]),
            (
                "shared::geo".into(),
                vec![protocol("Geo", "comline.call@1")],
            ),
        ];
        req.dependencies = vec!["shared".into()];
        req.linked = BTreeMap::from([(
            "shared".into(),
            protocol::LinkedPackage {
                package: "shared".into(),
                source: protocol::PackageSource::Path("deps/shared".into()),
                alias: None,
                ir_hashes: BTreeMap::new(),
            },
        )]);
        req.wire = BTreeMap::from([
            ("jsonrpc@1".into(), mapped("x::JsonRpc")),
            ("comline.call@1".into(), mapped("x::Call1")),
            ("comline.call@3".into(), mapped("x::Call3")),
        ]);
        req
    }

    #[test]
    fn wire_parts_are_the_entries_the_protocols_use() {
        let req = linking_request();
        let own = wire(&req, &crate::linking::split(&req).emitted);
        assert_eq!(own.keys().collect::<Vec<_>>(), ["wire.jsonrpc@1"]);
        assert!(own["wire.jsonrpc@1"].contains("x::JsonRpc"));
        let shared = linked_wire(&req, "shared");
        assert_eq!(shared.keys().collect::<Vec<_>>(), ["wire.comline.call@1"]);
        assert!(wire(&req, &[]).is_empty(), "types alone use no wire entry");
    }

    #[test]
    fn a_consumer_expects_its_own_options_and_the_dependencys_wire() {
        let req = linking_request();
        let own = fingerprint(&[("external_std", "true")])
            .with_wire(wire(&req, &crate::linking::split(&req).emitted));
        let expected = own.for_linked(&req, "shared");
        assert_eq!(expected.parts["external_std"], "true");
        assert!(expected.parts.contains_key("wire.comline.call@1"));
        assert!(!expected.parts.contains_key("wire.jsonrpc@1"));
    }
}

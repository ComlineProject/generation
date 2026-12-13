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
//! named parts. Every option that goes in one is the same for every package
//! sharing types, so packages that link each other must have the same one.
//!
//! A generator states its fingerprint in its response
//! ([`protocol::Generated::fingerprint`](crate::protocol::Generated)), and
//! emits [`Fingerprint::hash`] as a constant a consumer checks at compile
//! time. The CLI writes it into the output, as a [`Record`], with a hash of
//! every file it wrote, so a later run can compare without generating again.
//!
//! It only says that two packages differ, and in what. Which of them is
//! right is the package's and its consumers' (core#348).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::protocol::{self, GenerateRequest};
use crate::versions::{LangVersion, Versions};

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

/// The parts every generator's fingerprint has, from the request: the
/// version boundary it generates for (not the declared version, as the
/// output is the same between two boundaries), `external_std`,
/// `validate_on_decode`, `async_api`, and each wire mapping (`wire.<name>`).
///
/// Every wire mapping the request has goes in, not only the ones its types
/// use: two packages differing in a mapping neither uses are refused,
/// rather than one that does being let through.
pub fn options(req: &GenerateRequest, versions: &Versions) -> BTreeMap<String, String> {
    let boundary = LangVersion::parse(&req.target.version)
        .and_then(|version| versions.boundary_for(&version))
        .unwrap_or(versions.floor);
    let mut parts = BTreeMap::from([
        ("boundary".to_string(), boundary.to_string()),
        ("external_std".to_string(), req.external_std.to_string()),
        (
            "validate_on_decode".to_string(),
            req.validate_on_decode.name().to_string(),
        ),
        ("async_api".to_string(), req.async_api.to_string()),
    ]);
    for (name, mapping) in &req.wire {
        let mapping = serde_json::to_string(mapping)
            .expect("a wire mapping is strings; encoding it can't fail");
        parts.insert(format!("wire.{name}"), mapping);
    }
    parts
}

/// A generator's [`Generator::parts`](crate::Generator) when it adds none.
pub fn no_parts(_: &GenerateRequest) -> BTreeMap<String, String> {
    BTreeMap::new()
}

/// The file the CLI writes into a generated package's root: its
/// fingerprint, and a hash of each file it wrote there.
pub const RECORD_FILE: &str = ".comline-generated.toml";

/// What [`RECORD_FILE`] holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub generator: String,
    pub api_revision: u32,
    /// [`Fingerprint::hex`], for reading at a glance; [`Record::fingerprint`]
    /// is what's compared.
    pub hash: String,
    pub parts: BTreeMap<String, String>,
    /// Each file written, by its path in the package, `/`-separated: the
    /// first 8 bytes of its BLAKE3 digest, as hex. A file edited since
    /// generation no longer matches.
    pub files: BTreeMap<String, String>,
}

impl Record {
    /// The record of a package generated with `fingerprint`, whose files are
    /// `files`: each path in the package and its contents.
    pub fn new<'a>(
        fingerprint: &Fingerprint,
        files: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    ) -> Self {
        Self {
            generator: fingerprint.generator.clone(),
            api_revision: fingerprint.api_revision,
            hash: fingerprint.hex(),
            parts: fingerprint.parts.clone(),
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
    }
}

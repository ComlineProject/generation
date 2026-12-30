//! What generated code opens with: the envelope, the format and the
//! handshake of a protocol, or of the package's connection, each resolved to
//! the type it maps to (generation#249).
//!
//! Every generator takes the choice from here and only writes it in its own
//! syntax, so an entry a package declares is used the way an official one
//! is. None of it depends on an entry's name: what an entry does is read from
//! its profile's facts.
//!
//! One thing stays with a generator, being a fact of its language's runtime
//! and not of any entry: which type the runtime already defaults to, and so
//! needn't be passed. It tells by the type an entry maps to.

// Crate Uses
use crate::connections::{self, PackageConnection};
use crate::protocol::{GenerateRequest, WireMapping};
use crate::wire;

// External Uses
use comline_core::schema::idl::annotations::HANDSHAKE_NONE;
use comline_core::schema::ir::frozen::unit::FrozenUnit;
use comline_core::wire::WireKind;
use eyre::{bail, eyre, Result};

/// A wire entry the opening uses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Entry<'r> {
    /// Its canonical name: `comline.call@3`, `com.acme.lines@1`.
    pub name: &'r str,
    /// The type it maps to in the target's language.
    pub mapping: &'r WireMapping,
}

/// What a protocol, or the package's connection, opens with.
#[derive(Debug, Clone, PartialEq)]
pub struct Opening<'r> {
    pub envelope: Entry<'r>,
    /// What values are encoded with: the package's wire format, unless the
    /// envelope writes a [`grammar`](Self::grammar) that format doesn't.
    
    pub format: Entry<'r>,
    
    /// `None` where no handshake runs (`@handshake = "none"`).
    pub handshake: Option<Entry<'r>>,
    
    /// The grammar the envelope writes its payloads into (`json` for
    /// `jsonrpc@1`), which [`format`](Self::format) writes. `None` for an
    /// envelope that carries bytes, whose format is always the package's.
    pub grammar: Option<String>,
    
    /// The handshake compares schemas per protocol, so it's built from the
    /// protocols each end provides and calls, and each call is checked
    /// against what it agreed ([`wire::compares_per_protocol`]).
    pub per_protocol: bool,
}

impl<'r> Opening<'r> {
    /// What a protocol with these `parameters` opens with.
    pub fn of_protocol(req: &'r GenerateRequest, parameters: &[FrozenUnit]) -> Result<Self> {
        Self::resolve(
            req,
            &connections::envelope_name(parameters),
            &connections::handshake_name(parameters),
        )
    }

    /// What the package's `connection` opens with.
    pub fn of_connection(req: &'r GenerateRequest, connection: &PackageConnection) -> Result<Self> {
        Self::resolve(req, &connection.envelope, &connection.handshake)
    }

    /// An entry that has no mapping, is declared as another kind, or writes
    /// a grammar no format does is an error: there's no default to fall back
    /// to that both ends would agree on.
    fn resolve(req: &'r GenerateRequest, envelope: &str, handshake: &str) -> Result<Self> {
        let format = wire::connection_format(&req.wire, &req.wire_format, envelope)?;
        Ok(Self {
            envelope: entry(req, WireKind::Envelope, envelope)?,
            format: entry(req, WireKind::Format, &format)?,
            handshake: match handshake {
                HANDSHAKE_NONE => None,
                name => Some(entry(req, WireKind::Handshake, name)?),
            },
            grammar: wire::grammar(&req.wire, WireKind::Envelope, envelope),
            per_protocol: wire::compares_per_protocol(&req.wire, handshake),
        })
    }
}

/// The entry `name`, used as a `kind`.
fn entry<'r>(req: &'r GenerateRequest, kind: WireKind, name: &str) -> Result<Entry<'r>> {
    let canonical = wire::canonical(name);
    let (name, mapping) = req.wire.get_key_value(&canonical).ok_or_else(|| {
        eyre!(
            "{} `{canonical}` has no {} mapping in the request: map it in comline.toml, as \
             `wire = {{ \"{canonical}\" = \"<type>\" }}`",
            kind.as_str(),
            req.target.language
        )
    })?;
    
    if let Some(declared) = mapping.kind.filter(|declared| *declared != kind) {
        bail!("`{name}` is used as {} and declared as {}", kind.as_str(), declared.as_str());
    }
    
    Ok(Entry { name, mapping })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::TargetLanguage;
    use crate::{Mode, PackageMeta};
    use comline_core::schema::ir::frozen::unit::ConfigValue;
    use comline_core::schema::ir::frozen::unit_items;

    /// A request on `wire_format` whose mappings are the official ones and
    /// `acme`'s: an envelope carrying bytes, one writing JSON and one writing
    /// TOML, a format writing JSON and one writing bytes, and a handshake
    /// comparing per protocol.
    fn request(wire_format: &str) -> GenerateRequest {
        let mut wire = wire::official_for("rust");
        let mut declare = |name: &str, kind: WireKind, grammar: Option<&str>, facts: &[(&str, &str)]| {
            wire.insert(
                name.to_string(),
                WireMapping {
                    type_path: format!("acme::{name}"),
                    kind: Some(kind),
                    grammar: grammar.map(str::to_string),
                    facts: facts.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                    ..Default::default()
                },
            );
        };
    
        let both = [("directions", "both"), ("protocol", "named")];
        
        declare("com.acme.lines@1", WireKind::Envelope, None, &both);
        declare("com.acme.jsonlines@1", WireKind::Envelope, Some("json"), &both);
        declare("com.acme.tomllines@1", WireKind::Envelope, Some("toml"), &both);
        declare("com.acme.fastjson@1", WireKind::Format, Some("json"), &[]);
        declare("com.acme.codec@1", WireKind::Format, None, &[]);
        declare("com.acme.hello@1", WireKind::Handshake, None, &[(wire::SCHEMA_COMPARISON, "per_protocol")]);
        
        GenerateRequest {
            mode: Mode::Code,
            schemas: vec![],
            package: PackageMeta { name: "app".into(), version: "0.0.0".into() },
            target: TargetLanguage { language: "rust".into(), version: "1.85.0".into() },
            wire_format: wire_format.into(),
            external_std: false,
            validate_on_decode: Default::default(),
            async_api: false,
            wire,
            facts: None,
            dependencies: vec![],
            provenance: Default::default(),
            linked: Default::default(),
            connection_sets: vec![],
        }
    }

    fn parameters(envelope: &str, handshake: &str) -> Vec<FrozenUnit> {
        [("envelope", envelope), ("handshake", handshake)]
            .map(|(name, value)| FrozenUnit::Property { name: name.into(), value: ConfigValue::Str(value.into()) })
            .into()
    }

    /// The names a protocol opens with: envelope, format, handshake.
    fn names(wire_format: &str, envelope: &str, handshake: &str) -> (String, String, Option<String>) {
        let req = request(wire_format);
        let opening = Opening::of_protocol(&req, &parameters(envelope, handshake)).unwrap();
        (
            opening.envelope.name.into(),
            opening.format.name.into(),
            opening.handshake.map(|h| h.name.into()),
        )
    }

    #[test]
    fn official_and_declared_entries_resolve_alike() {
        let of = |e: &str, f: &str, h: Option<&str>| (e.to_string(), f.to_string(), h.map(str::to_string));
        assert_eq!(
            names("comline.packed@1", "comline.call@3", "comline.handshake@2"),
            of("comline.call@3", "comline.packed@1", Some("comline.handshake@2"))
        );
        assert_eq!(
            names("com.acme.codec@1", "com.acme.lines@1", "com.acme.hello@1"),
            of("com.acme.lines@1", "com.acme.codec@1", Some("com.acme.hello@1"))
        );
        // No handshake is no entry, and an official name may be any spelling.
        assert_eq!(names("json", "json-rpc", "none"), of("jsonrpc@1", "json@1", None));

        let req = request("com.acme.codec@1");
        let parameters = parameters("com.acme.lines@1", "com.acme.hello@1");
        let opening = Opening::of_protocol(&req, &parameters).unwrap();
        assert_eq!(opening.envelope.mapping.type_path, "acme::com.acme.lines@1");
        assert!(opening.per_protocol);
        assert_eq!(opening.grammar, None);
    }

    /// An envelope writing JSON takes the package's format where that writes
    /// JSON, whoever declares either (generation#119), and a format that does
    /// where it doesn't.
    #[test]
    fn an_envelope_writing_a_grammar_takes_the_packages_format_if_it_writes_it() {
        let format = |wire_format: &str, envelope: &str| names(wire_format, envelope, "none").1;
        for envelope in ["jsonrpc@1", "com.acme.jsonlines@1"] {
            assert_eq!(format("com.acme.fastjson@1", envelope), "com.acme.fastjson@1", "{envelope}");
            assert_eq!(format("json@1", envelope), "json@1", "{envelope}");
            assert_eq!(format("comline.packed@1", envelope), "json@1", "{envelope}");
            assert_eq!(format("com.acme.codec@1", envelope), "json@1", "{envelope}");
        }
        // One carrying bytes takes the package's, whatever that writes.
        assert_eq!(format("com.acme.fastjson@1", "com.acme.lines@1"), "com.acme.fastjson@1");
    }

    /// The package's connection opens as its protocols do.
    #[test]
    fn a_connection_opens_as_its_protocols_do() {
        let mut req = request("com.acme.codec@1");
        let parameters = parameters("com.acme.lines@1", "com.acme.hello@1");
        req.schemas = vec![(
            "app".into(),
            vec![FrozenUnit::Protocol(unit_items::Protocol {
                docstring: String::new(),
                parameters: parameters.clone(),
                name: "P".into(),
                functions: vec![],
                span: (0, 0),
            })],
        )];
        let connection = connections::package_connection_among(&req.schemas, req.packages(), &req.wire)
            .unwrap()
            .expect("frames both ways, naming the protocol");
        assert_eq!(
            Opening::of_connection(&req, &connection).unwrap(),
            Opening::of_protocol(&req, &parameters).unwrap()
        );
    }

    #[test]
    fn what_cant_be_resolved_is_an_error_never_a_default() {
        let error = |wire_format: &str, envelope: &str, handshake: &str| {
            let req = request(wire_format);
            Opening::of_protocol(&req, &parameters(envelope, handshake)).unwrap_err().to_string()
        };
        let packed = "comline.packed@1";
        assert!(error(packed, "com.acme.gone@1", "none").starts_with("envelope `com.acme.gone@1` has no rust mapping"));
        assert!(error("com.acme.gone@1", "comline.call@3", "none").starts_with("format `com.acme.gone@1` has no rust"));
        assert!(error(packed, "comline.call@3", "com.acme.gone@1").starts_with("handshake `com.acme.gone@1` has no"));
        assert_eq!(
            error(packed, "com.acme.codec@1", "none"),
            "`com.acme.codec@1` is used as envelope and declared as format"
        );
        assert!(error(packed, "com.acme.tomllines@1", "none").contains("writes its payloads as toml, and no format"));
    }
}

//! Which type implements each wire entry in a target's language: the
//! resolution that fills [`GenerateRequest::wire`] (core#120).
//!
//! A wire entry (a format, an envelope or a handshake) is declared in a
//! package's `config.idp`, the official ones by the embedded official
//! package, each with suggested mappings per language. A consumer may map or
//! override one in `comline.toml`. For one language, a wire entry's mapping is:
//!
//! 1. the consumer's override, if there is one;
//! 2. else the declaring package's `map` for that language;
//! 3. else nothing, which is an error only if the package uses it: as its
//!    wire format, as a protocol's envelope, or as a protocol's handshake.
//!
//! **Keys** are canonical spellings, the ones generators see in the IR: an
//! official wire entry's canonical spelling as core resolves it (`json-rpc`
//! is `jsonrpc@1`), any other name as declared.
//! The CLI and the playground both resolve through here, so they agree.

// Standard Uses
use std::collections::{BTreeMap, BTreeSet};

// Crate Uses
use crate::connections;
use crate::protocol::{WireMapping, GenerateRequest};

// External Uses
use comline_core::wire::{official, WireKind};
use comline_core::package::config::ir::frozen::FrozenUnit as ConfigUnit;
use comline_core::schema::ir::frozen::unit_items;
use comline_core::schema::idl::annotations::{FORMAT_JSON, HANDSHAKE_NONE};
use comline_core::schema::ir::frozen::unit::FrozenUnit;
use eyre::{bail, Result};

const KINDS: [WireKind; 3] = [
    WireKind::Format,
    WireKind::Envelope,
    WireKind::Handshake,
];

/// The canonical spelling of a wire entry name: an official entry's, in any
/// of its spellings, as core resolves it (`json-rpc` is `jsonrpc@1`); any
/// other name unchanged.
pub fn canonical(name: &str) -> String {
    KINDS
        .iter()
        .find_map(|kind| official::resolve(*kind, name))
        .unwrap_or(name)
        .to_string()
}

/// Every wire entry a package uses, canonical: its wire format, and each
/// protocol's envelope and handshake (`none` is no handshake, so not one).
/// A protocol on an envelope that writes JSON (`writes_json`) carries it whatever
/// the wire format is, so it uses `json@1` too.
pub fn used(
    schemas: &[(String, Vec<FrozenUnit>)],
    wire_format: &str,
    writes_json: &dyn Fn(&str) -> bool,
) -> BTreeSet<String> {
    let mut used = BTreeSet::from([canonical(wire_format)]);
    for (_, _, parameters, _) in connections::protocols(schemas) {
        let envelope = connections::envelope_name(parameters);
        if writes_json(&envelope) {
            used.insert(FORMAT_JSON.to_string());
        }
        used.insert(envelope);
        let handshake = connections::handshake_name(parameters);
        if handshake != HANDSHAKE_NONE {
            used.insert(handshake);
        }
    }
    used
}

/// [`used`], each envelope judged by what its declaration froze: its
/// `grammar` (a profile's `payload`), whether the official package, the
/// package itself or a dependency declares it. `official` is
/// [`official::units`], `declared` the frozen configs of the package and its
/// dependencies (anything but [`ConfigUnit::WireDeclaration`] is skipped). A
/// envelope nothing in view declares writes no JSON. What [`fill`] uses, so
/// an editor calling this expects what `comline generation` will.
pub fn used_as_declared(
    schemas: &[(String, Vec<FrozenUnit>)],
    wire_format: &str,
    official: &[ConfigUnit],
    declared: &[ConfigUnit],
) -> BTreeSet<String> {
    let writes_json = |envelope: &str| {
        let frozen = official.iter().chain(declared).find_map(|unit| match unit {
            ConfigUnit::WireDeclaration { name, grammar, .. } if canonical(name) == envelope => Some(grammar),
            _ => None,
        });
        frozen.is_some_and(|grammar| grammar.as_deref() == Some("json"))
    };
    used(schemas, wire_format, &writes_json)
}

/// Resolve every wire entry's mapping onto `language`, by canonical name.
///
/// `official` is the official package's declarations
/// ([`official::units`]), `declared` the frozen configs of the package and
/// its dependencies (anything but [`ConfigUnit::WireDeclaration`] is skipped), and
/// `overrides` the consumer's mappings from `comline.toml`, keyed by any
/// spelling. `used` is what the package uses ([`used`]): each of those left
/// unmapped is an error, one sentence per wire entry, naming the wire entry, the
/// language and how to map it.
///
/// The result has every wire entry that has a mapping, used or not.
pub fn resolve(
    language: &str,
    official: &[ConfigUnit],
    declared: &[ConfigUnit],
    overrides: &BTreeMap<String, WireMapping>,
    used: &BTreeSet<String>,
) -> Result<BTreeMap<String, WireMapping>> {
    let mut resolved = BTreeMap::new();
    for unit in official.iter().chain(declared) {
        let ConfigUnit::WireDeclaration { name, map, .. } = unit else {
            continue;
        };
        if let Some(m) = map.get(language) {
            resolved.insert(
                canonical(name),
                WireMapping {
                    type_path: m.ty.clone(),
                    package: m.package.clone(),
                    version: m.version.clone(),
                    ..Default::default()
                },
            );
        }
    }
    for (name, mapping) in overrides {
        resolved.insert(canonical(name), mapping.clone());
    }
    for unit in official.iter().chain(declared) {
        if let ConfigUnit::WireDeclaration { name, grammar, calls, .. } = unit {
            if let Some(mapping) = resolved.get_mut(&canonical(name)) {
                mapping.grammar = grammar.clone();
                mapping.calls = calls.clone();
            }
        }
    }
    let missing: Vec<&String> = used
        .iter()
        .filter(|name| !resolved.contains_key(*name))
        .collect();
    if !missing.is_empty() {
        let lines: Vec<String> = missing
            .iter()
            .map(|name| {
                format!(
                    "wire entry `{name}` has no {language} mapping: map it in comline.toml, under `[generate]` \
                     or the target, as `wire = {{ \"{name}\" = \"<type>\" }}` or \
                     `wire = {{ \"{name}\" = {{ type = \"<type>\", package = \"<package>\", version = \"<version>\" }} }}`"
                )
            })
            .collect();
        bail!("{}", lines.join("\n"));
    }
    Ok(resolved)
}

/// What a generator checks before rendering: every wire entry the request's
/// package uses has a mapping in `req.wire`. One sentence per missing
/// wire entry, naming it and the target's language; after this, a generator
/// may look any used wire entry up and rely on finding it.
pub fn check(req: &GenerateRequest) -> Result<()> {
    let writes_json = |envelope: &str| writes_json(&req.wire, envelope);
    let missing: Vec<String> = used(&req.schemas, &req.wire_format, &writes_json)
        .into_iter()
        .filter(|name| !req.wire.contains_key(name))
        .map(|name| {
            format!(
                "wire entry `{name}` has no {} mapping in the request: map it in comline.toml, as \
                 `wire = {{ \"{name}\" = \"<type>\" }}`",
                req.target.language
            )
        })
        .collect();
    if !missing.is_empty() {
        bail!("{}", missing.join("\n"));
    }
    Ok(())
}

/// Whether the envelope `name` writes its payloads as JSON, so a protocol on it
/// encodes with JSON whatever the package's format is.
pub fn writes_json(wire: &BTreeMap<String, WireMapping>, name: &str) -> bool {
    let grammar = match official::profile(WireKind::Envelope, name) {
        Some(profile) => profile.grammar(),
        None => wire.get(name).and_then(|mapping| mapping.grammar.clone()),
    };
    grammar.as_deref() == Some("json")
}

/// Whether the envelope `name` calls by a method's name.
pub fn names_calls(wire: &BTreeMap<String, WireMapping>, name: &str) -> bool {
    let calls = match official::profile(WireKind::Envelope, name) {
        Some(profile) => profile.stated("calls"),
        None => wire.get(name).and_then(|mapping| mapping.calls.clone()),
    };
    calls.as_deref() == Some("by_name")
}

/// The type a used wire entry maps to. Only for a name [`check`] has
/// already vouched for.
pub fn type_of<'a>(wire: &'a BTreeMap<String, WireMapping>, name: &str) -> &'a str {
    match wire.get(name) {
        Some(mapping) => &mapping.type_path,
        None => panic!("wire entry `{name}` wasn't checked: call wire::check first"),
    }
}

/// Every official wire entry's mapping onto `language`: what a package that
/// declares and overrides nothing gets. For a request built by hand (tests,
/// tools); the CLI and the playground go through [`fill`].
pub fn official_for(language: &str) -> BTreeMap<String, WireMapping> {
    resolve(
        language,
        official::units(),
        &[],
        &BTreeMap::new(),
        &BTreeSet::new(),
    )
    .expect("nothing is used, so nothing can be missing")
}

/// Fill `req.wire` for its target's language: [`resolve`] over what
/// the request's package uses.
pub fn fill(
    req: &mut GenerateRequest,
    official: &[ConfigUnit],
    declared: &[ConfigUnit],
    overrides: &BTreeMap<String, WireMapping>,
) -> Result<()> {
    let used = used_as_declared(&req.schemas, &req.wire_format, official, declared);
    req.wire = resolve(&req.target.language, official, declared, overrides, &used)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use comline_core::wire::WireMapping as Suggested;
    use comline_core::schema::ir::frozen::unit::ConfigValue;

    fn mapping(ty: &str) -> WireMapping {
        WireMapping {
            type_path: ty.into(),
            ..Default::default()
        }
    }

    fn declared(name: &str, kind: WireKind, rust: Option<&str>) -> ConfigUnit {
        let mut map = BTreeMap::new();
        if let Some(ty) = rust {
            map.insert(
                "rust".to_string(),
                Suggested {
                    ty: ty.into(),
                    package: Some("acme".into()),
                    version: Some("1".into()),
                },
            );
        }
        ConfigUnit::WireDeclaration {
            name: name.into(),
            kind,
            profile_hash: String::new(),
            map,
            establishes: Vec::new(),
            grammar: None,
            calls: None,
            directions: None,
            facts: BTreeMap::new(),
            has_vectors: false,
        }
    }

    fn protocol(envelope: &str) -> FrozenUnit {
        FrozenUnit::Protocol(unit_items::Protocol {
            docstring: String::new(),
            parameters: vec![FrozenUnit::Property {
                name: "envelope".into(),
                value: ConfigValue::Str(envelope.into()),
            }],
            name: "P".into(),
            functions: vec![],
            span: (0, 0),
        })
    }

    #[test]
    fn official_keys_are_canonical() {
        assert_eq!(canonical("jsonrpc@1"), "jsonrpc@1");
        assert_eq!(canonical("json-rpc"), "jsonrpc@1");
        assert_eq!(canonical("comline.call@1"), "comline.call@1");
        assert_eq!(canonical("comline.call@2"), "comline.call@2");
        assert_eq!(canonical("com.acme.lines@1"), "com.acme.lines@1");
        let all = resolve(
            "rust",
            official::units(),
            &[],
            &BTreeMap::new(),
            &BTreeSet::new(),
        )
        .unwrap();
        let keys: Vec<&str> = all.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "comline.call@1",
                "comline.call@2",
                "comline.call@3",
                "comline.handshake@1",
                "comline.handshake@2",
                "comline.packed@1",
                "json@1",
                "jsonrpc@1",
                "msgpack@1"
            ]
        );
        assert_eq!(
            all["jsonrpc@1"].type_path,
            "comline_runtime::envelope::JsonRpcEnvelope"
        );
    }

    #[test]
    fn an_override_beats_the_declaration() {
        let declared = [declared(
            "com.acme.lines@1",
            WireKind::Envelope,
            Some("acme::Lines"),
        )];
        let used = BTreeSet::from(["com.acme.lines@1".to_string()]);
        let suggested = resolve(
            "rust",
            official::units(),
            &declared,
            &BTreeMap::new(),
            &used,
        )
        .unwrap();
        assert_eq!(suggested["com.acme.lines@1"].type_path, "acme::Lines");
        assert_eq!(
            suggested["com.acme.lines@1"].package.as_deref(),
            Some("acme")
        );
        let overrides = BTreeMap::from([("com.acme.lines@1".to_string(), mapping("mine::Lines"))]);
        let overridden = resolve("rust", official::units(), &declared, &overrides, &used).unwrap();
        assert_eq!(overridden["com.acme.lines@1"], mapping("mine::Lines"));
        // An override of an official name, by its declared spelling, lands on
        // the canonical key.
        let overrides = BTreeMap::from([("json-rpc".to_string(), mapping("mine::Rpc"))]);
        let overridden =
            resolve("rust", official::units(), &[], &overrides, &BTreeSet::new()).unwrap();
        assert_eq!(overridden["jsonrpc@1"].type_path, "mine::Rpc");
        assert!(!overridden.contains_key("json-rpc"));
    }

    #[test]
    fn an_unmapped_wire_entry_is_an_error_only_when_used() {
        let declared = [declared("com.acme.lines@1", WireKind::Envelope, None)];
        assert!(resolve(
            "rust",
            official::units(),
            &declared,
            &BTreeMap::new(),
            &BTreeSet::new()
        )
        .is_ok());
        let used = BTreeSet::from(["com.acme.lines@1".to_string()]);
        let err = resolve(
            "rust",
            official::units(),
            &declared,
            &BTreeMap::new(),
            &used,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.starts_with(
                "wire entry `com.acme.lines@1` has no rust mapping: map it in comline.toml"
            ),
            "{err}"
        );
        // MessagePack has no TypeScript mapping.
        let used = BTreeSet::from(["msgpack@1".to_string()]);
        let err = resolve(
            "typescript",
            official::units(),
            &[],
            &BTreeMap::new(),
            &used,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("`msgpack@1` has no typescript mapping"),
            "{err}"
        );
    }

    #[test]
    fn a_envelope_writing_json_uses_json_and_its_facts_reach_the_mapping() {
        let schemas = vec![("app".to_string(), vec![protocol("com.acme.lines@1")])];
        for (grammar, uses_json) in [(Some("json"), true), (None, false)] {
            let mut unit = declared("com.acme.lines@1", WireKind::Envelope, Some("Lines"));
            if let ConfigUnit::WireDeclaration { grammar: g, calls, .. } = &mut unit {
                *g = grammar.map(str::to_string);
                *calls = Some("by_name".to_string());
            }
            let units = [unit];
            let writes_json = |envelope: &str| {
                envelope == "com.acme.lines@1" && grammar == Some("json")
            };
            assert_eq!(used(&schemas, "comline.packed@1", &writes_json).contains("json@1"), uses_json);
            // Judged by the declaration's frozen facts, wherever it's declared.
            let as_declared = used_as_declared(&schemas, "comline.packed@1", official::units(), &units);
            assert_eq!(as_declared.contains("json@1"), uses_json);

            // An override changes the type, not what the profile states.
            let overrides = BTreeMap::from([("com.acme.lines@1".to_string(), mapping("Mine"))]);
            let resolved = resolve("rust", &[], &units, &overrides, &BTreeSet::new()).unwrap();
            assert_eq!(writes_json_of(&resolved), uses_json);
            assert!(names_calls(&resolved, "com.acme.lines@1"));
            assert_eq!(resolved["com.acme.lines@1"].type_path, "Mine");
        }
        fn writes_json_of(resolved: &BTreeMap<String, WireMapping>) -> bool {
            super::writes_json(resolved, "com.acme.lines@1")
        }
        // An official envelope's come from its profile, mapped or not.
        assert!(writes_json(&BTreeMap::new(), "jsonrpc@1"));
        assert!(names_calls(&BTreeMap::new(), "jsonrpc@1"));
        assert!(!writes_json(&BTreeMap::new(), "comline.call@2"));
        assert!(!names_calls(&BTreeMap::new(), "comline.call@2"));
    }

    #[test]
    fn used_names_the_format_envelopes_and_handshakes() {
        let schemas = vec![(
            "app".to_string(),
            vec![protocol("com.acme.lines@1"), protocol("json-rpc")],
        )];
        let writes_json = |envelope: &str| writes_json(&BTreeMap::new(), envelope);
        let used: Vec<String> = used(&schemas, "comline.packed@1", &writes_json).into_iter().collect();
        assert_eq!(
            used,
            [
                "com.acme.lines@1",
                "comline.handshake@1",
                "comline.packed@1",
                "json@1",
                "jsonrpc@1"
            ]
        );
    }
}

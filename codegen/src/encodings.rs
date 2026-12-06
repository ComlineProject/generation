//! Which type implements each encoding in a target's language: the
//! resolution that fills [`GenerateRequest::encodings`] (core#120).
//!
//! An encoding (a format, a framing or a handshake) is declared in a
//! package's `config.idp`, the official ones by the embedded official
//! package, each with suggested mappings per language. A consumer may map or
//! override one in `comline.toml`. For one language, an encoding's mapping is:
//!
//! 1. the consumer's override, if there is one;
//! 2. else the declaring package's `map` for that language;
//! 3. else nothing, which is an error only if the package uses it: as its
//!    wire format, as a protocol's framing, or as a protocol's handshake.
//!
//! **Keys** are canonical spellings, the ones generators see in the IR: an
//! official encoding's canonical spelling as core resolves it (`jsonrpc@1`
//! is `jsonrpc`, `datagram@1` is `datagram`), any other name as declared.
//! The CLI and the playground both resolve through here, so they agree.

// Standard Uses
use std::collections::{BTreeMap, BTreeSet};

// Crate Uses
use crate::connections;
use crate::protocol::{EncodingMapping, GenerateRequest};

// External Uses
use comline_core::encodings::{official, EncodingKind};
use comline_core::package::config::ir::frozen::FrozenUnit as ConfigUnit;
use comline_core::schema::ir::frozen::unit_items;
use comline_core::schema::idl::annotations::{FORMAT_JSON, HANDSHAKE_NONE};
use comline_core::schema::ir::frozen::unit::FrozenUnit;
use eyre::{bail, Result};

const KINDS: [EncodingKind; 3] = [
    EncodingKind::Format,
    EncodingKind::Framing,
    EncodingKind::Handshake,
];

/// The canonical spelling of an encoding name: an official encoding's, in
/// any of its spellings, as core resolves it (`json-rpc` and `jsonrpc@1` are
/// `jsonrpc`); any other name unchanged.
pub fn canonical(name: &str) -> String {
    KINDS
        .iter()
        .find_map(|kind| official::resolve(*kind, name))
        .unwrap_or(name)
        .to_string()
}

/// Every encoding a package uses, canonical: its wire format, and each
/// protocol's framing and handshake (`none` is no handshake, so not one).
/// A protocol on a framing that writes JSON (`writes_json`) carries it whatever
/// the wire format is, so it uses `json@1` too.
pub fn used(
    schemas: &[(String, Vec<FrozenUnit>)],
    wire_format: &str,
    writes_json: &dyn Fn(&str) -> bool,
) -> BTreeSet<String> {
    let mut used = BTreeSet::from([canonical(wire_format)]);
    for (_, _, parameters, _) in connections::protocols(schemas) {
        let framing = connections::framing_name(parameters);
        if writes_json(&framing) {
            used.insert(FORMAT_JSON.to_string());
        }
        used.insert(framing);
        let handshake = connections::handshake_name(parameters);
        if handshake != HANDSHAKE_NONE {
            used.insert(handshake);
        }
    }
    used
}

/// [`used`], each framing judged by what its declaration froze: its
/// `grammar` (a profile's `payload`), whether the official package, the
/// package itself or a dependency declares it. `official` is
/// [`official::units`], `declared` the frozen configs of the package and its
/// dependencies (anything but [`ConfigUnit::Encoding`] is skipped). A
/// framing nothing in view declares writes no JSON. What [`fill`] uses, so
/// an editor calling this expects what `comline generation` will.
pub fn used_as_declared(
    schemas: &[(String, Vec<FrozenUnit>)],
    wire_format: &str,
    official: &[ConfigUnit],
    declared: &[ConfigUnit],
) -> BTreeSet<String> {
    let writes_json = |framing: &str| {
        let frozen = official.iter().chain(declared).find_map(|unit| match unit {
            ConfigUnit::Encoding { name, grammar, .. } if canonical(name) == framing => Some(grammar),
            _ => None,
        });
        frozen.is_some_and(|grammar| grammar.as_deref() == Some("json"))
    };
    used(schemas, wire_format, &writes_json)
}

/// Resolve every encoding's mapping onto `language`, by canonical name.
///
/// `official` is the official package's declarations
/// ([`official::units`]), `declared` the frozen configs of the package and
/// its dependencies (anything but [`ConfigUnit::Encoding`] is skipped), and
/// `overrides` the consumer's mappings from `comline.toml`, keyed by any
/// spelling. `used` is what the package uses ([`used`]): each of those left
/// unmapped is an error, one sentence per encoding, naming the encoding, the
/// language and how to map it.
///
/// The result has every encoding that has a mapping, used or not.
pub fn resolve(
    language: &str,
    official: &[ConfigUnit],
    declared: &[ConfigUnit],
    overrides: &BTreeMap<String, EncodingMapping>,
    used: &BTreeSet<String>,
) -> Result<BTreeMap<String, EncodingMapping>> {
    let mut resolved = BTreeMap::new();
    for unit in official.iter().chain(declared) {
        let ConfigUnit::Encoding { name, map, .. } = unit else {
            continue;
        };
        if let Some(m) = map.get(language) {
            resolved.insert(
                canonical(name),
                EncodingMapping {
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
        if let ConfigUnit::Encoding { name, grammar, calls, .. } = unit {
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
                    "encoding `{name}` has no {language} mapping: map it in comline.toml, under `[generate]` \
                     or the target, as `encodings = {{ \"{name}\" = \"<type>\" }}` or \
                     `encodings = {{ \"{name}\" = {{ type = \"<type>\", package = \"<package>\", version = \"<version>\" }} }}`"
                )
            })
            .collect();
        bail!("{}", lines.join("\n"));
    }
    Ok(resolved)
}

/// What a generator checks before rendering: every encoding the request's
/// package uses has a mapping in `req.encodings`. One sentence per missing
/// encoding, naming it and the target's language; after this, a generator
/// may look any used encoding up and rely on finding it.
pub fn check(req: &GenerateRequest) -> Result<()> {
    let writes_json = |framing: &str| writes_json(&req.encodings, framing);
    let missing: Vec<String> = used(&req.schemas, &req.wire_format, &writes_json)
        .into_iter()
        .filter(|name| !req.encodings.contains_key(name))
        .map(|name| {
            format!(
                "encoding `{name}` has no {} mapping in the request: map it in comline.toml, as \
                 `encodings = {{ \"{name}\" = \"<type>\" }}`",
                req.target.language
            )
        })
        .collect();
    if !missing.is_empty() {
        bail!("{}", missing.join("\n"));
    }
    Ok(())
}

/// Whether the framing `name` writes its payloads as JSON, so a protocol on it
/// encodes with JSON whatever the package's format is.
pub fn writes_json(encodings: &BTreeMap<String, EncodingMapping>, name: &str) -> bool {
    let grammar = match official::profile(EncodingKind::Framing, name) {
        Some(profile) => profile.grammar(),
        None => encodings.get(name).and_then(|mapping| mapping.grammar.clone()),
    };
    grammar.as_deref() == Some("json")
}

/// Whether the framing `name` calls by a method's name.
pub fn names_calls(encodings: &BTreeMap<String, EncodingMapping>, name: &str) -> bool {
    let calls = match official::profile(EncodingKind::Framing, name) {
        Some(profile) => profile.stated("calls"),
        None => encodings.get(name).and_then(|mapping| mapping.calls.clone()),
    };
    calls.as_deref() == Some("by_name")
}

/// The type a used encoding maps to. Only for a name [`check`] has
/// already vouched for.
pub fn type_of<'a>(encodings: &'a BTreeMap<String, EncodingMapping>, name: &str) -> &'a str {
    match encodings.get(name) {
        Some(mapping) => &mapping.type_path,
        None => panic!("encoding `{name}` wasn't checked: call encodings::check first"),
    }
}

/// Every official encoding's mapping onto `language`: what a package that
/// declares and overrides nothing gets. For a request built by hand (tests,
/// tools); the CLI and the playground go through [`fill`].
pub fn official_for(language: &str) -> BTreeMap<String, EncodingMapping> {
    resolve(
        language,
        official::units(),
        &[],
        &BTreeMap::new(),
        &BTreeSet::new(),
    )
    .expect("nothing is used, so nothing can be missing")
}

/// Fill `req.encodings` for its target's language: [`resolve`] over what
/// the request's package uses.
pub fn fill(
    req: &mut GenerateRequest,
    official: &[ConfigUnit],
    declared: &[ConfigUnit],
    overrides: &BTreeMap<String, EncodingMapping>,
) -> Result<()> {
    let used = used_as_declared(&req.schemas, &req.wire_format, official, declared);
    req.encodings = resolve(&req.target.language, official, declared, overrides, &used)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use comline_core::encodings::EncodingMapping as Suggested;
    use comline_core::schema::ir::frozen::unit::ConfigValue;

    fn mapping(ty: &str) -> EncodingMapping {
        EncodingMapping {
            type_path: ty.into(),
            ..Default::default()
        }
    }

    fn declared(name: &str, kind: EncodingKind, rust: Option<&str>) -> ConfigUnit {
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
        ConfigUnit::Encoding {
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

    fn protocol(framing: &str) -> FrozenUnit {
        FrozenUnit::Protocol(unit_items::Protocol {
            docstring: String::new(),
            parameters: vec![FrozenUnit::Property {
                name: "framing".into(),
                value: ConfigValue::Str(framing.into()),
            }],
            name: "P".into(),
            functions: vec![],
            span: (0, 0),
        })
    }

    #[test]
    fn official_keys_are_canonical() {
        assert_eq!(canonical("jsonrpc@1"), "jsonrpc");
        assert_eq!(canonical("json-rpc"), "jsonrpc");
        assert_eq!(canonical("datagram@1"), "datagram");
        assert_eq!(canonical("datagram@2"), "datagram@2");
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
                "comline@1",
                "comline@2",
                "datagram",
                "datagram@2",
                "datagram@3",
                "json@1",
                "jsonrpc",
                "msgpack@1",
                "packed@1"
            ]
        );
        assert_eq!(
            all["jsonrpc"].type_path,
            "comline_runtime::framing::JsonRpcFraming"
        );
    }

    #[test]
    fn an_override_beats_the_declaration() {
        let declared = [declared(
            "com.acme.lines@1",
            EncodingKind::Framing,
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
        let overrides = BTreeMap::from([("jsonrpc@1".to_string(), mapping("mine::Rpc"))]);
        let overridden =
            resolve("rust", official::units(), &[], &overrides, &BTreeSet::new()).unwrap();
        assert_eq!(overridden["jsonrpc"].type_path, "mine::Rpc");
        assert!(!overridden.contains_key("jsonrpc@1"));
    }

    #[test]
    fn an_unmapped_encoding_is_an_error_only_when_used() {
        let declared = [declared("com.acme.lines@1", EncodingKind::Framing, None)];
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
                "encoding `com.acme.lines@1` has no rust mapping: map it in comline.toml"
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
    fn a_framing_writing_json_uses_json_and_its_facts_reach_the_mapping() {
        let schemas = vec![("app".to_string(), vec![protocol("com.acme.lines@1")])];
        for (grammar, uses_json) in [(Some("json"), true), (None, false)] {
            let mut unit = declared("com.acme.lines@1", EncodingKind::Framing, Some("Lines"));
            if let ConfigUnit::Encoding { grammar: g, calls, .. } = &mut unit {
                *g = grammar.map(str::to_string);
                *calls = Some("by_name".to_string());
            }
            let units = [unit];
            let writes_json = |framing: &str| {
                framing == "com.acme.lines@1" && grammar == Some("json")
            };
            assert_eq!(used(&schemas, "packed@1", &writes_json).contains("json@1"), uses_json);
            // Judged by the declaration's frozen facts, wherever it's declared.
            let as_declared = used_as_declared(&schemas, "packed@1", official::units(), &units);
            assert_eq!(as_declared.contains("json@1"), uses_json);

            // An override changes the type, not what the profile states.
            let overrides = BTreeMap::from([("com.acme.lines@1".to_string(), mapping("Mine"))]);
            let resolved = resolve("rust", &[], &units, &overrides, &BTreeSet::new()).unwrap();
            assert_eq!(writes_json_of(&resolved), uses_json);
            assert!(names_calls(&resolved, "com.acme.lines@1"));
            assert_eq!(resolved["com.acme.lines@1"].type_path, "Mine");
        }
        fn writes_json_of(resolved: &BTreeMap<String, EncodingMapping>) -> bool {
            super::writes_json(resolved, "com.acme.lines@1")
        }
        // An official framing's come from its profile, mapped or not.
        assert!(writes_json(&BTreeMap::new(), "jsonrpc"));
        assert!(names_calls(&BTreeMap::new(), "jsonrpc"));
        assert!(!writes_json(&BTreeMap::new(), "datagram@2"));
        assert!(!names_calls(&BTreeMap::new(), "datagram@2"));
    }

    #[test]
    fn used_names_the_format_framings_and_handshakes() {
        let schemas = vec![(
            "app".to_string(),
            vec![protocol("com.acme.lines@1"), protocol("json-rpc")],
        )];
        let writes_json = |framing: &str| writes_json(&BTreeMap::new(), framing);
        let used: Vec<String> = used(&schemas, "packed@1", &writes_json).into_iter().collect();
        assert_eq!(
            used,
            [
                "com.acme.lines@1",
                "comline@1",
                "json@1",
                "jsonrpc",
                "packed@1"
            ]
        );
    }
}

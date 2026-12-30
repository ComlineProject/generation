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
use crate::sets;

// External Uses
use comline_core::wire::{official, WireKind};
use comline_core::package::config::ir::frozen::FrozenUnit as ConfigUnit;
use comline_core::schema::ir::frozen::unit_items;
use comline_core::schema::idl::annotations::HANDSHAKE_NONE;
use comline_core::schema::ir::frozen::unit::FrozenUnit;
use eyre::{bail, eyre, Result};

/// The mappings a request carries, by canonical name.
pub type WireEntries = BTreeMap<String, WireMapping>;

/// An envelope's profile facts generation asks about, by the catalog's names.
pub const CALLS: &str = "calls";
pub const DIRECTIONS: &str = "directions";
pub const PROTOCOL: &str = "protocol";
/// A handshake's fact: how it compares the two ends' schemas, `whole_schema`
/// (`comline.handshake@1`) or `per_protocol` (`comline.handshake@2`).
pub const SCHEMA_COMPARISON: &str = "schema_comparison";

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
///
/// A protocol on an envelope that writes a grammar into its payloads (jsonrpc
/// writes JSON) carries that grammar whatever the wire format is: in the wire
/// format if it writes the same grammar, else in a format that does
/// (`format_writing`), which the package then uses too. `grammar_of` says
/// what an entry of a kind writes ([`grammar`]); `format_writing`, which
/// format writes a grammar, canonical ([`format_writing`]).
pub fn used(
    schemas: &[(String, Vec<FrozenUnit>)],
    wire_format: &str,
    grammar_of: &dyn Fn(WireKind, &str) -> Option<String>,
    format_writing: &dyn Fn(&str) -> Option<String>,
) -> BTreeSet<String> {
    let wire = canonical(wire_format);
    let wire_grammar = grammar_of(WireKind::Format, &wire);
    let mut used = BTreeSet::from([wire]);
    for (_, _, parameters, _) in connections::protocols(schemas) {
        let envelope = connections::envelope_name(parameters);
        if let Some(grammar) = grammar_of(WireKind::Envelope, &envelope) {
            if wire_grammar.as_deref() != Some(grammar.as_str()) {
                used.extend(format_writing(&grammar));
            }
        }
        used.insert(envelope);
        let handshake = connections::handshake_name(parameters);
        if handshake != HANDSHAKE_NONE {
            used.insert(handshake);
        }
    }
    used
}

/// [`used`], each entry judged by what its declaration froze: its
/// `grammar` (a profile's `payload` or `output`), whether the official
/// package, the package itself or a dependency declares it. `official` is
/// [`official::units`], `declared` the frozen configs of the package and its
/// dependencies (anything but [`ConfigUnit::WireDeclaration`] is skipped). A
/// wire entry nothing in view declares writes no grammar, and the format
/// writing one is the first declared, the official package's before the
/// rest. What [`fill`] uses, so an editor calling this expects what
/// `comline generation` will.
pub fn used_as_declared(
    schemas: &[(String, Vec<FrozenUnit>)],
    wire_format: &str,
    official: &[ConfigUnit],
    declared: &[ConfigUnit],
) -> BTreeSet<String> {
    let units = || official.iter().chain(declared);
    let grammar_of = |kind: WireKind, name: &str| {
        units().find_map(|unit| match unit {
            ConfigUnit::WireDeclaration { name: n, kind: k, grammar, .. } if *k == kind && canonical(n) == name => {
                Some(grammar.clone())
            }
            _ => None,
        })?
    };
    let format_writing = |grammar: &str| {
        units().find_map(|unit| match unit {
            ConfigUnit::WireDeclaration { name, kind: WireKind::Format, grammar: g, .. }
                if g.as_deref() == Some(grammar) => Some(canonical(name)),
            _ => None,
        })
    };
    used(schemas, wire_format, &grammar_of, &format_writing)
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
        if let ConfigUnit::WireDeclaration { name, kind, grammar, calls, facts, .. } = unit {
            if let Some(mapping) = resolved.get_mut(&canonical(name)) {
                mapping.kind = Some(*kind);
                mapping.grammar = grammar.clone();
                mapping.calls = calls.clone();
                mapping.facts = facts.clone();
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
    let grammar_of = |kind: WireKind, name: &str| grammar(&req.wire, kind, name);
    let format_writing = |g: &str| format_writing(&req.wire, g);
    let missing: Vec<String> = used(&req.schemas, &req.wire_format, &grammar_of, &format_writing)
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

/// What the wire entry `name` (any spelling) of `kind` states as `fact`: an
/// official one's profile says it, any other's declaration froze it onto
/// its mapping. `None` when it states no such fact, or isn't known here.
pub fn fact(wire: &WireEntries, kind: WireKind, name: &str, fact: &str) -> Option<String> {
    if let Some(profile) = official::profile(kind, name) {
        return profile.stated(fact);
    }
    let mapping = declared_mapping(wire, kind, name)?;
    if mapping.facts.is_empty() {
        // From a sender that predates `facts`: only `calls` came along.
        return if fact == CALLS { mapping.calls.clone() } else { None };
    }
    mapping.facts.get(fact).cloned()
}

/// The grammar the wire entry `name` of `kind` writes in or into: an envelope's
/// payload, a format's output (`json`), `None` for bytes, or when it isn't
/// known here.
pub fn grammar(wire: &WireEntries, kind: WireKind, name: &str) -> Option<String> {
    match official::profile(kind, name) {
        Some(profile) => profile.grammar(),
        None => declared_mapping(wire, kind, name)?.grammar.clone(),
    }
}

/// The format writing `grammar`, canonical: an official one first, in the
/// order the official package declares them, else one of these entries
/// whose declaration says it's a format. `None` when none does.
pub fn format_writing(wire: &WireEntries, grammar: &str) -> Option<String> {
    let official = official::units().iter().filter_map(|unit| match unit {
        ConfigUnit::WireDeclaration { name, kind: WireKind::Format, grammar: g, .. }
            if g.as_deref() == Some(grammar) => Some(canonical(name)),
        _ => None,
    });
    let declared = wire.iter().filter_map(|(name, mapping)| {
        (mapping.kind == Some(WireKind::Format) && mapping.grammar.as_deref() == Some(grammar))
            .then(|| name.clone())
    });
    official.chain(declared).next()
}

/// The mapping of `name` (any spelling) unless its declaration says it's
/// of another kind than `kind`.
fn declared_mapping<'a>(wire: &'a WireEntries, kind: WireKind, name: &str) -> Option<&'a WireMapping> {
    wire
        .get(&canonical(name))
        .filter(|mapping| mapping.kind.is_none_or(|k| k == kind))
}

/// Whether the envelope `name` writes its payloads as JSON, so a protocol on it
/// encodes with JSON whatever the package's format is.
pub fn writes_json(wire: &WireEntries, name: &str) -> bool {
    grammar(wire, WireKind::Envelope, name).as_deref() == Some("json")
}

/// Whether the handshake `name` compares schemas per protocol
/// (`schema_comparison = per_protocol`): each end lists the protocols it
/// provides and calls, and the connection carries the ones both accept. Such
/// a handshake needs the package's facts, checks each call against what it
/// agreed, and is built by generated code from the protocols provided and
/// called.
pub fn compares_per_protocol(wire: &WireEntries, name: &str) -> bool {
    fact(wire, WireKind::Handshake, name, SCHEMA_COMPARISON).as_deref() == Some("per_protocol")
}

/// The format a protocol or a connection on the envelope `name` encodes
/// with, canonical: the package's `wire_format`, unless the envelope writes a
/// grammar (JSON for `jsonrpc@1`) that format doesn't. Then it's one that does
/// ([`format_writing`]), and an error when none does.
pub fn connection_format(wire: &WireEntries, wire_format: &str, name: &str) -> Result<String> {
    let wire_format = canonical(wire_format);
    let Some(written) = grammar(wire, WireKind::Envelope, name) else {
        return Ok(wire_format);
    };
    if grammar(wire, WireKind::Format, &wire_format).as_deref() == Some(written.as_str()) {
        return Ok(wire_format);
    }
    format_writing(wire, &written).ok_or_else(|| {
        eyre!(
            "the envelope `{}` writes its payloads as {written}, and no format the request maps writes {written}: \
             map one in comline.toml",
            canonical(name)
        )
    })
}

/// Whether the envelope `name` calls by a method's name.
pub fn names_calls(wire: &WireEntries, name: &str) -> bool {
    fact(wire, WireKind::Envelope, name, CALLS).as_deref() == Some("by_name")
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
    // With connection sets, their wires, and the package's only for a protocol
    // in none (a dependency's): a package-level `wire` nothing uses is no error.
    let mut used = BTreeSet::new();
    for set in &req.connection_sets {
        let on_set = sets::members_on(&req.schemas, set);
        used.extend(used_as_declared(&on_set, &set.format, official, declared));
    }
    let rest = sets::in_none(&req.schemas, &req.connection_sets);
    if req.connection_sets.is_empty() || connections::protocols(&rest).next().is_some() {
        used.extend(used_as_declared(&rest, &req.wire_format, official, declared));
    }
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
        // The type is the override's; what it is stays the declaration's.
        assert_eq!(
            overridden["com.acme.lines@1"],
            WireMapping { kind: Some(WireKind::Envelope), ..mapping("mine::Lines") }
        );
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
            let grammar_of = |kind: WireKind, name: &str| {
                (kind == WireKind::Envelope && name == "com.acme.lines@1")
                    .then(|| grammar.map(str::to_string))
                    .flatten()
            };
            let format_writing = |g: &str| (g == "json").then(|| "json@1".to_string());
            assert_eq!(
                used(&schemas, "comline.packed@1", &grammar_of, &format_writing).contains("json@1"),
                uses_json
            );
            // Judged by the declaration's frozen facts, wherever it's declared.
            let as_declared = used_as_declared(&schemas, "comline.packed@1", official::units(), &units);
            assert_eq!(as_declared.contains("json@1"), uses_json);

            // An override changes the type, not what the profile states.
            let overrides = BTreeMap::from([("com.acme.lines@1".to_string(), mapping("Mine"))]);
            let resolved = resolve("rust", &[], &units, &overrides, &BTreeSet::new()).unwrap();
            assert_eq!(writes_json_of(&resolved), uses_json);
            assert!(names_calls(&resolved, "com.acme.lines@1"));
            assert_eq!(resolved["com.acme.lines@1"].type_path, "Mine");
            assert_eq!(resolved["com.acme.lines@1"].kind, Some(WireKind::Envelope));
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
        let grammar_of = |kind: WireKind, name: &str| grammar(&BTreeMap::new(), kind, name);
        let format_writing = |g: &str| format_writing(&BTreeMap::new(), g);
        let used: Vec<String> = used(&schemas, "comline.packed@1", &grammar_of, &format_writing).into_iter().collect();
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

    /// A declared wire entry, with its profile's facts as core froze them.
    fn declared_with(name: &str, kind: WireKind, grammar: Option<&str>, facts: &[(&str, &str)]) -> ConfigUnit {
        let mut unit = declared(name, kind, Some(name));
        if let ConfigUnit::WireDeclaration { grammar: g, facts: f, .. } = &mut unit {
            *g = grammar.map(str::to_string);
            *f = facts.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        }
        unit
    }

    #[test]
    fn a_declared_wire_entrys_facts_are_read_from_its_mapping() {
        let lines = declared_with(
            "com.acme.lines@1",
            WireKind::Envelope,
            None,
            &[("calls", "by_id"), ("directions", "both"), ("protocol", "named")],
        );
        let resolved = resolve("rust", &[], &[lines], &BTreeMap::new(), &BTreeSet::new()).unwrap();

        // Every fact, not just the ones a field of the mapping is for.
        let fact_of = |f| fact(&resolved, WireKind::Envelope, "com.acme.lines@1", f);
        assert_eq!(fact_of(PROTOCOL).as_deref(), Some("named"));
        assert_eq!(fact_of(DIRECTIONS).as_deref(), Some("both"));
        assert!(crate::facts::calls_by_id(&resolved, "com.acme.lines@1"));
        // Not a format's.
        assert_eq!(fact(&resolved, WireKind::Format, "com.acme.lines@1", CALLS), None);

        // From a sender that predates `facts`: `calls` still reads.
        let legacy = BTreeMap::from([(
            "com.acme.lines@1".to_string(),
            WireMapping { calls: Some("by_name".into()), ..mapping("Lines") },
        )]);
        assert!(names_calls(&legacy, "com.acme.lines@1"));
        assert_eq!(fact(&legacy, WireKind::Envelope, "com.acme.lines@1", PROTOCOL), None);
    }

    #[test]
    fn whether_a_handshake_compares_per_protocol_is_its_profiles_fact() {
        let official = official_for("rust");
        assert!(compares_per_protocol(&official, "comline.handshake@2"));
        assert!(!compares_per_protocol(&official, "comline.handshake@1"));
        assert!(!compares_per_protocol(&official, "none"));

        // A declared handshake is judged by its frozen facts, as an official one is.
        let hello = declared_with("com.acme.hello@1", WireKind::Handshake, None, &[(SCHEMA_COMPARISON, "per_protocol")]);
        let greet = declared_with("com.acme.greet@1", WireKind::Handshake, None, &[(SCHEMA_COMPARISON, "whole_schema")]);
        let resolved = resolve("rust", &[], &[hello, greet], &BTreeMap::new(), &BTreeSet::new()).unwrap();
        assert!(compares_per_protocol(&resolved, "com.acme.hello@1"));
        assert!(!compares_per_protocol(&resolved, "com.acme.greet@1"));

        // And so is whether a protocol running it needs the package's facts.
        let running = |handshake: &str| {
            vec![
                FrozenUnit::Property { name: "envelope".into(), value: ConfigValue::Str("comline.call@2".into()) },
                FrozenUnit::Property { name: "handshake".into(), value: ConfigValue::Str(handshake.into()) },
            ]
        };
        assert!(crate::facts::needed_by(&resolved, &running("com.acme.hello@1")));
        assert!(!crate::facts::needed_by(&resolved, &running("com.acme.greet@1")));
    }

    #[test]
    fn a_connections_format_writes_its_envelopes_grammar() {
        let official = official_for("rust");
        let format = |wire: &WireEntries, own: &str, envelope: &str| connection_format(wire, own, envelope).unwrap();
        assert_eq!(format(&official, "comline.packed@1", "comline.call@2"), "comline.packed@1");
        assert_eq!(format(&official, "comline.packed@1", "jsonrpc"), "json@1");

        // The package's own, where it writes JSON too (generation#119).
        let acme_json = declared_with("com.acme.json@1", WireKind::Format, Some("json"), &[]);
        let resolved = resolve("rust", official::units(), &[acme_json], &BTreeMap::new(), &BTreeSet::new()).unwrap();
        assert_eq!(format(&resolved, "com.acme.json@1", "jsonrpc"), "com.acme.json@1");
        assert_eq!(format(&resolved, "comline.packed@1", "jsonrpc"), "json@1");
    }

    #[test]
    fn an_envelopes_grammar_is_carried_in_a_format_writing_it() {
        let schemas = vec![("app".to_string(), vec![protocol("jsonrpc")])];
        let acme_json = declared_with("com.acme.json@1", WireKind::Format, Some("json"), &[]);

        // A packed package's JSON-RPC protocol needs a format writing JSON:
        // the official one, first.
        let used_by = |wire: &str| used_as_declared(&schemas, wire, official::units(), std::slice::from_ref(&acme_json));
        assert!(used_by("comline.packed@1").contains("json@1"));
        // A wire format writing JSON already carries it, custom or official.
        assert!(!used_by("com.acme.json@1").contains("json@1"));
        assert_eq!(used_by("json@1").iter().filter(|n| n.contains("json@")).count(), 1);

        // The same from a request's mappings.
        let resolved = resolve("rust", official::units(), &[acme_json.clone()], &BTreeMap::new(), &BTreeSet::new()).unwrap();
        assert_eq!(format_writing(&resolved, "json").as_deref(), Some("json@1"));
        assert_eq!(grammar(&resolved, WireKind::Format, "com.acme.json@1").as_deref(), Some("json"));
        // A grammar only a declared format writes.
        let mut toml = resolved.clone();
        toml.get_mut("com.acme.json@1").unwrap().grammar = Some("toml".into());
        assert_eq!(format_writing(&toml, "toml").as_deref(), Some("com.acme.json@1"));
        assert_eq!(format_writing(&toml, "yaml"), None);
    }
}

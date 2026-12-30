//! The checks a generation run makes beyond generating, as structured
//! diagnostics: what a person who asked for something would otherwise take
//! for a bug in the generator when the output doesn't show it.
//!
//! - [`ASYNC_UNUSED`]: `async = true`, but no protocol is on a connection.
//! - [`NO_PACKAGE_CONNECTION`]: the protocols on connections disagree on a
//!   envelope or handshake, so the generators leave out the package's `serve`
//!   and `connect`.
//! - [`NO_CONNECTION_PROTOCOLS`]: the quiet case of the same, a note: no
//!   protocol is on a connection, so there's nothing to serve.
//! - [`IGNORED_FEATURE`]: the generator generates without a feature the
//!   package uses.
//! - [`METHOD_NAME_CLASH`]: bare JSON-RPC method names that one side
//!   couldn't tell apart; no generator can emit them.
//!
//! They're core's [`Diagnostic`]s, so the CLI, the language server and the
//! Observatory show the same ones. A message is a sentence for whoever reads
//! it with the target named next to it: the CLI puts the language in front
//! (`rust`: ...), the language server needn't. The frozen IR the checks read
//! keeps no spans, so a diagnostic about one place names its unit by path in
//! [`Diagnostic::unit`] (`app::Chat`, `app::Chat::send`), which a tool with
//! the source resolves to a span; one about the whole package has none.
//!
//! The codes are declared here, as core declares its own. A code's severity
//! is its own, never a call site's choice.

use std::collections::{BTreeMap, BTreeSet};

use comline_core::diagnostics::{Diagnostic, DiagnosticCode};
use comline_core::schema::ir::frozen::unit::FrozenUnit;
use comline_core::schema::ir::frozen::unit_items;

use crate::connections;
use crate::features::{self, State};
use crate::protocol::{ConnectionSet, WireMapping, GenerateRequest, Packages};
use crate::Resolved;

/// `async = true` on a package where no protocol runs on a connection, so the
/// output is the same as without it. Package-level: no unit.
pub const ASYNC_UNUSED: DiagnosticCode = DiagnosticCode::warning("generation::async-unused");

/// The package's protocols on connections disagree on the envelope or the
/// handshake, so there's no one connection to serve them on: no package
/// `serve` / `connect`, though each protocol still has its own. Its unit is
/// the first protocol that disagrees with the first on a connection.
pub const NO_PACKAGE_CONNECTION: DiagnosticCode =
    DiagnosticCode::warning("generation::no-package-connection");

/// Protocols are declared, but none is on a connection, so there's no package
/// `Services` / `serve` / `connect` to look for. Not a problem, a note, and a
/// code of its own, since a code's severity is intrinsic. Package-level: no
/// unit.
pub const NO_CONNECTION_PROTOCOLS: DiagnosticCode =
    DiagnosticCode::info("generation::no-connection-protocols");

/// The generator ignores a feature the package uses: it generates, but
/// without the feature. Its unit is the first use of it.
pub const IGNORED_FEATURE: DiagnosticCode = DiagnosticCode::warning("generation::ignored-feature");

/// Two protocols one side provides on one connection have a function of the
/// same name, where JSON-RPC's bare method names can't tell them apart. Its
/// unit is the second of the two protocols.
pub const METHOD_NAME_CLASH: DiagnosticCode =
    DiagnosticCode::error("generation::method-name-clash");

/// What generating `request` for one target warns about, in the order a
/// person reads it: the features the generator ignores, an `async` setting
/// that does nothing, then what there is to know about the package's
/// connection.
///
/// `resolved` is the target's generator, for what it ignores
/// ([`IGNORED_FEATURE`]); `None` for a generator that isn't built in, whose
/// support table isn't known here, which skips that check. `connections_doc`
/// is the generator's own page on connections (`Description::docs`, topic
/// `connections`), which [`NO_CONNECTION_PROTOCOLS`] links to when there is
/// one.
///
/// A feature the generator doesn't support at all isn't here: it refuses the
/// request, naming every use.
pub fn generation(
    request: &GenerateRequest,
    resolved: Option<&Resolved>,
    connections_doc: Option<&str>,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    if let Some(resolved) = resolved {
        diagnostics.extend(ignored_features(request, resolved));
    }
    diagnostics.extend(async_unused(request));
    diagnostics.extend(package_connection(request, connections_doc));
    diagnostics
}

/// The [`METHOD_NAME_CLASH`] errors for `schemas`: protocols on one
/// connection whose bare method names a side couldn't tell apart. `envelopes`
/// is what each envelope the package can see states, by canonical name, as the
/// generation request's `wire` carries them. One per function and side,
/// as [`connections::bare_name_clashes`] counts them, with the same wording.
///
/// A package's dependencies aren't known here, so only `std`'s protocols are
/// left out; see [`method_name_clashes_in`].
pub fn method_name_clashes(
    schemas: &[(String, Vec<FrozenUnit>)],
    envelopes: &BTreeMap<String, WireMapping>,
) -> Vec<Diagnostic> {
    method_name_clashes_among(schemas, Packages::default(), envelopes)
}

/// [`method_name_clashes`] for the request: only the protocols its package
/// reaches ([`connections::reached`]) take part, so a dependency's protocol
/// that shares a function name with the package's own is no clash.
pub fn method_name_clashes_in(request: &GenerateRequest) -> Vec<Diagnostic> {
    clashes(connections::name_clashes_in(request))
}

/// [`method_name_clashes`] for a package with these `packages`.
pub fn method_name_clashes_among(
    schemas: &[(String, Vec<FrozenUnit>)],
    packages: Packages<'_>,
    envelopes: &BTreeMap<String, WireMapping>,
) -> Vec<Diagnostic> {
    clashes(connections::name_clashes_among(schemas, packages, envelopes))
}

/// [`method_name_clashes_among`] for a package with these connection `sets`:
/// only protocols of one set share a connection.
pub fn method_name_clashes_with(
    schemas: &[(String, Vec<FrozenUnit>)],
    packages: Packages<'_>,
    sets: &[ConnectionSet],
    envelopes: &BTreeMap<String, WireMapping>,
) -> Vec<Diagnostic> {
    clashes(connections::name_clashes_with(schemas, packages, sets, envelopes))
}

fn clashes(found: Vec<connections::NameClash>) -> Vec<Diagnostic> {
    found
        .into_iter()
        .map(|clash| Diagnostic::new(METHOD_NAME_CLASH, clash.message()).with_unit(clash.second))
        .collect()
}

/// `async = true` changes only protocols on a connection; with none, the
/// output is the same as without it, which looks like the setting did nothing.
/// A protocol is on one by default when its envelope's frames go both ways and
/// name the protocol, so that's a package whose protocols are all lockstep:
/// each on an envelope that keeps it off a connection
/// ([`connections::why_lockstep`]), which the message names.
fn async_unused(request: &GenerateRequest) -> Option<Diagnostic> {
    if !request.async_api {
        return None;
    }

    let uses = features::used(&request.schemas, &features::Options::of(request));
    if uses.iter().any(|u| u.feature == features::Feature::Async) {
        return None;
    }

    let lockstep: Vec<String> = envelopes_in_use(request)
        .iter()
        .filter_map(|envelope| lockstep_description(envelope, &request.wire))
        .collect();

    let why = if lockstep.is_empty() {
        "the package has no protocols".to_owned()
    } else {
        format!(
            "every protocol here is lockstep: on {}",
            lockstep.join(" or ")
        )
    };

    Some(Diagnostic::new(
        ASYNC_UNUSED,
        format!(
            "`async = true`, but no protocol runs on a connection, so the output \
             is the same as without it - {why}"
        ),
    ))
}

/// The envelopes the package's protocols are on, canonical (`jsonrpc@1`,
/// `comline.call@2`, `com.acme.lines@1`), once each. A dependency's protocols
/// aren't the package's: they aren't on its connection to begin with.
fn envelopes_in_use(request: &GenerateRequest) -> BTreeSet<String> {
    connections::protocols(&request.schemas)
        .filter(|(namespace, name, _, _)| {
            connections::reached(request.packages(), namespace, name)
        })
        .map(|(_, _, parameters, _)| connections::envelope_name(parameters))
        .collect()
}

/// An envelope for a message about protocols that aren't on a connection: its
/// title, and why its protocols stay off one unless the client provides
/// them. `None` for an envelope that has no such reason (its frames go both
/// ways and name the protocol), where a protocol is on a connection already.
fn lockstep_description(envelope: &str, wire: &crate::wire::WireEntries) -> Option<String> {
    let reason = match connections::why_lockstep(envelope, wire)? {
        connections::Lockstep::OneDirection => {
            "its frames go one way, so the server can't call the client"
        }
        connections::Lockstep::UnnamedServerProvided => {
            "its frames don't name the protocol, and none of its protocols is client-provided"
        }
        connections::Lockstep::Unknown => {
            "an envelope of the package's own: a protocol on it is on a connection only when \
             the client provides it"
        }
    };

    Some(format!(
        "{} ({reason})",
        connections::envelope_title(envelope)
    ))
}

/// The package's `serve` / `connect` need its protocols on one connection;
/// when they disagree on the envelope or handshake, the generators leave them
/// out, which would otherwise look like they forgot.
fn package_connection(
    request: &GenerateRequest,
    connections_doc: Option<&str>,
) -> Option<Diagnostic> {
    // Each set has its own, and one that can't is refused (`facts::check`).
    if !request.connection_sets.is_empty() {
        return None;
    }
    match connections::package_connection_among(&request.schemas, request.packages(), &request.wire) {
        Err(disagreement) => Some(
            Diagnostic::new(
                NO_PACKAGE_CONNECTION,
                format!(
                    "no package `serve` / `connect` - {}; each protocol still has its own",
                    disagreement.reason
                ),
            )
            .with_unit(disagreement.protocol),
        ),
        Ok(None) => no_connection_protocols(request, connections_doc),
        Ok(Some(_)) => None,
    }
}

/// The quiet case: protocols are declared, but none is on a connection, so
/// there is no `Services` / `serve` to look for. A package with no protocols
/// has nothing to serve and gets no note. `connections_doc` is the generator's
/// own page on connections, which the note links to when it has one.
fn no_connection_protocols(
    request: &GenerateRequest,
    connections_doc: Option<&str>,
) -> Option<Diagnostic> {
    let envelopes = envelopes_in_use(request);

    if envelopes.is_empty() {
        return None;
    }

    // Each envelope's title and why it keeps its protocols off a connection;
    // one with no such reason (not expected here) is just its title.
    let envelopes: Vec<String> = envelopes
        .iter()
        .map(|f| lockstep_description(f, &request.wire).unwrap_or_else(|| connections::envelope_title(f)))
        .collect();

    let page = connections_doc
        .map(|url| format!(" ({url})"))
        .unwrap_or_default();

    Some(Diagnostic::new(
        NO_CONNECTION_PROTOCOLS,
        format!(
            "no package `Services` / `serve` / `connect` - every protocol is \
             server-provided on {}, and none is on a connection{page}",
            envelopes.join(" or ")
        ),
    ))
}

/// A diagnostic per feature `request` uses that this generator ignores - it
/// generates, but without the feature (a TypeScript target with
/// `@validators` gets the types, not the checks). The message continues
/// "ignores": what it says, with the generator's note and where it's tracked.
fn ignored_features(request: &GenerateRequest, resolved: &Resolved) -> Vec<Diagnostic> {
    let uses = features::used(&request.schemas, &features::Options::of(request));
    let mut ignored: BTreeMap<features::Feature, Vec<&features::FeatureUse>> = BTreeMap::new();
    for u in &uses {
        if resolved.support(u.feature).state == State::Ignored {
            ignored.entry(u.feature).or_default().push(u);
        }
    }

    ignored
        .into_iter()
        .map(|(feature, uses)| {
            let s = resolved.support(feature);
            let mut message = feature.title().to_owned();

            if let Some(note) = s.note {
                message.push_str(&format!(": {note}"));
            }

            if let Some(tracking) = s.tracking {
                message.push_str(&format!(" ({tracking})"));
            }

            let first = uses[0];
            let place = match first.namespace.is_empty() {
                true => first.owner.clone(),
                false => format!("schema '{}', {}", first.namespace, first.owner),
            };

            message.push_str(&format!(" - used by {place}"));
            if uses.len() > 1 {
                message.push_str(&format!(" and {} more", uses.len() - 1));
            }

            let diagnostic = Diagnostic::new(IGNORED_FEATURE, message);
            match unit_path(first) {
                Some(unit) => diagnostic.with_unit(unit),
                None => diagnostic,
            }
        })
        .collect()
}

/// The unit a [`features::FeatureUse`] is in, by path: the schema's
/// namespace, then the names of [`features::FeatureUse::unit`]
/// (`app::User::tags`, `app::Chat::send::x`). A use with no unit, such as an
/// import or a nested schema, is the schema itself; a request option has no
/// namespace and is in no unit at all.
fn unit_path(feature_use: &features::FeatureUse) -> Option<String> {
    if feature_use.namespace.is_empty() {
        return None;
    }

    let mut path = feature_use.namespace.clone();
    for name in &feature_use.unit {
        path.push_str("::");
        path.push_str(name);
    }

    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::{Feature, Support};
    use crate::protocol::TargetLanguage;
    use crate::validation::ValidateOnDecode;
    use crate::versions::{LangVersion, Versions};
    use crate::{Generator, Mode, PackageMeta};
    use comline_core::diagnostics::Severity;
    use comline_core::schema::ir::frozen::unit::ConfigValue;

    fn property(name: &str, value: ConfigValue) -> FrozenUnit {
        FrozenUnit::Property {
            name: name.to_string(),
            value,
        }
    }

    fn envelope(f: &str) -> FrozenUnit {
        property("envelope", ConfigValue::Str(f.to_string()))
    }

    fn provider(p: &str) -> FrozenUnit {
        property("provider", ConfigValue::Name(p.to_string()))
    }

    fn handshake(h: &str) -> FrozenUnit {
        property("handshake", ConfigValue::Str(h.to_string()))
    }

    fn protocol(name: &str, parameters: Vec<FrozenUnit>, functions: &[&str]) -> FrozenUnit {
        FrozenUnit::Protocol(unit_items::Protocol {
            docstring: String::new(),
            parameters,
            name: name.to_string(),
            functions: functions
                .iter()
                .map(|f| FrozenUnit::Function(unit_items::Function {
                    docstring: String::new(),
                    name: f.to_string(),
                    arguments: vec![],
                    _return: None,
                    throws: vec![],
                    parameters: vec![],
                    span: (0, 0),
                }))
                .collect(),
            span: (0, 0),
        })
    }

    fn request(schemas: Vec<(String, Vec<FrozenUnit>)>) -> GenerateRequest {
        GenerateRequest {
            mode: Mode::Code,
            schemas,
            package: PackageMeta {
                name: "demo".into(),
                version: "1.0.0".into(),
            },
            target: TargetLanguage {
                language: "toy".into(),
                version: "1.0.0".into(),
            },
            wire_format: "comline.packed@1".into(),
            external_std: false,
            validate_on_decode: ValidateOnDecode::default(),
            async_api: false,
            wire: BTreeMap::new(),
            facts: None,
            dependencies: vec![],
            provenance: Default::default(),
            linked: Default::default(),
            connection_sets: vec![],
        }
    }

    fn app(units: Vec<FrozenUnit>) -> Vec<(String, Vec<FrozenUnit>)> {
        vec![("app".to_string(), units)]
    }

    /// A generator of a made-up language that ignores `ignored`.
    fn resolved(table: features::SupportTable) -> Resolved {
        fn generate(_: &GenerateRequest) -> eyre::Result<Vec<crate::GeneratedFile>> {
            Ok(vec![])
        }
        Resolved {
            generator: Generator {
                language: "toy",
                ext: "toy",
                version: "0.1.0",
                generate,
                support: table,
                versions: Versions {
                    floor: "1.0.0",
                    changes: &[],
                    verified_up_to: "1.0.0",
                    forward_compatible: true,
                },
                docs: &[],
                api_revision: 1,
                parts: crate::fingerprint::no_parts,
            },
            version: LangVersion::parse("1.0.0").unwrap(),
        }
    }

    const PROTOCOLS_IGNORED: features::SupportTable = &[(
        Feature::Protocols,
        Support::ignored("they're generated as plain interfaces").tracked("core#1"),
    )];

    const LIB_MODE_IGNORED: features::SupportTable =
        &[(Feature::LibMode, Support::ignored("it makes no package"))];

    #[test]
    fn the_codes_have_the_severities_they_mean() {
        assert_eq!(ASYNC_UNUSED.id, "generation::async-unused");
        assert_eq!(ASYNC_UNUSED.severity, Severity::Warning);
        assert_eq!(
            NO_PACKAGE_CONNECTION.id,
            "generation::no-package-connection"
        );
        assert_eq!(NO_PACKAGE_CONNECTION.severity, Severity::Warning);
        assert_eq!(
            NO_CONNECTION_PROTOCOLS.id,
            "generation::no-connection-protocols"
        );
        assert_eq!(NO_CONNECTION_PROTOCOLS.severity, Severity::Info);
        assert_eq!(IGNORED_FEATURE.id, "generation::ignored-feature");
        assert_eq!(IGNORED_FEATURE.severity, Severity::Warning);
        assert_eq!(METHOD_NAME_CLASH.id, "generation::method-name-clash");
        assert_eq!(METHOD_NAME_CLASH.severity, Severity::Error);
    }

    #[test]
    fn async_with_every_protocol_lockstep_is_a_package_level_warning() {
        let mut request = request(app(vec![protocol("Chat", vec![envelope("jsonrpc")], &[])]));
        request.async_api = true;

        let found = generation(&request, None, None);
        let async_unused: Vec<_> = found.iter().filter(|d| d.code == ASYNC_UNUSED).collect();
        assert_eq!(async_unused.len(), 1, "{found:?}");
        let d = async_unused[0];
        assert_eq!(d.code.severity, Severity::Warning);
        assert_eq!(d.unit, None);
        assert_eq!(d.help, None);
        assert_eq!(
            d.message,
            "`async = true`, but no protocol runs on a connection, so the output is the same \
             as without it - every protocol here is lockstep: on JSON-RPC (its frames don't \
             name the protocol, and none of its protocols is client-provided)"
        );

        // Off, or in use, it's silent.
        request.async_api = false;
        assert!(generation(&request, None, None)
            .iter()
            .all(|d| d.code != ASYNC_UNUSED));
        let mut on_one = self::request(app(vec![protocol("Chat", vec![], &[])]));
        on_one.async_api = true;
        assert!(generation(&on_one, None, None)
            .iter()
            .all(|d| d.code != ASYNC_UNUSED));
    }

    #[test]
    fn async_with_no_protocols_says_so() {
        let mut request = request(app(vec![]));
        request.async_api = true;
        let found = generation(&request, None, None);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].message,
            "`async = true`, but no protocol runs on a connection, so the output is the same \
             as without it - the package has no protocols"
        );
    }

    #[test]
    fn protocols_that_disagree_have_no_package_connection_naming_the_one_that_does() {
        let request = request(app(vec![
            protocol("A", vec![], &[]),
            protocol("B", vec![handshake("none")], &[]),
        ]));
        let found = generation(&request, None, None);
        assert_eq!(found.len(), 1, "{found:?}");
        let d = &found[0];
        assert_eq!(d.code, NO_PACKAGE_CONNECTION);
        assert_eq!(d.code.severity, Severity::Warning);
        assert_eq!(d.unit.as_deref(), Some("app::B"));
        assert_eq!(
            d.message,
            "no package `serve` / `connect` - `app::A` runs the `comline.handshake@1` handshake and \
             `app::B` the `none` one, so there's no one connection to serve them on; each \
             protocol still has its own"
        );

        // On the envelope, too.
        let request = self::request(app(vec![
            protocol("A", vec![], &[]),
            protocol("B", vec![provider("Client"), envelope("jsonrpc")], &[]),
        ]));
        let found = generation(&request, None, None);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].unit.as_deref(), Some("app::B"));
        assert!(
            found[0]
                .message
                .contains("`comline.call@2` connection and `app::B` on a `jsonrpc@1` one"),
            "{found:?}"
        );
    }

    #[test]
    fn a_dependencys_protocols_are_not_the_packages_to_note() {
        // They disagree with the package's, and aren't on its connection.
        let mut request = request(vec![
            ("app".into(), vec![protocol("A", vec![], &[])]),
            ("localdeps/greeting".into(), vec![protocol("B", vec![handshake("none")], &[])]),
        ]);
        request.dependencies = vec!["localdeps".into()];
        assert_eq!(generation(&request, None, None), vec![]);
        request.dependencies.clear();
        assert_eq!(generation(&request, None, None).len(), 1);

        // A package with none of its own has nothing to say about a
        // dependency's lockstep ones.
        let mut request = request;
        request.schemas = vec![(
            "localdeps/greeting".into(),
            vec![protocol("B", vec![envelope("jsonrpc")], &[])],
        )];
        assert_eq!(generation(&request, None, None).len(), 1);
        request.dependencies = vec!["localdeps".into()];
        assert_eq!(generation(&request, None, None), vec![]);
    }

    #[test]
    fn no_protocol_on_a_connection_is_a_note_with_the_generators_page() {
        let request = request(app(vec![protocol("Chat", vec![envelope("jsonrpc")], &[])]));
        let expected = "no package `Services` / `serve` / `connect` - every protocol is \
                        server-provided on JSON-RPC (its frames don't name the protocol, and none \
                        of its protocols is client-provided), and none is on a connection";

        let found = generation(&request, None, None);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code, NO_CONNECTION_PROTOCOLS);
        assert_eq!(found[0].code.severity, Severity::Info);
        assert_eq!(found[0].unit, None);
        assert_eq!(found[0].help, None);
        assert_eq!(found[0].message, expected);

        let found = generation(&request, None, Some("https://example.com/connections"));
        assert_eq!(
            found[0].message,
            format!("{expected} (https://example.com/connections)")
        );

        // Nothing declared, nothing to note.
        assert!(generation(&self::request(app(vec![])), None, None).is_empty());
        // A package that has a connection has nothing to note either.
        assert!(generation(
            &self::request(app(vec![protocol("Chat", vec![], &[])])),
            None,
            None
        )
        .is_empty());
    }

    #[test]
    fn a_envelope_of_the_packages_own_is_named_as_such() {
        let request = request(app(vec![protocol(
            "Chat",
            vec![envelope("com.acme.lines@1")],
            &[],
        )]));
        let found = generation(&request, None, None);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].message.contains(
                "server-provided on `com.acme.lines@1` (an envelope of the package's own: a \
                 protocol on it is on a connection only when the client provides it)"
            ),
            "{found:?}"
        );
    }

    #[test]
    fn an_ignored_feature_names_its_first_use_and_how_many_more() {
        let resolved = resolved(PROTOCOLS_IGNORED);
        let request = request(vec![
            (
                "app".to_string(),
                vec![
                    protocol("Chat", vec![], &[]),
                    protocol("Admin", vec![], &[]),
                ],
            ),
            (
                "app::more".to_string(),
                vec![protocol("Other", vec![], &[])],
            ),
        ]);

        let found = generation(&request, Some(&resolved), None);
        assert_eq!(found.len(), 1, "{found:?}");
        let d = &found[0];
        assert_eq!(d.code, IGNORED_FEATURE);
        assert_eq!(d.code.severity, Severity::Warning);
        assert_eq!(d.unit.as_deref(), Some("app::Chat"));
        assert_eq!(
            d.message,
            format!(
                "{}: they're generated as plain interfaces (core#1) - used by schema 'app', \
                 protocol 'Chat' and 2 more",
                Feature::Protocols.title()
            )
        );

        // Without the generator, there's nothing to say about what it ignores.
        assert!(generation(&request, None, None)
            .iter()
            .all(|d| d.code != IGNORED_FEATURE));
    }

    #[test]
    fn an_ignored_request_option_is_in_no_unit() {
        let resolved = resolved(LIB_MODE_IGNORED);
        let mut request = request(app(vec![]));
        request.mode = Mode::Lib;

        let found = generation(&request, Some(&resolved), None);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].unit, None);
        assert_eq!(
            found[0].message,
            format!(
                "{}: it makes no package - used by the generation request (`lib` mode)",
                Feature::LibMode.title()
            )
        );
    }

    #[test]
    fn a_feature_use_is_in_its_namespace_then_its_units_names() {
        let in_schema = |namespace: &str, unit: &[&str]| features::FeatureUse {
            feature: Feature::Structs,
            namespace: namespace.to_string(),
            owner: String::new(),
            unit: unit.iter().map(|n| n.to_string()).collect(),
            span: None,
        };

        assert_eq!(
            unit_path(&in_schema("app", &["User"])).as_deref(),
            Some("app::User")
        );
        assert_eq!(
            unit_path(&in_schema("app", &["Chat", "send", "x"])).as_deref(),
            Some("app::Chat::send::x")
        );
        assert_eq!(unit_path(&in_schema("a/b", &[])).as_deref(), Some("a/b"));
        assert_eq!(unit_path(&in_schema("", &[])), None);
    }

    #[test]
    fn bare_method_names_that_clash_are_errors_naming_the_second_protocol() {
        let schemas = app(vec![
            protocol("Chat", vec![envelope("jsonrpc")], &["send", "count"]),
            protocol("Admin", vec![envelope("jsonrpc")], &["send"]),
            protocol(
                "Events",
                vec![provider("Client"), envelope("jsonrpc")],
                &["send"],
            ),
        ]);

        let found = method_name_clashes(&schemas, &BTreeMap::new());
        assert_eq!(found.len(), 1, "{found:?}");
        let d = &found[0];
        assert_eq!(d.code, METHOD_NAME_CLASH);
        assert_eq!(d.code.severity, Severity::Error);
        assert_eq!(d.unit.as_deref(), Some("app::Admin"));
        assert_eq!(
            d.message,
            "protocols `app::Chat` and `app::Admin` both have a function `send`, and the server \
             provides both on one `jsonrpc@1` connection, where bare method names can't tell them \
             apart - use `@envelope = { name = \"jsonrpc@1\", method_names = qualified }` on either"
        );

        // The messages are the strings the old check gave.
        assert_eq!(
            connections::bare_name_clashes(&schemas, &BTreeMap::new()),
            [d.message.clone()]
        );

        // Off a connection there's nothing to confuse.
        let lockstep = app(vec![
            protocol("Chat", vec![envelope("jsonrpc")], &["send"]),
            protocol("Admin", vec![envelope("jsonrpc")], &["send"]),
        ]);
        assert!(method_name_clashes(&lockstep, &BTreeMap::new()).is_empty());
    }

    /// What the request's dependencies decide: a dependency's `jsonrpc@1`
    /// protocol sharing a function name with the package's own is no clash,
    /// two of the package's own are.
    #[test]
    fn a_dependencys_method_names_are_not_clashes_in_the_request() {
        let jsonrpc = || vec![envelope("jsonrpc")];
        let client = || vec![provider("Client"), envelope("jsonrpc")];
        let schemas = vec![
            (
                "app".to_string(),
                vec![
                    protocol("Chat", jsonrpc(), &["send"]),
                    protocol("Events", client(), &["notify"]),
                ],
            ),
            (
                "localdeps/greeting".to_string(),
                vec![protocol("Greeter", jsonrpc(), &["send"])],
            ),
        ];

        // Without knowing the dependency, `Greeter` is a protocol like any.
        let mut request = request(schemas);
        let found = method_name_clashes(&request.schemas, &request.wire);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].unit.as_deref(), Some("localdeps/greeting::Greeter"));
        assert_eq!(method_name_clashes_in(&request), found);
        assert!(connections::check_in(&request).is_err());

        // Told, it's the dependency's, and reached by nothing.
        request.dependencies = vec!["localdeps".into()];
        assert!(method_name_clashes_in(&request).is_empty());
        assert!(
            method_name_clashes_among(&request.schemas, request.packages(), &request.wire)
                .is_empty()
        );
        assert!(connections::name_clashes_in(&request).is_empty());
        assert!(connections::bare_name_clashes_in(&request).is_empty());
        assert!(connections::check_in(&request).is_ok());

        // Two of the package's own still clash, the dependency or not.
        request.schemas[0]
            .1
            .insert(1, protocol("Admin", jsonrpc(), &["send"]));
        let found = method_name_clashes_in(&request);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code, METHOD_NAME_CLASH);
        assert_eq!(found[0].unit.as_deref(), Some("app::Admin"));
        assert_eq!(connections::name_clashes_in(&request).len(), 1);
        assert_eq!(connections::bare_name_clashes_in(&request).len(), 1);
        assert!(connections::check_in(&request).is_err());
    }
}

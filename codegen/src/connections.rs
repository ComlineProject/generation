//! Protocols that run on a connection: which ones, the number each carries
//! on the wire, and the hash a connection's handshake checks.
//!
//! A protocol runs on a `Connection` (the runtime's, calls in both
//! directions) by what its envelope's frames are, not by the envelope's name:
//!
//! - By default when the envelope's frames go both ways (`directions: both`)
//!   and name the protocol (`protocol: named`): `comline.call@3`, the default, and
//!   `comline.call@2`.
//! - Otherwise when the client provides it (`@provider = Client` or
//!   `Multiple`), which core only allows with an envelope that tells requests
//!   from replies.
//! - On an envelope whose frames go both ways but don't name the protocol
//!   (`jsonrpc@1`), the frames look the same for every protocol. So once any
//!   protocol on that envelope is client-provided, every protocol on it shares
//!   the connection: the server's API shares the connection its calls to the
//!   client use.
//!
//! The rest keep the lockstep `Client` / `Server`.
//!
//! The facts are an official envelope's profile's, and a package's own
//! envelope's as its declaration froze them, carried on its mapping
//! ([`crate::wire::fact`]): the two are judged alike. An envelope whose
//! facts aren't known here (one the request has no declaration of) states
//! none, so its protocols run on a connection only when each is
//! client-provided itself, and one that is takes no other protocol on its
//! envelope along.
//!
//! JSON-RPC names a call by its method, not by protocol and number: the
//! function's name (`bare`, the default), or `namespace.Protocol/function`
//! (`qualified`), as `@envelope`'s `method_names` says. [`check`] refuses
//! bare names that would collide on one connection.
//!
//! Every generator numbers protocols the same way, here: under `comline.handshake@1`
//! a protocol's number is its position among the package's protocols, in
//! the order the request lists the schemas. Both ends were generated from
//! the same IR, which the handshake checks with [`connection_ir_hash`], so
//! they agree. A protocol that needs the package's facts (`comline.call@3`,
//! which calls by wire number, or `comline.handshake@2`) carries its wire number
//! instead: see [`crate::facts::addressing`].
//!
//! **Only the package's own protocols.** A dependency's protocols have their
//! own package's numbers, and nothing yet lets the package reach one
//! ([`reached`]), so the package connection leaves them out: they're
//! generated as types, but never addressed, checked or served on it.

use crate::protocol::{ConnectionSet, WireMapping, GenerateRequest, Packages};
use std::collections::BTreeMap;

use comline_core::wire::{official, WireKind};
use comline_core::schema::idl::annotations::{
    EnvelopeValue, HandshakeValue, MethodNames, IMPLICIT_ENVELOPE,
};
use comline_core::schema::ir::frozen::schema_ir_hash;
use comline_core::schema::ir::frozen::unit_items;
use comline_core::schema::ir::frozen::unit::{ConfigValue, FrozenUnit};
use eyre::{bail, Result};

/// Which side implements a protocol (`@provider`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    /// The side that accepted the connection. The default.
    Server,
    /// The side that dialled: the server calls it.
    Client,
    /// Both sides: calls go either way.
    Multiple,
}

impl Provider {
    pub fn of(parameters: &[FrozenUnit]) -> Provider {
        match property(parameters, "provider") {
            Some("Client") => Provider::Client,
            Some("Multiple") => Provider::Multiple,
            _ => Provider::Server,
        }
    }
}

/// A protocol's envelope: its `@envelope` in either form, else `comline.call@2`.
/// Core has already written the package's `wire.envelope`, or its own
/// default (`comline.call@3`), into every protocol without its own, unless it's
/// `comline.call@2`, what an absent one means
/// ([`IMPLICIT_ENVELOPE`]), so this is the whole resolution.
pub fn envelope(parameters: &[FrozenUnit]) -> EnvelopeValue {
    EnvelopeValue::of_protocol(parameters)
        .or_else(|| EnvelopeValue::named(IMPLICIT_ENVELOPE))
        .expect("the default envelope is a known one")
}

/// A protocol's envelope by name, canonical: an official one in its
/// canonical spelling (`jsonrpc@1`, `comline.call@2`), a namespaced one as
/// declared (`com.acme.lines@1`), else `comline.call@2`. Unlike [`envelope`],
/// which only knows the official envelopes, this is every envelope core lets
/// through: what a generator looks up in the request's `wire`.
pub fn envelope_name(parameters: &[FrozenUnit]) -> String {
    if let Some(value) = EnvelopeValue::of_protocol(parameters) {
        return value.name.to_string();
    }
    let written = parameters.iter().find_map(|p| match p {
        FrozenUnit::Property { name, value } if name == "envelope" => match value {
            ConfigValue::Str(s) | ConfigValue::Name(s) => Some(s.as_str()),
            ConfigValue::Dict(_) => match value.entry("name") {
                Some(ConfigValue::Str(s)) => Some(s.as_str()),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    });
    written
        .map(crate::wire::canonical)
        .unwrap_or_else(|| IMPLICIT_ENVELOPE.to_string())
}

/// A protocol's handshake by name, canonical: `comline.handshake@1` (what an absent
/// one means: core freezes `comline.handshake@2`, its default, in),
/// `comline.handshake@2`, `none`, or a namespaced one as declared. Either form of
/// `@handshake`: the name, or a dictionary with its parameters.
pub fn handshake_name(parameters: &[FrozenUnit]) -> String {
    match property(parameters, "handshake") {
        Some(name) => crate::wire::canonical(name),
        None => crate::wire::canonical(&HandshakeValue::of_protocol(parameters).name),
    }
}

/// A protocol's handshake with its parameters, as [`HandshakeValue`] reads
/// it: a parameter written as its default is the same as one left out.
pub fn handshake_value(parameters: &[FrozenUnit]) -> HandshakeValue {
    match property(parameters, "handshake") {
        Some(name) => HandshakeValue::named(&crate::wire::canonical(name)),
        None => {
            let mut value = HandshakeValue::of_protocol(parameters);
            value.name = crate::wire::canonical(&value.name);
            value
        }
    }
}

/// Whether a protocol with these parameters, in a package of `schemas`,
/// runs on a connection: the client provides it, or its envelope's frames go
/// both ways and name the protocol, or they go both ways without naming it
/// and some protocol on the envelope is client-provided (see the module).
///
/// Only official envelopes' facts are known here; see [`on_connection_among`].
pub fn on_connection(schemas: &[(String, Vec<FrozenUnit>)], parameters: &[FrozenUnit]) -> bool {
    on_connection_among(schemas, Packages::default(), &BTreeMap::new(), parameters)
}

/// [`on_connection`] for a package with these `packages`: a protocol it
/// doesn't [`reach`](reached) doesn't make the others share a connection by
/// being client-provided.
///
/// An envelope's facts are its profile's, or for one of a package's own, what
/// its mapping in `wire` carries ([`crate::wire::fact`]).
pub fn on_connection_among(
    schemas: &[(String, Vec<FrozenUnit>)],
    packages: Packages<'_>,
    wire: &BTreeMap<String, WireMapping>,
    parameters: &[FrozenUnit],
) -> bool {
    if Provider::of(parameters) != Provider::Server {
        return true;
    }
    let name = envelope_name(parameters);
    let fact = |fact| crate::wire::fact(wire, WireKind::Envelope, &name, fact);
    // An envelope that doesn't state its frames go both ways (one whose facts
    // aren't known here states nothing) is a connection only for a protocol
    // the client provides.
    if fact(crate::wire::DIRECTIONS).as_deref() != Some("both") {
        return false;
    }
    fact(crate::wire::PROTOCOL).as_deref() == Some("named")
        || client_provided_on(schemas, packages, &name)
}

/// Whether any protocol the package reaches, in `schemas`, on the envelope
/// `name` is client-provided, which puts all of them on a connection when the
/// envelope's frames don't name the protocol.
fn client_provided_on(
    schemas: &[(String, Vec<FrozenUnit>)],
    packages: Packages<'_>,
    name: &str,
) -> bool {
    protocols(schemas).any(|(namespace, protocol, parameters, _)| {
        reached(packages, namespace, protocol)
            && envelope_name(parameters) == name
            && Provider::of(parameters) != Provider::Server
    })
}

/// Whether the schema `namespace` is a dependency's or `std`'s rather than
/// the package's own, as the request's provenance says
/// ([`GenerateRequest::provenance`]). A request from a sender that predates
/// provenance has the names the package gives its dependencies instead, and
/// a schema is then a dependency's when its namespace has one of them as the
/// first of at least two segments (`std` always counts).
///
/// The namespace is in either spelling (`localdeps/a` or `localdeps::a`).
pub fn is_dependency(packages: Packages<'_>, namespace: &str) -> bool {
    packages.is_dependency(namespace)
}

/// Whether the package reaches the protocol `namespace::name`, so that it's
/// the package's to put on its connection. One of its own is; a dependency's
/// isn't until a `use` can reach it, and none can yet (core#277: reach is
/// recorded in the facts, and the dependency's numbers with it). Until then
/// a dependency's protocol is generated as a type, and is never addressed,
/// checked, or put on the package's connection.
pub fn reached(packages: Packages<'_>, namespace: &str, _name: &str) -> bool {
    !is_dependency(packages, namespace)
}

/// Why an envelope keeps a protocol that isn't client-provided off a
/// connection, as [`why_lockstep`] reads it. Each variant's text is the
/// sentence to show the person who wrote the schemas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lockstep {
    /// Its frames go one way (`directions: one`), so the server can't call the
    /// client on it: no protocol on it runs on a connection.
    OneDirection,
    /// Its frames go both ways but don't name the protocol, so it's a
    /// connection only once some protocol on it is client-provided, and none
    /// is: every protocol on it is the server's, one call at a time.
    UnnamedServerProvided,
    /// Its facts aren't known here (an envelope the request has no
    /// declaration of): a protocol on it runs on a connection only when it's
    /// client-provided.
    Unknown,
}

/// Why the envelope `name` (any spelling) keeps its protocols off a connection
/// unless the client provides them, for a note on one that has none; `None`
/// for an envelope that doesn't (frames both ways, naming the protocol:
/// `comline.call@2`, `comline.call@3`, or a package's own stating the same), where a
/// protocol is on a connection already. Its facts are read as
/// [`on_connection_among`] reads them.
pub fn why_lockstep(name: &str, wire: &BTreeMap<String, WireMapping>) -> Option<Lockstep> {
    let fact = |fact| crate::wire::fact(wire, WireKind::Envelope, name, fact);
    match (fact(crate::wire::DIRECTIONS).as_deref(), fact(crate::wire::PROTOCOL).as_deref()) {
        (Some("both"), Some("named")) => None,
        (Some("both"), _) => Some(Lockstep::UnnamedServerProvided),
        (Some("one"), _) => Some(Lockstep::OneDirection),
        // One that doesn't state `directions` is no better known than one
        // nothing declares.
        _ => Some(Lockstep::Unknown),
    }
}

/// An envelope's name for a message, any spelling: an official one's title in
/// the catalog (`JSON-RPC`, `comline.call@2`), else its canonical name in
/// backticks (`com.acme.lines@1`).
pub fn envelope_title(name: &str) -> String {
    match official::title(WireKind::Envelope, name) {
        Some(title) => title.to_string(),
        None => format!("`{}`", crate::wire::canonical(name)),
    }
}

/// The method an envelope that names its calls calls `function` of `protocol` (declared in the
/// schema `namespace`) by: `send`, or `chat.Chat/send` when qualified.
pub fn method_name(namespace: &str, protocol: &str, function: &str, names: MethodNames) -> String {
    match names {
        MethodNames::Bare => function.to_string(),
        MethodNames::Qualified => {
            format!(
                "{}.{protocol}/{function}",
                namespace.replace("::", ".").replace('/', ".")
            )
        }
    }
}

/// Refuses protocols on one connection whose bare method names one side
/// couldn't tell apart: two protocols the same side provides, both with a
/// function of the same name, on an envelope that names its calls.
///
/// A package's dependencies aren't known here, so only `std`'s protocols are
/// left out; see [`check_in`].
pub fn check(
    schemas: &[(String, Vec<FrozenUnit>)],
    wire: &BTreeMap<String, WireMapping>,
) -> Result<()> {
    check_among(schemas, Packages::default(), wire)
}

/// [`check`] for the request: only the protocols its package
/// [`reached`] take part, so a dependency's protocol that shares a function
/// name with the package's own doesn't refuse it.
pub fn check_in(req: &GenerateRequest) -> Result<()> {
    refuse(bare_name_clashes_in(req))
}

/// [`check`] for a package with these `packages`.
pub fn check_among(
    schemas: &[(String, Vec<FrozenUnit>)],
    packages: Packages<'_>,
    wire: &BTreeMap<String, WireMapping>,
) -> Result<()> {
    refuse(bare_name_clashes_among(schemas, packages, wire))
}

fn refuse(problems: Vec<String>) -> Result<()> {
    if !problems.is_empty() {
        bail!("{}", problems.join("\n"));
    }
    Ok(())
}

/// [`check`]'s problems, one sentence each.
pub fn bare_name_clashes(
    schemas: &[(String, Vec<FrozenUnit>)],
    wire: &BTreeMap<String, WireMapping>,
) -> Vec<String> {
    bare_name_clashes_among(schemas, Packages::default(), wire)
}

/// [`bare_name_clashes`] for the request, as [`check_in`] counts them.
pub fn bare_name_clashes_in(req: &GenerateRequest) -> Vec<String> {
    name_clashes_in(req).iter().map(NameClash::message).collect()
}

/// [`bare_name_clashes`] for a package with these `packages`.
pub fn bare_name_clashes_among(
    schemas: &[(String, Vec<FrozenUnit>)],
    packages: Packages<'_>,
    wire: &BTreeMap<String, WireMapping>,
) -> Vec<String> {
    name_clashes_among(schemas, packages, wire)
        .iter()
        .map(NameClash::message)
        .collect()
}

/// Two protocols one side provides on one connection, with a function of the
/// same name, where bare method names can't tell them apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameClash {
    /// The protocol seen first, `namespace::Protocol`.
    pub first: String,
    /// The protocol whose function repeats it, `namespace::Protocol`.
    pub second: String,
    /// The function both have.
    pub function: String,
    /// The side that provides both: `server` or `client`.
    pub side: &'static str,
    /// The envelope they share, canonical.
    pub envelope: String,
}

impl NameClash {
    /// The problem in one sentence, as [`bare_name_clashes`] gives it.
    pub fn message(&self) -> String {
        let NameClash {
            first: other,
            second: protocol,
            function,
            side,
            envelope,
        } = self;
        format!(
            "protocols `{other}` and `{protocol}` both have a function `{function}`, and the {side} \
             provides both on one `{envelope}` connection, where bare method names can't tell them \
             apart - use `@envelope = {{ name = \"{envelope}\", method_names = qualified }}` on either"
        )
    }
}

/// [`bare_name_clashes`]' problems, each with the protocols it's between.
pub fn name_clashes(
    schemas: &[(String, Vec<FrozenUnit>)],
    wire: &BTreeMap<String, WireMapping>,
) -> Vec<NameClash> {
    name_clashes_among(schemas, Packages::default(), wire)
}

/// [`name_clashes`] for the request, as [`check_in`] counts them.
pub fn name_clashes_in(req: &GenerateRequest) -> Vec<NameClash> {
    name_clashes_with(&req.schemas, req.packages(), &req.connection_sets, &req.wire)
}

/// [`name_clashes_among`] for a package with these connection `sets`: within
/// each, on its wire, since protocols of two sets are never on one connection.
pub fn name_clashes_with(
    schemas: &[(String, Vec<FrozenUnit>)],
    packages: Packages<'_>,
    sets: &[ConnectionSet],
    wire: &BTreeMap<String, WireMapping>,
) -> Vec<NameClash> {
    if sets.is_empty() {
        return name_clashes_among(schemas, packages, wire);
    }
    sets.iter()
        .flat_map(|set| name_clashes_among(&crate::sets::schemas_on(schemas, packages, set), packages, wire))
        .collect()
}

/// [`name_clashes`] for a package with these `packages`: a protocol it
/// doesn't [`reach`](reached) is on none of its connections, so it clashes
/// with nothing, and its client-provided `jsonrpc@1` protocol doesn't put the
/// package's own on a connection.
pub fn name_clashes_among(
    schemas: &[(String, Vec<FrozenUnit>)],
    packages: Packages<'_>,
    wire: &BTreeMap<String, WireMapping>,
) -> Vec<NameClash> {
    let mut problems = Vec::new();
    // Each side looks a method up among the protocols it provides.
    for (side, provides) in [
        ("server", [Provider::Server, Provider::Multiple]),
        ("client", [Provider::Client, Provider::Multiple]),
    ] {
        let mut seen: Vec<(&str, String)> = Vec::new();
        for (namespace, name, parameters, functions) in protocols(schemas) {
            let envelope = envelope_name(parameters);
            let bare = crate::wire::names_calls(wire, &envelope)
                && MethodNames::of_protocol(parameters) == MethodNames::Bare;
            if !bare
                || !reached(packages, namespace, name)
                || !provides.contains(&Provider::of(parameters))
                || !on_connection_among(schemas, packages, wire, parameters)
            {
                continue;
            }
            let protocol = format!("{namespace}::{name}");
            for function in functions.iter().filter_map(|f| match f {
                FrozenUnit::Function(unit_items::Function { name, .. }) => Some(name.as_str()),
                _ => None,
            }) {
                match seen.iter().find(|(f, _)| *f == function) {
                    Some((_, other)) if *other != protocol => problems.push(NameClash {
                        first: other.clone(),
                        second: protocol.clone(),
                        function: function.to_string(),
                        side,
                        envelope: envelope.clone(),
                    }),
                    Some(_) => {}
                    None => seen.push((function, protocol.clone())),
                }
            }
        }
    }
    problems
}

/// One protocol a side provides on the package's connection, for the
/// `Services` a generator emits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provided {
    /// The schema it's declared in.
    pub namespace: String,
    pub name: String,
    /// Its field in `Services`, snake case: the protocol's name, prefixed
    /// with its namespace only where two the same side provides would
    /// otherwise share one.
    pub field: String,
}

/// The package's one connection: how it frames and greets, and what each
/// side provides on it. A generator emits `Services` and a package-level
/// `serve` / `connect` from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageConnection {
    /// Canonical: `comline.call@2`, `jsonrpc@1`, or a namespaced envelope.
    pub envelope: String,
    /// Canonical: `comline.handshake@1`, `comline.handshake@2` or `none`.
    pub handshake: String,
    /// The handshake with its parameters, which every protocol on the
    /// connection shares.
    pub handshake_value: HandshakeValue,
    /// What the accepting side provides (`@provider = Server`, the default,
    /// and `Multiple`).
    pub server: Vec<Provided>,
    /// What the dialling side provides (`Client` and `Multiple`).
    pub client: Vec<Provided>,
}

/// The package's connection, when its protocols on one agree on an envelope
/// and a handshake. `Ok(None)` when no protocol is on a connection; `Err`,
/// one sentence, when they disagree, since no single connection carries
/// them.
pub fn package_connection(
    schemas: &[(String, Vec<FrozenUnit>)],
) -> Result<Option<PackageConnection>, String> {
    package_connection_of(schemas).map_err(|disagreement| disagreement.reason)
}

/// Why the protocols on a connection have no one connection to share: the
/// first protocol that disagrees with the first one on a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disagreement {
    /// The protocol that disagrees, `namespace::Protocol`.
    pub protocol: String,
    /// One sentence, as [`package_connection`] gives it.
    pub reason: String,
}

/// [`package_connection`], with the protocol that breaks it named apart from
/// the sentence.
///
/// Only official envelopes' facts are known here; see [`package_connection_among`].
pub fn package_connection_of(
    schemas: &[(String, Vec<FrozenUnit>)],
) -> Result<Option<PackageConnection>, Disagreement> {
    package_connection_among(schemas, Packages::default(), &BTreeMap::new())
}

/// [`package_connection_of`] for a package with these `packages` (the
/// request's): only the protocols it [`reached`] are on its connection, so a
/// dependency's, which its own package numbers and the handshake has no
/// place for, don't share it and can't disagree with it. An envelope's facts
/// are read from `wire` as [`on_connection_among`] reads them.
pub fn package_connection_among(
    schemas: &[(String, Vec<FrozenUnit>)],
    packages: Packages<'_>,
    wire: &BTreeMap<String, WireMapping>,
) -> Result<Option<PackageConnection>, Disagreement> {
    let on: Vec<_> = protocols(schemas)
        .filter(|(namespace, name, parameters, _)| {
            reached(packages, namespace, name)
                && on_connection_among(schemas, packages, wire, parameters)
        })
        .collect();
    let Some((first_ns, first, first_parameters, _)) = on.first() else {
        return Ok(None);
    };
    let envelope_name = self::envelope_name(first_parameters);
    let handshake_name = self::handshake_name(first_parameters);
    let handshake_value = self::handshake_value(first_parameters);
    for (namespace, name, parameters, _) in &on[1..] {
        let (f, h) = (
            self::envelope_name(parameters),
            self::handshake_name(parameters),
        );
        if f != envelope_name {
            return Err(Disagreement {
                protocol: format!("{namespace}::{name}"),
                reason: format!(
                    "`{first_ns}::{first}` is on a `{envelope_name}` connection and `{namespace}::{name}` on a `{f}` \
                     one, so there's no one connection to serve them on"
                ),
            });
        }
        if h != handshake_name {
            return Err(Disagreement {
                protocol: format!("{namespace}::{name}"),
                reason: format!(
                    "`{first_ns}::{first}` runs the `{handshake_name}` handshake and `{namespace}::{name}` the `{h}` \
                     one, so there's no one connection to serve them on"
                ),
            });
        }
        if self::handshake_value(parameters) != handshake_value {
            return Err(Disagreement {
                protocol: format!("{namespace}::{name}"),
                reason: format!(
                    "`{first_ns}::{first}` and `{namespace}::{name}` give the `{handshake_name}` handshake different \
                     parameters, so there's no one connection to serve them on"
                ),
            });
        }
    }
    let side = |sides: [Provider; 2]| {
        let provided: Vec<_> = on
            .iter()
            .filter(|(_, _, parameters, _)| sides.contains(&Provider::of(parameters)))
            .collect();
        provided
            .iter()
            .map(|(namespace, name, _, _)| {
                let clash = provided
                    .iter()
                    .filter(|(_, other, _, _)| other == name)
                    .count()
                    > 1;
                let field = match clash {
                    true => format!(
                        "{}_{}",
                        namespace.replace("::", "_").replace('/', "_"),
                        crate::naming::snake(name)
                    ),
                    false => crate::naming::snake(name),
                };
                Provided {
                    namespace: namespace.to_string(),
                    name: name.to_string(),
                    field,
                }
            })
            .collect()
    };
    Ok(Some(PackageConnection {
        envelope: envelope_name,
        handshake: handshake_name,
        handshake_value,
        server: side([Provider::Server, Provider::Multiple]),
        client: side([Provider::Client, Provider::Multiple]),
    }))
}

/// Every protocol in `schemas`: its namespace, name, parameters and
/// functions.
pub(crate) fn protocols(
    schemas: &[(String, Vec<FrozenUnit>)],
) -> impl Iterator<Item = (&str, &str, &[FrozenUnit], &[FrozenUnit])> {
    schemas.iter().flat_map(|(ns, units)| {
        units.iter().filter_map(move |u| match u {
            FrozenUnit::Protocol(unit_items::Protocol {
                name,
                parameters,
                functions,
                ..
            }) => Some((
                ns.as_str(),
                name.as_str(),
                parameters.as_slice(),
                functions.as_slice(),
            )),
            _ => None,
        })
    })
}

/// The number `protocol`, declared in the schema `namespace`, carries on a
/// connection: its position among every protocol in `schemas`.
pub fn protocol_number(
    schemas: &[(String, Vec<FrozenUnit>)],
    namespace: &str,
    protocol: &str,
) -> Option<u16> {
    schemas
        .iter()
        .flat_map(|(ns, units)| {
            units.iter().filter_map(move |u| match u {
                FrozenUnit::Protocol(unit_items::Protocol { name, .. }) => Some((ns.as_str(), name.as_str())),
                _ => None,
            })
        })
        .position(|(ns, name)| ns == namespace && name == protocol)
        .and_then(|i| u16::try_from(i).ok())
}

/// The digest a connection's `comline.handshake@1` handshake checks: every schema in
/// `schemas`, in order, so both ends agree on all of them and on the
/// numbers [`protocol_number`] gives their protocols.
pub fn connection_ir_hash(schemas: &[(String, Vec<FrozenUnit>)]) -> u64 {
    let all: Vec<FrozenUnit> = schemas
        .iter()
        .flat_map(|(_, units)| units.iter().cloned())
        .collect();
    schema_ir_hash(&all)
}

fn property<'a>(parameters: &'a [FrozenUnit], key: &str) -> Option<&'a str> {
    parameters.iter().find_map(|p| match p {
        FrozenUnit::Property {
            name,
            value: ConfigValue::Str(s) | ConfigValue::Name(s),
        } if name == key => Some(s.as_str()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn protocol(name: &str, parameters: Vec<FrozenUnit>) -> FrozenUnit {
        FrozenUnit::Protocol(unit_items::Protocol {
            docstring: String::new(),
            parameters,
            name: name.to_string(),
            functions: vec![],
            span: (0, 0),
        })
    }

    fn property(name: &str, value: ConfigValue) -> FrozenUnit {
        FrozenUnit::Property {
            name: name.to_string(),
            value,
        }
    }

    #[test]
    fn numbers_count_every_protocol_in_schema_order() {
        let schemas = vec![
            (
                "chat".to_string(),
                vec![protocol("Chat", vec![]), protocol("Admin", vec![])],
            ),
            ("models".to_string(), vec![]),
            ("events".to_string(), vec![protocol("Events", vec![])]),
        ];
        assert_eq!(protocol_number(&schemas, "chat", "Chat"), Some(0));
        assert_eq!(protocol_number(&schemas, "chat", "Admin"), Some(1));
        assert_eq!(protocol_number(&schemas, "events", "Events"), Some(2));
        assert_eq!(protocol_number(&schemas, "events", "Chat"), None);
    }

    fn envelope(f: &str) -> FrozenUnit {
        property("envelope", ConfigValue::Str(f.to_string()))
    }

    fn provider(p: &str) -> FrozenUnit {
        property("provider", ConfigValue::Name(p.to_string()))
    }

    fn qualified() -> FrozenUnit {
        property(
            "envelope",
            ConfigValue::Dict(vec![
                ("name".to_string(), ConfigValue::Str("jsonrpc".to_string())),
                (
                    "method_names".to_string(),
                    ConfigValue::Name("qualified".to_string()),
                ),
            ]),
        )
    }

    fn with_functions(name: &str, parameters: Vec<FrozenUnit>, functions: &[&str]) -> FrozenUnit {
        let FrozenUnit::Protocol(unit_items::Protocol {
            docstring, span, ..
        }) = protocol(name, vec![])
        else {
            unreachable!()
        };
        FrozenUnit::Protocol(unit_items::Protocol {
            docstring,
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
            span,
        })
    }

    #[test]
    fn call2_by_default_or_a_client_provider_puts_a_protocol_on_a_connection() {
        let alone = |parameters: Vec<FrozenUnit>| {
            let schemas = vec![("app".to_string(), vec![protocol("P", parameters.clone())])];
            on_connection(&schemas, &parameters)
        };
        assert!(alone(vec![]));
        assert!(alone(vec![provider("Server")]));
        assert!(alone(vec![envelope("comline.call@2")]));
        assert!(!alone(vec![envelope("comline.call@1")]));
        assert!(!alone(vec![envelope("comline.call@1")]));
        assert!(!alone(vec![envelope("jsonrpc")]));
        assert!(alone(vec![provider("Client"), envelope("jsonrpc")]));
        assert!(alone(vec![provider("Client"), qualified()]));
        assert!(alone(vec![provider("Multiple")]));
    }

    #[test]
    fn the_package_connection_says_what_each_side_provides() {
        let schemas = vec![
            (
                "game".to_string(),
                vec![
                    protocol("Account", vec![]),
                    protocol("Player", vec![provider("Multiple")]),
                ],
            ),
            (
                "game::admin".to_string(),
                vec![
                    protocol("Player", vec![]),
                    protocol("Events", vec![provider("Client")]),
                ],
            ),
            (
                "legacy".to_string(),
                vec![protocol("Old", vec![envelope("comline.call@1")])],
            ),
        ];
        let c = package_connection(&schemas).unwrap().unwrap();
        assert_eq!(
            (c.envelope.as_str(), c.handshake.as_str()),
            ("comline.call@2", "comline.handshake@1")
        );
        let fields = |side: &[Provided]| side.iter().map(|p| p.field.clone()).collect::<Vec<_>>();
        // Two `Player`s on the server side: both prefixed; the lone one on
        // the client side isn't.
        assert_eq!(
            fields(&c.server),
            ["account", "game_player", "game_admin_player"]
        );
        assert_eq!(fields(&c.client), ["player", "events"]);

        assert_eq!(
            package_connection(&[(
                "legacy".to_string(),
                vec![protocol("Old", vec![envelope("comline.call@1")])]
            )]),
            Ok(None)
        );
    }

    #[test]
    fn protocols_that_disagree_have_no_package_connection() {
        let none = property("handshake", ConfigValue::Str("none".to_string()));
        let schemas = vec![(
            "app".to_string(),
            vec![protocol("A", vec![]), protocol("B", vec![none])],
        )];
        let err = package_connection(&schemas).unwrap_err();
        assert!(
            err.contains("`app::A` runs the `comline.handshake@1` handshake and `app::B` the `none` one"),
            "{err}"
        );

        let schemas = vec![(
            "app".to_string(),
            vec![
                protocol("A", vec![]),
                protocol("B", vec![provider("Client"), envelope("jsonrpc")]),
            ],
        )];
        let err = package_connection(&schemas).unwrap_err();
        assert!(
            err.contains("`comline.call@2` connection and `app::B` on a `jsonrpc@1` one"),
            "{err}"
        );
    }

    #[test]
    fn one_json_rpc_protocol_on_a_connection_takes_the_others_with_it() {
        let chat = vec![envelope("json-rpc")];
        let schemas = |client: Vec<FrozenUnit>| {
            vec![
                ("chat".to_string(), vec![protocol("Chat", chat.clone())]),
                ("events".to_string(), vec![protocol("Events", client)]),
            ]
        };
        assert!(!on_connection(&schemas(vec![envelope("jsonrpc")]), &chat));
        assert!(on_connection(
            &schemas(vec![provider("Client"), qualified()]),
            &chat
        ));
        // A comline.call@2 connection doesn't take JSON-RPC protocols along.
        assert!(!on_connection(
            &schemas(vec![provider("Client"), envelope("comline.call@2")]),
            &chat
        ));
    }

    #[test]
    fn a_method_is_the_function_or_qualified_by_its_protocol() {
        assert_eq!(
            method_name("chat", "Chat", "send", MethodNames::Bare),
            "send"
        );
        assert_eq!(
            method_name("chat", "Chat", "send", MethodNames::Qualified),
            "chat.Chat/send"
        );
        assert_eq!(
            method_name("chat::admin", "Admin", "kick", MethodNames::Qualified),
            "chat.admin.Admin/kick"
        );
    }

    #[test]
    fn bare_names_clash_on_any_envelope_that_names_its_calls() {
        let lines = "com.acme.lines@1";
        let on_lines = |name, functions: &[&str]| {
            with_functions(name, vec![provider("Client"), envelope(lines)], functions)
        };
        let clash = vec![(
            "app".to_string(),
            vec![on_lines("Chat", &["send"]), on_lines("Admin", &["send"])],
        )];
        let facts = |calls: &str| {
            BTreeMap::from([(
                lines.to_string(),
                WireMapping {
                    calls: Some(calls.to_string()),
                    ..Default::default()
                },
            )])
        };
        let problems = bare_name_clashes(&clash, &facts("by_name"));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains("one `com.acme.lines@1` connection"),
            "{problems:?}"
        );
        assert!(bare_name_clashes(&clash, &facts("by_index")).is_empty());
    }

    #[test]
    fn bare_names_one_side_could_confuse_are_refused() {
        let chat = |parameters| with_functions("Chat", parameters, &["send", "count"]);
        let admin = |parameters| with_functions("Admin", parameters, &["send"]);
        let events = with_functions(
            "Events",
            vec![provider("Client"), envelope("jsonrpc")],
            &["send"],
        );

        // Both provided by the server, both bare: `send` is ambiguous.
        let clash = vec![(
            "app".to_string(),
            vec![
                chat(vec![envelope("jsonrpc")]),
                admin(vec![envelope("jsonrpc")]),
                events.clone(),
            ],
        )];
        let problems = bare_name_clashes(&clash, &Default::default());
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains("`app::Chat` and `app::Admin` both have a function `send`"),
            "{problems:?}"
        );
        assert!(
            problems[0].contains("the server provides both"),
            "{problems:?}"
        );
        assert!(check(&clash, &Default::default()).is_err());

        // Qualifying either is enough; `Events` is the client's, so its
        // `send` never meets the server's.
        let fine = vec![(
            "app".to_string(),
            vec![
                chat(vec![envelope("jsonrpc")]),
                admin(vec![qualified()]),
                events.clone(),
            ],
        )];
        assert!(check(&fine, &Default::default()).is_ok());

        // Off a connection there's one protocol per server, so nothing clashes.
        let lockstep = vec![(
            "app".to_string(),
            vec![
                chat(vec![envelope("jsonrpc")]),
                admin(vec![envelope("jsonrpc")]),
            ],
        )];
        assert!(check(&lockstep, &Default::default()).is_ok());
    }

    #[test]
    fn a_dictionary_handshake_is_read_by_its_name() {
        let dict = |entries: Vec<(&str, &str)>| {
            property(
                "handshake",
                ConfigValue::Dict(
                    entries
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), ConfigValue::Str(v.to_string())))
                        .collect(),
                ),
            )
        };
        let params = vec![dict(vec![
            ("name", "comline.handshake@2"),
            ("newer_consumer", "refuse"),
        ])];
        assert_eq!(handshake_name(&params), "comline.handshake@2");
        assert_eq!(
            handshake_value(&params).param("newer_consumer"),
            Some("refuse")
        );
        assert_eq!(
            handshake_name(&[dict(vec![("name", "comline.handshake@2")])]),
            "comline.handshake@2"
        );
        assert_eq!(
            handshake_name(&[property("handshake", ConfigValue::Str("comline.handshake@2".into()))]),
            "comline.handshake@2"
        );
        assert_eq!(handshake_name(&[]), "comline.handshake@1");

        // One connection, one set of parameters.
        let schemas = vec![(
            "app".to_string(),
            vec![
                protocol(
                    "A",
                    vec![envelope("comline.call@3"), dict(vec![("name", "comline.handshake@2")])],
                ),
                protocol(
                    "B",
                    vec![
                        envelope("comline.call@3"),
                        dict(vec![("name", "comline.handshake@2"), ("scope", "package")]),
                    ],
                ),
            ],
        )];
        let err = package_connection(&schemas).unwrap_err();
        assert!(err.contains("different parameters"), "{err}");
    }

    /// A dependency's schemas are the ones prefixed with its name, and `std`'s;
    /// its protocols aren't reached, the package's own are.
    #[test]
    fn a_dependencys_protocols_are_not_reached() {
        let dependencies = vec!["localdeps".to_string()];
        assert!(is_dependency(Packages::named(&dependencies), "localdeps/greeting"));
        assert!(is_dependency(Packages::named(&dependencies), "localdeps/a/b"));
        assert!(is_dependency(Packages::default(), "std/http"));
        // Not by a name that only starts the same, nor by a schema that has
        // the dependency's name and no module beneath it.
        assert!(!is_dependency(Packages::named(&dependencies), "localdeps2/greeting"));
        assert!(!is_dependency(Packages::named(&dependencies), "localdeps"));
        assert!(!is_dependency(Packages::named(&dependencies), "api/localdeps"));
        // Without being told, only `std` is one.
        assert!(!is_dependency(Packages::default(), "localdeps/greeting"));
        assert!(reached(Packages::named(&dependencies), "api", "Chat"));
        assert!(!reached(Packages::named(&dependencies), "localdeps/greeting", "Foo"));
    }

    /// A dependency's protocol on an envelope of its own, or with other
    /// parameters, doesn't stop the package having a connection, or put a
    /// client-provided protocol's neighbours on one.
    #[test]
    fn a_dependencys_protocol_is_not_on_the_package_connection() {
        let schemas = vec![
            ("api".to_string(), vec![protocol("Chat", vec![envelope("comline.call@3")])]),
            (
                "localdeps/greeting".to_string(),
                vec![
                    protocol("Foo", vec![envelope("comline.call@2")]),
                    protocol("Bar", vec![envelope("jsonrpc@1"), provider("Client")]),
                ],
            ),
        ];
        let dependencies = vec!["localdeps".to_string()];
        // Counted, the envelopes disagree.
        let err = package_connection(&schemas).unwrap_err();
        assert!(err.contains("`localdeps/greeting::Foo`"), "{err}");
        // Left out, `Chat` is on its own connection.
        let connection = package_connection_among(&schemas, Packages::named(&dependencies), &BTreeMap::new()).unwrap().unwrap();
        assert_eq!(connection.envelope, "comline.call@3");
        let served: Vec<_> = connection.server.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(served, ["Chat"]);
        assert!(connection.client.is_empty());
        // A dependency's client-provided protocol on `jsonrpc@1` doesn't put
        // the package's own on a connection.
        let own = vec![envelope("jsonrpc@1")];
        let schemas = vec![
            ("api".to_string(), vec![protocol("Own", own.clone())]),
            (
                "localdeps/greeting".to_string(),
                vec![protocol("Bar", vec![envelope("jsonrpc@1"), provider("Client")])],
            ),
        ];
        assert!(on_connection(&schemas, &own));
        assert!(!on_connection_among(&schemas, Packages::named(&dependencies), &BTreeMap::new(), &own));
    }

    /// A dependency's `jsonrpc@1` protocol with a function the package's own has
    /// isn't a clash: it's on none of the package's connections. Two of the
    /// package's own still are.
    #[test]
    fn a_dependencys_function_names_are_not_bare_name_clashes() {
        let dependencies = vec!["localdeps".to_string()];
        let jsonrpc = || vec![envelope("jsonrpc")];
        let client = || vec![provider("Client"), envelope("jsonrpc")];
        let own = |units| ("api".to_string(), units);
        let theirs = |units| ("localdeps/greeting".to_string(), units);
        let none = BTreeMap::new();

        // The package's `Chat` and its client's `Events` share a connection,
        // as does the dependency's `Greeter` when it's counted: it's a clash.
        let schemas = vec![
            own(vec![
                with_functions("Chat", jsonrpc(), &["send"]),
                with_functions("Events", client(), &["notify"]),
            ]),
            theirs(vec![with_functions("Greeter", jsonrpc(), &["send"])]),
        ];
        let counted = name_clashes(&schemas, &none);
        assert_eq!(counted.len(), 1, "{counted:?}");
        assert_eq!(counted[0].second, "localdeps/greeting::Greeter");
        assert!(check(&schemas, &none).is_err());
        // Reached ones only: it's no clash.
        assert!(name_clashes_among(&schemas, Packages::named(&dependencies), &none).is_empty());
        assert!(bare_name_clashes_among(&schemas, Packages::named(&dependencies), &none).is_empty());
        assert!(check_among(&schemas, Packages::named(&dependencies), &none).is_ok());

        // A dependency's client-provided protocol is the only thing that puts
        // the package's own on a connection: without it they're lockstep.
        let schemas = vec![
            own(vec![
                with_functions("Chat", jsonrpc(), &["send"]),
                with_functions("Admin", jsonrpc(), &["send"]),
            ]),
            theirs(vec![with_functions("Events", client(), &["notify"])]),
        ];
        assert_eq!(name_clashes(&schemas, &none).len(), 1);
        assert!(name_clashes_among(&schemas, Packages::named(&dependencies), &none).is_empty());

        // Two of the package's own still clash, with a dependency's alongside.
        let schemas = vec![
            own(vec![
                with_functions("Chat", jsonrpc(), &["send"]),
                with_functions("Admin", jsonrpc(), &["send"]),
                with_functions("Events", client(), &["notify"]),
            ]),
            theirs(vec![with_functions("Greeter", jsonrpc(), &["send"])]),
        ];
        let found = name_clashes_among(&schemas, Packages::named(&dependencies), &none);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            (found[0].first.as_str(), found[0].second.as_str()),
            ("api::Chat", "api::Admin")
        );
        assert_eq!(found[0].side, "server");
        assert!(check_among(&schemas, Packages::named(&dependencies), &none).is_err());
    }

    #[test]
    fn call3_puts_a_protocol_on_a_connection() {
        let parameters = vec![envelope("comline.call@3")];
        let schemas = vec![("app".to_string(), vec![protocol("P", parameters.clone())])];
        assert!(on_connection(&schemas, &parameters));
    }

    /// What each official envelope's facts decide, one protocol on it alone:
    /// `directions` and `protocol` read from core's profiles.
    #[test]
    fn the_official_envelopes_are_judged_by_their_facts() {
        let alone = |envelope_name: &str, provider_name: Option<&str>| {
            let mut parameters = vec![envelope(envelope_name)];
            parameters.extend(provider_name.map(provider));
            let schemas = vec![("app".to_string(), vec![protocol("P", parameters.clone())])];
            on_connection(&schemas, &parameters)
        };
        // Both ways and named: a connection by default.
        assert!(alone("comline.call@2", None));
        assert!(alone("comline.call@3", None));
        // One way: only a client-provided protocol (which core would refuse).
        assert!(!alone("comline.call@1", None));
        assert!(!alone("comline.call@1", None));
        assert!(alone("comline.call@1", Some("Client")));
        // Both ways, unnamed: only when some protocol on it is client-provided.
        assert!(!alone("jsonrpc@1", None));
        assert!(!alone("json-rpc", None));
        assert!(alone("jsonrpc@1", Some("Client")));
        assert!(alone("jsonrpc", Some("Multiple")));
    }

    /// Frames that go both ways without naming the protocol look the same for
    /// every protocol, so one client-provided protocol takes the rest of its
    /// envelope along, and no other envelope's.
    #[test]
    fn an_unnamed_envelope_shares_its_connection_by_facts() {
        let on = |name: &str, others: Vec<FrozenUnit>| {
            let schemas = vec![
                ("a".to_string(), vec![protocol("A", vec![envelope(name)])]),
                ("b".to_string(), vec![protocol("B", others)]),
            ];
            on_connection(&schemas, &[envelope(name)])
        };
        assert!(on(
            "jsonrpc@1",
            vec![envelope("json-rpc"), provider("Client")]
        ));
        assert!(!on("jsonrpc@1", vec![envelope("json-rpc")]));
        // One way, so nothing is shared.
        assert!(!on(
            "comline.call@1",
            vec![envelope("comline.call@1"), provider("Client")]
        ));
        // Another envelope's client-provided protocol doesn't spread here.
        assert!(!on(
            "jsonrpc@1",
            vec![envelope("comline.call@3"), provider("Client")]
        ));
    }

    /// An envelope whose facts aren't known here (the request has no declaration
    /// of it) states none: its protocol is on a connection when it's
    /// client-provided, and nothing spreads to another protocol on it.
    #[test]
    fn a_custom_envelope_is_on_a_connection_only_for_a_client_provider() {
        let lines = "com.acme.lines@1";
        let alone = |parameters: Vec<FrozenUnit>| {
            let schemas = vec![("app".to_string(), vec![protocol("P", parameters.clone())])];
            on_connection(&schemas, &parameters)
        };
        assert!(!alone(vec![envelope(lines)]));
        assert!(!alone(vec![envelope(lines), provider("Server")]));
        assert!(alone(vec![envelope(lines), provider("Client")]));
        assert!(alone(vec![envelope(lines), provider("Multiple")]));

        // Two on one custom envelope, one client-provided: only that one.
        let served = vec![envelope(lines)];
        let dialled = vec![envelope(lines), provider("Client")];
        let schemas = vec![(
            "app".to_string(),
            vec![
                protocol("Served", served.clone()),
                protocol("Dialled", dialled.clone()),
            ],
        )];
        assert!(!on_connection(&schemas, &served));
        assert!(on_connection(&schemas, &dialled));
        let c = package_connection(&schemas).unwrap().unwrap();
        let fields = |side: &[Provided]| side.iter().map(|p| p.field.clone()).collect::<Vec<_>>();
        // `Served` stays the lockstep server's: not on the connection.
        assert_eq!(fields(&c.server), Vec::<String>::new());
        assert_eq!(fields(&c.client), ["dialled"]);
        assert_eq!(c.envelope, lines);
    }

    /// A package's own envelope, as its declaration froze its facts.
    fn declared_envelope(directions: &str, protocol: &str) -> BTreeMap<String, WireMapping> {
        let facts = [("calls", "by_name"), ("directions", directions), ("protocol", protocol)];
        BTreeMap::from([(
            "com.acme.lines@1".to_string(),
            WireMapping {
                type_path: "Lines".into(),
                kind: Some(WireKind::Envelope),
                facts: facts.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                ..Default::default()
            },
        )])
    }

    /// A declared envelope is judged by its facts as an official one is.
    #[test]
    fn a_declared_envelope_is_judged_by_its_frozen_facts() {
        let lines = "com.acme.lines@1";
        let served = vec![envelope(lines)];
        let dialled = vec![envelope(lines), provider("Client")];
        let both = vec![(
            "app".to_string(),
            vec![protocol("Served", served.clone()), protocol("Dialled", dialled.clone())],
        )];
        let alone = vec![("app".to_string(), vec![protocol("Served", served.clone())])];
        let on = |schemas: &[(String, Vec<FrozenUnit>)], wire, parameters: &[FrozenUnit]| {
            on_connection_among(schemas, Packages::default(), wire, parameters)
        };

        // Both ways, naming the protocol: as `comline.call@3`, on a connection alone.
        let named = declared_envelope("both", "named");
        assert!(on(&alone, &named, &served));
        assert_eq!(why_lockstep(lines, &named), None);
        let c = package_connection_among(&alone, Packages::default(), &named).unwrap().unwrap();
        assert_eq!(c.envelope, lines);

        // Both ways, unnamed: as `jsonrpc@1`, a client-provided one takes the
        // others along.
        let unnamed = declared_envelope("both", "unnamed");
        assert!(!on(&alone, &unnamed, &served));
        assert!(on(&both, &unnamed, &served));
        assert_eq!(why_lockstep(lines, &unnamed), Some(Lockstep::UnnamedServerProvided));

        // One way: as `comline.call@1`, never for the server's.
        let one = declared_envelope("one", "named");
        assert!(!on(&both, &one, &served));
        assert!(on(&both, &one, &dialled));
        assert_eq!(why_lockstep(lines, &one), Some(Lockstep::OneDirection));
    }

    #[test]
    fn why_a_envelope_is_lockstep_is_read_from_its_facts() {
        assert_eq!(why_lockstep("comline.call@1", &BTreeMap::new()), Some(Lockstep::OneDirection));
        assert_eq!(why_lockstep("comline.call@1", &BTreeMap::new()), Some(Lockstep::OneDirection));
        assert_eq!(
            why_lockstep("jsonrpc@1", &BTreeMap::new()),
            Some(Lockstep::UnnamedServerProvided)
        );
        assert_eq!(
            why_lockstep("json-rpc", &BTreeMap::new()),
            Some(Lockstep::UnnamedServerProvided)
        );
        assert_eq!(why_lockstep("comline.call@2", &BTreeMap::new()), None);
        assert_eq!(why_lockstep("comline.call@3", &BTreeMap::new()), None);
        assert_eq!(why_lockstep("com.acme.lines@1", &BTreeMap::new()), Some(Lockstep::Unknown));
    }

    #[test]
    fn a_envelope_is_named_by_its_title_or_its_name_in_backticks() {
        assert_eq!(envelope_title("jsonrpc@1"), "JSON-RPC");
        assert_eq!(envelope_title("json-rpc"), "JSON-RPC");
        assert_eq!(envelope_title("comline.call@3"), "comline.call@3");
        assert_eq!(envelope_title("com.acme.lines@1"), "`com.acme.lines@1`");
    }

    #[test]
    fn the_connection_hash_covers_every_schema() {
        let one = vec![("a".to_string(), vec![protocol("A", vec![])])];
        let mut two = one.clone();
        two.push(("b".to_string(), vec![protocol("B", vec![])]));
        assert_ne!(connection_ir_hash(&one), connection_ir_hash(&two));
        assert_eq!(connection_ir_hash(&two), connection_ir_hash(&two.clone()));
    }
}

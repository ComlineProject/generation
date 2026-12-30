//! A package's named connection sets (core#300, generation#161): `@connection
//! = admin` puts a protocol in the set `admin`, which runs on a connection of
//! its own, with a format, an envelope and a handshake of its own where
//! `connections` in `config.idp` states them.
//!
//! **A set's connection is a package's, of fewer protocols on another wire.**
//! So [`GenerateRequest::on_set`] makes that request: the set's members in place
//! of the package's protocols, on the set's wire, with the facts they have
//! there. Whatever reads a request then says of the set what it says of a
//! package: its connection ([`connections::package_connection_among`]), its
//! opening ([`crate::opening`]), its numbers and what its handshake compares
//! ([`crate::facts::package_facts`]).
//!
//! A generator goes through [`of`], which gives the package's one connection
//! where it has no sets and one per set where it has. With sets there's no
//! package-wide connection: every protocol that runs on one is in a set, which
//! core checks.
//!
//! **A set needs a generator that knows of them.** One that doesn't would put
//! every protocol on one connection, `admin`'s beside `public`'s, and an older
//! one can't tell that it's asked for more. So a request with sets only goes to
//! a generator that claims [`Feature::ConnectionSets`]: [`refusal`].

// Standard Uses
use std::borrow::Cow;

// Crate Uses
use crate::connections::{self, Disagreement, PackageConnection};
use crate::facts::{canonical_namespace, PackageFacts};
use crate::features::{self, Feature, State};
use crate::protocol::{ConnectionSet, GenerateRequest, Packages, SetMember};
use crate::Resolved;

// External Uses
use comline_core::schema::ir::frozen::unit::{ConfigValue, FrozenUnit};
use comline_core::schema::ir::frozen::unit_items;

/// A connection the package has: its only one, or a set's.
#[derive(Debug, Clone, PartialEq)]
pub struct Connection<'r> {
    /// The set it is for; `None` for the connection of a package without sets.
    pub set: Option<&'r ConnectionSet>,
    /// The request it's generated from: the package's, or the set's
    /// ([`GenerateRequest::on_set`]). What takes a request beside a
    /// [`PackageConnection`] takes this one.
    pub request: Cow<'r, GenerateRequest>,
    /// How it opens, and what each side provides on it.
    pub connection: PackageConnection,
}

/// The package's connections: one per set, by name, or the one of a package
/// without sets, if any of its protocols is on a connection. `Err` when the
/// protocols of one disagree on how it opens. For a set that is only on the
/// policies of the handshake, which core lets each member state and a
/// connection has one of.
pub fn of(req: &GenerateRequest) -> Result<Vec<Connection<'_>>, Disagreement> {
    let connection = |req: &GenerateRequest| {
        connections::package_connection_among(&req.schemas, req.packages(), &req.wire)
    };
    if req.connection_sets.is_empty() {
        let connection = connection(req)?;
        let only = |connection| Connection { set: None, request: Cow::Borrowed(req), connection };
        return Ok(connection.map(only).into_iter().collect());
    }
    let mut all = vec![];
    for set in &req.connection_sets {
        let request = req.on_set(set);
        if let Some(connection) = connection(&request)? {
            all.push(Connection { set: Some(set), request: Cow::Owned(request), connection });
        }
    }
    Ok(all)
}

impl GenerateRequest {
    /// The request as `set`'s connection has it: `schemas` as [`schemas_on`] has
    /// them, the set's format, and the facts of its members on its wire. It has
    /// no sets itself. The facts are without protocols where the request's have
    /// none for the set ([`crate::facts::check`] refuses that).
    ///
    /// It's for what a connection needs. Everything else, types and each
    /// schema's IR hash, is the package's, from the request itself.
    pub fn on_set(&self, set: &ConnectionSet) -> GenerateRequest {
        let facts = self.facts.as_ref().map(|facts| {
            let own = facts.connection_sets.iter().find(|s| s.name == set.name);
            PackageFacts {
                id: facts.id.clone(),
                version: facts.version.clone(),
                protocols: own.map(|s| s.protocols.clone()).unwrap_or_default(),
                wire_entries: own.map(|s| s.wire_entries.clone()).unwrap_or_default(),
                connection_sets: vec![],
            }
        });
        GenerateRequest {
            schemas: schemas_on(&self.schemas, self.packages(), set),
            wire_format: set.format.clone(),
            facts,
            connection_sets: vec![],
            ..self.clone()
        }
    }
}

/// `schemas` with `set`'s members as the package's only protocols, each with
/// the envelope and the handshake it has in the set. What isn't a protocol, and
/// a dependency's, is as it was.
pub fn schemas_on(
    schemas: &[(String, Vec<FrozenUnit>)],
    packages: Packages<'_>,
    set: &ConnectionSet,
) -> Vec<(String, Vec<FrozenUnit>)> {
    let on = |namespace: &str, unit: &FrozenUnit| {
        let FrozenUnit::Protocol(protocol) = unit else { return Some(unit.clone()) };
        if !connections::reached(packages, namespace, &protocol.name) {
            return Some(unit.clone());
        }
        let member = member(set, namespace, &protocol.name)?;
        Some(FrozenUnit::Protocol(in_set(protocol, set, member)))
    };
    schemas
        .iter()
        .map(|(namespace, units)| (namespace.clone(), units.iter().filter_map(|u| on(namespace, u)).collect()))
        .collect()
}

/// `schemas` with only `set`'s members, as [`schemas_on`] has them.
pub(crate) fn members_on(
    schemas: &[(String, Vec<FrozenUnit>)],
    set: &ConnectionSet,
) -> Vec<(String, Vec<FrozenUnit>)> {
    let on = |namespace: &str, unit: &FrozenUnit| {
        let FrozenUnit::Protocol(protocol) = unit else { return None };
        let member = member(set, namespace, &protocol.name)?;
        Some(FrozenUnit::Protocol(in_set(protocol, set, member)))
    };
    schemas
        .iter()
        .map(|(namespace, units)| (namespace.clone(), units.iter().filter_map(|u| on(namespace, u)).collect()))
        .collect()
}

/// `schemas` without the members of any of `sets`.
pub(crate) fn in_none(
    schemas: &[(String, Vec<FrozenUnit>)],
    sets: &[ConnectionSet],
) -> Vec<(String, Vec<FrozenUnit>)> {
    let in_one = |namespace: &str, unit: &FrozenUnit| match unit {
        FrozenUnit::Protocol(protocol) => sets.iter().any(|set| member(set, namespace, &protocol.name).is_some()),
        _ => false,
    };
    schemas
        .iter()
        .map(|(namespace, units)| {
            (namespace.clone(), units.iter().filter(|u| !in_one(namespace, u)).cloned().collect())
        })
        .collect()
}

/// The member of `set` that is the protocol `namespace::name`, in either
/// spelling of the namespace.
pub fn member<'s>(set: &'s ConnectionSet, namespace: &str, name: &str) -> Option<&'s SetMember> {
    let namespace = canonical_namespace(namespace);
    set.members.iter().find(|m| m.name == name && canonical_namespace(&m.namespace) == namespace)
}

/// `protocol` with the envelope and the handshake it has as `member` of `set`.
fn in_set(protocol: &unit_items::Protocol, set: &ConnectionSet, member: &SetMember) -> unit_items::Protocol {
    let mut protocol = protocol.clone();
    // What it says of the set's envelope beside its name stays.
    if connections::envelope_name(&protocol.parameters) != crate::wire::canonical(&set.envelope) {
        put(&mut protocol.parameters, "envelope", ConfigValue::Str(set.envelope.clone()));
    }
    let named = |name: &String| ConfigValue::Str(name.clone());
    let handshake = match member.handshake.params.is_empty() {
        true => named(&member.handshake.name),
        false => {
            let params = member.handshake.params.iter().map(|(name, value)| (name.clone(), named(value)));
            let name = ("name".to_string(), named(&member.handshake.name));
            ConfigValue::Dict(std::iter::once(name).chain(params).collect())
        }
    };
    put(&mut protocol.parameters, "handshake", handshake);
    protocol
}

/// Set the property `key` of a protocol, in place where it has it.
fn put(parameters: &mut Vec<FrozenUnit>, key: &str, value: ConfigValue) {
    let written = parameters.iter_mut().find_map(|p| match p {
        FrozenUnit::Property { name, value } if name == key => Some(value),
        _ => None,
    });
    match written {
        Some(written) => *written = value,
        None => parameters.push(FrozenUnit::Property { name: key.to_string(), value }),
    }
}

/// Why `resolved` can't be sent `req`: it has connection sets, and the generator
/// doesn't claim them. `None` where it does, or there are none. Whoever sends a
/// request asks this first: a generator from before sets doesn't refuse them,
/// and would put every protocol on one connection.
pub fn refusal(language: &str, resolved: &Resolved, req: &GenerateRequest) -> Option<String> {
    if req.connection_sets.is_empty()
        || matches!(resolved.support(Feature::ConnectionSets).state, State::Supported | State::Partial)
    {
        return None;
    }
    let options = features::Options { connection_sets: req.connection_sets.clone(), ..Default::default() };
    let uses = features::used(&[], &options);
    let sets: Vec<_> = uses.iter().filter(|u| u.feature == Feature::ConnectionSets).collect();
    let table = resolved.generator.support;
    let mut refusal = features::refusal(language, &sets, table, &resolved.version);
    if !table.iter().any(|(feature, _)| *feature == Feature::ConnectionSets) {
        refusal.push_str("\nit's from before there were any: a newer version may support them");
    }
    Some(refusal)
}

/// Core's sets of a compiled package, as a request carries them. Empty for a
/// package without `@connection`.
#[cfg(feature = "compiler")]
pub fn live(context: &comline_core::package::config::ir::context::ProjectContext) -> Vec<ConnectionSet> {
    use comline_core::schema::idl::annotations::HandshakeValue;
    use crate::protocol::SetHandshake;

    let handshake = |value: &HandshakeValue| SetHandshake {
        name: value.name.clone(),
        params: value.params.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
    };
    let sets = context.connection_sets.borrow();
    sets.iter()
        .flatten()
        .map(|set| ConnectionSet {
            name: set.name.clone(),
            format: set.format.clone(),
            envelope: set.envelope.clone(),
            members: set
                .members
                .iter()
                .map(|m| SetMember {
                    namespace: m.namespace.join("::"),
                    name: m.name.clone(),
                    handshake: handshake(&m.handshake),
                })
                .collect(),
        })
        .collect()
}

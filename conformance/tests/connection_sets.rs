//! A package with named connection sets has a connection per set and none of
//! its own (generation#161): what `sets::of` gives every generator, on the
//! corpus's two fixtures with sets, and what's refused.

use comline_codegen::features::{self, Feature, Options, State};
use comline_codegen::opening::Opening;
use comline_codegen::sets::{self, Connection};
use comline_codegen::validation::ValidateOnDecode;
use comline_codegen::versions::{LangVersion, Versions};
use comline_codegen::{connections, facts, GenerateRequest, Generator, PackageMeta, Registry, TargetLanguage};
use comline_conformance::{corpus, facts_with_sets};
use comline_core::schema::ir::frozen::unit::{ConfigValue, FrozenUnit};

/// The request a Rust generator gets for the fixture.
fn request(fixture: &str) -> GenerateRequest {
    let fx = corpus().into_iter().find(|fx| fx.name == fixture).unwrap();
    let wire_format = fx.wire_format.unwrap_or("comline.packed@1");
    GenerateRequest {
        mode: fx.mode,
        facts: Some(facts_with_sets(&fx.schemas, wire_format, &fx.connection_sets)),
        schemas: fx.schemas,
        package: PackageMeta { name: "conformance".into(), version: "0.0.0".into() },
        target: TargetLanguage { language: "rust".into(), version: "1.85.0".into() },
        wire_format: wire_format.into(),
        external_std: false,
        validate_on_decode: ValidateOnDecode::Off,
        async_api: false,
        wire: comline_codegen::wire::official_for("rust"),
        dependencies: vec![],
        provenance: Default::default(),
        linked: Default::default(),
        connection_sets: fx.connection_sets,
    }
}

/// A connection's set, and the protocols each side provides on it.
fn sides(c: &Connection) -> (String, Vec<String>, Vec<String>) {
    let parts = facts::hello_parts(&c.request, &c.connection).unwrap();
    let on = |provider: connections::Provider| {
        parts.protocols.iter().filter(|p| p.provider == provider).map(|p| p.name.clone()).collect()
    };
    let set = c.set.map(|s| s.name.clone()).unwrap_or_default();
    (set, on(connections::Provider::Server), on(connections::Provider::Client))
}

#[test]
fn a_connection_per_set_with_a_shared_protocol_on_both() {
    let req = request("connection_sets");
    facts::check(&req).unwrap();
    let all = sets::of(&req).unwrap();
    let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    assert_eq!(
        all.iter().map(sides).collect::<Vec<_>>(),
        [
            ("admin".to_string(), names(&["Chat", "Admin"]), names(&["Alerts"])),
            ("public".to_string(), names(&["Chat"]), names(&["Events"])),
        ]
    );
    // Nothing is left that could be taken for the package's one connection.
    let error = facts::per_protocol_connection(&req).unwrap_err().to_string();
    assert!(error.contains("connection sets"), "{error}");
}

#[test]
fn without_sets_the_one_connection_is_the_packages() {
    let mut req = request("connection_sets");
    req.connection_sets.clear();
    let all = sets::of(&req).unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].set, None);
    assert_eq!(*all[0].request, req, "the request itself");
    let whole = connections::package_connection_among(&req.schemas, req.packages(), &req.wire).unwrap().unwrap();
    assert_eq!(all[0].connection, whole);
}

/// The numbers are the package's in every set, so a protocol keeps the one it
/// was released with whichever connection it's called on.
#[test]
fn a_sets_hello_lists_its_members_under_the_packages_numbers() {
    let req = request("connection_sets");
    let all = sets::of(&req).unwrap();
    let numbers = |c: &Connection| -> Vec<(String, u16)> {
        let parts = facts::hello_parts(&c.request, &c.connection).unwrap();
        parts.protocols.iter().map(|p| (p.name.clone(), p.number)).collect()
    };
    let expected = |list: &[(&str, u16)]| list.iter().map(|(n, i)| (n.to_string(), *i)).collect::<Vec<_>>();
    assert_eq!(numbers(&all[0]), expected(&[("Chat", 0), ("Admin", 2), ("Alerts", 3)]));
    assert_eq!(numbers(&all[1]), expected(&[("Chat", 0), ("Events", 1)]));
}

#[test]
fn a_set_with_its_own_wire_opens_and_compares_on_it() {
    let req = request("connection_sets_own_wire");
    facts::check(&req).unwrap();
    let all = sets::of(&req).unwrap();
    let formats: Vec<&str> = all.iter().map(|c| c.request.wire_format.as_str()).collect();
    assert_eq!(formats, ["json@1", "comline.packed@1"]);

    let [admin, public] = &all[..] else { panic!("two sets") };
    assert_ne!(
        Opening::of_connection(&admin.request, &admin.connection).unwrap(),
        Opening::of_connection(&public.request, &public.connection).unwrap(),
        "a peer on the other connection is told apart at once"
    );

    let chat = |c: &Connection| {
        let parts = facts::hello_parts(&c.request, &c.connection).unwrap();
        parts.protocols.into_iter().find(|p| p.name == "Chat").unwrap()
    };
    let (on_admin, on_public) = (chat(admin), chat(public));
    assert_eq!(on_admin.identity, on_public.identity);
    assert_ne!(on_admin.functions, on_public.functions, "what a function is depends on its format");
}

/// A generator that reads the package's `wire.format` for a set would encode it
/// wrongly, so what the set uses is named as a feature, and the package's isn't
/// where nothing is on it.
#[test]
fn the_features_are_the_sets_wires() {
    let of = |req: &GenerateRequest| {
        let uses = features::used(&req.schemas, &Options::of(req));
        let has = |feature| uses.iter().any(|u| u.feature == feature);
        (has(Feature::ConnectionSets), has(Feature::FormatPacked), has(Feature::FormatJson), has(Feature::FormatMsgPack))
    };
    assert_eq!(of(&request("connection_sets")), (true, true, false, false));
    assert_eq!(of(&request("connection_sets_own_wire")), (true, true, true, false));

    let mut unused = request("connection_sets");
    unused.wire_format = "msgpack@1".into();
    assert_eq!(of(&unused), (true, true, false, false), "no protocol is on the package's format");
    assert_eq!(of(&request("connections_subset")), (false, true, false, false));
}

/// Core lets each member state its handshake's policies, but a connection runs
/// one handshake: none is picked silently.
#[test]
fn members_with_different_policies_are_refused() {
    let mut req = request("connection_sets");
    let params = &mut req.connection_sets[0].members[1].handshake.params;
    params.insert("newer_consumer".into(), "refuse".into());
    assert!(sets::of(&req).is_err());
    let error = facts::check(&req).unwrap_err().to_string();
    assert!(error.starts_with("connection set `admin`: "), "{error}");
    assert!(error.contains("conformance/admin::Admin") && error.contains("different"), "{error}");

    // Every member the same is one handshake, read as written in a schema.
    for member in &mut req.connection_sets[0].members {
        member.handshake.params.insert("newer_consumer".into(), "refuse".into());
    }
    facts::check(&req).unwrap();
    let all = sets::of(&req).unwrap();
    let written = {
        let fx = corpus().into_iter().find(|fx| fx.name == "handshake_2").unwrap();
        connections::package_connection_among(&fx.schemas, Default::default(), &req.wire).unwrap().unwrap()
    };
    assert_eq!(all[0].connection.handshake_value, written.handshake_value);
}

#[test]
fn a_set_without_facts_or_with_an_unknown_member_is_refused() {
    let mut req = request("connection_sets");
    req.facts.as_mut().unwrap().connection_sets.remove(1);
    let error = facts::check(&req).unwrap_err().to_string();
    assert!(error.starts_with("connection set `public`: ") && error.contains("update `comline`"), "{error}");

    let mut req = request("connection_sets");
    req.facts = None;
    assert!(facts::check(&req).is_err());

    let mut req = request("connection_sets");
    req.connection_sets[1].members[0].name = "Gone".into();
    let error = facts::check(&req).unwrap_err().to_string();
    assert!(error.contains("`conformance::Gone`"), "{error}");
}

/// Two protocols with a function of the same name clash on a connection they
/// share, by bare method names, and not where each is in a set of its own.
#[test]
fn names_clash_within_a_set_only() {
    let mut req = request("connection_sets");
    let jsonrpc = |set: &mut comline_codegen::protocol::ConnectionSet| set.envelope = "jsonrpc@1".into();
    req.connection_sets.iter_mut().for_each(jsonrpc);
    for (_, units) in &mut req.schemas {
        for unit in units {
            let FrozenUnit::Protocol(protocol) = unit else { continue };
            for function in &mut protocol.functions {
                let FrozenUnit::Function(function) = function else { continue };
                if function.name == "ban" {
                    function.name = "send".into();
                }
            }
        }
    }
    // `Chat` and `Admin` both have `send`: only `admin` has both.
    let clashes = connections::name_clashes_in(&req);
    assert_eq!(clashes.len(), 1, "{clashes:?}");
    req.connection_sets.remove(0);
    assert_eq!(connections::name_clashes_in(&req), []);
}

/// The envelope a member states beside a parameter of it is kept where it's
/// the set's too, and what isn't its wire always is.
#[test]
fn a_member_keeps_what_isnt_its_wire() {
    let req = request("connection_sets_own_wire");
    let on_set = req.on_set(&req.connection_sets[1]);
    let events = |req: &GenerateRequest| {
        let units = req.schemas.iter().flat_map(|(_, units)| units);
        let protocols = units.filter_map(|u| match u {
            FrozenUnit::Protocol(protocol) => Some(protocol),
            _ => None,
        });
        let events = protocols.into_iter().find(|p| p.name == "Events").unwrap();
        (events.parameters.clone(), events.functions.clone())
    };
    assert_eq!(events(&on_set), events(&req));
    let provider = FrozenUnit::Property { name: "provider".into(), value: ConfigValue::Name("Client".into()) };
    assert!(events(&on_set).0.contains(&provider));
    assert_eq!(on_set.connection_sets, []);
}

/// An older installed generator ignores a field it doesn't know, so whoever
/// sends the request asks first.
#[test]
fn a_generator_that_doesnt_claim_sets_isnt_sent_them() {
    const VERSIONS: Versions =
        Versions { floor: "1.70.0", changes: &[], verified_up_to: "1.99.0", forward_compatible: true };
    let refusal = |support: features::SupportTable, req: &GenerateRequest| {
        let mut registry = Registry::new();
        registry.register(Generator {
            language: "rust",
            ext: "rs",
            version: "0.1.0",
            generate: |_| Ok(vec![]),
            support,
            docs: &[],
            api_revision: 1,
            parts: comline_codegen::fingerprint::no_parts,
            versions: VERSIONS,
        });
        let resolved = registry.resolve("rust", "1.85.0").unwrap();
        sets::refusal("rust", &resolved, req)
    };
    let req = request("connection_sets");
    let older = refusal(&[], &req).unwrap();
    assert!(older.contains("(connection-sets)") && older.contains("connection set `admin`"), "{older}");
    assert!(older.contains("a newer version"), "{older}");

    const UNSUPPORTED: features::SupportTable =
        &[(Feature::ConnectionSets, features::Support::unsupported("not yet"))];
    let said = refusal(UNSUPPORTED, &req).unwrap();
    assert!(said.contains("not yet") && !said.contains("a newer version"), "{said}");

    const SUPPORTED: features::SupportTable = &[(Feature::ConnectionSets, features::Support::supported())];
    assert_eq!(features::support_at(SUPPORTED, Feature::ConnectionSets, &LangVersion::parse("1.85").unwrap()).state, State::Supported);
    assert_eq!(refusal(SUPPORTED, &req), None);
    assert_eq!(refusal(&[], &request("connections_subset")), None, "without sets nothing changes");
}

/// The field is left out where there are none, so a request without sets is
/// the bytes it was.
#[test]
fn the_protocol_carries_them_and_nothing_without() {
    let req = request("connection_sets_own_wire");
    let json = serde_json::to_value(&req).unwrap();
    assert_eq!(json["connection_sets"][0]["format"], "json@1");
    assert_eq!(serde_json::from_value::<GenerateRequest>(json).unwrap(), req);
    let without = serde_json::to_value(request("connections_subset")).unwrap();
    assert_eq!(without.get("connection_sets"), None);
    assert_eq!(without["facts"].get("connection_sets"), None);
}

/// Each set's wire entries need a mapping, and the package's own only where a
/// protocol is on them: once every protocol is in a set, an unused `wire` is no
/// error.
#[test]
fn the_wire_mappings_needed_are_the_sets() {
    let fill = |req: &mut GenerateRequest| {
        comline_codegen::wire::fill(req, comline_core::wire::official::units(), &[], &Default::default())
            .map_err(|e| e.to_string())
    };
    let mut req = request("connection_sets");
    req.wire_format = "acme.unused@1".into();
    fill(&mut req).unwrap();

    req.connection_sets[1].format = "acme.used@1".into();
    let error = fill(&mut req).unwrap_err();
    assert!(error.contains("acme.used@1") && !error.contains("acme.unused@1"), "{error}");

    let mut without = request("connections_subset");
    without.wire_format = "acme.unused@1".into();
    assert!(fill(&mut without).is_err(), "without sets the package's format is every protocol's");
}

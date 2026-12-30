use comline_codegen::protocol::{LanguageInfo, RendererInfo, VersionsInfo, IR_FORMAT};
use tempfile::TempDir;

use super::*;

fn store() -> (TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    // Not created yet, as on a machine that has never installed anything.
    let store = Store::at(dir.path().join("components"));
    (dir, store)
}

fn language(id: &str, version: &str) -> LanguageInfo {
    LanguageInfo {
        id: id.into(),
        ext: "x".into(),
        version: version.into(),
        versions: VersionsInfo {
            floor: "1.0.0".into(),
            changes: vec![],
            verified_up_to: "1.0.0".into(),
            forward_compatible: true,
        },
        support: vec![],
        docs: Default::default(),
    }
}

fn description(languages: Vec<LanguageInfo>) -> Description {
    Description {
        languages,
        protocols: (0, 0),
        ir_formats: vec![IR_FORMAT],
        renderers: vec![],
    }
}

fn new<'a>(name: &str, version: &str, wasm: &'a [u8]) -> New<'a> {
    New {
        name: name.parse().unwrap(),
        wasm,
        description: description(vec![language("rust", version)]),
        symbols: None,
        source: None,
        repository: None,
    }
}

/// A module with nothing but a build id, and `extra` in a section of its own.
fn module(id: &[u8], extra: &[u8]) -> Vec<u8> {
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    for (name, contents) in [("extra", extra), ("build_id", id)] {
        wasm.push(0);
        wasm.push((1 + name.len() + contents.len()) as u8);
        wasm.push(name.len() as u8);
        wasm.extend(name.as_bytes());
        wasm.extend(contents);
    }
    wasm
}

fn names(listing: &Listing) -> Vec<String> {
    let shown = |c: &Installed| format!("{} {}", c.manifest.name, c.manifest.version);
    listing.components.iter().map(shown).collect()
}

/// Everything in the store's directory: nothing may be left behind.
fn on_disk(store: &Store) -> usize {
    fs::read_dir(store.root()).unwrap().count()
}

#[test]
fn an_installed_component_is_listed_and_read_back() {
    let (_dir, store) = store();
    assert!(store.list().components.is_empty() && store.list().problems.is_empty());

    let installed = store
        .install(new("comline/rust", "0.1.0", b"wasm"))
        .unwrap();
    assert_eq!(installed.manifest.kind, Kind::Generator);
    assert_eq!(installed.manifest.hash, Digest::of(b"wasm"));
    assert_eq!(installed.wasm().unwrap(), b"wasm");
    assert!(!installed.has_symbols());

    let listing = store.list();
    assert_eq!(listing.components, [installed]);
    assert_eq!(on_disk(&store), 1);
}

#[test]
fn components_are_listed_by_name_with_the_newest_version_first() {
    let (_dir, store) = store();
    for (name, version) in [
        ("comline/rust", "0.9.0"),
        ("comline/rust", "0.10.0"),
        ("comline/rust", "0.10.0-rc.1"),
        ("acme/rust", "1.0.0"),
    ] {
        let wasm = format!("{name}{version}");
        store.install(new(name, version, wasm.as_bytes())).unwrap();
    }
    assert_eq!(
        names(&store.list()),
        [
            "acme/rust 1.0.0",
            "comline/rust 0.10.0",
            "comline/rust 0.10.0-rc.1",
            "comline/rust 0.9.0"
        ]
    );
}

#[test]
fn installing_the_same_file_again_changes_nothing() {
    let (_dir, store) = store();
    let first = store
        .install(new("comline/rust", "0.1.0", b"wasm"))
        .unwrap();
    let again = store
        .install(new("comline/rust", "0.1.0", b"wasm"))
        .unwrap();
    assert_eq!(first, again);
    assert_eq!(on_disk(&store), 1);

    // What its release adds is kept.
    let mut stated = new("comline/rust", "0.1.0", b"wasm");
    stated.source = Some(Digest::of(b"source"));
    stated.repository = Some("https://example.com/comline-rust".into());
    store.install(stated).unwrap();
    let kept = store
        .install(new("comline/rust", "0.1.0", b"wasm"))
        .unwrap();
    assert_eq!(kept.manifest.source, Some(Digest::of(b"source")));

    // Where it first came from stays, too.
    let mut elsewhere = new("comline/rust", "0.1.0", b"wasm");
    elsewhere.repository = Some("https://example.org/another".into());
    let kept = store.install(elsewhere).unwrap();
    let repository = kept.manifest.repository.as_deref();
    assert_eq!(repository, Some("https://example.com/comline-rust"));
}

#[test]
fn a_version_is_one_file_and_a_file_has_one_name() {
    let (_dir, store) = store();
    let installed = store.install(new("comline/rust", "0.1.0", b"one")).unwrap();
    let taken = store.install(new("comline/rust", "0.1.0", b"two"));
    assert!(
        matches!(taken, Err(Error::VersionTaken { .. })),
        "{taken:?}"
    );
    let renamed = store.install(new("acme/rust", "0.1.0", b"one"));
    assert!(
        matches!(renamed, Err(Error::OtherName { .. })),
        "{renamed:?}"
    );

    store.remove(&installed).unwrap();
    store.install(new("comline/rust", "0.1.0", b"two")).unwrap();
    assert_eq!(on_disk(&store), 1);
}

#[test]
fn a_changed_file_is_refused_and_installing_again_repairs_it() {
    let (_dir, store) = store();
    let installed = store
        .install(new("comline/rust", "0.1.0", b"wasm"))
        .unwrap();
    fs::write(installed.dir().join(COMPONENT), b"other").unwrap();
    let changed = installed.wasm();
    assert!(matches!(changed, Err(Error::Changed { .. })), "{changed:?}");

    let repaired = store
        .install(new("comline/rust", "0.1.0", b"wasm"))
        .unwrap();
    assert_eq!(repaired.wasm().unwrap(), b"wasm");

    // The same when it's the manifest that can't be read.
    fs::write(installed.dir().join(MANIFEST), b"{").unwrap();
    let listing = store.list();
    assert!(listing.components.is_empty());
    assert!(matches!(listing.problems[..], [Error::Manifest { .. }]));
    store
        .install(new("comline/rust", "0.1.0", b"wasm"))
        .unwrap();
    assert!(store.list().problems.is_empty());
    assert_eq!(on_disk(&store), 1);
}

#[test]
fn one_unreadable_entry_does_not_hide_the_others() {
    let (_dir, store) = store();
    store
        .install(new("comline/rust", "0.1.0", b"good"))
        .unwrap();
    let newer = store.root().join(Digest::of(b"newer").hex());
    fs::create_dir(&newer).unwrap();
    fs::write(newer.join(MANIFEST), br#"{ "manifest": 2, "else": [] }"#).unwrap();
    // Neither is a component, and neither is a problem.
    fs::write(store.root().join(".DS_Store"), b"").unwrap();
    fs::create_dir(store.root().join(".new-interrupted")).unwrap();

    let listing = store.list();
    assert_eq!(names(&listing), ["comline/rust 0.1.0"]);
    assert!(matches!(
        listing.problems[..],
        [Error::NewerManifest { found: 2, .. }]
    ));
}

#[test]
fn a_manifest_in_another_components_directory_is_refused() {
    let (_dir, store) = store();
    let installed = store
        .install(new("comline/rust", "0.1.0", b"wasm"))
        .unwrap();
    let elsewhere = store.root().join(Digest::of(b"another").hex());
    fs::rename(installed.dir(), elsewhere).unwrap();
    let listing = store.list();
    assert!(listing.components.is_empty());
    assert!(matches!(listing.problems[..], [Error::Manifest { .. }]));
}

#[test]
fn a_component_has_to_say_what_it_is() {
    let (_dir, store) = store();
    let renderer = |version: &str| RendererInfo {
        id: "markdown".into(),
        model_versions: vec![1],
        version: version.into(),
        sites: true,
    };
    let install = |languages, renderers| {
        let mut new = new("acme/it", "0.1.0", b"wasm");
        new.description = description(languages);
        new.description.renderers = renderers;
        store.install(new)
    };
    for (languages, renderers, why) in [
        (vec![], vec![], "no language and no renderer"),
        (vec![language("a", "")], vec![], "doesn't state its version"),
        (vec![language("a", "one")], vec![], "isn't one"),
        (
            vec![language("a", "1.0.0"), language("b", "2.0.0")],
            vec![],
            "two versions",
        ),
        (
            vec![language("a", "1.0.0")],
            vec![renderer("1.0.0")],
            "both",
        ),
    ] {
        let error = install(languages, renderers).unwrap_err().to_string();
        assert!(error.contains(why), "{error}");
    }
    let mut malformed = language("a", "1.0.0");
    malformed.versions.floor = "old".into();
    let error = install(vec![malformed], vec![]).unwrap_err().to_string();
    assert!(error.contains("`old`, which isn't one"), "{error}");

    let installed = install(vec![], vec![renderer("0.1.0")]).unwrap();
    assert_eq!(installed.manifest.kind, Kind::Renderer);
}

#[test]
fn symbols_have_to_be_the_components_own() {
    let (_dir, store) = store();
    let stripped = module(b"id-1", b"");
    let symbols = module(b"id-1", b"lines");
    let installed = store
        .install(new("comline/rust", "0.1.0", &stripped))
        .unwrap();

    // Nothing states their hash, so the build id decides.
    for other in [module(b"id-2", b"lines"), b"not a module".to_vec()] {
        let refused = store.add_symbols(&installed, &other);
        assert!(matches!(refused, Err(Error::Symbols { .. })), "{refused:?}");
    }
    let with = store.add_symbols(&installed, &symbols).unwrap();
    assert_eq!(with.symbols().unwrap().unwrap(), symbols);
    assert_eq!(with.manifest.symbols, Some(Digest::of(&symbols)));

    // Once it's known, the hash decides: the same build id isn't enough.
    let refused = store.add_symbols(&with, &module(b"id-1", b"other"));
    assert!(matches!(refused, Err(Error::Symbols { .. })), "{refused:?}");

    fs::write(with.dir().join(SYMBOLS), b"other").unwrap();
    assert!(matches!(with.symbols(), Err(Error::Changed { .. })));

    // They go with the component.
    store.remove(&with).unwrap();
    assert_eq!(on_disk(&store), 0);
}

#[test]
fn a_shared_directory_is_read_and_never_changed() {
    let (dir, own) = store();
    let provided = Store::at(dir.path().join("provided"));
    provided
        .install(new("comline/rust", "0.1.0", b"wasm"))
        .unwrap();
    let store = own.with_shared(provided.root());

    let shared = store.list().components.remove(0);
    assert!(shared.shared);
    assert!(matches!(store.remove(&shared), Err(Error::Shared { .. })));
    assert!(matches!(
        store.add_symbols(&shared, b""),
        Err(Error::Shared { .. })
    ));
    // It counts as installed.
    let again = store
        .install(new("comline/rust", "0.1.0", b"wasm"))
        .unwrap();
    assert!(again.shared && !store.root().exists());

    // A damaged one is installed for this user instead, and comes first.
    fs::write(shared.dir().join(COMPONENT), b"other").unwrap();
    let mine = store
        .install(new("comline/rust", "0.1.0", b"wasm"))
        .unwrap();
    assert!(!mine.shared);
    assert_eq!(store.list().components, [mine]);
}

#[test]
fn comlines_own_generator_is_the_default_at_its_newest_usable_version() {
    let (_dir, store) = store();
    let default = || {
        let found = store.default_generator("Rust", None);
        found.map(|c| c.map(|c| format!("{} {}", c.manifest.name, c.manifest.version)))
    };
    assert_eq!(default().unwrap(), None);

    // With one of someone else's, that one; with two, there's no telling.
    store.install(new("acme/rust", "9.0.0", b"a")).unwrap();
    assert_eq!(default().unwrap().unwrap(), "acme/rust 9.0.0");
    store.install(new("other/rust", "9.0.0", b"o")).unwrap();
    let error = default().unwrap_err().to_string();
    assert!(error.contains("`acme/rust`, `other/rust`"), "{error}");

    // One this tool can't talk to is better than none, which would hide why.
    let mut ahead = new("comline/rust", "0.3.0", b"3");
    ahead.description.ir_formats = vec![IR_FORMAT + 1];
    store.install(ahead).unwrap();
    assert_eq!(default().unwrap().unwrap(), "comline/rust 0.3.0");
    store.install(new("comline/rust", "0.1.0", b"1")).unwrap();
    store.install(new("comline/rust", "0.2.0", b"2")).unwrap();
    assert_eq!(default().unwrap().unwrap(), "comline/rust 0.2.0");

    assert!(store.default_generator("cobol", None).unwrap().is_none());
}

#[test]
fn a_built_in_generator_gives_way_to_comlines_own_unless_it_is_newer() {
    let (_dir, store) = store();
    let version = |v: &str| Version::parse(v).unwrap();
    let instead_of = |builtin: &str| {
        let found = store.default_generator("rust", Some(&version(builtin)));
        found.unwrap().map(|c| c.manifest.version.to_string())
    };
    // Someone else's never takes its place, however new.
    store.install(new("acme/rust", "9.0.0", b"a")).unwrap();
    assert_eq!(instead_of("0.1.0"), None);

    store.install(new("comline/rust", "0.2.0", b"2")).unwrap();
    assert_eq!(instead_of("0.1.0").unwrap(), "0.2.0");
    assert_eq!(instead_of("0.2.0+built-in").unwrap(), "0.2.0");
    assert_eq!(instead_of("0.2.1"), None);

    // One this tool can't talk to leaves the built-in one in place.
    store.remove(&store.list().components[1]).unwrap();
    let mut ahead = new("comline/rust", "0.3.0", b"3");
    ahead.description.ir_formats = vec![IR_FORMAT + 1];
    store.install(ahead).unwrap();
    assert_eq!(instead_of("0.1.0"), None);
}

#[test]
fn every_languages_generator_is_the_one_a_target_gets() {
    let (_dir, store) = store();
    let builtin = |language: &'static str| {
        let mut info = self::language(language, "0.2.0");
        info.ext = "builtin".into();
        described::generator(&info).unwrap()
    };
    let mut own = Registry::new();
    own.register(builtin("rust"));
    own.register(builtin("typescript"));
    let install = |name: &str, language: &str, version: &str| {
        let wasm = format!("{name} {version}");
        let mut new = new(name, version, wasm.as_bytes());
        new.description = description(vec![self::language(language, version)]);
        store.install(new).unwrap()
    };
    let have = || {
        let (registry, problems) = store.generators(&own);
        let shown = |g: &Generator| format!("{} {} {}", g.language, g.version, g.ext);
        let shown: Vec<String> = registry.generators().map(shown).collect();
        (shown, problems)
    };

    install("comline/rust", "rust", "0.3.0");
    install("comline/typescript", "typescript", "0.1.0");
    install("acme/typescript", "typescript", "9.0.0");
    install("acme/go", "go", "1.0.0");
    let expected = ["go 1.0.0 x", "rust 0.3.0 x", "typescript 0.2.0 builtin"];
    let (shown, problems) = have();
    assert_eq!(shown, expected);
    assert!(problems.is_empty(), "{problems:?}");

    // One that can't be settled is left out, and says so.
    install("other/go", "go", "1.0.0");
    let (shown, problems) = have();
    assert_eq!(shown, expected[1..]);
    assert!(matches!(problems[..], [Error::Ambiguous { .. }]));
}

#[test]
fn a_component_is_found_by_name_and_version() {
    let (_dir, store) = store();
    for version in ["0.1.0", "0.2.0"] {
        let wasm = version.as_bytes();
        store.install(new("acme/rust", version, wasm)).unwrap();
    }
    let name: Name = "acme/rust".parse().unwrap();
    let find = |version: Option<&str>| {
        let version = version.map(|v| Version::parse(v).unwrap());
        let found = store.find(&name, version.as_ref());
        found.map(|c| c.manifest.version.to_string())
    };
    assert_eq!(find(None).unwrap(), "0.2.0");
    assert_eq!(find(Some("0.1.0")).unwrap(), "0.1.0");
    assert_eq!(find(Some("0.3.0")), None);
    assert!(store.find(&"acme/go".parse().unwrap(), None).is_none());
}

#[test]
fn a_renderer_is_the_default_for_its_formats() {
    let (_dir, store) = store();
    let mut markdown = new("comline/markdown", "0.2.0", b"wasm");
    markdown.description = description(vec![]);
    markdown.description.renderers = vec![RendererInfo {
        id: "markdown".into(),
        model_versions: vec![1],
        version: "0.2.0".into(),
        sites: true,
    }];
    // It's sent no IR, so it doesn't matter which one its build reads.
    markdown.description.ir_formats = vec![IR_FORMAT + 1];
    store.install(markdown).unwrap();
    let builtin = Version::parse("0.1.0+abc").unwrap();
    let default = |format| store.default_renderer(format, Some(&builtin)).unwrap();
    assert!(default("markdown").is_some());
    assert!(default("html").is_none());
}

#[test]
fn many_installs_at_once_leave_one_component() {
    let (_dir, store) = store();
    // Each round starts with nothing installed, which is where they race.
    for round in 0..50 {
        let version = format!("0.1.{round}");
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    let installed =
                        store.install(new("comline/rust", &version, version.as_bytes()));
                    assert_eq!(installed.unwrap().wasm().unwrap(), version.as_bytes());
                });
            }
        });
        assert_eq!(on_disk(&store), round + 1);
    }
}

#[test]
fn names_and_hashes_are_checked_when_read() {
    for good in ["comline/rust", "acme/rust-2", "a1/b"] {
        assert_eq!(good.parse::<Name>().unwrap().as_str(), good);
    }
    for bad in [
        "rust",
        "/rust",
        "comline/",
        "a/b/c",
        "Comline/rust",
        "comline/ru st",
        "../rust",
        "-a/b",
        "a/b-",
        "1a/b",
        "",
    ] {
        assert!(bad.parse::<Name>().is_err(), "{bad}");
    }
    let digest = Digest::of(b"wasm");
    assert_eq!(digest.to_string().parse::<Digest>().unwrap(), digest);
    let capitals = format!("blake3:{}", digest.hex().to_uppercase());
    for bad in [
        digest.hex(),
        capitals,
        "blake3:00".into(),
        "sha256:00".into(),
    ] {
        assert!(bad.parse::<Digest>().is_err(), "{bad}");
    }
}

#[test]
fn a_truncated_module_has_no_build_id() {
    let whole = module(b"id", b"lines");
    assert_eq!(wasm::build_id(&whole), Some(&b"id"[..]));
    for end in 0..whole.len() {
        assert_eq!(wasm::build_id(&whole[..end]), None, "{end}");
    }
    assert_eq!(
        wasm::build_id(b"\0asm\x01\0\0\0\0\xff\xff\xff\xff\xff"),
        None
    );
}

#[test]
#[cfg(all(unix, not(target_os = "macos")))]
fn the_store_is_in_the_data_directory_unless_it_is_moved() {
    let root = |vars: &[(&str, &str)]| {
        let vars = vars.to_vec();
        root_from(move |name| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| v.into()))
    };
    let home = ("HOME", "/home/me");
    let expected = |path: &str| Some(PathBuf::from(path));
    assert_eq!(
        root(&[home]),
        expected("/home/me/.local/share/comline/components")
    );
    assert_eq!(
        root(&[home, ("XDG_DATA_HOME", "/data")]),
        expected("/data/comline/components")
    );
    assert_eq!(
        root(&[home, ("XDG_DATA_HOME", "data")]),
        expected("/home/me/.local/share/comline/components")
    );
    assert_eq!(root(&[home, (COMPONENTS_ENV, "/it")]), expected("/it"));
    assert_eq!(root(&[(COMPONENTS_ENV, "")]), None);
}

#[test]
fn a_linked_build_takes_the_place_of_the_installed_ones() {
    let (dir, store) = store();
    let name: Name = "acme/rust".parse().unwrap();
    let file = dir.path().join("gen.wasm");
    let link = |version: &str| {
        let wasm = fs::read(&file).unwrap();
        let described = description(vec![language("rust", version)]);
        store.link(name.clone(), &file, &wasm, described).unwrap()
    };
    fs::write(&file, b"build one").unwrap();
    assert!(!store.unlink(&name).unwrap());
    let linked = link("0.3.0");
    assert_eq!(linked.linked.as_ref(), Some(&file));
    assert_eq!(store.list().components, [linked]);

    // The newer version is installed beside it all the same.
    for version in ["0.3.0", "0.9.0"] {
        store
            .install(new("acme/rust", version, version.as_bytes()))
            .unwrap();
    }
    assert_eq!(
        names(&store.list()),
        ["acme/rust 0.3.0", "acme/rust 0.9.0", "acme/rust 0.3.0"]
    );
    let newer = Version::new(0, 9, 0);
    for version in [None, Some(&newer)] {
        assert!(store.find(&name, version).unwrap().linked.is_some());
    }
    let default = store.default_generator("rust", None).unwrap().unwrap();
    assert!(default.linked.is_some());

    // It's what was built last, and there's still one link.
    fs::write(&file, b"build two").unwrap();
    assert_eq!(default.wasm().unwrap(), b"build two");
    link("0.4.0");
    let (registry, problems) = store.generators(&Registry::new());
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(registry.generators().next().unwrap().version, "0.4.0");
    assert!(matches!(store.remove(&default), Err(Error::Linked { .. })));

    fs::remove_file(&file).unwrap();
    assert!(default.wasm().is_err());
    assert!(store.unlink(&name).unwrap());
    let found = store.find(&name, None).unwrap();
    assert_eq!((found.linked, found.manifest.version), (None, newer));
    assert_eq!(on_disk(&store), 2);
}

#[test]
fn a_shared_directorys_links_are_not_followed() {
    let (dir, theirs) = store();
    let file = dir.path().join("gen.wasm");
    let described = description(vec![language("rust", "0.1.0")]);
    theirs
        .link("acme/rust".parse().unwrap(), &file, b"x", described)
        .unwrap();
    let mine = Store::at(dir.path().join("mine")).with_shared(theirs.root());
    assert!(mine.list().components.is_empty());

    // One under another component's file name isn't, either.
    let link = theirs.root().join("link-acme.rust.json");
    fs::rename(link, theirs.root().join("link-acme.go.json")).unwrap();
    assert!(matches!(
        theirs.list().problems[..],
        [Error::Manifest { .. }]
    ));
}

#[test]
fn a_component_is_unsafe_unless_something_says_otherwise() {
    use crate::trust::{own_repository, Standing, Trusted};

    let (dir, store) = store();
    let mut trusted = Trusted::default();
    let from = |repository: Option<String>, name, wasm| {
        let new = New {
            repository,
            ..new(name, "0.1.0", wasm)
        };
        store.install(new).unwrap()
    };
    let rust: Name = "comline/rust".parse().unwrap();
    let own = own_repository(&rust);
    assert_eq!(
        trusted.standing(&from(own.clone(), "comline/rust", b"own")),
        Standing::Official
    );
    // A name of Comline's own proves nothing, and neither does its repository
    // under another name.
    for (repository, name, wasm) in [
        (None, "comline/typescript", b"a"),
        (own.clone(), "comline/go", b"b"),
        (own, "acme/rust", b"c"),
    ] {
        assert_eq!(
            trusted.standing(&from(repository, name, wasm)),
            Standing::Unsafe,
            "{name}"
        );
    }

    // Exactly this file.
    let go = from(None, "acme/go", b"go");
    trusted.components.insert((&go.manifest).into());
    assert_eq!(trusted.standing(&go), Standing::Trusted);
    store.remove(&go).unwrap();
    let other = from(None, "acme/go", b"other");
    assert_eq!(trusted.standing(&other), Standing::Unsafe);

    // A link counts when the user made it.
    let name: Name = "me/go".parse().unwrap();
    let file = dir.path().join("go.wasm");
    let go = description(vec![language("go", "0.1.0")]);
    let linked = store.link(name, &file, b"built", go).unwrap();
    assert_eq!(trusted.standing(&linked), Standing::Unsafe);
    let place = linked.linked.clone().unwrap();
    trusted.links.insert("me/go".into(), place);
    assert_eq!(trusted.standing(&linked), Standing::Linked);
}

//! The store of installed components: generators and documentation renderers,
//! each a `.wasm` with a name, a version and a hash.
//!
//! One store per machine, which every tool reads. The CLI installs into it and
//! runs what's there; the language server only reads the descriptions, so it
//! never runs a generator. This crate finds, checks and lists components. It
//! doesn't download one, and doesn't run one: whoever installs a component asks
//! it to describe itself first, and hands the answer over ([`New`]).
//!
//! ```text
//! <root>/<blake3 of the .wasm>/component.json   the manifest
//!                              component.wasm   the component
//!                              symbols.wasm     its debug symbols, if installed
//! <root>/link-<owner>.<name>.json                a linked build, and where it is
//! ```
//!
//! A component's directory appears whole or not at all, and what's read from it
//! is checked against its hash every time. A [linked](Store::link) build is the
//! exception: it stays where it's built, and is whatever was built last.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::{fs, io};

use comline_codegen::described;
use comline_codegen::protocol::{check_description, Description};
use comline_codegen::{Generator, Registry};
use semver::Version;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

mod digest;
mod name;
pub mod trust;
mod wasm;

pub use digest::Digest;
pub use name::Name;

/// The environment variable that moves the store (see [`default_root`]).
pub const COMPONENTS_ENV: &str = "COMLINE_COMPONENTS";

/// The manifest's format. A manifest with a higher one was written by a newer
/// tool, and isn't read.
pub const MANIFEST_FORMAT: u32 = 1;

const MANIFEST: &str = "component.json";
const COMPONENT: &str = "component.wasm";
const SYMBOLS: &str = "symbols.wasm";
/// What a link's file is called before the component's name.
const LINK: &str = "link-";

/// Where the store is: `COMLINE_COMPONENTS` when it's set, else
/// `comline/components` in the platform's data directory: `$XDG_DATA_HOME` (or
/// `~/.local/share`) on Linux and other Unixes, `~/Library/Application Support`
/// on macOS, `%LOCALAPPDATA%` on Windows. Not the cache directory: an installed
/// component can't always be fetched again, so cleaning the cache keeps it.
///
/// `None` when none of those is known (no home directory, or a wasm build).
pub fn default_root() -> Option<PathBuf> {
    root_from(|name| std::env::var_os(name))
}

fn root_from(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |name| {
        var(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(root) = var(COMPONENTS_ENV) {
        return Some(root);
    }
    let base = if cfg!(windows) {
        var("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|home| home.join("Library/Application Support"))
    } else {
        // The XDG spec ignores a relative `XDG_DATA_HOME`.
        var("XDG_DATA_HOME")
            .filter(|dir| dir.is_absolute())
            .or_else(|| var("HOME").map(|home| home.join(".local/share")))
    };
    base.map(|base| base.join("comline/components"))
}

/// What a component does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Generates code for one or more languages.
    Generator,
    /// Renders documentation.
    Renderer,
}

/// What the store keeps about a component, as `component.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// [`MANIFEST_FORMAT`].
    pub manifest: u32,
    pub kind: Kind,
    pub name: Name,
    /// The component's own version, not a language's.
    pub version: Version,
    /// The `.wasm`'s hash.
    pub hash: Digest,
    /// The hash of its debug symbols, when they're known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbols: Option<Digest>,
    /// The hash of its source archive, when it's known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Digest>,
    /// The address of the repository it was downloaded from, to look for newer
    /// releases in. None for one installed from a file. What installed it says
    /// so, not its release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// What it answered to `Describe` when it was installed.
    pub description: Description,
}

/// A component to install.
pub struct New<'a> {
    pub name: Name,
    pub wasm: &'a [u8],
    /// What it answers to `Describe`. The caller asks it, in its sandbox.
    pub description: Description,
    /// The hashes its release states, if it states them.
    pub symbols: Option<Digest>,
    pub source: Option<Digest>,
    /// The repository it was downloaded from, if it was.
    pub repository: Option<String>,
}

/// A link, as its file has it.
#[derive(Serialize, Deserialize)]
struct Link {
    #[serde(flatten)]
    manifest: Manifest,
    /// The `.wasm`, by its absolute path.
    file: PathBuf,
}

/// An installed component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// For a linked build, of the file it was when it last described itself.
    pub manifest: Manifest,
    /// Where a [linked](Store::link) build is. None for one in the store.
    pub linked: Option<PathBuf>,
    /// Whether it's in a [shared](Store::with_shared) directory, which this
    /// store never changes.
    pub shared: bool,
    dir: PathBuf,
}

/// What [`Store::list`] found.
#[derive(Debug, Default)]
pub struct Listing {
    /// By name: a linked build, then the newest version first.
    pub components: Vec<Installed>,
    /// Entries that couldn't be read. The others are still usable.
    pub problems: Vec<Error>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("couldn't {what} `{}`: {source}", path.display())]
    Io {
        what: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    #[error("`{}` isn't a component's manifest: {why}", path.display())]
    Manifest { path: PathBuf, why: String },
    #[error(
        "`{}` has manifest format {found}, and this tool reads up to {MANIFEST_FORMAT}: a newer \
         comline installed it",
        path.display()
    )]
    NewerManifest { path: PathBuf, found: u32 },
    #[error("`{}` has changed since it was installed: its hash is {found}, not {expected}", path.display())]
    Changed {
        path: PathBuf,
        expected: Digest,
        found: Digest,
    },
    #[error("`{}` can't be read: {why}", path.display())]
    Trust { path: PathBuf, why: String },
    #[error("`{}` was written by a newer comline", path.display())]
    NewerTrust { path: PathBuf },
    #[error("`{name}` {why}")]
    Description { name: Name, why: String },
    #[error("`{name}` {version} is already installed as another file ({installed})")]
    VersionTaken {
        name: Name,
        version: Version,
        installed: Digest,
    },
    #[error("this component is already installed as `{installed}`, not `{new}`")]
    OtherName { installed: Name, new: Name },
    #[error("the symbols don't belong to `{name}` {version}: {why}")]
    Symbols {
        name: Name,
        version: Version,
        why: String,
    },
    #[error("`{name}` {version} is in a shared directory, which can't be changed from here")]
    Shared { name: Name, version: Version },
    #[error("`{name}` is a linked build, which isn't in the store")]
    Linked { name: Name },
    #[error("several installed components offer `{what}`: {}", listed(names))]
    Ambiguous { what: String, names: Vec<Name> },
}

pub type Result<T> = std::result::Result<T, Error>;

fn listed(names: &[Name]) -> String {
    let names: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    names.join(", ")
}

/// The components on this machine: one directory that's installed into, and any
/// number of shared ones that are only read.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    shared: Vec<PathBuf>,
}

impl Store {
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Store {
            root: root.into(),
            shared: Vec::new(),
        }
    }

    /// Also reads the components in `dir`, laid out like the store's own, after
    /// it: what an organisation provides on every machine, say.
    pub fn with_shared(mut self, dir: impl Into<PathBuf>) -> Self {
        self.shared.push(dir.into());
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Every installed component and linked build. It reads manifests only: a
    /// `.wasm` is checked when it's [read](Installed::wasm).
    pub fn list(&self) -> Listing {
        let mut listing = self.installed();
        // Those of a shared directory aren't this user's builds.
        match links(&self.root) {
            Ok(files) => {
                for file in files {
                    match load_link(&file) {
                        Ok(link) => listing.components.push(link),
                        Err(e) => listing.problems.push(e),
                    }
                }
            }
            Err(e) => listing.problems.push(e),
        }
        listing.components.sort_by(|a, b| {
            let (a_name, b_name) = (&a.manifest.name, &b.manifest.name);
            a_name
                .cmp(b_name)
                .then_with(|| b.linked.is_some().cmp(&a.linked.is_some()))
        });
        listing
    }

    /// What there is to choose from: a linked build takes the place of every
    /// installed version of the same component.
    fn choices(&self) -> Listing {
        let mut listing = self.list();
        let components = &mut listing.components;
        let linked: Vec<Name> = components
            .iter()
            .filter(|c| c.linked.is_some())
            .map(|c| c.manifest.name.clone())
            .collect();
        components.retain(|c| c.linked.is_some() || !linked.contains(&c.manifest.name));
        listing
    }

    /// The components in the store, without the linked ones.
    fn installed(&self) -> Listing {
        let mut listing = Listing::default();
        let own = std::iter::once((&self.root, false));
        for (root, shared) in own.chain(self.shared.iter().map(|dir| (dir, true))) {
            let entries = match entries(root) {
                Ok(entries) => entries,
                Err(e) => {
                    listing.problems.push(e);
                    continue;
                }
            };
            for dir in entries {
                match load(&dir, shared) {
                    Ok(found) => {
                        let hash = &found.manifest.hash;
                        if !listing.components.iter().any(|c| c.manifest.hash == *hash) {
                            listing.components.push(found);
                        }
                    }
                    Err(e) => listing.problems.push(e),
                }
            }
        }
        listing.components.sort_by(|a, b| {
            let (a, b) = (&a.manifest, &b.manifest);
            a.name
                .cmp(&b.name)
                .then_with(|| b.version.cmp(&a.version))
                .then_with(|| a.hash.cmp(&b.hash))
        });
        listing
    }

    /// Installs a component, and returns it as the store now has it. Installing
    /// the same file again changes nothing, but repairs one that was damaged.
    ///
    /// A version is one file: another file under the same name and version is
    /// refused until the installed one is [removed](Store::remove).
    pub fn install(&self, new: New) -> Result<Installed> {
        let (kind, version) = identify(&new.name, &new.description)?;
        let hash = Digest::of(new.wasm);

        let mut manifest = Manifest {
            manifest: MANIFEST_FORMAT,
            kind,
            name: new.name,
            version,
            hash,
            symbols: new.symbols,
            source: new.source,
            repository: new.repository,
            description: new.description,
        };
        for found in self.installed().components {
            let old = &found.manifest;
            if old.hash == manifest.hash {
                if old.name != manifest.name {
                    return Err(Error::OtherName {
                        installed: old.name.clone(),
                        new: manifest.name,
                    });
                }
                if found.wasm().is_err() {
                    continue;
                }
                if found.shared {
                    return Ok(found);
                }
                // The same file: only what wasn't known before is new.
                manifest.symbols = old.symbols.or(manifest.symbols);
                manifest.source = old.source.or(manifest.source);
                manifest.repository = old.repository.clone().or(manifest.repository);
                if *old != manifest {
                    write(&found.dir, MANIFEST, &encode(&manifest))?;
                }
                return load(&found.dir, false);
            }
            if old.name == manifest.name && old.version == manifest.version {
                return Err(Error::VersionTaken {
                    name: manifest.name,
                    version: manifest.version,
                    installed: old.hash,
                });
            }
        }

        let dir = self.root.join(manifest.hash.hex());
        let staged = self.aside("new", &manifest.hash);
        let placed = fs::create_dir_all(&staged)
            .map_err(io_error("create", &staged))
            .and_then(|()| write(&staged, COMPONENT, new.wasm))
            .and_then(|()| write(&staged, MANIFEST, &encode(&manifest)))
            .and_then(|()| {
                // Another process may have installed the same file meanwhile, and
                // may be using it: only a damaged one makes way.
                if dir.exists() && !intact(&dir, &manifest.name) {
                    self.delete(&dir, &manifest.hash)?;
                }
                // This fails when there's one already.
                fs::rename(&staged, &dir).map_err(io_error("create", &dir))
            });
        if let Err(e) = placed {
            let _ = fs::remove_dir_all(&staged);
            if !intact(&dir, &manifest.name) {
                return Err(e);
            }
        }
        load(&dir, false)
    }

    /// Links `name` to the build at `file`: it's used from there, as whatever it is
    /// then, in place of any installed version. For whoever builds a component
    /// and runs it from its build directory. Linking it again replaces the link;
    /// that's also how a new `description` is saved once the file has changed.
    pub fn link(
        &self,
        name: Name,
        file: &Path,
        wasm: &[u8],
        description: Description,
    ) -> Result<Installed> {
        let (kind, version) = identify(&name, &description)?;
        let file = std::path::absolute(file).map_err(io_error("find", file))?;
        let link = Link {
            manifest: Manifest {
                manifest: MANIFEST_FORMAT,
                kind,
                name,
                version,
                hash: Digest::of(wasm),
                symbols: None,
                source: None,
                repository: None,
                description,
            },
            file,
        };
        fs::create_dir_all(&self.root).map_err(io_error("create", &self.root))?;
        // In the root itself, whose time then changes: that's what tells a
        // reader to look again.
        let path = link_file(&link.manifest.name);
        write(&self.root, &path, &encode(&link))?;
        load_link(&self.root.join(path))
    }

    /// Removes the link to `name`. Whether there was one. The build stays.
    pub fn unlink(&self, name: &Name) -> Result<bool> {
        let path = self.root.join(link_file(name));
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io_error("remove", &path)(e)),
        }
    }

    /// Adds a component's debug symbols: the same build, before it was stripped.
    /// They have to be the ones its release states, or, when it states none, to
    /// have the component's build id.
    pub fn add_symbols(&self, component: &Installed, symbols: &[u8]) -> Result<Installed> {
        let mut manifest = component.manifest.clone();
        own(component)?;
        let refuse = |why: String| Error::Symbols {
            name: component.manifest.name.clone(),
            version: component.manifest.version.clone(),
            why,
        };
        let found = Digest::of(symbols);
        match manifest.symbols {
            Some(expected) if expected != found => {
                return Err(refuse(format!("their hash is {found}, not {expected}")));
            }
            Some(_) => {}
            None => {
                let wasm = component.wasm()?;
                match (wasm::build_id(&wasm), wasm::build_id(symbols)) {
                    (Some(a), Some(b)) if a == b => {}
                    (Some(_), Some(_)) => return Err(refuse("their build ids differ".into())),
                    (None, _) => return Err(refuse("the component has no build id".into())),
                    (_, None) => return Err(refuse("the symbols have no build id".into())),
                }
            }
        }
        write(&component.dir, SYMBOLS, symbols)?;
        if manifest.symbols.is_none() {
            manifest.symbols = Some(found);
            write(&component.dir, MANIFEST, &encode(&manifest))?;
        }
        load(&component.dir, false)
    }

    /// Removes a component and its symbols.
    pub fn remove(&self, component: &Installed) -> Result<()> {
        own(component)?;
        self.delete(&component.dir, &component.manifest.hash)
    }

    /// The component `name`: exactly `version`, or else the newest that this
    /// tool can talk to. When there's none, the newest, whose use then says why
    /// it can't. `None` when it isn't installed. A linked build is the one,
    /// whichever version is asked for.
    pub fn find(&self, name: &Name, version: Option<&Version>) -> Option<Installed> {
        let mut found = self.choices().components;
        found.retain(|c| {
            let this = version.is_none_or(|v| c.manifest.version == *v);
            c.manifest.name == *name && (c.linked.is_some() || this)
        });
        newest(found)
    }

    /// The component to generate `language` with where nothing names one.
    /// `builtin` is the version of the generator the tool itself has for it.
    ///
    /// - Comline's own (`comline/…`) comes before anyone else's, so installing
    ///   another one doesn't change what existing projects generate.
    /// - It takes the built-in one's place, unless that's newer or this tool
    ///   can't talk to the installed one.
    /// - Someone else's is taken only for a language that Comline has no
    ///   generator for, here or installed.
    ///
    /// `None` for the built-in one, or for none at all.
    pub fn default_generator(
        &self,
        language: &str,
        builtin: Option<&Version>,
    ) -> Result<Option<Installed>> {
        self.default_for(language, builtin, |c| c.generates(language))
    }

    /// The component to render `format` with where nothing names one, chosen as
    /// [`Store::default_generator`] does.
    pub fn default_renderer(
        &self,
        format: &str,
        builtin: Option<&Version>,
    ) -> Result<Option<Installed>> {
        self.default_for(format, builtin, |c| c.renders(format))
    }

    /// The generator that a target naming none gets, for every language that
    /// `builtin` or the store has one for, by the same choice as
    /// [`Store::default_generator`]. The installed ones are here by their
    /// descriptions, so the registry answers what's supported, and generates
    /// only with the built-in ones.
    ///
    /// Also what was in the way of using one: those languages keep the built-in
    /// generator, if there's one.
    pub fn generators(&self, builtin: &Registry) -> (Registry, Vec<Error>) {
        let Listing {
            components,
            mut problems,
        } = self.choices();
        let mut registry = Registry::new();
        builtin
            .renderers()
            .for_each(|r| registry.register_renderer(*r));

        let installed = components
            .iter()
            .flat_map(|c| &c.manifest.description.languages);
        let languages: BTreeSet<&str> = builtin
            .generators()
            .map(|g| g.language)
            .chain(installed.map(|l| l.id.as_str()))
            .collect();
        for language in languages {
            let own: Vec<Generator> = builtin
                .generators()
                .filter(|g| g.language == language)
                .copied()
                .collect();
            let version = own.first().and_then(|g| Version::parse(g.version).ok());
            let described = self
                .default_generator(language, version.as_ref())
                .and_then(|found| found.map(|c| c.described(language)).transpose());
            let generators = match described {
                Ok(described) => described.unwrap_or(own),
                Err(e) => {
                    problems.push(e);
                    own
                }
            };
            generators.into_iter().for_each(|g| registry.register(g));
        }
        (registry, problems)
    }

    fn default_for(
        &self,
        what: &str,
        builtin: Option<&Version>,
        offers: impl Fn(&Installed) -> bool,
    ) -> Result<Option<Installed>> {
        let mut offering = self.choices().components;
        offering.retain(|c| offers(c));
        let official = |c: &Installed| c.manifest.name.is_official();
        if builtin.is_some() || offering.iter().any(official) {
            offering.retain(official);
        }
        let mut names: Vec<Name> = offering.iter().map(|c| c.manifest.name.clone()).collect();
        names.dedup();
        if names.len() > 1 {
            return Err(Error::Ambiguous {
                what: what.to_string(),
                names,
            });
        }
        Ok(newest(offering).filter(|c| match builtin {
            // Build metadata says nothing of which is newer.
            Some(builtin) => c.usable() && c.manifest.version.cmp_precedence(builtin).is_ge(),
            None => true,
        }))
    }

    /// Moves `dir` aside, then deletes it, so that nothing reads half of it.
    fn delete(&self, dir: &Path, hash: &Digest) -> Result<()> {
        let aside = self.aside("old", hash);
        fs::rename(dir, &aside).map_err(io_error("remove", dir))?;
        fs::remove_dir_all(&aside).map_err(io_error("remove", &aside))
    }

    /// A directory of this process's own, which [`entries`] doesn't list.
    fn aside(&self, what: &str, hash: &Digest) -> PathBuf {
        self.root
            .join(format!(".{what}-{}-{}", hash.hex(), unique()))
    }
}

impl Installed {
    /// The component, once it's checked against its hash. A linked build is read
    /// as it is.
    pub fn wasm(&self) -> Result<Vec<u8>> {
        if let Some(file) = &self.linked {
            return fs::read(file).map_err(io_error("read", file));
        }
        read_checked(&self.dir.join(COMPONENT), &self.manifest.hash)
    }

    /// Its debug symbols, checked too, or `None` when they aren't installed.
    pub fn symbols(&self) -> Result<Option<Vec<u8>>> {
        match &self.manifest.symbols {
            Some(hash) if self.has_symbols() => {
                read_checked(&self.dir.join(SYMBOLS), hash).map(Some)
            }
            _ => Ok(None),
        }
    }

    pub fn has_symbols(&self) -> bool {
        self.manifest.symbols.is_some() && self.dir.join(SYMBOLS).is_file()
    }

    /// Its directory in the store, or the store's own for a linked build.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn generates(&self, language: &str) -> bool {
        let languages = &self.manifest.description.languages;
        languages
            .iter()
            .any(|l| l.id.eq_ignore_ascii_case(language))
    }

    /// Its generators for `language`, one per floor, as its description has
    /// them.
    fn described(&self, language: &str) -> Result<Vec<Generator>> {
        let languages = &self.manifest.description.languages;
        languages
            .iter()
            .filter(|l| l.id == language)
            .map(|l| {
                described::generator(l).map_err(|why| Error::Description {
                    name: self.manifest.name.clone(),
                    why,
                })
            })
            .collect()
    }

    fn renders(&self, format: &str) -> bool {
        let renderers = &self.manifest.description.renderers;
        renderers.iter().any(|r| r.id == format)
    }

    fn usable(&self) -> bool {
        check_description(self.manifest.name.as_str(), &self.manifest.description).is_ok()
    }
}

/// Of one component's `versions`, the newest first: the first that this tool can
/// talk to, or else the first.
fn newest(versions: Vec<Installed>) -> Option<Installed> {
    let at = versions.iter().position(Installed::usable).unwrap_or(0);
    versions.into_iter().nth(at)
}

/// What a component is, by its own description: its kind, and the one version
/// that everything in it states.
fn identify(name: &Name, description: &Description) -> Result<(Kind, Version)> {
    let refuse = |why: String| Error::Description {
        name: name.clone(),
        why,
    };
    let (kind, versions): (Kind, Vec<&str>) = match (
        description.languages.as_slice(),
        description.renderers.as_slice(),
    ) {
        ([], []) => return Err(refuse("offers no language and no renderer".into())),
        (languages, []) => (
            Kind::Generator,
            languages.iter().map(|l| l.version.as_str()).collect(),
        ),
        ([], renderers) => (
            Kind::Renderer,
            renderers.iter().map(|r| r.version.as_str()).collect(),
        ),
        _ => {
            return Err(refuse(
                "offers both languages and renderers, and a component is one or the other".into(),
            ))
        }
    };
    for language in &description.languages {
        described::generator(language).map_err(refuse)?;
    }
    let version = versions[0];
    if let Some(other) = versions.iter().find(|v| **v != version) {
        return Err(refuse(format!(
            "states two versions, `{version}` and `{other}`"
        )));
    }
    if version.is_empty() {
        return Err(refuse("doesn't state its version".into()));
    }
    let version = Version::parse(version).map_err(|e| {
        refuse(format!(
            "states the version `{version}`, which isn't one: {e}"
        ))
    })?;
    Ok((kind, version))
}

/// Whether `dir` has the component `name`, undamaged.
fn intact(dir: &Path, name: &Name) -> bool {
    load(dir, false).is_ok_and(|c| c.manifest.name == *name && c.wasm().is_ok())
}

/// A part of a temporary name that no other call uses, here or in another
/// process.
fn unique() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    format!("{}-{count}", std::process::id())
}

fn own(component: &Installed) -> Result<()> {
    if component.linked.is_some() {
        return Err(Error::Linked {
            name: component.manifest.name.clone(),
        });
    }
    if component.shared {
        return Err(Error::Shared {
            name: component.manifest.name.clone(),
            version: component.manifest.version.clone(),
        });
    }
    Ok(())
}

/// The component directories in `root`. Anything else isn't the store's: a file a
/// system leaves, or what an interrupted install did.
fn entries(root: &Path) -> Result<Vec<PathBuf>> {
    matching(root, |name| Digest::from_hex(name).is_some())
}

/// The links in `root`.
fn links(root: &Path) -> Result<Vec<PathBuf>> {
    matching(root, |name| {
        name.starts_with(LINK) && name.ends_with(".json")
    })
}

fn link_file(name: &Name) -> String {
    // A name has one `/`, and no `.`.
    format!("{LINK}{}.json", name.as_str().replace('/', "."))
}

/// What's in `root` under a name that `is` one. A `root` that doesn't exist has
/// nothing.
fn matching(root: &Path, is: impl Fn(&str) -> bool) -> Result<Vec<PathBuf>> {
    let read = match fs::read_dir(root) {
        Ok(read) => read,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        // A build without a filesystem, which has no store either.
        Err(e) if e.kind() == io::ErrorKind::Unsupported => return Ok(Vec::new()),
        Err(e) => return Err(io_error("read", root)(e)),
    };
    let mut dirs = Vec::new();
    for entry in read {
        let entry = entry.map_err(io_error("read", root))?;
        if is(&entry.file_name().to_string_lossy()) {
            dirs.push(entry.path());
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn load(dir: &Path, shared: bool) -> Result<Installed> {
    let path = dir.join(MANIFEST);
    let manifest: Manifest = parse(&path)?;
    if dir.file_name() != Some(manifest.hash.hex().as_ref()) {
        return Err(Error::Manifest {
            path,
            why: format!("it's for {}, which isn't this directory", manifest.hash),
        });
    }
    Ok(Installed {
        manifest,
        linked: None,
        shared,
        dir: dir.to_path_buf(),
    })
}

fn load_link(path: &Path) -> Result<Installed> {
    let Link { manifest, file } = parse(path)?;
    if path.file_name() != Some(link_file(&manifest.name).as_ref()) {
        return Err(Error::Manifest {
            path: path.to_path_buf(),
            why: format!("it's for `{}`, which isn't this file", manifest.name),
        });
    }
    Ok(Installed {
        manifest,
        linked: Some(file),
        shared: false,
        dir: path.parent().unwrap_or(Path::new("")).to_path_buf(),
    })
}

/// A manifest, or a link, which is one with more in it.
fn parse<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).map_err(io_error("read", path))?;
    let bad = |why: String| Error::Manifest {
        path: path.to_path_buf(),
        why,
    };
    // The format first: a newer manifest may have none of the rest.
    #[derive(Deserialize)]
    struct Format {
        manifest: u32,
    }
    let format: Format = serde_json::from_slice(&bytes).map_err(|e| bad(e.to_string()))?;
    if format.manifest > MANIFEST_FORMAT {
        return Err(Error::NewerManifest {
            path: path.to_path_buf(),
            found: format.manifest,
        });
    }
    serde_json::from_slice(&bytes).map_err(|e| bad(e.to_string()))
}

fn encode(manifest: &impl Serialize) -> Vec<u8> {
    let mut text = serde_json::to_vec_pretty(manifest).expect("a manifest is plain data");
    text.push(b'\n');
    text
}

fn read_checked(path: &Path, expected: &Digest) -> Result<Vec<u8>> {
    let bytes = fs::read(path).map_err(io_error("read", path))?;
    let found = Digest::of(&bytes);
    if found != *expected {
        return Err(Error::Changed {
            path: path.to_path_buf(),
            expected: *expected,
            found,
        });
    }
    Ok(bytes)
}

/// Writes `dir/name` through a file beside it, so a reader sees the old one or
/// the new one, never a part.
fn write(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let path = dir.join(name);
    let partial = dir.join(format!(".{name}-{}", unique()));
    fs::write(&partial, bytes)
        .and_then(|()| fs::rename(&partial, &path))
        .map_err(|e| {
            let _ = fs::remove_file(&partial);
            io_error("write", &path)(e)
        })
}

fn io_error(what: &'static str, path: &Path) -> impl FnOnce(io::Error) -> Error {
    let path = path.to_path_buf();
    move |source| Error::Io { what, path, source }
}

#[cfg(test)]
mod tests;

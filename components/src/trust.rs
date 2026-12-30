//! What the user lets run on this machine (docs: proposals/component-trust).
//!
//! - **Comline's own components**, downloaded from its repositories: official.
//! - **A linked build**: the user's own, when the user is who linked it.
//! - **Any other component** is unsafe until the user trusts it, as exactly that
//!   file.
//! - **A program that a project names by its path** is trusted for that project.
//!
//! The answers are in the user's own configuration: never in the project or the
//! component store, which could then vouch for themselves. The CLI asks and
//! writes them; the language server only reads them, to say what isn't trusted
//! yet.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::{fs, io};

use serde::{Deserialize, Serialize};

use crate::{io_error, write, Error, Installed, Manifest, Name, Result};

/// The environment variable that names the file to use (see [`default_file`]).
pub const TRUST_ENV: &str = "COMLINE_TRUST";

/// The file's format. A higher one was written by a newer tool.
const FORMAT: u32 = 1;

/// What the user trusts, as the file has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trusted {
    format: u32,
    #[serde(default)]
    pub paths: BTreeSet<TrustedPath>,
    #[serde(default)]
    pub components: BTreeSet<TrustedComponent>,
    /// The builds the user linked, by the component's name.
    #[serde(default)]
    pub links: BTreeMap<String, PathBuf>,
}

/// A program that a project names. Both paths are absolute, with no links in
/// them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TrustedPath {
    /// The directory of the `comline.toml` that names it.
    pub project: PathBuf,
    pub program: PathBuf,
}

/// One version of a component, as exactly this file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TrustedComponent {
    pub name: String,
    pub version: String,
    pub hash: String,
}

impl From<&Manifest> for TrustedComponent {
    fn from(manifest: &Manifest) -> Self {
        TrustedComponent {
            name: manifest.name.to_string(),
            version: manifest.version.to_string(),
            hash: manifest.hash.to_string(),
        }
    }
}

/// Why a component may run, or that it may not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Standing {
    /// Comline's own.
    Official,
    /// The user's own build.
    Linked,
    /// The user trusts this version.
    Trusted,
    Unsafe,
}

impl Default for Trusted {
    fn default() -> Self {
        Trusted {
            format: FORMAT,
            paths: BTreeSet::new(),
            components: BTreeSet::new(),
            links: BTreeMap::new(),
        }
    }
}

impl Trusted {
    /// What's in `file`, or nothing trusted when there's none. One that can't be
    /// read is an error, not an empty one, which the next answer would
    /// overwrite.
    pub fn read(file: &Path) -> Result<Self> {
        let text = match fs::read(file) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Trusted::default()),
            Err(e) => return Err(io_error("read", file)(e)),
        };
        let bad = |e: serde_json::Error| Error::Trust {
            path: file.to_path_buf(),
            why: e.to_string(),
        };
        /// First, since a newer file may have none of the rest.
        #[derive(Deserialize)]
        struct Format {
            format: u32,
        }
        let Format { format } = serde_json::from_slice(&text).map_err(bad)?;
        if format > FORMAT {
            return Err(Error::NewerTrust {
                path: file.to_path_buf(),
            });
        }
        serde_json::from_slice(&text).map_err(bad)
    }

    /// Writes it as `file`, which is never half written.
    pub fn write(&self, file: &Path) -> Result<()> {
        let mut text = serde_json::to_vec_pretty(self).expect("plain data");
        text.push(b'\n');
        let dir = file.parent().unwrap_or(Path::new("."));
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        fs::create_dir_all(dir).map_err(io_error("create", dir))?;
        write(dir, &name, &text)
    }

    /// Whether `component` may run, and why.
    pub fn standing(&self, component: &Installed) -> Standing {
        let manifest = &component.manifest;
        if let Some(linked) = &component.linked {
            // The store says what's linked, and only this file that it was the
            // user who did it.
            let by_user = self.links.get(manifest.name.as_str()) == Some(linked);
            return if by_user {
                Standing::Linked
            } else {
                Standing::Unsafe
            };
        }
        if is_official(manifest) {
            Standing::Official
        } else if self.components.contains(&manifest.into()) {
            Standing::Trusted
        } else {
            Standing::Unsafe
        }
    }
}

/// Whether this is one of Comline's own, downloaded from its repository. The name
/// alone says nothing: a file can have any.
pub fn is_official(manifest: &Manifest) -> bool {
    let own = own_repository(&manifest.name);
    own.is_some() && manifest.repository == own
}

/// The repository that releases `name`, when it's one of Comline's own names: a
/// language's own for its generator, and `generation` for the documentation
/// renderers, `comline/doc-...`.
pub fn own_repository(name: &Name) -> Option<String> {
    let short = name.as_str().strip_prefix("comline/")?;
    let repository = match own_renderer(name) {
        Some(_) => "generation".to_string(),
        None => format!("comline-{short}"),
    };
    Some(format!("{}/{repository}", own_repositories()))
}

/// What `name`'s release tags have before the version. A repository that
/// releases a generator has one component, and `generation` has several, so
/// Comline's own renderers have their name in the tag: `doc-html-v`.
pub fn release_tag(name: &Name) -> String {
    match own_renderer(name) {
        Some(short) => format!("{short}-v"),
        None => "generator-v".to_string(),
    }
}

/// What the files of `name`'s releases are called, before the extension:
/// `comline-gen-rust`, `comline-doc-html`.
pub fn release_file(name: &Name) -> String {
    match own_renderer(name) {
        Some(short) => format!("comline-{short}"),
        None => {
            let short = name.as_str().rsplit('/').next().unwrap_or_default();
            format!("comline-gen-{short}")
        }
    }
}

/// `doc-html` for `comline/doc-html`: the name of one of Comline's own
/// documentation renderers.
fn own_renderer(name: &Name) -> Option<&str> {
    let short = name.as_str().strip_prefix("comline/")?;
    short.starts_with("doc-").then_some(short)
}

/// Where Comline's own repositories are. The tests have them on this machine: a
/// debug build can be told so, and a released one can't, since it's what makes a
/// component Comline's own.
fn own_repositories() -> String {
    let told = if cfg!(debug_assertions) {
        std::env::var("COMLINE_TEST_REPOSITORIES").ok()
    } else {
        None
    };
    told.unwrap_or_else(|| "https://github.com/ComlineProject".to_string())
}

/// Where the answers are: `COMLINE_TRUST` when it's set, else
/// `comline/trust.json` in the platform's configuration directory:
/// `$XDG_CONFIG_HOME` (or `~/.config`) on Linux and other Unixes,
/// `~/Library/Application Support` on macOS, `%APPDATA%` on Windows.
///
/// `None` when none of those is known (no home directory, or a wasm build).
pub fn default_file() -> Option<PathBuf> {
    file_from(|name| std::env::var_os(name))
}

fn file_from(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |name| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(file) = var(TRUST_ENV) {
        return Some(file);
    }
    let base = if cfg!(windows) {
        var("APPDATA")
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|home| home.join("Library/Application Support"))
    } else {
        // The XDG spec ignores a relative `XDG_CONFIG_HOME`.
        var("XDG_CONFIG_HOME")
            .filter(|dir| dir.is_absolute())
            .or_else(|| var("HOME").map(|home| home.join(".config")))
    };
    base.map(|base| base.join("comline/trust.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_is_found_by_the_components_name() {
        let release = |name: &str| {
            let name = name.parse().unwrap();
            let repository = own_repository(&name);
            let repository = repository.map(|r| r.rsplit('/').next().unwrap().to_string());
            (repository, release_tag(&name), release_file(&name))
        };
        let is = |repository: Option<&str>, tag: &str, file: &str| {
            (
                repository.map(String::from),
                tag.to_string(),
                file.to_string(),
            )
        };
        assert_eq!(
            release("comline/rust"),
            is(Some("comline-rust"), "generator-v", "comline-gen-rust")
        );
        assert_eq!(
            release("comline/doc-html"),
            is(Some("generation"), "doc-html-v", "comline-doc-html")
        );
        // Only Comline's own: anyone else's repository has one component.
        assert_eq!(
            release("acme/doc-html"),
            is(None, "generator-v", "comline-gen-doc-html")
        );
    }

    #[test]
    fn the_file_is_the_users_own_unless_it_is_named() {
        let from = |vars: &[(&str, &str)]| {
            file_from(|name| {
                let found = vars.iter().find(|(n, _)| *n == name);
                found.map(|(_, value)| value.into())
            })
        };
        assert_eq!(
            from(&[(TRUST_ENV, "/t.json"), ("HOME", "/me")]),
            Some("/t.json".into())
        );
        assert_eq!(from(&[]), None);
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let home = Some("/me/.config/comline/trust.json".into());
            assert_eq!(from(&[("HOME", "/me")]), home);
            assert_eq!(from(&[("HOME", "/me"), ("XDG_CONFIG_HOME", "rel")]), home);
        }
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("new/trust.json");
        let mut trusted = Trusted::read(&file).unwrap();
        assert_eq!(trusted, Trusted::default());
        trusted.paths.insert(TrustedPath {
            project: "/a".into(),
            program: "/a/gen".into(),
        });
        trusted.write(&file).unwrap();
        assert_eq!(Trusted::read(&file).unwrap(), trusted);
        assert_eq!(fs::read_dir(dir.path().join("new")).unwrap().count(), 1);

        for text in ["", "{}", "{\"format\": 2}", "{\"format\": 1, \"paths\": 3}"] {
            fs::write(&file, text).unwrap();
            assert!(Trusted::read(&file).is_err(), "{text}");
        }
    }
}

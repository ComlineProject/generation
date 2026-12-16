//! Which `comline.toml` a run reads, and the package it configures
//! (docs#217): a file names its package with `package`, or configures the
//! one in its own directory. A consumer's file lives in the consumer's tree,
//! and its paths (`out`, `generator`, `dependency.<name>.path`) are from
//! there; the package's `config.idp`, schemas and history are read from the
//! package's directory.

use std::path::{Path, PathBuf};

use comline_codegen::config::{ComlineToml, PackageRef, PackageSource, FILE_NAME};
use comline_core::package::config::is_package_path;
use comline_core::package::deps::git_checkout;
use miette::Result;

use crate::error::ConfigError;
use crate::linking::{absolute, plain};
use crate::dependency_config::Configuration;

/// A run's settings, and the package they're for.
#[derive(Debug)]
pub struct Located {
    /// The file's settings, or the defaults where there's no file.
    pub toml: ComlineToml,
    /// The file, when there's one.
    pub file: Option<PathBuf>,
    /// The directory the file's paths are from: its own, or the package's
    /// when there's no file. Absolute.
    pub dir: PathBuf,
    /// The package's directory, with its `config.idp`. Absolute.
    pub package: PathBuf,
}

impl Located {
    /// From `start` up to the nearest directory with a `comline.toml`, which
    /// is read, or with a `config.idp` and no `comline.toml`, a package with
    /// the defaults. The walk stops at the first of either, as Cargo's does at
    /// the first `Cargo.toml`.
    pub fn find(start: &Path) -> Result<Self> {
        let start = plain(&absolute(start)?);
        for dir in start.ancestors() {
            let file = dir.join(FILE_NAME);
            if file.is_file() {
                return Self::file(&file);
            }
            if is_package_path(dir) {
                return Ok(Self {
                    toml: ComlineToml::default(),
                    file: None,
                    dir: dir.to_path_buf(),
                    package: dir.to_path_buf(),
                });
            }
        }
        Err(ConfigError::NotFound(start).into())
    }

    /// The file at `path`, whatever it's named, and the package it names: a
    /// package in a git repository is fetched into the shared cache first,
    /// unless it's there already.
    pub fn file(path: &Path) -> Result<Self> {
        let file = plain(&absolute(path)?);
        let toml = ComlineToml::load_file(&file)?;
        let dir = file.parent().map(Path::to_path_buf).unwrap_or_default();
        let package = match toml.package.as_ref().map(PackageRef::source) {
            Some(Ok(PackageSource::Git { uri, commit })) => {
                let git = |why: String| ConfigError::GitPackage {
                    file: file.clone(),
                    uri: uri.to_string(),
                    commit: commit.to_string(),
                    why,
                };
                let checkout = git_checkout(uri, commit).map_err(|e| git(e.to_string()))?;
                if !is_package_path(&checkout) {
                    return Err(git("there's no config.idp at the repository's root".to_string()).into());
                }
                checkout
            }
            _ => plain(&toml.package_dir(&dir).unwrap_or_else(|| dir.clone())),
        };
        if !is_package_path(&package) {
            return Err(ConfigError::NoPackage { file, package }.into());
        }
        Ok(Self {
            toml,
            file: Some(file),
            dir,
            package,
        })
    }

    /// The package in `dir`, with what its own `comline.toml` says of it
    /// ([`ComlineToml::load_own`]): a linked dependency's.
    pub fn own(dir: &Path) -> Result<Self> {
        let dir = plain(&absolute(dir)?);
        let (toml, file) = match ComlineToml::load_own(&dir)? {
            Some(toml) => (toml, Some(dir.join(FILE_NAME))),
            None => (ComlineToml::default(), None),
        };
        Ok(Self {
            toml,
            file,
            dir: dir.clone(),
            package: dir,
        })
    }

    /// The package in `dir`, with what its configuration `configuration`
    /// says of it ([`Configuration::load`]): a linked dependency's, as the
    /// run configures it. [`Located::own`] for its own file; the defaults,
    /// with no file, read nothing of `dir` but the package.
    pub fn configured(dir: &Path, configuration: &Configuration) -> Result<Self> {
        let dir = plain(&absolute(dir)?);
        if *configuration == Configuration::Own {
            return Self::own(&dir);
        }
        match configuration.load(&dir)? {
            Some((file, toml)) => {
                let file = plain(&file);
                Ok(Self {
                    toml,
                    dir: file.parent().map(Path::to_path_buf).unwrap_or_else(|| dir.clone()),
                    file: Some(file),
                    package: dir,
                })
            }
            None => Ok(Self {
                toml: ComlineToml::default(),
                file: None,
                dir: dir.clone(),
                package: dir,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ConfigError;

    fn touch(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn config_error(result: Result<Located>) -> ConfigError {
        result.unwrap_err().downcast::<ConfigError>().unwrap()
    }

    #[test]
    fn the_nearest_file_or_package_is_found_walking_up() {
        let temp = tempfile::tempdir().unwrap();
        let root = plain(&absolute(temp.path()).unwrap());
        touch(&root.join("api/config.idp"), "");
        touch(&root.join("api/src/api.ids"), "");
        touch(&root.join("client/comline.toml"), "package = \"../api\"\n");
        touch(&root.join("client/src/main.rs"), "");

        let client = Located::find(&root.join("client/src")).unwrap();
        assert_eq!(client.file, Some(root.join("client/comline.toml")));
        assert_eq!(client.dir, root.join("client"));
        assert_eq!(client.package, root.join("api"));

        // A package with no file of its own, which a file further up doesn't
        // reach.
        touch(&root.join("comline.toml"), "");
        let api = Located::find(&root.join("api/src")).unwrap();
        assert_eq!(
            (api.file, &api.dir, &api.package),
            (None, &root.join("api"), &root.join("api"))
        );
    }

    #[test]
    fn nothing_found_and_a_file_without_a_package_are_errors() {
        let temp = tempfile::tempdir().unwrap();
        let root = plain(&absolute(temp.path()).unwrap());
        std::fs::create_dir_all(root.join("empty")).unwrap();
        // The walk goes on above `root`, where the system's directories are
        // unlikely to hold either file.
        if let Err(report) = Located::find(&root.join("empty")) {
            if let Ok(ConfigError::NotFound(start)) = report.downcast::<ConfigError>() {
                assert_eq!(start, root.join("empty"));
            }
        }

        touch(&root.join("client/comline.toml"), "package = \"../api\"\n");
        let ConfigError::NoPackage { file, package } =
            config_error(Located::find(&root.join("client")))
        else {
            panic!("not NoPackage");
        };
        assert_eq!(file, root.join("client/comline.toml"));
        assert_eq!(package, root.join("api"));
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// A repository at `dir` with `files` committed; its commit.
    fn repository(dir: &Path, files: &[(&str, &str)]) -> String {
        for (path, contents) in files {
            touch(&dir.join(path), contents);
        }
        git(dir, &["init", "--quiet"]);
        git(dir, &["config", "user.email", "test@example.test"]);
        git(dir, &["config", "user.name", "Test"]);
        git(dir, &["add", "."]);
        git(dir, &["commit", "--quiet", "-m", "initial"]);
        git(dir, &["rev-parse", "HEAD"])
    }

    #[test]
    fn a_package_in_a_git_repository_is_fetched_into_the_shared_cache() {
        use comline_core::package::config::dependency::{git_checkout_dir, with_cache_root};
        let temp = tempfile::tempdir().unwrap();
        let root = plain(&absolute(temp.path()).unwrap());
        let api = root.join("api");
        let commit = repository(
            &api,
            &[("config.idp", "congregation api\nspecification_version = 1\n"), ("src/api.ids", "")],
        );
        let uri = api.to_string_lossy().replace('\\', "/");
        touch(
            &root.join("client/comline.toml"),
            &format!("package = {{ git = \"{uri}\", commit = \"{commit}\" }}\n"),
        );

        let cache = root.join("cache");
        let client = with_cache_root(&cache, || Located::find(&root.join("client"))).unwrap();
        assert_eq!(client.dir, root.join("client"));
        assert_eq!(client.package, git_checkout_dir(&cache, &uri, &commit));

        // A commit without a package at its root.
        let empty = root.join("empty");
        let commit = repository(&empty, &[("README", "")]);
        let uri = empty.to_string_lossy().replace('\\', "/");
        touch(
            &root.join("other/comline.toml"),
            &format!("package = {{ git = \"{uri}\", commit = \"{commit}\" }}\n"),
        );
        let error = with_cache_root(&cache, || Located::find(&root.join("other")));
        let ConfigError::GitPackage { why, .. } = config_error(error) else {
            panic!("not GitPackage");
        };
        assert!(why.contains("no config.idp"), "{why}");
    }

    #[test]
    fn a_file_by_another_name_is_read_as_given() {
        let temp = tempfile::tempdir().unwrap();
        let root = plain(&absolute(temp.path()).unwrap());
        touch(&root.join("api/config.idp"), "");
        touch(
            &root.join("ci/comline.server.toml"),
            "package = \"../api\"\n",
        );
        let server = Located::file(&root.join("ci/comline.server.toml")).unwrap();
        assert_eq!(server.dir, root.join("ci"));
        assert_eq!(server.package, root.join("api"));
    }

    #[test]
    fn a_dependencys_own_file_is_read_only_when_it_configures_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = plain(&absolute(temp.path()).unwrap());
        touch(&root.join("shared/config.idp"), "");
        touch(&root.join("other/config.idp"), "");
        for (written, own) in [
            ("[generate]\nout = \"x\"\n", true),
            ("package = \".\"\n", true),
            ("package = \"../shared\"\n", true),
            ("package = \"../other\"\n", false),
        ] {
            touch(&root.join("shared/comline.toml"), written);
            let located = Located::own(&root.join("shared")).unwrap();
            assert_eq!(located.file.is_some(), own, "{written}");
            assert_eq!(located.package, root.join("shared"));
        }
    }

    /// A fetched dependency is configured with the defaults: its own
    /// `comline.toml` isn't read, as it isn't pinned with it. A file naming
    /// it by its repository configures it.
    #[test]
    fn a_fetched_dependency_is_configured_by_the_defaults_or_a_file_naming_it() {
        use comline_core::package::config::dependency::with_cache_root;
        let temp = tempfile::tempdir().unwrap();
        let root = plain(&absolute(temp.path()).unwrap());
        let api = root.join("api");
        let commit = repository(
            &api,
            &[
                ("config.idp", "congregation api\nspecification_version = 1\n"),
                ("src/api.ids", ""),
                ("comline.toml", "[generate]\nout = \"theirs\"\n"),
            ],
        );
        let uri = api.to_string_lossy().replace('\\', "/");
        let cache = root.join("cache");
        let checkout = with_cache_root(&cache, || git_checkout(&uri, &commit)).unwrap();

        let defaults = Located::configured(&checkout, &Configuration::Defaults).unwrap();
        assert_eq!(defaults.file, None);
        assert_eq!(defaults.toml.generate.out, None);
        assert_eq!(defaults.package, plain(&checkout));

        let file = |name: &str, contents: &str| {
            let path = root.join("consumer").join(name);
            touch(&path, contents);
            Configuration::File { path, shown: name.to_string() }
        };
        let naming = file(
            "api.toml",
            &format!("package = {{ git = \"{uri}\", commit = \"{commit}\" }}\n[generate]\nout = \"mine\"\n"),
        );
        let configured = with_cache_root(&cache, || Located::configured(&checkout, &naming)).unwrap();
        assert_eq!(configured.toml.generate.out.as_deref(), Some("mine"));
        assert_eq!(configured.dir, root.join("consumer"));

        let other = file("other.toml", "package = \"../api\"\n");
        let error = Located::configured(&checkout, &other).unwrap_err().to_string();
        assert!(error.contains("configures another package"), "{error}");
    }
}

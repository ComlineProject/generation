//! Which `comline.toml` a run reads, and the package it configures
//! (docs#217): a file names its package with `package`, or configures the
//! one in its own directory. A consumer's file lives in the consumer's tree,
//! and its paths (`out`, `generator`, `dependency.<name>.path`) are from
//! there; the package's `config.idp`, schemas and history are read from the
//! package's directory.

use std::path::{Path, PathBuf};

use comline_codegen::config::{ComlineToml, FILE_NAME};
use comline_core::package::config::is_package_path;
use miette::Result;

use crate::error::ConfigError;
use crate::linking::{absolute, plain};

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

    /// The file at `path`, whatever it's named, and the package it names.
    pub fn file(path: &Path) -> Result<Self> {
        let file = plain(&absolute(path)?);
        let toml = ComlineToml::load_file(&file)?;
        let dir = file.parent().map(Path::to_path_buf).unwrap_or_default();
        let package = plain(&toml.package_dir(&dir));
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
}

//! Which directories a run may write to (cli#258).
//!
//! `comline generation` overwrites what's in a target's `out`, and `comline
//! generation clean` removes it whole. So `out` can't be a directory that
//! holds something else of the project's: the package's version history, its
//! schemas, or the project or package itself. Every host that writes or
//! removes there checks it first ([`check`]).

use std::path::{Component, Path, PathBuf};

use comline_codegen::config::{check_layout, ResolvedTarget, DEFAULT_OUT};
use comline_codegen::Mode;
use miette::{miette, Result};

use crate::linking::{absolute, plain};

/// The package's version history, in its directory.
const STORE: &str = ".comline";
/// The package's schemas, in its directory. Core reads them from there only.
const SCHEMAS: &str = "src";

/// Whether `target` may write to its `out`, with `project` the directory of
/// the `comline.toml` it's from and `package` the package's: the error says
/// why not. Its `layout` has to stay in there too.
pub fn check(target: &ResolvedTarget, project: &Path, package: &Path) -> Result<()> {
    let language = &target.language;
    // `layout` does nothing in `lib` mode.
    if target.mode == Mode::Code {
        check_layout(&target.layout).map_err(|e| miette!("target `{language}`: {e}"))?;
    }
    let Some(holds) = held_by(&target.out, project, package)? else {
        return Ok(());
    };
    let example = match plain(&absolute(project)?) == plain(&absolute(package)?) {
        true => DEFAULT_OUT.to_string(),
        // An application's, which has no schemas in its `src/`.
        false => format!("src/{DEFAULT_OUT}"),
    };
    Err(miette!(
        "target `{language}`: `out` can't be `{}`: {}. Generating overwrites files in `out`, and \
         cleaning removes it whole, so it needs a directory of its own, like `{example}`",
        plain(&absolute(&target.out)?).display(),
        match holds {
            Holds::Store => "a `.comline` directory holds a package's version history",
            Holds::Schemas => "a package's `src` directory is for its schemas",
            Holds::Project => "it's the project's own directory, or one above it",
            Holds::Package => "it's the directory of the package it generates, or one above it",
        },
    ))
}

/// Whether documentation may go to `out` (`[doc] out`, `--out`): anywhere but
/// a `.comline` directory. `comline doc` only replaces the directories it
/// rendered, so the rest of [`check`] doesn't apply.
pub fn check_doc(out: &Path, project: &Path, package: &Path) -> Result<()> {
    match held_by(out, project, package)? {
        Some(Holds::Store) => Err(miette!(
            "documentation can't go to `{}`: a `.comline` directory holds a package's version \
             history",
            plain(&absolute(out)?).display()
        )),
        _ => Ok(()),
    }
}

/// What a directory holds, or is in, that isn't generated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holds {
    Store,
    Schemas,
    Project,
    Package,
}

fn held_by(out: &Path, project: &Path, package: &Path) -> Result<Option<Holds>> {
    let out = real(&absolute(out)?);
    let project = real(&absolute(project)?);
    let package = real(&absolute(package)?);

    // Any `.comline`, another package's too, but for one the project itself is
    // in. By name, so it needn't exist yet; by path for one that's a link.
    let in_a_store = out.ancestors().any(|dir| {
        dir.file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(STORE))
            && !project.starts_with(dir)
    });
    Ok(
        if in_a_store || out.starts_with(real(&package.join(STORE))) {
            Some(Holds::Store)
        } else if out.starts_with(real(&package.join(SCHEMAS))) {
            Some(Holds::Schemas)
        } else if project.starts_with(&out) {
            Some(Holds::Project)
        } else if package.starts_with(&out) {
            Some(Holds::Package)
        } else {
            None
        },
    )
}

/// `path`, absolute, as the system reads it: with its links and `..`
/// followed, for as much of it as exists. The rest is taken as written, since
/// `out` is often not there yet.
fn real(path: &Path) -> PathBuf {
    let mut real = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                real.pop();
            }
            Component::Normal(name) => {
                real.push(name);
                if let Ok(found) = real.canonicalize() {
                    real = found;
                }
            }
            root => real.push(root),
        }
    }
    real
}

#[cfg(test)]
mod tests {
    use super::*;
    use comline_codegen::config::{resolve, ComlineToml, DeclaredLang, Overrides};

    /// `/api`, a package, and `/client`, an application that generates it.
    struct Dirs {
        _temp: tempfile::TempDir,
        root: PathBuf,
    }

    impl Dirs {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().to_path_buf();
            for dir in ["api/src", "api/.comline/objects", "client/src"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::fs::write(root.join("api/config.idp"), "").unwrap();
            std::fs::write(root.join("api/src/api.ids"), "").unwrap();
            Self { _temp: temp, root }
        }

        /// What [`check`] says of `out` in the file in `project`: `ok`, or why
        /// not.
        fn check(&self, project: &str, out: &str) -> String {
            self.check_file(project, &format!("[generate]\nout = '{out}'\n"))
        }

        fn check_file(&self, project: &str, toml: &str) -> String {
            let project = self.root.join(project);
            let declared = [DeclaredLang {
                language: "rust".into(),
                lang_version: "1.85.0".into(),
            }];
            let toml = ComlineToml::parse(toml).unwrap();
            let targets = resolve(&toml, &declared, &project, &Overrides::default()).unwrap();
            match check(&targets[0], &project, &self.root.join("api")) {
                Ok(()) => "ok".to_string(),
                Err(e) => e.to_string(),
            }
        }
    }

    #[track_caller]
    fn refused(said: &str, why: &str) {
        assert!(said.contains(why), "expected `{why}`, got: {said}");
    }

    #[test]
    fn a_directory_of_its_own_is_fine() {
        let dirs = Dirs::new();
        for out in [
            "generated",
            "generated/rust",
            "./generated",
            "src/../generated",
            // Beside `src` and `.comline`, not in them.
            "src-generated",
            ".comline-generated",
            // Another project's, as a package generating for its consumers does.
            "../client/src/generated",
        ] {
            assert_eq!(dirs.check("api", out), "ok", "{out}");
        }
        // An application has no schemas in its `src`.
        for out in [
            "generated",
            "src/generated",
            "../bindings",
            "../api/generated",
        ] {
            assert_eq!(dirs.check("client", out), "ok", "{out}");
        }
    }

    #[test]
    fn the_version_history_is_refused() {
        let dirs = Dirs::new();
        let why = "version history";
        for out in [
            ".comline",
            ".comline/generated",
            "generated/../.comline",
            ".Comline",
        ] {
            refused(&dirs.check("api", out), why);
        }
        refused(&dirs.check("client", "../api/.comline/rust"), why);
        // One that isn't there yet, or is another package's.
        refused(&dirs.check("client", ".comline"), why);
        refused(&dirs.check("client", "../other/.comline/rust"), why);
    }

    #[test]
    fn the_schemas_are_refused_with_everything_in_them() {
        let dirs = Dirs::new();
        let why = "for its schemas";
        for out in ["src", "src/", "src/generated", "src/a/b", "./src/generated"] {
            refused(&dirs.check("api", out), why);
        }
        refused(&dirs.check("client", "../api/src/generated"), why);
    }

    #[test]
    fn the_project_and_the_package_are_refused_and_what_they_are_in() {
        let dirs = Dirs::new();
        for out in [".", "", "./", "..", "../..", "../api", "src/.."] {
            refused(&dirs.check("api", out), "the project's own directory");
        }
        refused(&dirs.check("client", "."), "the project's own directory");
        refused(
            &dirs.check("client", "../api"),
            "the directory of the package",
        );
    }

    #[test]
    fn the_error_names_the_directory_and_one_to_use() {
        let dirs = Dirs::new();
        let said = dirs.check("api", "generated/../src");
        refused(&said, "target `rust`");
        refused(
            &said,
            &format!("`{}`", dirs.root.join("api").join("src").display()),
        );
        refused(&said, "like `generated`");
        refused(&dirs.check("client", "."), "like `src/generated`");
    }

    /// `out` as the system reads it, not as it's written.
    #[cfg(unix)]
    #[test]
    fn links_are_followed() {
        use std::os::unix::fs::symlink;
        let dirs = Dirs::new();
        let at = |path: &str| dirs.root.join(path);
        symlink(at("api/src"), at("client/bindings")).unwrap();
        refused(&dirs.check("client", "bindings/rust"), "for its schemas");
        symlink(at("client"), at("client/here")).unwrap();
        refused(&dirs.check("client", "here"), "the project's own directory");

        // A history that's a link elsewhere is still the history.
        std::fs::rename(at("api/.comline"), at("history")).unwrap();
        symlink(at("history"), at("api/.comline")).unwrap();
        refused(&dirs.check("api", "../history/rust"), "version history");
        refused(&dirs.check("api", ".comline"), "version history");
    }

    /// A checkout in an old store's `deps-cache` is a project like another.
    #[test]
    fn a_project_inside_a_store_can_write_beside_itself() {
        let dirs = Dirs::new();
        let project = "api/.comline/deps-cache/shared";
        std::fs::create_dir_all(dirs.root.join(project)).unwrap();
        let out = dirs.root.join(project).join("generated");
        let project = dirs.root.join(project);
        assert_eq!(held_by(&out, &project, &project).unwrap(), None);
        let nested = project.join(".comline/rust");
        assert_eq!(
            held_by(&nested, &project, &project).unwrap(),
            Some(Holds::Store)
        );
    }

    #[test]
    fn a_layout_stays_in_out() {
        let dirs = Dirs::new();
        let layout = |mode: &str| {
            let toml = "[generate]\nlayout = '../src/{{namespace}}.{{ext}}'\n";
            dirs.check_file("api", &format!("{toml}mode = '{mode}'\n"))
        };
        refused(&layout("code"), "files go under `out`");
        // Ignored there, with a warning.
        assert_eq!(layout("lib"), "ok");
    }

    #[test]
    fn documentation_only_keeps_out_of_the_history() {
        let dirs = Dirs::new();
        let api = dirs.root.join("api");
        for out in ["docs/api", "src", "."] {
            assert!(check_doc(&api.join(out), &api, &api).is_ok(), "{out}");
        }
        let error = check_doc(&api.join(".comline/docs"), &api, &api).unwrap_err();
        refused(&error.to_string(), "version history");
    }
}

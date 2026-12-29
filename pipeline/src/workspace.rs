//! Whether a generated crate builds where it lands. Cargo takes a crate
//! under a workspace's directory for one of its members, and refuses to
//! build it when that workspace neither has it as a member nor excludes it
//! (comline-rust#180). This names the fixes rather than writing a
//! `[workspace]` of the crate's own, which would break a crate the
//! workspace does list.
//!
//! As Cargo finds a crate's workspace: the nearest `Cargo.toml` above it with
//! a `[workspace]` that doesn't exclude it is its root, whose members are
//! its `members` globs, its own package, and every path dependency of
//! those under its directory, all the way down.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::generate::Plan;
use crate::linking::{plain, relative};

const MANIFEST: &str = "Cargo.toml";

/// A warning for each crate `plan` writes that a workspace above it
/// wouldn't build: one with a `Cargo.toml` and no `[workspace]` of its own.
/// The manifests the plan writes are read from it, before they're on disk.
pub fn outside_members(plan: &Plan) -> Vec<String> {
    let manifests = Manifests { plan };
    let crates: Vec<PathBuf> = plan
        .targets
        .iter()
        .filter_map(|t| t.root.as_deref())
        .filter(|root| manifests.planned(&root.join(MANIFEST)).is_some())
        .map(plain)
        .collect();
    let mut warnings = Vec::new();
    for root in crates.iter().collect::<BTreeSet<_>>() {
        let Some(own) = manifests.read(&root.join(MANIFEST)) else {
            continue;
        };
        // Its own workspace, or one it names: Cargo is told already.
        if own.contains_key("workspace") || package_key(&own, "workspace") {
            continue;
        }
        let Some((workspace, config)) = enclosing(&manifests, root) else {
            continue;
        };
        if !Members::of(&manifests, &workspace, &config, &crates).contains(root) {
            let at = relative(&workspace, root);
            warnings.push(format!(
                "the crate at `{}` is under the Cargo workspace `{}`, which doesn't list it, so it \
                 won't build on its own: add `{at}` to that workspace's `members`, or to its \
                 `exclude`, or depend on it by path from one of its members",
                root.display(),
                workspace.join(MANIFEST).display(),
            ));
        }
    }
    warnings
}

/// Manifests as this run leaves them: the plan's, or else the file's.
struct Manifests<'a> {
    plan: &'a Plan,
}

impl Manifests<'_> {
    fn planned(&self, path: &Path) -> Option<&[u8]> {
        self.plan
            .files()
            .find(|f| plain(&f.dest) == plain(path))
            .map(|f| f.contents.as_slice())
    }

    /// `None` for no file, or one that doesn't parse: Cargo would say so
    /// itself.
    fn read(&self, path: &Path) -> Option<toml::Table> {
        let text = match self.planned(path) {
            Some(contents) => String::from_utf8(contents.to_vec()).ok()?,
            None => std::fs::read_to_string(path).ok()?,
        };
        text.parse().ok()
    }
}

/// Whether `[package] key` is set.
fn package_key(manifest: &toml::Table, key: &str) -> bool {
    manifest.get("package").and_then(|p| p.get(key)).is_some()
}

/// The workspace Cargo finds for the crate at `root`: the nearest directory
/// above it whose `Cargo.toml` has a `[workspace]` that doesn't exclude it.
fn enclosing(manifests: &Manifests, root: &Path) -> Option<(PathBuf, toml::Table)> {
    root.ancestors().skip(1).find_map(|dir| {
        let manifest = manifests.read(&dir.join(MANIFEST))?;
        let config = manifest.get("workspace")?.as_table()?.clone();
        (!excluded(dir, &config, root)).then(|| (dir.to_path_buf(), manifest))
    })
}

/// The workspace's string list under `key`.
fn list<'a>(config: &'a toml::Table, key: &str) -> Vec<&'a str> {
    config
        .get(key)
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default()
}

/// Cargo's rule: under an `exclude` entry, and not under a `members` entry
/// as written (a glob there doesn't count).
fn excluded(workspace: &Path, config: &toml::Table, path: &Path) -> bool {
    let under = |key| {
        list(config, key)
            .iter()
            .any(|entry| path.starts_with(plain(&workspace.join(entry))))
    };
    under("exclude") && !under("members")
}

/// The directories of a workspace's members.
struct Members {
    dirs: BTreeSet<PathBuf>,
}

impl Members {
    /// The workspace at `workspace`, whose `Cargo.toml` is `manifest`.
    /// `planned` are crates the plan writes, which its `members` globs
    /// match before they're on disk.
    fn of(
        manifests: &Manifests,
        workspace: &Path,
        manifest: &toml::Table,
        planned: &[PathBuf],
    ) -> Self {
        let config = manifest
            .get("workspace")
            .and_then(|w| w.as_table())
            .cloned()
            .unwrap_or_default();
        let mut queue: Vec<PathBuf> = Vec::new();
        if manifest.contains_key("package") {
            queue.push(workspace.to_path_buf());
        }
        for member in list(&config, "members") {
            let pattern = workspace.join(member);
            let Some(pattern_text) = pattern.to_str() else {
                continue;
            };
            if let Ok(found) = glob::glob(pattern_text) {
                queue.extend(found.flatten().filter(|p| p.is_dir()).map(|p| plain(&p)));
            }
            if let Ok(pattern) = glob::Pattern::new(pattern_text) {
                queue.extend(planned.iter().filter(|p| pattern.matches_path(p)).cloned());
            }
        }

        let mut dirs = BTreeSet::new();
        while let Some(dir) = queue.pop() {
            if !dirs.insert(dir.clone()) {
                continue;
            }
            let Some(member) = manifests.read(&dir.join(MANIFEST)) else {
                continue;
            };
            for dep in path_dependencies(&member, &dir, workspace, &config) {
                // Only under the workspace's directory, and not excluded.
                if dep.starts_with(workspace) && !excluded(workspace, &config, &dep) {
                    queue.push(dep);
                }
            }
        }
        Self { dirs }
    }

    fn contains(&self, dir: &Path) -> bool {
        self.dirs.contains(dir)
    }
}

/// The directory of each dependency `manifest` (at `dir`) has by path, in
/// every dependency table and target-specific one. One inherited with
/// `workspace = true` is the workspace's, relative to its directory.
fn path_dependencies(
    manifest: &toml::Table,
    dir: &Path,
    workspace: &Path,
    config: &toml::Table,
) -> Vec<PathBuf> {
    const TABLES: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];
    let mut tables: Vec<&toml::Table> = TABLES
        .iter()
        .filter_map(|t| manifest.get(*t)?.as_table())
        .collect();
    if let Some(targets) = manifest.get("target").and_then(|t| t.as_table()) {
        for target in targets.values().filter_map(|t| t.as_table()) {
            tables.extend(TABLES.iter().filter_map(|t| target.get(*t)?.as_table()));
        }
    }
    let inherited = config.get("dependencies").and_then(|d| d.as_table());
    let path = |dependency: &toml::Value| dependency.get("path")?.as_str().map(str::to_owned);
    let mut paths = Vec::new();
    for (name, dependency) in tables.into_iter().flatten() {
        if let Some(own) = path(dependency) {
            paths.push(plain(&dir.join(own)));
        } else if dependency.get("workspace").and_then(|w| w.as_bool()) == Some(true) {
            if let Some(shared) = inherited.and_then(|d| d.get(name)).and_then(path) {
                paths.push(plain(&workspace.join(shared)));
            }
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generate::{PlannedFile, PlannedTarget, PlannedVersion};
    use comline_codegen::Mode;

    /// A plan writing a crate at each of `crates` (relative to `dir`), with
    /// the manifest given.
    fn plan(dir: &Path, crates: &[(&str, &str)]) -> Plan {
        Plan {
            targets: crates
                .iter()
                .map(|(at, manifest)| {
                    let root = dir.join(at);
                    PlannedTarget {
                        package: dir.to_path_buf(),
                        config: dir.to_path_buf(),
                        language: "rust".into(),
                        lang_version: "1.85.0".into(),
                        mode: Mode::Lib,
                        versions: vec![PlannedVersion {
                            package_version: String::new(),
                            files: vec![PlannedFile {
                                dest: root.join(MANIFEST),
                                path: MANIFEST.into(),
                                schema: None,
                                contents: manifest.as_bytes().to_vec(),
                            }],
                            fingerprint: None,
                        }],
                        root: Some(root),
                        links: vec![],
                    }
                })
                .collect(),
            removed: vec![],
        }
    }

    const CRATE: &str = "[package]\nname = \"shared\"\n";

    fn write(dir: &Path, at: &str, text: &str) {
        std::fs::create_dir_all(dir.join(at).parent().unwrap()).unwrap();
        std::fs::write(dir.join(at), text).unwrap();
    }

    /// The warnings for a crate at `a/generated/rust` under `dir`, with
    /// `workspace` as `dir`'s `Cargo.toml`.
    fn warnings(dir: &Path, workspace: &str) -> Vec<String> {
        write(dir, MANIFEST, workspace);
        outside_members(&plan(dir, &[("a/generated/rust", CRATE)]))
    }

    #[test]
    fn a_crate_under_a_workspace_that_doesnt_list_it_is_named_with_the_fixes() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let warned = warnings(dir, "[workspace]\nmembers = [\"app\"]\n");
        assert_eq!(
            warned,
            [format!(
                "the crate at `{}` is under the Cargo workspace `{}`, which doesn't list it, so it \
                 won't build on its own: add `a/generated/rust` to that workspace's `members`, or \
                 to its `exclude`, or depend on it by path from one of its members",
                plain(&dir.join("a/generated/rust")).display(),
                dir.join(MANIFEST).display(),
            )]
        );
    }

    #[test]
    fn no_workspace_above_or_one_of_its_own_is_fine() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        assert!(outside_members(&plan(dir, &[("a/generated/rust", CRATE)])).is_empty());
        write(dir, MANIFEST, "[workspace]\n");
        let own = format!("{CRATE}\n[workspace]\n");
        assert!(outside_members(&plan(dir, &[("a/generated/rust", &own)])).is_empty());
    }

    #[test]
    fn a_members_glob_lists_it_before_its_on_disk() {
        let temp = tempfile::tempdir().unwrap();
        let listed = warnings(
            temp.path(),
            "[workspace]\nmembers = [\"*/generated/rust\"]\n",
        );
        assert!(listed.is_empty(), "{listed:?}");
    }

    #[test]
    fn an_excluded_crate_looks_further_up() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let excluded = warnings(dir, "[workspace]\nexclude = [\"a/generated\"]\n");
        assert!(excluded.is_empty(), "{excluded:?}");

        // Excluded from the inner one, so the outer one is its workspace.
        let outer = dir.join("outer");
        write(&outer, MANIFEST, "[workspace]\nmembers = [\"app\"]\n");
        write(
            &outer,
            "a/Cargo.toml",
            "[workspace]\nexclude = [\"generated\"]\n",
        );
        let warned = outside_members(&plan(&outer, &[("a/generated/rust", CRATE)]));
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains(&format!("`{}`", outer.join(MANIFEST).display())));
    }

    #[test]
    fn a_path_dependency_of_a_member_is_one() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        write(
            dir,
            "app/Cargo.toml",
            "[package]\nname = \"app\"\n\n[dependencies]\nshared = { path = \"../a/generated/rust\" }\n",
        );
        let by_path = warnings(dir, "[workspace]\nmembers = [\"app\"]\n");
        assert!(by_path.is_empty(), "{by_path:?}");

        // Inherited from the workspace, by its path, from a target table.
        write(
            dir,
            "app/Cargo.toml",
            "[package]\nname = \"app\"\n\n[target.'cfg(unix)'.dev-dependencies]\nshared = { workspace = true }\n",
        );
        let inherited = warnings(
            dir,
            "[workspace]\nmembers = [\"app\"]\n\n[workspace.dependencies]\nshared = { path = \"a/generated/rust\" }\n",
        );
        assert!(inherited.is_empty(), "{inherited:?}");

        // The workspace's own package depends on it.
        let root = warnings(
            dir,
            "[package]\nname = \"root\"\n\n[dependencies]\nshared = { path = \"a/generated/rust\" }\n\n[workspace]\n",
        );
        assert!(root.is_empty(), "{root:?}");
    }

    #[test]
    fn a_planned_crate_a_member_links_is_one_through_its_planned_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        write(
            dir,
            MANIFEST,
            "[workspace]\nmembers = [\"a/generated/rust\"]\n",
        );
        let app =
            "[package]\nname = \"app\"\n\n[dependencies]\nshared = { path = \"deps/shared\" }\n";
        let crates = [
            ("a/generated/rust", app),
            ("a/generated/rust/deps/shared", CRATE),
            ("a/generated/rust/deps/other", CRATE),
        ];
        let warned = outside_members(&plan(dir, &crates));
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0].contains("a/generated/rust/deps/other"),
            "{warned:?}"
        );
    }
}

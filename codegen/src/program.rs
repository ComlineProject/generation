//! A generator or documentation renderer outside this binary, as
//! `comline.toml` names it: the file at a path, or an installed component.

use std::fmt;
use std::path::{Path, PathBuf};

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::de::value::MapAccessDeserializer;
use serde::de::{Deserializer, MapAccess, Visitor};
use serde::Deserialize;

/// TOML: `"tools/gen.wasm"`, or `{ name = "acme/go" }` with an optional
/// `version`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Program {
    /// A `.wasm`, run sandboxed, or an executable.
    Path(PathBuf),
    /// One that `comline component add` installed.
    Installed(Installed),
}

/// An installed component, by name.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Installed {
    /// `<owner>/<name>`, like `comline/rust`.
    pub name: String,
    /// Exactly this version. Unset, the newest one installed.
    pub version: Option<String>,
}

impl Program {
    /// With a path made absolute from `dir`, the directory of the file that
    /// names it.
    pub fn from_dir(&self, dir: &Path) -> Self {
        match self {
            Program::Path(path) => Program::Path(dir.join(path)),
            installed => installed.clone(),
        }
    }

    /// As it's written in `comline.toml`.
    pub fn toml(&self) -> String {
        match self {
            Program::Path(path) => format!("\"{}\"", path.display()),
            Program::Installed(Installed { name, version }) => match version {
                Some(version) => format!("{{ name = \"{name}\", version = \"{version}\" }}"),
                None => format!("{{ name = \"{name}\" }}"),
            },
        }
    }
}

/// For a message: the path, or `acme/go 0.2.0`.
impl fmt::Display for Program {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Program::Path(path) => path.display().fmt(f),
            Program::Installed(Installed { name, version }) => match version {
                Some(version) => write!(f, "{name} {version}"),
                None => f.write_str(name),
            },
        }
    }
}

impl<'de> Deserialize<'de> for Program {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Either;

        impl<'de> Visitor<'de> for Either {
            type Value = Program;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a path, or `{ name = \"<owner>/<name>\" }` for an installed component")
            }

            fn visit_str<E>(self, path: &str) -> Result<Program, E> {
                Ok(Program::Path(path.into()))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Program, A::Error> {
                Installed::deserialize(MapAccessDeserializer::new(map)).map(Program::Installed)
            }
        }

        d.deserialize_any(Either)
    }
}

impl JsonSchema for Program {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Program".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "A program outside this binary: the path of a `.wasm` or an \
                executable, or an installed component by name.",
            "anyOf": [
                {
                    "description": "The path of a `.wasm` (run sandboxed) or of an \
                        executable, relative to `comline.toml`'s directory.",
                    "type": "string"
                },
                {
                    "type": "object",
                    "properties": {
                        "name": {
                            "description": "The name it was installed under, like \
                                `comline/rust` (`comline component list` shows them).",
                            "type": "string",
                            "pattern": "^[a-z]([a-z0-9-]*[a-z0-9])?/[a-z]([a-z0-9-]*[a-z0-9])?$"
                        },
                        "version": {
                            "description": "Exactly this version of it. Unset, the newest \
                                one installed.",
                            "type": "string"
                        }
                    },
                    "required": ["name"],
                    "additionalProperties": false
                }
            ]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct File {
        generator: Program,
    }

    fn read(value: &str) -> Result<Program, String> {
        toml::from_str::<File>(&format!("generator = {value}"))
            .map(|f| f.generator)
            .map_err(|e| e.to_string())
    }

    #[test]
    fn a_path_and_a_component_are_read_and_written_back() {
        for text in [
            "\"tools/gen.wasm\"",
            "{ name = \"acme/go\" }",
            "{ name = \"acme/go\", version = \"0.2.0\" }",
        ] {
            assert_eq!(read(text).unwrap().toml(), text);
        }
    }

    #[test]
    fn only_a_path_is_from_the_files_directory() {
        let dir = Path::new("dir");
        let path = read("\"gen.wasm\"").unwrap().from_dir(dir);
        assert_eq!(path, Program::Path(dir.join("gen.wasm")));
        let installed = read("{ name = \"acme/go\" }").unwrap();
        assert_eq!(installed.from_dir(dir), installed);
    }

    #[test]
    fn a_mistake_is_named() {
        for (text, why) in [
            ("3", "a path, or `{ name"),
            ("{ version = \"1.0.0\" }", "missing field `name`"),
            ("{ name = \"a/b\", hash = \"x\" }", "unknown field `hash`"),
        ] {
            let error = read(text).unwrap_err();
            assert!(error.contains(why), "{error}");
        }
    }
}

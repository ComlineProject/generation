//! The codegen conformance corpus.
//!
//! Each [`Fixture`] is a whole *package* — one or more schemas, as
//! `Vec<FrozenUnit>` built here rather than parsed, so the corpus pins exactly
//! what IR shape every generator must handle, independent of the parser.
//! The [`harness`] runs a generator over every fixture and compares to its
//! checked-in golden output. The generators are not here: each is a repository
//! of its own that depends on this crate and keeps its own goldens (see the
//! harness's docs), so this crate depends on core and `comline-codegen` only.
//!
//! **Why a package and not a schema.** Until this was a package, every fixture
//! had exactly one namespace, so the corpus could not express a reference that
//! crosses schemas — and that is precisely the shape that broke twice, in the
//! Rust generator and then independently in the TypeScript one, both times
//! under a green suite. A corpus that cannot state the bug cannot guard
//! against it. See Proposals → How generators are built.

pub mod harness;
pub mod wire_names;

use comline_codegen::protocol::{ConnectionSet, SetHandshake, SetMember};
use comline_codegen::validation::ValidateOnDecode;
use comline_codegen::Mode;
use comline_core::schema::ir::frozen::types::{Literal, PrimitiveType, TypeRef};
use comline_core::schema::ir::frozen::unit_items;
use comline_core::schema::ir::frozen::unit::{ConfigValue, FrozenArgument, FrozenUnit, Guarantee};

/// One package: every schema in it, and the request knobs it exists to
/// exercise.
pub struct Fixture {
    pub name: &'static str,
    /// `(namespace, units)` per schema, in the order a generator receives
    /// them.
    pub schemas: Vec<(String, Vec<FrozenUnit>)>,
    /// `Code` for most fixtures; `Lib` for the ones whose point is the
    /// package shape a generator builds (module trees, barrels, manifests).
    pub mode: Mode,
    /// Whether `std` is referenced from its own package rather than inlined.
    pub external_std: bool,
    /// Whether decoding runs the `@validators` checks.
    pub validate_on_decode: ValidateOnDecode,
    /// Whether connection protocols get async handlers and senders.
    pub async_api: bool,
    /// The package's `wire.format`; `None` is the built-in default.
    pub wire_format: Option<&'static str>,
    /// The names the package gives its dependencies, whose schemas are among
    /// `schemas`, prefixed with them.
    pub dependencies: Vec<&'static str>,
    /// Whether every dependency is linked as its own package rather than
    /// inlined.
    pub linked: bool,
    /// The package's named connection sets, as core resolves them from
    /// `@connection` and `config.idp`'s `connections`.
    pub connection_sets: Vec<ConnectionSet>,
}

impl Fixture {
    /// A single-schema `Code`-mode fixture — the common case.
    fn one(name: &'static str, namespace: &str, units: Vec<FrozenUnit>) -> Self {
        Self {
            name,
            schemas: vec![(namespace.to_string(), units)],
            mode: Mode::Code,
            external_std: false,
            validate_on_decode: ValidateOnDecode::Off,
            async_api: false,
            wire_format: None,
            dependencies: vec![],
            linked: false,
            connection_sets: vec![],
        }
    }

    /// A multi-schema fixture; `Code` mode unless [`Self::in_lib_mode`] is
    /// used.
    fn package(name: &'static str, schemas: Vec<(String, Vec<FrozenUnit>)>) -> Self {
        Self {
            name,
            schemas,
            mode: Mode::Code,
            external_std: false,
            validate_on_decode: ValidateOnDecode::Off,
            async_api: false,
            wire_format: None,
            dependencies: vec![],
            linked: false,
            connection_sets: vec![],
        }
    }

    fn in_lib_mode(mut self) -> Self {
        self.mode = Mode::Lib;
        self
    }

    fn with_external_std(mut self) -> Self {
        self.external_std = true;
        self
    }

    fn with_validate_on_decode(mut self, on_decode: ValidateOnDecode) -> Self {
        self.validate_on_decode = on_decode;
        self
    }

    fn with_async(mut self) -> Self {
        self.async_api = true;
        self
    }

    fn with_dependencies(mut self, dependencies: &[&'static str]) -> Self {
        self.dependencies = dependencies.to_vec();
        self
    }

    fn with_linked_dependencies(mut self) -> Self {
        self.linked = true;
        self
    }

    fn with_format(mut self, format: &'static str) -> Self {
        self.wire_format = Some(format);
        self
    }

    /// Puts the protocols each set names (`namespace::Protocol`) in it, on
    /// `comline.call@3` and `comline.handshake@2` with the set's format.
    fn with_sets(mut self, sets: &[(&str, &str, &[&str])]) -> Self {
        self.connection_sets = sets
            .iter()
            .map(|(name, format, members)| ConnectionSet {
                name: name.to_string(),
                format: format.to_string(),
                envelope: "comline.call@3".to_string(),
                members: members
                    .iter()
                    .map(|path| {
                        let (namespace, name) = path.rsplit_once("::").expect("a member is `namespace::Protocol`");
                        SetMember {
                            namespace: namespace.to_string(),
                            name: name.to_string(),
                            handshake: SetHandshake {
                                name: "comline.handshake@2".to_string(),
                                params: Default::default(),
                            },
                        }
                    })
                    .collect(),
            })
            .collect();
        self
    }
}

/// Every fixture, in a stable order.
pub fn corpus() -> Vec<Fixture> {
    vec![
        primitives(),
        optional_and_arrays(),
        enum_basic(),
        type_refs(),
        protocol(),
        error_shapes(),
        constant(),
        shapes(),
        // Shapes a single-schema fixture could not express at all.
        cross_schema(),
        import_alias(),
        import_glob(),
        nested_namespace(),
        external_std(),
        validators(),
        validators_on_decode(),
        // One per feature the rest don't reach - each generator's claim about
        // it is proven here (see `comline_codegen::features`).
        unions(),
        large_fixed_arrays_nested(),
        envelope_jsonrpc(),
        handshake_none(),
        envelope_call3(),
        handshake_2(),
        lockstep(),
        connections(),
        connections_async(),
        connections_jsonrpc(),
        connections_default(),
        format_json(),
        format_msgpack(),
        bounds(),
        chars(),
        // A dependency's protocols: generated as types, not on the package's
        // connection (generation#143).
        dependency_protocol(),
        dependency_and_own_protocols(),
        // A protocol in a nested schema, whose facts name its namespace the
        // way core does (the nested-namespace facts fix).
        nested_protocol(),
        // Two applications in one package, so a side can provide a subset of
        // its protocols and the Hello lists only that (generation#153).
        connections_subset(),
        // A dependency's schemas naming each other relative to the
        // dependency, as core writes them (generation#176).
        dependency_imports(),
        linked_dependency(),
        // Protocols in named connection sets: a connection per set, and none
        // for the package (generation#161).
        connection_sets(),
        connection_sets_own_wire(),
    ]
}

/// Maximums and exact lengths: on a string, a list, a list of strings, an
/// alias, and a depth limit on a type that contains itself.
fn bounds() -> Fixture {
    Fixture::one(
        "bounds",
        "conformance",
        vec![
            FrozenUnit::TypeAlias(unit_items::TypeAlias {
                docstring: None,
                parameters: vec![],
                name: "Name".to_string(),
                target: type_of("char[max 32]"),
                span: (0, 0),
            }),
            structure(
                "Customer",
                vec![
                    field("name", "Name", false),
                    field("country", "char[2]", false),
                    field("email", "char[max 254]", true),
                    field("tags", "char[max 16][max 8]", false),
                    field("scores", "u32[max 10]", false),
                ],
            ),
            FrozenUnit::Struct(unit_items::Struct {
                docstring: None,
                parameters: vec![FrozenUnit::Property { name: "max_depth".to_string(), value: ConfigValue::Integer(16) }],
                name: "Node".to_string(),
                fields: vec![field("label", "char[max 64]", false), field("children", "Node[max 4]", false)],
                span: (0, 0),
            }),
        ],
    )
}

/// A single `char`.
fn chars() -> Fixture {
    Fixture::one("chars", "conformance", vec![structure("Grade", vec![field("letter", "char", false)])])
}

// ── builders ────────────────────────────────────────────────────────────────

/// The type a schema spells `written`: a primitive name, a named type, or
/// either followed by `[]`, `[N]` or `[max N]`. `char[]` is `string`, as
/// core stores it.
fn type_of(written: &str) -> TypeRef {
    if let Some(rest) = written.strip_suffix(']') {
        let (element, size) = rest.rsplit_once('[').expect("an array type");
        let element = type_of(element);
        let (length, max) = match size.strip_prefix("max ") {
            Some(max) => (None, Some(max.parse().expect("an array maximum"))),
            None => ((!size.is_empty()).then(|| size.parse().expect("an array length")), None),
        };
        if element == TypeRef::Primitive(PrimitiveType::Char) && length.is_none() && max.is_none() {
            return TypeRef::Primitive(PrimitiveType::String);
        }
        return TypeRef::Array { element: Box::new(element), length, max };
    }
    match PrimitiveType::from_name(written) {
        Some(p) => TypeRef::Primitive(p),
        None => TypeRef::Named(written.to_string()),
    }
}

fn field(name: &str, ty: &str, optional: bool) -> FrozenUnit {
    FrozenUnit::Field(unit_items::Field {
        docstring: None,
        parameters: vec![],
        optional,
        name: name.to_string(),
        ty: type_of(ty),
        default: None,
        span: (0, 0),
    })
}

fn structure(name: &str, fields: Vec<FrozenUnit>) -> FrozenUnit {
    FrozenUnit::Struct(unit_items::Struct {
        docstring: None,
        parameters: vec![],
        name: name.to_string(),
        fields,
        span: (0, 0),
    })
}

fn variant(name: &str) -> FrozenUnit {
    FrozenUnit::EnumVariant(name.to_string(), (0, 0))
}

fn arg(name: &str, prim: PrimitiveType) -> FrozenArgument {
    FrozenArgument {
        name: name.to_string(),
        ty: TypeRef::Primitive(prim),
        span: (0, 0),
        parameters: vec![],
    }
}

fn function(
    name: &str,
    args: Vec<FrozenArgument>,
    ret: Option<&str>,
    throws: Vec<u16>,
) -> FrozenUnit {
    FrozenUnit::Function(unit_items::Function {
        docstring: String::new(),
        parameters: vec![],
        name: name.to_string(),
        arguments: args,
        _return: ret.map(type_of),
        throws,
        span: (0, 0),
    })
}

/// A local `error`, ordinal assigned by the fixture itself (mirroring what
/// `plan_error_space` would freeze from a real schema — see
/// `core::schema::ir::compiler::interpreter::incremental`).
fn error(ordinal: u16, name: &str) -> FrozenUnit {
    FrozenUnit::Error(unit_items::Error {
        docstring: None,
        parameters: vec![],
        ordinal,
        imported_from: None,
        name: name.to_string(),
        message: format!("{name} occurred"),
        fields: vec![],
        span: Some((0, 0)),
        message_span: None,
        uninterpolated: vec![],
    })
}

/// A `use` declaration as core freezes it: one leaf entry per bound name,
/// its path `::`-joined. `alias` is `Some` for `use path as Alias`; a glob is
/// the path with a trailing `::*`, which binds no name on its own.
fn import(path: &str, alias: Option<&str>) -> FrozenUnit {
    FrozenUnit::Import(unit_items::Import { path: path.to_string(), alias: alias.map(str::to_string), span: (0, 0) })
}

// ── fixtures ────────────────────────────────────────────────────────────────

fn primitives() -> Fixture {
    Fixture::one(
        "primitives",
        "conformance",
        vec![structure(
            "Scalars",
            vec![
                field("flag", "bool", false),
                field("small", "u8", false),
                field("medium", "u32", false),
                field("large", "u64", false),
                field("huge", "u128", false),
                field("signed_small", "s8", false),
                field("signed_large", "s64", false),
                field("name", "string", false),
            ],
        )],
    )
}

fn optional_and_arrays() -> Fixture {
    Fixture::one(
        "optional_and_arrays",
        "conformance",
        vec![structure(
            "Bag",
            vec![
                field("required", "string", false),
                field("maybe", "u32", true),
                field("many", "string[]", false),
                field("maybe_many", "u32[]", true),
            ],
        )],
    )
}

fn enum_basic() -> Fixture {
    Fixture::one(
        "enum_basic",
        "conformance",
        vec![FrozenUnit::Enum(unit_items::Enum {
            docstring: None,
            name: "State".to_string(),
            variants: vec![variant("Pending"), variant("Active"), variant("Closed")],
            span: (0, 0),
        })],
    )
}

fn type_refs() -> Fixture {
    Fixture::one(
        "type_refs",
        "conformance",
        vec![
            structure("Inner", vec![field("value", "s32", false)]),
            structure(
                "Outer",
                vec![
                    field("one", "Inner", false),
                    field("some", "Inner", true),
                    field("list", "Inner[]", false),
                ],
            ),
        ],
    )
}

fn protocol() -> Fixture {
    Fixture::one(
        "protocol",
        "conformance",
        vec![
            // Declared, not just named: a generator must render a reference
            // to it, and a TypeScript `Record` must shadow the global one.
            structure(
                "Record",
                vec![field("id", "s32", false), field("name", "string", false)],
            ),
            error(0, "NotFound"),
            FrozenUnit::Protocol(unit_items::Protocol {
                docstring: "Conformance protocol".to_string(),
                parameters: vec![],
                name: "Service".to_string(),
                functions: vec![
                    function(
                        "lookup",
                        vec![arg("id", PrimitiveType::S32)],
                        Some("Record"),
                        vec![0], // ordinal of `NotFound`, above
                    ),
                    function("count", vec![], Some("u64"), vec![]),
                    function(
                        "notify",
                        vec![arg("code", PrimitiveType::U16)],
                        None,
                        vec![],
                    ),
                ],
                span: (0, 0),
            }),
        ],
    )
}

/// The error-handling shapes `protocol()` cannot express: a function that
/// throws **several** errors, a protocol where **nothing** throws, and an
/// error whose `message` **interpolates a field**.
///
/// Each one pins a decision from the fault-channel work:
///
/// - `! Denied, TooLong` must produce one enum variant per declared error, in
///   *declaration* order rather than ordinal order — hence `Denied` is ordinal
///   2 and listed first.
/// - A protocol with no `!` anywhere makes even the `<Proto>Error` union
///   uninhabited, so it too becomes an `Infallible` alias rather than
///   `pub enum … {}`.
/// - `message = f"{self.limit} is the limit"` is what the generated `Display`
///   renders. `protocol()`'s errors have no fields, so without this the
///   interpolating branch of the message renderer is never exercised by the
///   corpus.
fn error_shapes() -> Fixture {
    let with_message =
        |ordinal: u16, name: &str, message: &str, fields: Vec<FrozenUnit>| FrozenUnit::Error(unit_items::Error {
            docstring: None,
            parameters: vec![],
            ordinal,
            imported_from: None,
            name: name.to_string(),
            message: message.to_string(),
            fields,
            span: Some((0, 0)),
            message_span: None,
            uninterpolated: vec![],
        });

    Fixture::one(
        "error_shapes",
        "conformance",
        vec![
            with_message(
                1,
                "TooLong",
                "{self.limit} is the limit",
                vec![field("limit", "u32", false)],
            ),
            with_message(2, "Denied", "denied", vec![]),
            FrozenUnit::Protocol(unit_items::Protocol {
                docstring: "Throws more than one error".to_string(),
                parameters: vec![],
                name: "Multi".to_string(),
                functions: vec![function(
                    "send",
                    vec![arg("body", PrimitiveType::String)],
                    Some("u64"),
                    vec![2, 1], // `! Denied, TooLong` — declaration order
                )],
                span: (0, 0),
            }),
            FrozenUnit::Protocol(unit_items::Protocol {
                docstring: "Nothing here can fail".to_string(),
                parameters: vec![],
                name: "Quiet".to_string(),
                functions: vec![
                    function("ping", vec![], Some("u64"), vec![]),
                    function("hush", vec![], None, vec![]),
                ],
                span: (0, 0),
            }),
        ],
    )
}

/// A `const` declaration.
///
/// Both goldens were **empty**, and saying so in this comment is what
/// eventually got it fixed: neither generator handled
/// `FrozenUnit::Constant`, so a schema declaring a constant produced a file
/// with nothing in it. An empty golden is indistinguishable from a correct
/// one at a glance, and a golden pins missing behaviour exactly as silently
/// as it pins present behaviour.
///
/// Closed by comline-rust#42 and comline-typescript#35, which needed
/// core#92 first: the declared type was being inferred from the literal, so
/// this fixture's `U8(Some(5))` could not be told from a `u64` in a real
/// build, and emitting it would have written `u64`.
///
/// The Rust golden also lost `use serde::{Deserialize, Serialize};` - it had
/// nothing to derive on, which was an unused import in generated code. The
/// same shape in `comline-rust`'s generated `comline_std` is what made
/// clippy fail there, and no longer does.
fn constant() -> Fixture {
    Fixture::one(
        "constant",
        "conformance",
        vec![FrozenUnit::Constant(unit_items::Constant {
            docstring: None,
            name: "MAX_RETRIES".to_string(),
            ty: TypeRef::Primitive(PrimitiveType::U8),
            value: Some(Literal::Integer(5)),
            span: (0, 0),
        })],
    )
}

/// Exact float widths and fixed arrays - both reached generators as text
/// that had lost them (`"float"`, `"T[]"`) until core froze types
/// structurally. `u8[64]` is past serde's derive limit, so Rust routes it
/// through `serde_big_array`; `u16[3][]` nests a small fixed array in a
/// dynamic one.
fn shapes() -> Fixture {
    Fixture::one(
        "shapes",
        "conformance",
        vec![
            structure(
                "Sample",
                vec![
                    field("ratio", "f32", false),
                    field("precise", "f64", false),
                    field("rgba", "u8[4]", false),
                    field("digest", "u8[64]", false),
                    field("rows", "u16[3][]", false),
                    field("maybe_rgba", "u8[4]", true),
                ],
            ),
            FrozenUnit::Constant(unit_items::Constant {
                docstring: None,
                name: "SCALE".to_string(),
                ty: TypeRef::Primitive(PrimitiveType::F32),
                value: Some(Literal::Integer(2)),
                span: (0, 0),
            }),
        ],
    )
}

// ── multi-schema fixtures ───────────────────────────────────────────────────
//
// Everything below needs more than one namespace, which is why none of it
// existed before. These are the shapes that broke in both generators.

/// A type named across schemas. The defect this pins: the reference emitted as
/// a bare name with nothing importing or qualifying it — valid syntax,
/// uncompilable output, shipped twice.
fn cross_schema() -> Fixture {
    Fixture::package(
        "cross_schema",
        vec![
            (
                "shared".to_string(),
                vec![structure("Shared", vec![field("value", "s32", false)])],
            ),
            (
                "api".to_string(),
                vec![
                    import("shared::Shared", None),
                    structure(
                        "Holder",
                        vec![
                            field("one", "Shared", false),
                            field("maybe", "Shared", true),
                            field("list", "Shared[]", false),
                        ],
                    ),
                ],
            ),
        ],
    )
}

/// `use shared::Shared as Aliased`. The name the *other* schema exports is
/// `Shared`; `Aliased` is only this schema's name for it, so a generator that
/// forgets the difference emits a path to something that doesn't exist.
fn import_alias() -> Fixture {
    Fixture::package(
        "import_alias",
        vec![
            (
                "shared".to_string(),
                vec![structure("Shared", vec![field("value", "s32", false)])],
            ),
            (
                "api".to_string(),
                vec![
                    import("shared::Shared", Some("Aliased")),
                    structure("Holder", vec![field("one", "Aliased", false)]),
                ],
            ),
        ],
    )
}

/// `use shared::*`, in the shape core actually freezes it:
/// `resolve_use_declaration` emits the `::*` marker **and** one leaf entry per
/// name the target schema declares. The marker binds nothing by itself, so a
/// generator that only saw it would have no name to resolve — this pins that
/// the leaves are what carry the binding, and that an unreferenced one
/// (`Unused`) produces no import.
fn import_glob() -> Fixture {
    Fixture::package(
        "import_glob",
        vec![
            (
                "shared".to_string(),
                vec![
                    structure("Shared", vec![field("value", "s32", false)]),
                    structure("Unused", vec![field("ignored", "bool", false)]),
                ],
            ),
            (
                "api".to_string(),
                vec![
                    import("shared::*", None),
                    import("shared::Shared", None),
                    import("shared::Unused", None),
                    structure("Holder", vec![field("one", "Shared", false)]),
                ],
            ),
        ],
    )
}

/// Nested namespaces in `lib` mode — the module tree each generator builds
/// (`pub mod` declarations for Rust, `index.ts` barrels for TypeScript), plus
/// a reference that crosses a directory boundary so the relative path between
/// two schemas is pinned too.
fn nested_namespace() -> Fixture {
    Fixture::package(
        "nested_namespace",
        vec![
            (
                "top".to_string(),
                vec![structure("Top", vec![field("value", "s32", false)])],
            ),
            (
                "group/first".to_string(),
                vec![
                    import("top::Top", None),
                    structure("First", vec![field("top", "Top", false)]),
                ],
            ),
            (
                "group/second".to_string(),
                vec![
                    import("group::first::First", None),
                    structure("Second", vec![field("first", "First", false)]),
                ],
            ),
        ],
    )
    .in_lib_mode()
}

/// `std` referenced from its own package instead of inlined: no `std/*` file
/// is emitted, the manifest declares the dependency, and the reference points
/// outside the package. The `std` schemas are built here like any other
/// fixture rather than pulled from the real standard library, so the corpus
/// stays independent of what std happens to contain.
fn external_std() -> Fixture {
    Fixture::package(
        "external_std",
        vec![
            (
                "std/http".to_string(),
                vec![structure("Request", vec![field("uri", "string", false)])],
            ),
            (
                "api".to_string(),
                vec![
                    import("std::http::Request", None),
                    structure("Call", vec![field("request", "Request", false)]),
                ],
            ),
        ],
    )
    .in_lib_mode()
    .with_external_std()
}

// ── validators ──────────────────────────────────────────────────────────────

/// Every way a check reaches a value: a field's own `@validators` (std's
/// `StringBounds`, bound through a constant, and a local validator over a
/// number), a `type` alias carrying checks into a field, an optional field,
/// an array of the alias, a struct nested in another, and a function
/// argument checked through the alias. Written as IDL rather than built by
/// hand: the condition tree and the alias annotations are core's to freeze.
const VALIDATED: &str = r#"
use std::validators::StringBounds

const MIN_HANDLE: u32 = 2

validator Range for u32 {
    min: u32 = 0
    max: u32 = 100

    validate {
        assert(value >= params.min and value <= params.max,
               f"{value.name} must be between {params.min} and {params.max}")
    }
}

@validators = [StringBounds(min_chars = MIN_HANDLE, max_chars = 8)]
type Handle = string

struct Profile {
    handle: Handle
    @validators = [Range(max = 120)]
    age: u32
    optional nickname: Handle
    friends: Handle[]
}

struct Post {
    author: Profile
    @validators = [StringBounds(min_chars = 1)]
    body: string
}

protocol Social {
    function rename(to: Handle) -> Handle;
}
"#;

fn validated_schemas() -> Vec<(String, Vec<FrozenUnit>)> {
    use comline_core::package::embedded::STD;
    use comline_core::schema::ir::compiler::interpreter::incremental::IncrementalInterpreter;
    use comline_core::schema::ir::compiler::Compile;
    let (_, std_validators) = STD
        .schemas()
        .find(|(namespace, _)| namespace.join("/") == "std/validators")
        .expect("std ships validators");
    vec![
        (
            "std/validators".to_string(),
            // Std's source is embedded as checked out; on Windows a git checkout
            // may have turned its newlines into CRLF, which the IR hash sees.
            IncrementalInterpreter::from_source(&std_validators.replace("\r\n", "\n")),
        ),
        (
            "conformance".to_string(),
            IncrementalInterpreter::from_source(VALIDATED),
        ),
    ]
}

fn validators() -> Fixture {
    Fixture::package("validators", validated_schemas())
}

/// The same package, with decoding running the checks.
fn validators_on_decode() -> Fixture {
    Fixture::package("validators_on_decode", validated_schemas())
        .with_validate_on_decode(ValidateOnDecode::Collect)
}

/// A union, as a field and through an alias. A generator either renders it
/// or refuses the schema - never something else.
fn unions() -> Fixture {
    let either = TypeRef::Union(vec![type_of("string"), type_of("u32")]);
    Fixture::one(
        "unions",
        "conformance",
        vec![
            FrozenUnit::TypeAlias(unit_items::TypeAlias {
                docstring: None,
                parameters: vec![],
                name: "Id".to_string(),
                target: either.clone(),
                span: (0, 0),
            }),
            structure(
                "Lookup",
                vec![FrozenUnit::Field(unit_items::Field {
                    docstring: None,
                    parameters: vec![],
                    optional: false,
                    name: "key".to_string(),
                    ty: either,
                    default: None,
                    span: (0, 0),
                })],
            ),
        ],
    )
}

/// A fixed array over 32 elements where it isn't a field's own,
/// non-optional type: optional, and inside another array.
fn large_fixed_arrays_nested() -> Fixture {
    Fixture::one(
        "large_fixed_arrays_nested",
        "conformance",
        vec![structure(
            "Blocks",
            vec![field("maybe", "u8[64]", true), field("many", "u8[64][]", false)],
        )],
    )
}

/// A protocol that picks JSON-RPC envelope with `@envelope`.
fn envelope_jsonrpc() -> Fixture {
    Fixture::one(
        "envelope_jsonrpc",
        "conformance",
        vec![FrozenUnit::Protocol(unit_items::Protocol {
            docstring: "Speaks JSON-RPC".to_string(),
            parameters: vec![FrozenUnit::Property {
                name: "envelope".to_string(),
                value: ConfigValue::Str("jsonrpc@1".to_string()),
            }],
            name: "Rpc".to_string(),
            functions: vec![function("ping", vec![arg("n", PrimitiveType::U32)], Some("u32"), vec![])],
            span: (0, 0),
        })],
    )
}

/// A protocol on `comline.call@3`, which calls by wire number: two functions
/// whose numbers (from the facts the harness supplies) aren't their positions.
fn envelope_call3() -> Fixture {
    Fixture::one(
        "envelope_call3",
        "conformance",
        vec![FrozenUnit::Protocol(unit_items::Protocol {
            docstring: "Calls by wire number".to_string(),
            parameters: vec![FrozenUnit::Property {
                name: "envelope".to_string(),
                value: ConfigValue::Str("comline.call@3".to_string()),
            }],
            name: "Counter".to_string(),
            functions: vec![
                function("add", vec![arg("n", PrimitiveType::U32)], Some("u32"), vec![]),
                function("reset", vec![], None, vec![]),
            ],
            span: (0, 0),
        })],
    )
}

/// `comline.handshake@2` on `comline.call@3`, in the dictionary form with a parameter,
/// and an error, which [`facts_for`] has as one the function wasn't released with.
fn handshake_2() -> Fixture {
    Fixture::one(
        "handshake_2",
        "conformance",
        vec![error(0, "Away"), FrozenUnit::Protocol(unit_items::Protocol {
            docstring: "Checks compatibility by facts".to_string(),
            parameters: vec![
                FrozenUnit::Property {
                    name: "envelope".to_string(),
                    value: ConfigValue::Str("comline.call@3".to_string()),
                },
                FrozenUnit::Property {
                    name: "handshake".to_string(),
                    value: ConfigValue::Dict(vec![
                        ("name".to_string(), ConfigValue::Str("comline.handshake@2".to_string())),
                        ("newer_consumer".to_string(), ConfigValue::Name("refuse".to_string())),
                    ]),
                },
            ],
            name: "Chat".to_string(),
            functions: vec![
                function("send", vec![arg("text", PrimitiveType::U32)], Some("u32"), vec![0]),
                function("leave", vec![], None, vec![]),
            ],
            span: (0, 0),
        })],
    )
}

/// The facts a package's history would give `schemas` (`comline_core::compat`):
/// what `comline generation` supplies for a package that needs them. Here the
/// numbers run backwards from the declaration order, so a golden shows them
/// apart from positions; the hashes are fixed stand-ins, and an identity one
/// that ends in its number. Every error a function throws is one it wasn't
/// released with, so a golden shows how those are listed. The namespaces are
/// spelled as core's are, `::`-joined (`chat::admin`), where the schemas'
/// are `/`-joined (`chat/admin`) as the CLI builds them from the paths.
pub fn facts_for(schemas: &[(String, Vec<FrozenUnit>)], wire_format: &str) -> comline_codegen::facts::PackageFacts {
    use comline_codegen::facts::{
        AddedFacts, AdditionFacts, FunctionFacts, PackageFacts, ProtocolFacts, WireEntryFacts,
    };
    let mut protocols = vec![];
    let mut wire_entries: Vec<WireEntryFacts> = vec![];
    let mut add = |kind: &str, name: &str, params: std::collections::BTreeMap<String, String>| {
        let e = comline_core::compat::wire_facts(kind, name, params);
        if !wire_entries.iter().any(|x| x.param_hash == e.param_hash) {
            wire_entries.push(WireEntryFacts { kind: e.kind, name: e.name, params: e.params, param_hash: e.param_hash });
        }
    };
    add("format", &comline_codegen::wire::canonical(wire_format), Default::default());
    let mut number = 0u16;
    for (namespace, units) in schemas {
        for unit in units {
            let FrozenUnit::Protocol(unit_items::Protocol { name, parameters, functions, .. }) = unit else { continue };
            add("envelope", &comline_codegen::connections::envelope_name(parameters), Default::default());
            let handshake = comline_codegen::connections::handshake_value(parameters);
            add("handshake", &handshake.name, handshake.wire_params());
            let functions: Vec<&unit_items::Function> = functions
                .iter()
                .filter_map(|f| match f {
                    FrozenUnit::Function(function) => Some(function),
                    _ => None,
                })
                .collect();
            let count = functions.len() as u16;
            let numbered = || functions.iter().enumerate().map(|(i, f)| (count - 1 - i as u16, *f));
            let namespace = namespace.replace('/', "::");
            let mut additions = vec![];
            for unit in units {
                let FrozenUnit::Error(unit_items::Error { ordinal, name, .. }) = unit else { continue };
                let mut throwing: Vec<u16> =
                    numbered().filter(|(_, f)| f.throws.contains(ordinal)).map(|(number, _)| number).collect();
                throwing.sort();
                if !throwing.is_empty() {
                    additions.push(AdditionFacts {
                        path: format!("{namespace}::{name}"),
                        place: format!("c3d4{ordinal:04x}").repeat(8),
                        functions: throwing,
                        added: vec![AddedFacts {
                            name: name.clone(),
                            number: u32::from(*ordinal),
                            identity: format!("e5f6{ordinal:04x}").repeat(8),
                        }],
                    });
                }
            }
            protocols.push(ProtocolFacts {
                path: format!("{namespace}::{name}"),
                namespace,
                name: name.clone(),
                line: "0.1.0".to_string(),
                number,
                identity: Some(format!("a1b2{number:04x}").repeat(8)),
                shape_hash: "5a".repeat(32),
                functions: numbered()
                    .map(|(number, f)| FunctionFacts {
                        name: f.name.clone(),
                        since: "0.1.0".to_string(),
                        number,
                        identity: Some(format!("f1e2{number:04x}").repeat(8)),
                    })
                    .collect(),
                additions,
            });
            number += 1;
        }
    }
    PackageFacts {
        id: Some("0123456789abcdef0123456789abcdef".to_string()),
        version: "0.1.0".to_string(),
        protocols,
        wire_entries,
        connection_sets: vec![],
    }
}

/// [`facts_for`] a package with these connection `sets`: beside its own, each
/// set's, with the numbers, line and protocol identities the package's history
/// gave, as core keeps them. On a wire that isn't the package's, the shape
/// hashes and the functions' identities are others, as they're of the wire too:
/// here stand-ins that end the same.
pub fn facts_with_sets(
    schemas: &[(String, Vec<FrozenUnit>)],
    wire_format: &str,
    sets: &[ConnectionSet],
) -> comline_codegen::facts::PackageFacts {
    use comline_codegen::facts::ConnectionSetFacts;
    let mut facts = facts_for(schemas, wire_format);
    for set in sets {
        let members = comline_codegen::sets::schemas_on(schemas, Default::default(), set);
        let on_wire = facts_for(&members, &set.format);
        let own_wire = !on_wire.wire_entries.iter().all(|e| facts.wire_entries.contains(e));
        let mut protocols: Vec<_> = facts
            .protocols
            .iter()
            .filter(|p| comline_codegen::sets::member(set, &p.namespace, &p.name).is_some())
            .cloned()
            .collect();
        if own_wire {
            for protocol in &mut protocols {
                protocol.shape_hash = "6b".repeat(32);
                for function in &mut protocol.functions {
                    function.identity = Some(format!("0a1b{:04x}", function.number).repeat(8));
                }
            }
        }
        facts.connection_sets.push(ConnectionSetFacts {
            name: set.name.clone(),
            protocols,
            wire_entries: on_wire.wire_entries,
        });
    }
    facts
}

/// A package that uses only a dependency's types, where the dependency also
/// declares a protocol under the defaults (`comline.call@3`, `comline.handshake@2`), as core
/// writes them into it. The package has no protocol of its own, so nothing
/// needs its facts and it has no connection: the dependency's protocol is a
/// type to generate, not something to address, check or serve.
/// (`tests/dependency_protocols.rs` checks the facts, connection and Hello
/// every generator builds from, beside the goldens.)
pub fn dependency_protocol() -> Fixture {
    let dependency = dependency_greeting(vec![
        structure("Greeting", vec![field("text", "string", false)]),
        defaulted_protocol("Foo"),
    ]);
    Fixture::package(
        "dependency_protocol",
        vec![
            dependency,
            (
                "api".to_string(),
                vec![
                    import("localdeps::greeting::Greeting", None),
                    structure("Message", vec![field("greeting", "Greeting", false)]),
                ],
            ),
        ],
    )
    .with_dependencies(&["localdeps"])
}

/// [`dependency_protocol`], with a protocol of the package's own on the
/// defaults too: the one the package's connection and facts are about.
pub fn dependency_and_own_protocols() -> Fixture {
    let mut fixture = dependency_protocol();
    fixture.name = "dependency_and_own_protocols";
    fixture.schemas[1].1.push(defaulted_protocol("Chat"));
    fixture
}

/// A package using a type of a dependency's that names another of the
/// dependency's. The dependency's schemas are in the request under its name
/// (`localdeps/geo`), but core writes the names between them relative to the
/// dependency: `geo::Point`, `package::geo::Point`, or a type named by its
/// full path with no `use`. Taken as written, each names no schema in the
/// request, and was emitted as a path to a module that doesn't exist (Rust)
/// or a bare name nothing imports (TypeScript): generation#176.
pub fn dependency_imports() -> Fixture {
    Fixture::package(
        "dependency_imports",
        vec![
            (
                "localdeps/geo".to_string(),
                vec![structure("Point", vec![field("x", "s32", false), field("y", "s32", false)])],
            ),
            (
                "localdeps/shapes".to_string(),
                vec![
                    import("geo::Point", None),
                    structure("Line", vec![field("a", "Point", false), field("b", "Point", false)]),
                ],
            ),
            (
                "localdeps/paths".to_string(),
                vec![
                    import("package::geo::Point", Some("Spot")),
                    structure(
                        "Path",
                        vec![field("start", "Spot", false), field("rest", "geo::Point[]", false)],
                    ),
                ],
            ),
            (
                "api".to_string(),
                vec![
                    import("localdeps::shapes::Line", None),
                    import("localdeps::paths::Path", None),
                    structure("Drawing", vec![field("line", "Line", false), field("path", "Path", true)]),
                ],
            ),
        ],
    )
    .with_dependencies(&["localdeps"])
}

/// [`dependency_imports`] with the dependency linked as its own package
/// rather than inlined (`dependencies = "link"`), and a type of it named by
/// its full path too. None of the dependency's schemas is emitted; each
/// reference goes into its package, where they sit at the root (`geo`, not
/// `localdeps/geo`), and the manifest depends on it.
pub fn linked_dependency() -> Fixture {
    let mut fixture = dependency_imports();
    fixture.name = "linked_dependency";
    let (_, api) = fixture.schemas.last_mut().expect("the package's own schema");
    api.push(structure("Marker", vec![field("at", "localdeps::geo::Point", false)]));
    fixture.in_lib_mode().with_linked_dependencies()
}

/// A package with no dependencies whose protocol is in a schema under a
/// folder (`src/chat/admin.ids`, namespace `chat/admin`), on the defaults
/// (`comline.call@3`, `comline.handshake@2`). Its facts spell the namespace `chat::admin`,
/// as core's do, so finding them takes comparing the two spellings.
/// (`tests/nested_protocols.rs` checks what every generator builds from.)
pub fn nested_protocol() -> Fixture {
    Fixture::package(
        "nested_protocol",
        vec![(
            "chat/admin".to_string(),
            vec![
                structure("Notice", vec![field("text", "string", false)]),
                defaulted_protocol("Admin"),
            ],
        )],
    )
}

/// Two applications in one package, each with a protocol per side, all on the
/// defaults (`comline.call@3`, `comline.handshake@2`): `Chat` and `Events` in `conformance`
/// are the public application, `Admin` and `Alerts` in `conformance/admin` the
/// private one. A server can provide `Chat` alone, or `Chat` and `Admin`, and a
/// client only `Events`, and the Hello each sends then lists just those and
/// the protocols it calls. With all four provided the Hello is the package's
/// whole one. (`tests/hello_entries.rs` checks what every generator builds
/// from; the goldens hold each generator's own output.)
fn connections_subset() -> Fixture {
    let protocol = |name: &str, provider: &str, functions: Vec<FrozenUnit>| FrozenUnit::Protocol(unit_items::Protocol {
        docstring: String::new(),
        parameters: [
            // `Server` is the default and isn't written.
            (provider != "Server")
                .then(|| FrozenUnit::Property {
                    name: "provider".to_string(),
                    value: ConfigValue::Name(provider.to_string()),
                })
                .into_iter()
                .collect::<Vec<_>>(),
            vec![
                FrozenUnit::Property {
                    name: "envelope".to_string(),
                    value: ConfigValue::Str("comline.call@3".to_string()),
                },
                FrozenUnit::Property {
                    name: "handshake".to_string(),
                    value: ConfigValue::Str("comline.handshake@2".to_string()),
                },
            ],
        ]
        .concat(),
        name: name.to_string(),
        functions,
        span: (0, 0),
    });
    Fixture::package(
        "connections_subset",
        vec![
            (
                "conformance".to_string(),
                vec![
                    protocol(
                        "Chat",
                        "Server",
                        vec![
                            function("send", vec![arg("n", PrimitiveType::U32)], Some("u32"), vec![]),
                            function("leave", vec![], None, vec![]),
                        ],
                    ),
                    protocol(
                        "Events",
                        "Client",
                        vec![function("shown", vec![arg("n", PrimitiveType::U32)], Some("bool"), vec![])],
                    ),
                ],
            ),
            (
                "conformance/admin".to_string(),
                vec![
                    protocol(
                        "Admin",
                        "Server",
                        vec![
                            function("kick", vec![arg("user", PrimitiveType::U32)], None, vec![]),
                            function("ban", vec![arg("user", PrimitiveType::U32)], None, vec![]),
                        ],
                    ),
                    protocol(
                        "Alerts",
                        "Client",
                        vec![function("raised", vec![arg("code", PrimitiveType::U32)], None, vec![])],
                    ),
                ],
            ),
        ],
    )
}

/// [`connections_subset`] with its two applications in named sets, all on the
/// package's wire: `public` has `Chat` and `Events`, `admin` has `Admin`,
/// `Alerts` and `Chat` too, which is `@connection = [admin, public]`. So a
/// connection each, `Chat` served on both, and none for the whole package.
/// (`tests/connection_sets.rs` checks what every generator builds from.)
fn connection_sets() -> Fixture {
    Fixture { name: "connection_sets", ..connections_subset() }.with_sets(&[
        (
            "admin",
            "comline.packed@1",
            &["conformance::Chat", "conformance::admin::Admin", "conformance::admin::Alerts"],
        ),
        ("public", "comline.packed@1", &["conformance::Chat", "conformance::Events"]),
    ])
}

/// [`connection_sets`] with a wire of `admin`'s own: `connections = { admin =
/// { wire = { format = "json@1" } } }`, where the package's is
/// `comline.packed@1`. `Chat`, in both, is encoded as each connection's format
/// says, so its shape hash and its functions' identities differ between them.
fn connection_sets_own_wire() -> Fixture {
    let mut fixture = Fixture { name: "connection_sets_own_wire", ..connection_sets() };
    fixture.connection_sets[0].format = "json@1".to_string();
    fixture
}

/// The dependency `localdeps`'s one schema, `greeting`.
fn dependency_greeting(units: Vec<FrozenUnit>) -> (String, Vec<FrozenUnit>) {
    ("localdeps/greeting".to_string(), units)
}

/// A protocol with the envelope and handshake core writes by default.
fn defaulted_protocol(name: &str) -> FrozenUnit {
    FrozenUnit::Protocol(unit_items::Protocol {
        docstring: String::new(),
        parameters: vec![
            FrozenUnit::Property {
                name: "envelope".to_string(),
                value: ConfigValue::Str("comline.call@3".to_string()),
            },
            FrozenUnit::Property {
                name: "handshake".to_string(),
                value: ConfigValue::Str("comline.handshake@2".to_string()),
            },
        ],
        name: name.to_string(),
        functions: vec![function("greet", vec![arg("n", PrimitiveType::U32)], Some("u32"), vec![])],
        span: (0, 0),
    })
}

/// A protocol that runs no handshake, marked `@waives` with the set core
/// freezes for it.
fn handshake_none() -> Fixture {
    Fixture::one(
        "handshake_none",
        "conformance",
        vec![FrozenUnit::Protocol(unit_items::Protocol {
            docstring: "Talks to a peer with no handshake".to_string(),
            parameters: vec![
                FrozenUnit::Property {
                    name: "handshake".to_string(),
                    value: ConfigValue::Str("none".to_string()),
                },
                FrozenUnit::Property {
                    name: "waives".to_string(),
                    value: ConfigValue::Str("the gateway predates Comline".to_string()),
                },
                FrozenUnit::GivenUp(vec![
                    Guarantee::SchemaAgreement,
                    Guarantee::WireAgreement,
                ]),
            ],
            name: "Gateway".to_string(),
            functions: vec![function("ping", vec![arg("n", PrimitiveType::U32)], Some("u32"), vec![])],
            span: (0, 0),
        })],
    )
}

/// The Protocols guide's `Mail`, on the lockstep `comline.call@1` envelope (no
/// version), which gets a `<Proto>Dispatcher` and a `<Proto>Client`: a
/// function that returns a string and throws, with a call
/// timeout, and one that returns an array.
fn lockstep() -> Fixture {
    let send_message = FrozenUnit::Function(unit_items::Function {
        docstring: String::new(),
        parameters: vec![FrozenUnit::Property { name: "timeout_ms".to_string(), value: ConfigValue::Integer(1000) }],
        name: "send_message".to_string(),
        arguments: vec![FrozenArgument {
            name: "message".to_string(),
            ty: type_of("Message"),
            span: (0, 0),
            parameters: vec![],
        }],
        _return: Some(type_of("string")),
        throws: vec![0],
        span: (0, 0),
    });
    Fixture::one(
        "lockstep",
        "conformance",
        vec![
            structure("Message", vec![field("body", "string", false)]),
            error(0, "RecipientNotFound"),
            FrozenUnit::Protocol(unit_items::Protocol {
                docstring: "Lockstep".to_string(),
                parameters: vec![FrozenUnit::Property {
                    name: "envelope".to_string(),
                    value: ConfigValue::Str("comline.call@1".to_string()),
                }],
                name: "Mail".to_string(),
                functions: vec![send_message, function("fetch_inbox", vec![], Some("Message[]"), vec![])],
                span: (0, 0),
            }),
        ],
    )
}

/// Two protocols on one connection: `Chat`, which the accepting side
/// provides over `comline.call@2`, and `Events`, which the dialling side does.
/// `connections`, with `async`: the same protocols, generated for an async
/// driver where a generator has one.
fn connections_async() -> Fixture {
    Fixture { name: "connections_async", ..connections() }.with_async()
}

/// [`connections`] over JSON-RPC: `Chat` names only its envelope and joins
/// the connection `Events` is on; `Events` qualifies its method names.
fn connections_jsonrpc() -> Fixture {
    let jsonrpc = FrozenUnit::Property { name: "envelope".to_string(), value: ConfigValue::Str("jsonrpc@1".to_string()) };
    let qualified = FrozenUnit::Property {
        name: "envelope".to_string(),
        value: ConfigValue::Dict(vec![
            ("name".to_string(), ConfigValue::Str("jsonrpc@1".to_string())),
            ("method_names".to_string(), ConfigValue::Name("qualified".to_string())),
        ]),
    };
    let mut fixture = Fixture { name: "connections_jsonrpc", ..connections() };
    for (_, units) in &mut fixture.schemas {
        for unit in units {
            if let FrozenUnit::Protocol(unit_items::Protocol { name, parameters, .. }) = unit {
                let envelope = if name == "Chat" { jsonrpc.clone() } else { qualified.clone() };
                for p in parameters.iter_mut() {
                    if matches!(p, FrozenUnit::Property { name, .. } if name == "envelope") {
                        *p = envelope.clone();
                    }
                }
            }
        }
    }
    fixture
}

fn connections() -> Fixture {
    let call2 = || FrozenUnit::Property {
        name: "envelope".to_string(),
        value: ConfigValue::Str("comline.call@2".to_string()),
    };
    Fixture::one(
        "connections",
        "conformance",
        vec![
            FrozenUnit::Protocol(unit_items::Protocol {
                docstring: "What the server provides".to_string(),
                parameters: vec![call2()],
                name: "Chat".to_string(),
                functions: vec![function("send", vec![arg("n", PrimitiveType::U32)], Some("u32"), vec![])],
                span: (0, 0),
            }),
            FrozenUnit::Protocol(unit_items::Protocol {
                docstring: "What the client provides".to_string(),
                parameters: vec![
                    FrozenUnit::Property {
                        name: "provider".to_string(),
                        value: ConfigValue::Name("Client".to_string()),
                    },
                    call2(),
                ],
                name: "Events".to_string(),
                functions: vec![
                    function("shown", vec![arg("n", PrimitiveType::U32)], Some("bool"), vec![]),
                    function("ping", vec![], None, vec![]),
                ],
                span: (0, 0),
            }),
        ],
    )
}

/// [`connections`] under the defaults core writes into a protocol, `comline.call@3`
/// and `comline.handshake@2`: the server's `Services`, the client's `ClientServices`, and
/// the handshake between them.
fn connections_default() -> Fixture {
    let defaults = || {
        vec![
            FrozenUnit::Property { name: "envelope".to_string(), value: ConfigValue::Str("comline.call@3".to_string()) },
            FrozenUnit::Property { name: "handshake".to_string(), value: ConfigValue::Str("comline.handshake@2".to_string()) },
        ]
    };
    Fixture::one(
        "connections_default",
        "conformance",
        vec![
            FrozenUnit::Protocol(unit_items::Protocol {
                docstring: "What the server provides".to_string(),
                parameters: defaults(),
                name: "Chat".to_string(),
                functions: vec![function("send", vec![arg("n", PrimitiveType::U32)], Some("u32"), vec![])],
                span: (0, 0),
            }),
            FrozenUnit::Protocol(unit_items::Protocol {
                docstring: "What the client provides".to_string(),
                parameters: [
                    vec![FrozenUnit::Property {
                        name: "provider".to_string(),
                        value: ConfigValue::Name("Client".to_string()),
                    }],
                    defaults(),
                ]
                .concat(),
                name: "Events".to_string(),
                functions: vec![
                    function("shown", vec![arg("n", PrimitiveType::U32)], Some("bool"), vec![]),
                    function("ping", vec![], None, vec![]),
                ],
                span: (0, 0),
            }),
        ],
    )
}

/// [`protocol`] under `wire.format = "json@1"`.
fn format_json() -> Fixture {
    Fixture { name: "format_json", ..protocol() }.with_format("json@1")
}

/// [`protocol`] under `wire.format = "msgpack@1"`.
fn format_msgpack() -> Fixture {
    Fixture { name: "format_msgpack", ..protocol() }.with_format("msgpack@1")
}

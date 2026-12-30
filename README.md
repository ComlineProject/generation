# Code & Library Generation

The shared, language-neutral half of Comline's code generation. **Nothing here
generates code for a package by itself**, and no language's generator lives
here: generators are their own repositories, and the `comline` CLI is what
runs them over a package.

| Crate | What it is |
|---|---|
| [`codegen/`](codegen) (`comline-codegen`) | The contract every generator is built against: the request and response types, the `Registry`, the generator protocol (`serve_stdio`), the shared checks, and `comline.toml`'s definition |
| [`components/`](components) (`comline-components`) | The store of installed generators and renderers, which the CLI and the language server share |
| [`conformance/`](conformance) (`comline-conformance`) | The fixture corpus and the harness a generator runs over it, in its own test suite |
| [`docgen/doc-markdown/`](docgen/doc-markdown), [`docgen/doc-html/`](docgen/doc-html) | The official documentation renderers behind `comline doc`. The HTML one is also released as a component: [`RELEASING.md`](RELEASING.md) |

```
comline-core ──► comline-codegen ──► comline-rust, comline-typescript, … ──► comline CLI
  (schemas → IR)   (this repository)    (IR → files, one repo per language)    (runs it all)
```

What happens in one `comline generation` run, from schemas to files on disk, is
in the docs: [How generation works](https://comlineproject.github.io/docs/guides/codegen/how-generation-works/).

## Testing a generator

Generators are tested in their own repositories, not here. To test a specific
language's generator, whether that's running its tests, generating code from a
real package with it, or building the CLI with it, see
[Testing a generator](https://comlineproject.github.io/docs/developer/extending/testing-generators/)
in the docs.

## Testing a change to this repository

A change to `comline-codegen` or the corpus shows up in the generators. Patch
them onto your checkout in the generator's workspace `Cargo.toml` (paths
relative to it):

```toml
[patch."https://github.com/ComlineProject/generation"]
comline-codegen = { path = "../../generation/codegen" }
comline-conformance = { path = "../../generation/conformance" }
```

and run [its test suite](https://comlineproject.github.io/docs/developer/extending/testing-generators/#1-its-test-suite).
Changed goldens belong in the generator's PR that pins the new revision. Here, `cargo test` covers only what needs no generator.

## Feature support

What each generator implements, and the conformance fixtures that prove it, is
in the generator's own repository, which checks it with the corpus and harness
here: `FEATURES.md` (also as `features.json`, a langsframew claims report
against specification's catalog,
[`codegen.json`](https://github.com/ComlineProject/specification/blob/main/codegen.json)) in
[`comline-rust`](https://github.com/ComlineProject/comline-rust) and
[`comline-typescript`](https://github.com/ComlineProject/comline-typescript).
See [`conformance/README.md`](conformance/README.md).

## `comline.toml`

`comline-codegen`'s `config` module is the one definition of `comline.toml`:
the CLI parses and resolves it, and [`schemas/comline-toml.json`](schemas/comline-toml.json)
is generated from it for editors (published at
`https://comlineproject.github.io/docs/schemas/comline-toml/0.x.json`). A test
fails when the committed schema drifts from the types; regenerate it with
`COMLINE_BLESS=1 cargo test -p comline-codegen --test comline_toml_schema`.

## Resource links
Rust: https://crates.io/crates/abi_stable

C / C++:
- https://crates.io/crates/cbindgen,
- https://doc.rust-lang.org/nomicon/ffi.html,
- https://rust-lang.github.io/rust-bindgen/introduction.html

C#: https://crates.io/crates/csbindgen

Lua/Luau: https://crates.io/crates/mlua

Python: https://crates.io/crates/pyo3



## License

**GNU General Public License v3.0 only** ([LICENSE](LICENSE) or
<https://www.gnu.org/licenses/gpl-3.0.html>) — the `comline-codegen` contract
and the conformance corpus link `comline-core` and are part of Comline's
GPL toolchain. Copyleft covers the generators, not the code they emit
(generated bindings link only `comline-runtime`, MPL-2.0). Contributions are
GPL-3.0-only. See [`design/licensing.md`](https://github.com/ComlineProject/docs).

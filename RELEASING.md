# Releasing the HTML renderer

A release holds the HTML documentation renderer as a WASM component,
`comline-doc-html.wasm`, which `comline` runs. Nothing else in this repository is
released: the other crates are used by their git revision.

1. Set `version` in `docgen/doc-html/Cargo.toml`, if it isn't the one to release
   yet, and run `cargo update -w`. Commit both files and merge them.
2. Tag that commit `doc-html-v<version>` and push the tag.
3. `.github/workflows/release.yml` builds and checks the archives, attests them
   and creates a **draft** release. Review it, then publish it.
4. Raise `version` to the next one right away, the same way as in step 1.

Step 4 matters because `comline` also has this renderer built in, and at equal
versions it uses the installed one. Without a new version, an installed release
would hide every later change to the built-in renderer.

The component states its version, so a tag that doesn't match
`docgen/doc-html/Cargo.toml` fails.

`Cargo.lock` is committed, so a tag always builds the same dependencies. A change
to a dependency or a `rev` in a `Cargo.toml` needs the lock file updated with it.

## What a release holds

| File | Holds |
| --- | --- |
| `comline-doc-html.json` | What this release is: the name `comline/doc-html`, version, hashes, what the renderer offers, and each archive's size and checksum. `comline component` reads it. |
| `comline-doc-html.tar.gz` | The renderer, without debug symbols, and its `component.json`. |
| `comline-doc-html-symbols.tar.gz` | The same build with its debug symbols. |
| `comline-doc-html-source.tar.xz` | The source it was built from, with every dependency. |
| `<file>.sha256` | That file's checksum: `sha256sum -c <file>.sha256`. |
| `SHA256SUMS` | Every one of these files' checksum: `sha256sum --ignore-missing -c SHA256SUMS`. |

Each archive also has a `SHA256SUMS` inside, for the files in it. A checksum shows
that a file arrived whole. The attestation shows who built it:
`gh attestation verify <file> --repo ComlineProject/generation`.

## Debugging a released renderer

The `.wasm` in the symbols archive runs in the released one's place, and its line
numbers lead into the source archive. Both have the same build id, which is how to
tell that they belong together.

To build the same file again, without a network, unpack the source archive and run
`sh build-generator.sh` in it. It needs the Rust version in `rust-toolchain.toml`,
with the `wasm32-wasip1` target.

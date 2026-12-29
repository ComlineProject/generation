//! Finds a generator telling official wire entries apart by name.
//!
//! A generator that asks whether an envelope is `jsonrpc@1` treats a declared
//! one that does the same differently, and has nothing right to do with one it
//! never heard of (comline-typescript#252). What an entry does is a fact of its
//! profile, and which entries to use is `comline_codegen::opening`'s to say.
//! Each generator tests its own sources with [`assert_unnamed`].
//!
//! This reads text, not syntax: it finds core's constants and quoted official
//! names, in code that isn't a comment or `#[cfg(test)]`. A name inside a
//! longer string (a doc the generator writes) is fine.

use std::path::Path;

use comline_core::wire::{official, WireKind};

/// Core's and `comline_codegen`'s constants for official names.
const CONSTANTS: &[&str] = &[
    "DEFAULT_ENVELOPE", "DEFAULT_FORMAT", "DEFAULT_HANDSHAKE",
    "ENVELOPE_CALL1", "ENVELOPE_CALL2", "ENVELOPE_CALL3", "ENVELOPE_JSONRPC",
    "FORMAT_JSON", "FORMAT_MSGPACK", "FORMAT_PACKED",
    "HANDSHAKE_2", "HANDSHAKE_NONE",
    "IMPLICIT_ENVELOPE", "IMPLICIT_HANDSHAKE",
];

/// Panics, listing every line, if a Rust file under `sources` names an
/// official wire entry.
pub fn assert_unnamed(sources: &Path) {
    let mut found = vec![];
    visit(sources, &mut found);
    assert!(
        found.is_empty(),
        "a generator reads what a wire entry does from its facts, and which ones to use from \
         `comline_codegen::opening`, never by name:\n{}",
        found.join("\n")
    );
}

fn visit(path: &Path, found: &mut Vec<String>) {
    if path.is_dir() {
        let entries = std::fs::read_dir(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let mut entries: Vec<_> = entries.map(|entry| entry.unwrap().path()).collect();
        entries.sort();
        entries.iter().for_each(|entry| visit(entry, found));
    } else if path.extension().is_some_and(|e| e == "rs") {
        let source = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        found.extend(named(&source).into_iter().map(|(line, text)| format!("{}:{line}: {text}", path.display())));
    }
}

/// The lines of `source` that name an official wire entry, from 1.
fn named(source: &str) -> Vec<(usize, &str)> {
    let quoted: Vec<String> = [WireKind::Format, WireKind::Envelope, WireKind::Handshake]
        .into_iter()
        .flat_map(official::names)
        .filter(|name| name.contains('@')) // not `none`
        .map(|name| format!("\"{name}\""))
        .collect();
    let mut test_item = false;
    let mut found = vec![];
    for (i, line) in source.lines().enumerate() {
        // A top-level test item ends at the first brace in the first column.
        if line.starts_with("#[cfg(test)]") {
            test_item = true;
        }
        if test_item {
            test_item = line != "}";
            continue;
        }
        if line.trim_start().starts_with("//") {
            continue;
        }
        let constant = line
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|word| CONSTANTS.contains(&word));
        if constant || quoted.iter().any(|name| line.contains(name.as_str())) {
            found.push((i + 1, line.trim()));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_in_code_is_found_and_one_in_a_comment_doc_or_test_isnt() {
        let source = r#"
// Not `ENVELOPE_JSONRPC`, nor "jsonrpc@1".
fn a(name: &str) -> bool { name == ENVELOPE_JSONRPC }
fn b(name: &str) -> bool { name == "comline.call@3" }
fn c() -> &'static str { "runs `comline.handshake@2` first" }
const HANDSHAKE_PARAMS: &str = "json";
#[cfg(test)]
mod tests {
    use annotations::HANDSHAKE_NONE;
}
fn d(name: &str) -> bool { name == facts::HANDSHAKE_2 }
"#;
        let lines: Vec<usize> = named(source).into_iter().map(|(line, _)| line).collect();
        assert_eq!(lines, [3, 4, 11]);
    }
}

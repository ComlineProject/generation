//! The official Markdown documentation renderer (core#145).
//!
//! A package's documentation model (`comline_core::doc`, as JSON) in,
//! Markdown pages out:
//!
//! - `index.md`: the package, its `//!` header and its modules;
//! - one page per module (`api.md`, `types/user.md`) with its header and every
//!   unit in it: docs, fields, arguments, and each protocol's wire summary
//!   (the rows the language server's hover shows);
//! - `changelog.md` when the model carries a changelog;
//! - `nav.yml`: a `nav` for mkdocs or zensical, listing the pages above.
//!
//! **Several versions.** `comline doc` renders each version into its own
//! folder ([`RenderOptions::version`]), then asks for the site's index
//! ([`RenderOptions::versions`]): an `index.md` listing every version, grouped
//! by release, newest first. Switching versions on a published site is left
//! to site tooling (mike, for mkdocs). A version's
//! [`RenderOptions::notes`] (what an old version's documentation lacks) open
//! its index and module pages as a quote.
//!
//! **Links.** Each unit has an anchor, its name in lowercase
//! (`<a id="order"></a>`), and a type links to its unit's anchor, on the same
//! page or another module's. A type from a dependency (or `std`) links to
//! `<base>/<module>/#<anchor>` when [`RenderOptions::links`] gives that
//! dependency a base URL, the directory-URL form mkdocs and zensical publish
//! pages at; `std` defaults to its hosted docs
//! (`STD_DOCS`).
//!
//! **Dependencies.** The model's `dependencies` hold what the package reaches
//! of each dependency, apart from its own modules: the index lists them under
//! "Dependencies" and so does `nav.yml`. One with a
//! published base URL links there; any other gets pages of its own at
//! `deps/<package>/<module>.md`, with only what the package reaches. A type
//! from a dependency the package doesn't reach that far is plain text.
//!
//! **Changelog.** A release's page shows its changes since the previous
//! release (span `release`); a dev build's shows the step from the build
//! before it and links to its changes since the last release (span
//! `since_release`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use comline_codegen::protocol::{RenderOptions, RenderRequest, SiteVersion, VersionKind};
use comline_codegen::{GeneratedFile, Registry, Renderer};
use eyre::{eyre, Result};

use comline_codegen::doc_model::*;

/// The documentation model versions this renderer reads.
pub const MODEL_VERSIONS: &[u32] = &[1];

/// This renderer, as it registers.
pub const RENDERER: Renderer = Renderer {
    id: "markdown",
    model_versions: MODEL_VERSIONS,
    version: concat!(
        env!("CARGO_PKG_VERSION"),
        "+",
        env!("COMLINE_RENDERER_HASH")
    ),
    sites: true,
    render,
};

/// Register the Markdown renderer.
pub fn register(registry: &mut Registry) {
    registry.register_renderer(RENDERER);
}

/// [`RENDERER`]'s entry point.
pub fn render(req: &RenderRequest) -> Result<Vec<GeneratedFile>> {
    if !MODEL_VERSIONS.contains(&req.model_version) {
        return Err(eyre!(
            "documentation model {} isn't one this renderer reads ({MODEL_VERSIONS:?})",
            req.model_version
        ));
    }
    if !req.options.versions.is_empty() {
        return Ok(vec![file("index.md", site_index(&req.options.versions)?)]);
    }
    render_json(&req.model, &req.options)
}

/// A multi-version site's `index.md`: every version, newest first, dev
/// builds under the release they lead to.
fn site_index(versions: &[SiteVersion]) -> Result<String> {
    let mut name = String::new();
    let mut groups: Vec<(&str, Vec<&SiteVersion>)> = vec![];
    for version in versions.iter().rev() {
        if name.is_empty() {
            let model: DocModel = serde_json::from_str(&version.model)
                .map_err(|e| eyre!("version `{}`'s model doesn't parse: {e}", version.id))?;
            name = model.package.name;
        }
        match groups
            .iter_mut()
            .find(|(release, _)| *release == version.release)
        {
            Some((_, members)) => members.push(version),
            None => groups.push((&version.release, vec![version])),
        }
    }
    let latest = latest(versions).map(|v| v.id.as_str()).unwrap_or("");
    let mut out = format!("# {name}: versions\n\n");
    if !latest.is_empty() {
        out.push_str(&format!("The latest is [{latest}]({latest}/index.md).\n\n"));
    }
    for (release, members) in groups {
        out.push_str(&format!("## {release}\n\n"));
        for version in members {
            let what = match version.kind {
                VersionKind::Release => "release",
                VersionKind::Dev => "dev build",
                VersionKind::Unreleased => "the working tree's changes since the last build",
            };
            out.push_str(&format!(
                "- [{}]({}/index.md): {what}\n",
                version.id, version.id
            ));
        }
        out.push('\n');
    }
    Ok(finish(out))
}

/// The version a site's index points at: the newest release, else the
/// newest dev build, else the unreleased state.
pub fn latest(versions: &[SiteVersion]) -> Option<&SiteVersion> {
    [
        VersionKind::Release,
        VersionKind::Dev,
        VersionKind::Unreleased,
    ]
    .into_iter()
    .find_map(|kind| versions.iter().rev().find(|v| v.kind == kind))
}

/// The pages for the model `json`.
pub fn render_json(json: &str, options: &RenderOptions) -> Result<Vec<GeneratedFile>> {
    let model: DocModel = serde_json::from_str(json)
        .map_err(|e| eyre!("the documentation model doesn't parse: {e}"))?;
    Ok(Pages {
        model: &model,
        links: &options.links,
        notes: &options.notes,
    }
    .all())
}

struct Pages<'a> {
    model: &'a DocModel,
    links: &'a BTreeMap<String, String>,
    notes: &'a [String],
}

/// A module's page, relative to the output root: `types::user` is
/// `types/user.md`.
fn page_of(module: &str) -> String {
    comline_codegen::doc_model::page_of(module, "md")
}

/// Text for one table cell: no `|` or line break of its own.
fn cell(text: &str) -> String {
    text.trim().replace('|', "\\|").replace('\n', "<br>")
}

fn annotation(a: &Annotation) -> String {
    match &a.value {
        Some(value) => format!("`@{} = {}`", a.key, value),
        None => format!("`@{}`", a.key),
    }
}

/// A table whose "Description" column is dropped when no row has anything
/// in it.
fn described_table(out: &mut String, head: [&str; 2], rows: &[(String, String, String)]) {
    if rows.iter().any(|r| !r.2.trim().is_empty()) {
        let _ = write!(
            out,
            "| {} | {} | Description |\n|---|---|---|\n",
            head[0], head[1]
        );
        for (a, b, c) in rows {
            let _ = writeln!(out, "| {a} | {b} | {c} |");
        }
    } else {
        let _ = write!(out, "| {} | {} |\n|---|---|\n", head[0], head[1]);
        for (a, b, _) in rows {
            let _ = writeln!(out, "| {a} | {b} |");
        }
    }
    out.push('\n');
}

impl Pages<'_> {
    fn all(&self) -> Vec<GeneratedFile> {
        let mut files = vec![file("index.md", self.index())];
        for module in &self.model.modules {
            files.push(file(&page_of(&module.path), self.module(module)));
        }
        for dependency in self.unlinked() {
            for module in &dependency.modules {
                let page = dependency_page(&dependency.package, &module.path, "md");
                let heading = format!("{}::{}", dependency.package, module.path);
                files.push(file(&page, self.module_page(&page, &heading, module)));
            }
        }
        if !self.model.changelog.is_empty() {
            files.push(file("changelog.md", self.changelog()));
        }
        files.push(file("nav.yml", self.nav()));
        files
    }

    /// The dependencies documented here: those `[doc] links` gives no
    /// published docs.
    fn unlinked(&self) -> impl Iterator<Item = &Dependency> {
        self.model
            .dependencies
            .iter()
            .filter(|d| dependency_link(self.links, &d.package).is_none())
    }

    /// This version's notes, as a quote; empty without any.
    fn notes(&self) -> String {
        let mut out = String::new();
        for note in self.notes {
            out.push_str(&format!("> **Note:** {}\n>\n", note.trim()));
        }
        if !out.is_empty() {
            out.truncate(out.len() - 2);
            out.push('\n');
        }
        out
    }

    fn title(&self) -> String {
        match &self.model.package.version {
            Some(version) => format!("{} {version}", self.model.package.name),
            None => self.model.package.name.clone(),
        }
    }

    fn index(&self) -> String {
        let mut out = format!("# {}\n\n", self.title());
        out.push_str(&self.notes());
        if let Some(docs) = &self.model.package.docs {
            out.push_str(&format!("{}\n\n", docs.trim()));
        }
        if !self.model.modules.is_empty() {
            out.push_str("## Modules\n\n| Module | Summary |\n|---|---|\n");
            for module in &self.model.modules {
                let text = module.docs.as_deref().map(summary).unwrap_or("");
                out.push_str(&format!(
                    "| [`{}`]({}) | {} |\n",
                    module.path,
                    page_of(&module.path),
                    cell(text)
                ));
            }
            out.push('\n');
        }
        if !self.model.dependencies.is_empty() {
            out.push_str("## Dependencies\n\nWhat this package uses of each dependency.\n\n| Dependency | Modules used |\n|---|---|\n");
            for d in &self.model.dependencies {
                let link = dependency_link(self.links, &d.package);
                let modules: Vec<String> = d
                    .modules
                    .iter()
                    .map(|m| match link {
                        Some(base) => {
                            format!("[`{}`]({})", m.path, external_url(base, &m.path, None))
                        }
                        None => format!(
                            "[`{}`]({})",
                            m.path,
                            dependency_page(&d.package, &m.path, "md")
                        ),
                    })
                    .collect();
                let package = match link {
                    Some(base) => format!(
                        "[`{}`]({}/) (published docs)",
                        d.package,
                        base.trim_end_matches('/')
                    ),
                    None => format!("`{}`", d.package),
                };
                out.push_str(&format!("| {package} | {} |\n", modules.join(", ")));
            }
            out.push('\n');
        }
        if !self.model.changelog.is_empty() {
            out.push_str("See the [changelog](changelog.md).\n");
        }
        finish(out)
    }

    fn nav(&self) -> String {
        let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
        let mut out = String::from("# The pages, as an mkdocs / zensical `nav`.\nnav:\n");
        out.push_str(&format!(
            "  - {}: index.md\n",
            quote(&self.model.package.name)
        ));
        for module in &self.model.modules {
            out.push_str(&format!(
                "  - {}: {}\n",
                quote(&module.path),
                page_of(&module.path)
            ));
        }
        if !self.model.dependencies.is_empty() {
            out.push_str("  - Dependencies:\n");
            for d in &self.model.dependencies {
                match dependency_link(self.links, &d.package) {
                    Some(base) => {
                        out.push_str(&format!(
                            "    - {}: {}\n",
                            quote(&d.package),
                            quote(&format!("{}/", base.trim_end_matches('/')))
                        ));
                    }
                    None => {
                        out.push_str(&format!("    - {}:\n", quote(&d.package)));
                        for m in &d.modules {
                            out.push_str(&format!(
                                "      - {}: {}\n",
                                quote(&m.path),
                                dependency_page(&d.package, &m.path, "md")
                            ));
                        }
                    }
                }
            }
        }
        if !self.model.changelog.is_empty() {
            out.push_str("  - Changelog: changelog.md\n");
        }
        out
    }

    fn module(&self, module: &Module) -> String {
        let page = page_of(&module.path);
        self.module_page(&page, &module.path, module)
    }

    /// A unit's type, for the module table's "Type" column: a constant's
    /// type, an alias's target.
    fn type_cell(&self, page: &str, unit: &Unit) -> Option<String> {
        match unit {
            Unit::Constant { ty, .. } => Some(self.ty(page, ty)),
            Unit::TypeAlias { target, .. } => Some(self.ty(page, target)),
            _ => None,
        }
    }

    /// A unit's value, for the module table's "Value" column: a constant's.
    fn value_cell(&self, unit: &Unit) -> Option<String> {
        match unit {
            Unit::Constant {
                value: Some(value), ..
            } => Some(format!("`{value}`")),
            _ => None,
        }
    }

    /// A module's page at `page`, headed `heading`: one of the package's,
    /// or an unlinked dependency's.
    fn module_page(&self, page: &str, heading: &str, module: &Module) -> String {
        let mut out = format!("# `{heading}`\n\n");
        out.push_str(&self.notes());
        if let Some(docs) = &module.docs {
            out.push_str(&format!("{}\n\n", docs.trim()));
        }
        let units: Vec<&Unit> = module.units.iter().filter(|u| u.name().is_some()).collect();
        if !units.is_empty() {
            // A "Type" and a "Value" column, each only when some unit has one.
            let cells: Vec<(Option<String>, Option<String>)> = units
                .iter()
                .map(|u| (self.type_cell(page, u), self.value_cell(u)))
                .collect();
            let typed = cells.iter().any(|(t, _)| t.is_some());
            let valued = cells.iter().any(|(_, v)| v.is_some());
            let mut head = String::from("| Item | Summary |");
            let mut rule = String::from("|---|---|");
            for (on, name) in [(typed, "Type"), (valued, "Value")] {
                if on {
                    head.push_str(&format!(" {name} |"));
                    rule.push_str("---|");
                }
            }
            out.push_str(&format!("{head}\n{rule}\n"));
            for (unit, (ty, value)) in units.iter().zip(&cells) {
                let name = unit.name().unwrap_or_default();
                let text = unit.docs().map(|d| summary(&d.text)).unwrap_or("");
                out.push_str(&format!(
                    "| {} [`{name}`](#{}) | {} |",
                    unit.kind(),
                    anchor(name),
                    cell(text)
                ));
                if typed {
                    out.push_str(&format!(" {} |", cell(ty.as_deref().unwrap_or(""))));
                }
                if valued {
                    out.push_str(&format!(" {} |", cell(value.as_deref().unwrap_or(""))));
                }
                out.push('\n');
            }
            out.push('\n');
        }
        for unit in units {
            self.unit(&mut out, page, unit);
        }
        finish(out)
    }

    fn unit(&self, out: &mut String, page: &str, unit: &Unit) {
        let name = unit.name().unwrap_or_default();
        let _ = write!(
            out,
            "<a id=\"{}\"></a>\n\n## {} `{name}`\n\n",
            anchor(name),
            unit.kind()
        );
        let docs = unit.docs();
        if let Some(docs) = docs {
            if !docs.text.trim().is_empty() {
                let _ = write!(out, "{}\n\n", docs.text.trim());
            }
        }
        let annotations = unit.annotations();
        if !annotations.is_empty() {
            let list: Vec<String> = annotations.iter().map(annotation).collect();
            let _ = write!(out, "Annotations: {}\n\n", list.join(", "));
        }
        match unit {
            Unit::Struct { fields, .. } => self.fields(out, page, "Field", fields, docs),
            Unit::Enum { variants, .. } => {
                out.push_str("Variants:\n\n");
                for variant in variants {
                    let _ = writeln!(out, "- `{variant}`");
                }
                out.push('\n');
            }
            Unit::Error {
                ordinal,
                message,
                fields,
                ..
            } => {
                let _ = write!(out, "Ordinal `{ordinal}`. Message: `{message}`\n\n");
                self.fields(out, page, "Field", fields, docs);
            }
            Unit::Validator {
                targets,
                params,
                asserts,
                ..
            } => {
                let targets: Vec<String> = targets.iter().map(|t| self.ty(page, t)).collect();
                let _ = write!(out, "Applies to: {}\n\n", targets.join(", "));
                self.fields(out, page, "Parameter", params, docs);
                if !asserts.is_empty() {
                    out.push_str("| Assert | Message |\n|---|---|\n");
                    for a in asserts {
                        let _ =
                            writeln!(out, "| `{}` | {} |", cell(&a.condition), cell(&a.message));
                    }
                    out.push('\n');
                }
            }
            Unit::Constant {
                name, ty, value, ..
            } => {
                let value = value
                    .as_ref()
                    .map(|v| format!(" = {v}"))
                    .unwrap_or_default();
                let _ = write!(
                    out,
                    "```comline\nconst {name}: {}{value}\n```\n\n",
                    type_text(ty)
                );
            }
            Unit::TypeAlias { target, .. } => {
                let _ = write!(out, "Alias of {}\n\n", self.ty(page, target));
            }
            Unit::Settings { values, .. } => {
                if !values.is_empty() {
                    out.push_str("| Key | Value |\n|---|---|\n");
                    for v in values {
                        let _ = writeln!(out, "| `{}` | `{}` |", cell(&v.key), cell(&v.value));
                    }
                    out.push('\n');
                }
            }
            Unit::Protocol {
                functions, wire, ..
            } => {
                for function in functions {
                    self.function(out, page, name, function);
                }
                if let Some(wire) = wire {
                    wire_summary(out, wire);
                }
            }
            Unit::Unknown => {}
        }
    }

    fn fields(
        &self,
        out: &mut String,
        page: &str,
        what: &str,
        fields: &[Field],
        parent: Option<&Doc>,
    ) {
        if fields.is_empty() {
            return;
        }
        let rows: Vec<(String, String, String)> = fields
            .iter()
            .map(|f| {
                let mut ty = self.ty(page, &f.ty);
                if f.optional {
                    ty.push_str(" (optional)");
                }
                if let Some(default) = &f.default {
                    let _ = write!(ty, " = `{default}`");
                }
                let mut text = param_doc(f.docs.as_ref(), parent, &f.name);
                for a in &f.annotations {
                    if !text.is_empty() {
                        text.push(' ');
                    }
                    text.push_str(&annotation(a));
                }
                (format!("`{}`", f.name), ty, cell(&text))
            })
            .collect();
        described_table(out, [what, "Type"], &rows);
    }

    fn function(&self, out: &mut String, page: &str, protocol: &str, f: &Function) {
        let _ = write!(
            out,
            "<a id=\"{}-{}\"></a>\n\n### function `{}`\n\n",
            anchor(protocol),
            anchor(&f.name),
            f.name
        );
        // The signature as the IDL line a schema would have. A code block
        // can't link its types; the arguments' table below does.
        let _ = write!(out, "```comline\nfunction {};\n```\n\n", signature_text(f));
        if let Some(docs) = &f.docs {
            if !docs.text.trim().is_empty() {
                let _ = write!(out, "{}\n\n", docs.text.trim());
            }
        }
        if !f.annotations.is_empty() {
            let list: Vec<String> = f.annotations.iter().map(annotation).collect();
            let _ = write!(out, "Annotations: {}\n\n", list.join(", "));
        }
        if !f.arguments.is_empty() {
            let rows: Vec<(String, String, String)> = f
                .arguments
                .iter()
                .map(|a| {
                    let text = param_doc(None, f.docs.as_ref(), &a.name);
                    (format!("`{}`", a.name), self.ty(page, &a.ty), cell(&text))
                })
                .collect();
            described_table(out, ["Argument", "Type"], &rows);
        }
    }

    /// A type as Markdown, each name linked where it can be.
    fn ty(&self, page: &str, ty: &Type) -> String {
        match ty {
            Type::Primitive { name } => format!("`{name}`"),
            Type::Unit => "`()`".to_string(),
            Type::Named { name, target } => {
                match target.as_ref().and_then(|t| self.link(page, t)) {
                    Some(url) => format!("[`{name}`]({url})"),
                    None => format!("`{name}`"),
                }
            }
            Type::Array {
                element,
                length,
                max,
            } => array_type(&self.ty(page, element), &array_suffix(*length, *max)),
            Type::Union { members } => {
                let members: Vec<String> = members.iter().map(|m| self.ty(page, m)).collect();
                format!("union({})", members.join(" "))
            }
        }
    }

    fn link(&self, page: &str, target: &UnitRef) -> Option<String> {
        if target.package == self.model.package.name {
            let to = page_of(&target.schema);
            let to = if to == page {
                String::new()
            } else {
                relative(page, &to)
            };
            return Some(format!("{to}#{}", anchor(&target.name)));
        }
        if let Some(base) = dependency_link(self.links, &target.package) {
            return Some(external_url(base, &target.schema, Some(&target.name)));
        }
        // An unlinked dependency's page, when the package reaches the unit.
        let documented = self.model.dependencies.iter().any(|d| {
            d.package == target.package
                && d.modules.iter().any(|m| {
                    m.path == target.schema
                        && m.units
                            .iter()
                            .any(|u| u.name() == Some(target.name.as_str()))
                })
        });
        if !documented {
            return None;
        }
        let to = dependency_page(&target.package, &target.schema, "md");
        let to = if to == page {
            String::new()
        } else {
            relative(page, &to)
        };
        Some(format!("{to}#{}", anchor(&target.name)))
    }

    /// A release's changes since the previous release, or a dev build's
    /// step from the build before it, with a link to everything since the
    /// last release.
    fn changelog(&self) -> String {
        let mut out = String::from("# Changelog\n\n");
        let since = self.model.since_release();
        for log in self.model.shown_changelogs() {
            let _ = write!(out, "## {} to {}\n\n", log.from, log.to);
            for range in &since {
                let _ = write!(
                    out,
                    "Everything since the last release: [{0} to {1}](#since-{2}).\n\n",
                    range.from,
                    range.to,
                    anchor(&range.from)
                );
            }
            self.changes(&mut out, log, "###");
        }
        for range in since {
            let _ = write!(
                out,
                "<a id=\"since-{}\"></a>\n\n## Since the last release: {} to {}\n\n",
                anchor(&range.from),
                range.from,
                range.to
            );
            self.changes(&mut out, range, "###");
        }
        finish(out)
    }

    fn changes(&self, out: &mut String, log: &Changelog, heading: &str) {
        if log.is_empty() {
            out.push_str("No changes.\n\n");
            return;
        }
        let entries = entries(log);
        for (title, severity) in [
            ("Breaking", "major"),
            ("Added", "minor"),
            ("Changed", "patch"),
        ] {
            let list: Vec<&Entry> = entries.iter().filter(|e| e.severity == severity).collect();
            if list.is_empty() {
                continue;
            }
            let _ = write!(out, "{heading} {title}\n\n");
            for e in list {
                entry(out, e, unit_target(self.model, e, "md").as_deref());
            }
        }
    }
}

/// The protocol's wire summary: the same rows as the language server's hover
/// (`protocol_summary.rs`) and `comline inspect`.
fn wire_summary(out: &mut String, p: &ProtocolSummary) {
    out.push_str("**On the wire**\n\n| | | from |\n|---|---|---|\n");
    for row in p.choices() {
        let mut value = format!("`{}`", row.value);
        if !row.params.is_empty() {
            let params: Vec<String> = row
                .params
                .iter()
                .map(|(k, v)| format!("{k} = {v}"))
                .collect();
            let _ = write!(value, " ({})", params.join(", "));
        }
        let from = match &row.source {
            ChoiceSource::Annotation(key) => format!("`@{key}`"),
            ChoiceSource::PackageDefault(key) => format!("config.idp `{key}`"),
            ChoiceSource::CoreDefault => "core's default".to_string(),
            ChoiceSource::Envelope => "JSON-RPC's format".to_string(),
            ChoiceSource::Other(other) => other.clone(),
        };
        let _ = writeln!(out, "| {} | {} | {from} |", row.key, cell(&value));
    }

    out.push_str("\n**Guarantees**\n\n| guarantee | | why | accepted |\n|---|---|---|---|\n");
    for row in p.guarantee_rows() {
        let state = if row.held { "held" } else { "**given up**" };
        let accepted = match row.accepted {
            Accepted::ByEachConsumer => "by each consumer".to_string(),
            Accepted::By(by) => format!("by {by}"),
            Accepted::NotAccepted => "**not accepted**".to_string(),
            Accepted::None => String::new(),
        };
        let _ = writeln!(
            out,
            "| {} | {state} | {} | {accepted} |",
            row.guarantee,
            cell(&row.causes)
        );
    }
    if let Some(reason) = p.unverified_reason() {
        let _ = writeln!(out, "\n`@unverified`: \"{reason}\"");
    }
    out.push('\n');
}

/// One changelog entry: a heading line with its severity and title (the
/// subject linked to `href`), then its old and new IDL lines as a `diff`
/// block, or a sentence.
fn entry(out: &mut String, e: &Entry, href: Option<&str>) {
    let _ = write!(out, "#### {} · ", e.severity.to_uppercase());
    if e.subject.is_empty() {
        out.push_str(&e.title());
    } else {
        match href {
            Some(href) => {
                let _ = write!(out, "[`{}`]({href})", e.subject);
            }
            None => {
                let _ = write!(out, "`{}`", e.subject);
            }
        }
        let _ = write!(out, ": {}", e.what);
    }
    out.push_str("\n\n");
    if e.old.is_some() || e.new.is_some() {
        out.push_str("```diff\n");
        if let Some(old) = &e.old {
            let _ = writeln!(out, "-{old}");
        }
        if let Some(new) = &e.new {
            let _ = writeln!(out, "+{new}");
        }
        out.push_str("```\n\n");
    } else if let Some(sentence) = &e.sentence {
        let _ = write!(out, "{sentence}\n\n");
    }
}

fn file(path: &str, contents: String) -> GeneratedFile {
    GeneratedFile {
        path: PathBuf::from(path),
        contents,
    }
}

/// One trailing newline.
fn finish(mut out: String) -> String {
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

/// An array type in Markdown: one code span when the element is one
/// (`` `char[max 64]` ``), since two touching spans (`` `char``[max 64]` ``)
/// read as a single span holding the backticks. A linked element or a union
/// keeps the suffix as its own span.
fn array_type(element: &str, suffix: &str) -> String {
    match element.strip_suffix('`') {
        Some(open) => format!("{open}{suffix}`"),
        None => format!("{element}`{suffix}`"),
    }
}

#[cfg(test)]
mod array_type_tests {
    use super::array_type;

    #[test]
    fn a_code_span_element_and_its_suffix_are_one_span() {
        assert_eq!(array_type("`char`", "[max 8192]"), "`char[max 8192]`");
        assert_eq!(
            array_type(&array_type("`u8`", "[4]"), "[max 10]"),
            "`u8[4][max 10]`"
        );
        assert_eq!(array_type("[`Item`](#item)", "[]"), "[`Item`](#item)`[]`");
        assert_eq!(
            array_type("union(`u8` `char`)", "[]"),
            "union(`u8` `char`)`[]`"
        );
    }
}

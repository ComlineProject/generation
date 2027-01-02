//! The official HTML documentation renderer (generation#97, after core#145).
//!
//! A package's documentation model (`comline_core::doc`, as JSON) in, a
//! self-contained static site out, with the same content as the Markdown
//! renderer:
//!
//! - `index.html`: the package, its `//!` header and its modules;
//! - one page per module (`api.html`, `types/user.html`) with its header and
//!   every unit in it: docs, fields, arguments, function signatures, and each
//!   protocol's wire summary (the rows the language server's hover shows);
//! - `changelog.html` when the model carries a changelog;
//! - `style.css`: the fixed theme, light and dark from `prefers-color-scheme`
//!   unless the header's toggle picks one (kept in `localStorage`, applied
//!   before first paint by an inline script in `<head>`);
//! - `search.js`: the search index, inlined as data, and the search box's
//!   script. Inlined because a browser blocks `fetch` under `file://`.
//!
//! Nothing loads from the network, and every link is relative, so
//! `index.html` opens straight from disk or from any static host.
//!
//! **Several versions** (generation#101). With [`RenderOptions::version`]
//! set, the pages are one version's folder of a site: the header carries a
//! version picker and a link to the site's comparison page, both fed by
//! `../versions.js`, so a version's pages don't change when versions are
//! added and `comline doc` can keep them. [`RenderOptions::notes`] open every
//! page. The site's index render ([`RenderOptions::versions`]) writes the
//! root: `index.html` (pointing at the latest version), `versions.js` (the
//! version list, each version's pages and anchors, and the picker's script),
//! and `compare.html` with `compare.js`: choose two versions for what changed
//! between them, more for a grid of every unit and member per version. The
//! change labels come from each version's changelog, computed by core from
//! the version before it; the page only collects the steps between the two
//! chosen versions and never judges a change itself.
//!
//! **Links.** Each unit's section has an anchor, its name in lowercase
//! (`id="order"`), and a type links to its unit's anchor, on the same page or
//! another module's. A type from a dependency (or `std`) links to
//! `<base>/<module>/#<anchor>` when [`RenderOptions::links`] gives that
//! dependency a base URL; `std` defaults to its hosted docs
//! (`STD_DOCS`).
//!
//! **Dependencies.** The model's `dependencies` hold what the package reaches
//! of each dependency, apart from its own modules: the index lists them under
//! "Dependencies", and so does the sidebar, collapsed. One with a
//! published base URL links there; any other gets pages of its own at
//! `deps/<package>/<module>.html`, with only what the package reaches. A type
//! from a dependency the package doesn't reach that far is plain text.
//!
//! **Changelog.** A release's page shows its changes since the previous
//! release (span `release`); a dev build's shows the step from the build
//! before it and links to its changes since the last release (span
//! `since_release`).
//!
//! Doc text is Markdown, rendered with `pulldown-cmark`; raw HTML in it is
//! escaped, not passed through. Everything else is escaped.

//
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

//
use comline_codegen::doc_model::*;
use comline_codegen::protocol::{RenderOptions, RenderRequest, SiteVersion, VersionKind};
use comline_codegen::{GeneratedFile, Registry, Renderer};
use eyre::{eyre, Result};


/// The documentation model versions this renderer reads.
pub const MODEL_VERSIONS: &[u32] = &[1];

/// This renderer, as it registers.
pub const RENDERER: Renderer =
    Renderer { id: "html", model_versions: MODEL_VERSIONS, version: concat!(env!("CARGO_PKG_VERSION"), "+", env!("COMLINE_RENDERER_HASH")), sites: true, render };

const STYLE: &str = include_str!("../assets/style.css");
const SEARCH: &str = include_str!("../assets/search.js");
const PICKER: &str = include_str!("../assets/picker.js");
const COMPARE: &str = include_str!("../assets/compare.js");
const THEME: &str = include_str!("../assets/theme.js");

/// In `<head>`: the saved theme choice, applied before the page paints. The
/// choice comes from `?theme=` on the address (carried by internal links, and
/// stripped here), else the `comline-doc-theme=` token in `window.name`
/// (which follows a tab from page to page even where `file://` pages each get
/// their own `localStorage`), else `localStorage`; whichever it came from is
/// then saved to the other two. `auto` sets no `data-theme`, so the
/// stylesheet's `prefers-color-scheme` rule decides. Every storage is tried,
/// never trusted: any may be blocked.
const THEME_EARLY: &str = "<script>(function(){var K=\"comline-doc-theme\",t=null,\
v=function(x){return x===\"auto\"||x===\"light\"||x===\"dark\"?x:null};\
try{var u=new URL(location.href);t=v(u.searchParams.get(\"theme\"));\
if(u.searchParams.has(\"theme\")){u.searchParams.delete(\"theme\");history.replaceState(history.state,\"\",u.pathname+u.search+u.hash)}}catch(e){}\
if(!t)try{var m=new RegExp(\"(?:^|;)\"+K+\"=(auto|light|dark)(?=;|$)\").exec(window.name);t=m&&m[1]}catch(e){}\
if(!t)try{t=v(localStorage.getItem(K))}catch(e){}\
try{if(t===\"light\"||t===\"dark\")document.documentElement.setAttribute(\"data-theme\",t);\
else document.documentElement.removeAttribute(\"data-theme\")}catch(e){}\
if(t){try{window.name=window.name.split(\";\").filter(function(p){return p&&p.indexOf(K+\"=\")!==0}).concat(K+\"=\"+t).join(\";\")}catch(e){}\
try{if(t===\"auto\")localStorage.removeItem(K);else localStorage.setItem(K,t)}catch(e){}}})()</script>\n";

/// The header's theme button: hidden until its script runs.
const THEME_BUTTON: &str = "<button type=\"button\" class=\"theme\" id=\"theme-toggle\" \
aria-label=\"Theme: auto. Switch to light\" hidden>\u{25D0} Auto</button>\n";

/// The theme button's script, inline at the end of `<body>`.
fn theme_script() -> String {
    format!("<script>\n{THEME}</script>\n")
}

/// Register the HTML renderer.
pub fn register(registry: &mut Registry) {
    registry.register_renderer(RENDERER);
}

/// Register the HTML renderer as the component `comline/doc-html`, which
/// states the version it's released as: the crate's alone. A component is
/// known by its file's hash, so it needs no content hash in its version.
pub fn register_component(registry: &mut Registry) {
    registry.register_renderer(Renderer { version: env!("CARGO_PKG_VERSION"), ..RENDERER });
}

/// [`RENDERER`]'s entry point.
pub fn render(req: &RenderRequest) -> Result<Vec<GeneratedFile>> {
    if !MODEL_VERSIONS.contains(&req.model_version) {
        return Err(eyre!("documentation model {} isn't one this renderer reads ({MODEL_VERSIONS:?})", req.model_version));
    }
    if !req.options.versions.is_empty() {
        return site_index(&req.options.versions, &req.options.links);
    }
    render_json(&req.model, &req.options)
}

/// The site for the model `json`.
pub fn render_json(json: &str, options: &RenderOptions) -> Result<Vec<GeneratedFile>> {
    let model: DocModel = serde_json::from_str(json).map_err(|e| eyre!("the documentation model doesn't parse: {e}"))?;
    Ok(Site { model: &model, links: &options.links, version: options.version.as_deref(), notes: &options.notes }.all())
}

struct Site<'a> {
    model: &'a DocModel,
    links: &'a BTreeMap<String, String>,
    /// The version folder this site is, in a multi-version site.
    version: Option<&'a str>,
    notes: &'a [String],
}

fn page_of(module: &str) -> String {
    comline_codegen::doc_model::page_of(module, "html")
}

/// `text`, escaped for HTML text and attribute values.
fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn code(text: &str) -> String {
    format!("<code>{}</code>", esc(text))
}

/// Doc text (Markdown) as HTML. Raw HTML in it is shown as text.
fn markdown(text: &str) -> String {
    use pulldown_cmark::{Event, Options, Parser};
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let events = Parser::new_ext(text.trim(), options).map(|event| match event {
        Event::Html(html) | Event::InlineHtml(html) => Event::Text(html),
        other => other,
    });
    let mut out = String::new();
    pulldown_cmark::html::push_html(&mut out, events);
    out
}

/// Doc text kept to one line, for a table cell: inline Markdown only.
fn markdown_inline(text: &str) -> String {
    let html = markdown(text);
    let trimmed = html.trim_end();
    match trimmed.strip_prefix("<p>").and_then(|t| t.strip_suffix("</p>")) {
        Some(inner) if !inner.contains("<p>") => inner.to_string(),
        _ => trimmed.to_string(),
    }
}

fn annotation(a: &Annotation) -> String {
    match &a.value {
        Some(value) => code(&format!("@{} = {}", a.key, value)),
        None => code(&format!("@{}", a.key)),
    }
}

/// A table: a header row and body rows of ready HTML cells, in a wrapper
/// that scrolls sideways on its own, never the page.
fn table(out: &mut String, head: &[&str], rows: &[Vec<String>]) {
    out.push_str("<div class=\"table\"><table>\n<thead><tr>");
    for h in head {
        let _ = write!(out, "<th>{h}</th>");
    }
    out.push_str("</tr></thead>\n<tbody>\n");
    for row in rows {
        out.push_str("<tr>");
        for c in row {
            let _ = write!(out, "<td>{c}</td>");
        }
        out.push_str("</tr>\n");
    }
    out.push_str("</tbody>\n</table></div>\n");
}

/// A table whose last column, "Description", is dropped when no row has
/// anything in it (each row's last cell is its description).
fn described_table(out: &mut String, head: &[&str], mut rows: Vec<Vec<String>>) {
    let described = rows.iter().any(|r| r.last().is_some_and(|c| !c.trim().is_empty()));
    let mut head = head.to_vec();
    if described {
        head.push("Description");
    } else {
        for row in &mut rows {
            row.pop();
        }
    }
    table(out, &head, &rows);
}

/// A page's `<title>`: `<page> - package <name> - Comline` (a module's page is
/// `Schema <module>`), or
/// `package <name> - Comline` for a package's overview; no version.
fn page_title(page: &str, package: &str) -> String {
    if page.is_empty() {
        format!("package {package} - Comline")
    } else {
        format!("{page} - package {package} - Comline")
    }
}

impl Site<'_> {
    fn all(&self) -> Vec<GeneratedFile> {
        let mut files = vec![file("index.html", self.index())];
        for module in &self.model.modules {
            files.push(file(&page_of(&module.path), self.module(module)));
        }
        for dependency in self.unlinked() {
            for module in &dependency.modules {
                let page = dependency_page(&dependency.package, &module.path, "html");
                let heading = format!("{}::{}", dependency.package, module.path);
                let title = page_title(&format!("Schema {}", module.path), &dependency.package);
                files.push(file(&page, self.module_page(&page, &heading, &title, module)));
            }
        }
        if !self.model.changelog.is_empty() {
            files.push(file("changelog.html", self.changelog()));
        }
        files.push(file("style.css", STYLE.to_string()));
        files.push(file("search.js", self.search()));
        files
    }

    fn title(&self) -> String {
        match &self.model.package.version {
            Some(version) => format!("{} {version}", self.model.package.name),
            None => self.model.package.name.clone(),
        }
    }

    /// The dependencies documented on the site: those `[doc] links` gives
    /// no published docs.
    fn unlinked(&self) -> impl Iterator<Item = &Dependency> {
        self.model.dependencies.iter().filter(|d| dependency_link(self.links, &d.package).is_none())
    }

    fn units(module: &Module) -> impl Iterator<Item = &Unit> {
        module.units.iter().filter(|u| u.name().is_some())
    }

    /// A whole page: `page` is its path from the root.
    fn page(&self, page: &str, title: &str, body: &str) -> String {
        let root = relative(page, "x");
        let root = &root[..root.len() - 1];
        let mut out = String::new();
        let body_attrs = match self.version {
            Some(version) => format!(" data-page=\"{}\" data-version=\"{}\"", esc(page), esc(version)),
            None => String::new(),
        };
        let picker = match self.version {
            Some(version) => format!(
                "<form class=\"picker\" id=\"version-form\">\n<label for=\"version-picker\">Version</label>\n\
                 <select id=\"version-picker\"><option value=\"{v}\" selected>{v}</option></select>\n\
                 <button type=\"submit\">Go</button>\n<a href=\"{root}../compare.html\">Compare</a>\n</form>\n",
                v = esc(version)
            ),
            None => String::new(),
        };
        let _ = write!(
            out,
            "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
             <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
             <title>{}</title>\n{THEME_EARLY}<link rel=\"stylesheet\" href=\"{root}style.css\">\n</head>\n<body{body_attrs}>\n\
             <header class=\"top\">\n<a class=\"brand\" href=\"{root}index.html\">{}</a>\n{picker}\
             <div class=\"search\" role=\"search\">\n<input id=\"search\" type=\"search\" placeholder=\"Search (press /)\" \
             aria-label=\"Search the documentation\" autocomplete=\"off\" spellcheck=\"false\">\n\
             <ul id=\"results\" class=\"results\" hidden></ul>\n</div>\n{THEME_BUTTON}</header>\n<div class=\"layout\">\n",
            esc(title),
            esc(&self.model.package.name),
        );
        self.sidebar(&mut out, page);
        let mut notes = String::new();
        for note in self.notes {
            let _ = writeln!(notes, "<p class=\"note\" role=\"note\">{}</p>", esc(note.trim()));
        }
        if self.version.is_some() && page == "index.html" {
            notes.push_str("<p class=\"note\" id=\"version-note\" role=\"status\" hidden></p>\n");
        }
        let versions = match self.version {
            Some(_) => format!("<script src=\"{root}../versions.js\"></script>\n"),
            None => String::new(),
        };
        let _ = write!(
            out,
            "<main>\n{notes}{body}</main>\n</div>\n{versions}<script src=\"{root}search.js\"></script>\n{}</body>\n</html>\n",
            theme_script()
        );
        out
    }

    fn sidebar(&self, out: &mut String, page: &str) {
        out.push_str("<nav class=\"sidebar\" aria-label=\"Modules\">\n<ul>\n");
        let here = |to: &str| if to == page { " aria-current=\"page\"" } else { "" };
        let _ = writeln!(out, "<li><a href=\"{}\"{}>Overview</a></li>", relative(page, "index.html"), here("index.html"));
        for module in &self.model.modules {
            let to = page_of(&module.path);
            Self::sidebar_module(out, &module.path, &relative(page, &to), to == page, module, |name| {
                format!("{}#{}", relative(page, &to), anchor(name))
            });
        }
        if !self.model.dependencies.is_empty() {
            // Open by default; each package inside stays collapsed unless
            // this page is one of theirs.
            out.push_str("<li class=\"dependencies\"><details open><summary>Dependencies</summary>\n<ul>\n");
            for dependency in &self.model.dependencies {
                let package = &dependency.package;
                match dependency_link(self.links, package) {
                    Some(base) => {
                        let _ = write!(
                            out,
                            "<li><details><summary><a href=\"{}\" rel=\"external\">{}</a> <span class=\"external\" aria-label=\"published docs\">\u{2197}</span></summary>\n<ul>\n",
                            esc(&format!("{}/", base.trim_end_matches('/'))),
                            code(package)
                        );
                        for module in &dependency.modules {
                            let href = external_url(base, &module.path, None);
                            Self::sidebar_module(out, &module.path, &href, false, module, |name| {
                                external_url(base, &module.path, Some(name))
                            });
                        }
                    }
                    None => {
                        let open = if page.starts_with(&format!("deps/{package}/")) { " open" } else { "" };
                        let _ = write!(out, "<li><details{open}><summary>{}</summary>\n<ul>\n", code(package));
                        for module in &dependency.modules {
                            let to = dependency_page(package, &module.path, "html");
                            Self::sidebar_module(out, &module.path, &relative(page, &to), to == page, module, |name| {
                                format!("{}#{}", relative(page, &to), anchor(name))
                            });
                        }
                    }
                }
                out.push_str("</ul></details></li>\n");
            }
            out.push_str("</ul></details></li>\n");
        }
        if !self.model.changelog.is_empty() {
            let _ = writeln!(
                out,
                "<li><a href=\"{}\"{}>Changelog</a></li>",
                relative(page, "changelog.html"),
                here("changelog.html")
            );
        }
        out.push_str("</ul>\n</nav>\n");
    }

    /// One module in the sidebar, open when it's the page shown: its
    /// summary links to `href`, each unit to `unit_href(name)`.
    fn sidebar_module(
        out: &mut String,
        path: &str,
        href: &str,
        current: bool,
        module: &Module,
        unit_href: impl Fn(&str) -> String,
    ) {
        let (open, here) = if current { (" open", " aria-current=\"page\"") } else { ("", "") };
        let _ = write!(
            out,
            "<li><details{open}><summary><a href=\"{}\"{here}>{}</a></summary>\n<ul>\n",
            esc(href),
            code(path)
        );
        for unit in Self::units(module) {
            let name = unit.name().unwrap_or_default();
            let _ = writeln!(
                out,
                "<li><a href=\"{}\"><span class=\"kind\">{}</span> {}</a></li>",
                esc(&unit_href(name)),
                unit.kind(),
                esc(name)
            );
        }
        out.push_str("</ul></details></li>\n");
    }

    fn index(&self) -> String {
        let mut body = format!("<h1>{}</h1>\n", esc(&self.title()));
        if let Some(docs) = &self.model.package.docs {
            body.push_str(&markdown(docs));
        }
        if !self.model.modules.is_empty() {
            body.push_str("<h2>Modules</h2>\n");
            let rows: Vec<Vec<String>> = self
                .model
                .modules
                .iter()
                .map(|m| {
                    let text = m.docs.as_deref().map(summary).unwrap_or("");
                    vec![format!("<a href=\"{}\">{}</a>", page_of(&m.path), code(&m.path)), markdown_inline(text)]
                })
                .collect();
            table(&mut body, &["Module", "Summary"], &rows);
        }
        if !self.model.dependencies.is_empty() {
            body.push_str("<h2>Dependencies</h2>\n<p>What this package uses of each dependency.</p>\n");
            let rows: Vec<Vec<String>> = self
                .model
                .dependencies
                .iter()
                .map(|d| {
                    let link = dependency_link(self.links, &d.package);
                    let modules: Vec<String> = d
                        .modules
                        .iter()
                        .map(|m| {
                            let href = match link {
                                Some(base) => external_url(base, &m.path, None),
                                None => dependency_page(&d.package, &m.path, "html"),
                            };
                            format!("<a href=\"{}\">{}</a>", esc(&href), code(&m.path))
                        })
                        .collect();
                    let package = match link {
                        Some(base) => format!(
                            "<a href=\"{}\" rel=\"external\">{}</a> (published docs)",
                            esc(&format!("{}/", base.trim_end_matches('/'))),
                            code(&d.package)
                        ),
                        None => code(&d.package),
                    };
                    vec![package, modules.join(", ")]
                })
                .collect();
            table(&mut body, &["Dependency", "Modules used"], &rows);
        }
        if !self.model.changelog.is_empty() {
            body.push_str("<p>See the <a href=\"changelog.html\">changelog</a>.</p>\n");
        }
        self.page("index.html", &page_title("", &self.model.package.name), &body)
    }

    fn module(&self, module: &Module) -> String {
        let page = page_of(&module.path);
        let title = page_title(&format!("Schema {}", module.path), &self.model.package.name);
        self.module_page(&page, &module.path, &title, module)
    }

    /// A module's page at `page`, headed `heading`: one of the package's,
    /// or an unlinked dependency's.
    fn module_page(&self, page: &str, heading: &str, title: &str, module: &Module) -> String {
        let mut body = format!("<h1>{}</h1>\n", code(heading));
        if let Some(docs) = &module.docs {
            body.push_str(&markdown(docs));
        }
        // A "Type" and a "Value" column, each only when some unit has one.
        let cells: Vec<(Option<String>, Option<String>)> =
            Self::units(module).map(|u| (self.type_cell(page, u), self.value_cell(u))).collect();
        let typed = cells.iter().any(|(t, _)| t.is_some());
        let valued = cells.iter().any(|(_, v)| v.is_some());
        let rows: Vec<Vec<String>> = Self::units(module)
            .zip(&cells)
            .map(|(unit, (ty, value))| {
                let name = unit.name().unwrap_or_default();
                let text = unit.docs().map(|d| summary(&d.text)).unwrap_or("");
                let mut row = vec![
                    format!("{} <a href=\"#{}\">{}</a>", unit.kind(), esc(&anchor(name)), code(name)),
                    markdown_inline(text),
                ];
                if typed {
                    row.push(ty.clone().unwrap_or_default());
                }
                if valued {
                    row.push(value.clone().unwrap_or_default());
                }
                row
            })
            .collect();
        if !rows.is_empty() {
            let mut head = vec!["Item", "Summary"];
            if typed {
                head.push("Type");
            }
            if valued {
                head.push("Value");
            }
            table(&mut body, &head, &rows);
        }
        for unit in Self::units(module) {
            self.unit(&mut body, page, unit);
        }
        self.page(page, title, &body)
    }

    fn unit(&self, out: &mut String, page: &str, unit: &Unit) {
        let name = unit.name().unwrap_or_default();
        let id = esc(&anchor(name));
        let _ = write!(
            out,
            "<section class=\"unit\" id=\"{id}\">\n<h2><a class=\"self\" href=\"#{id}\">{} {}</a></h2>\n",
            unit.kind(),
            code(name)
        );
        let docs = unit.docs();
        if let Some(docs) = docs {
            if !docs.text.trim().is_empty() {
                out.push_str(&markdown(&docs.text));
            }
        }
        let annotations = unit.annotations();
        if !annotations.is_empty() {
            let list: Vec<String> = annotations.iter().map(annotation).collect();
            let _ = writeln!(out, "<p>Annotations: {}</p>", list.join(", "));
        }
        match unit {
            Unit::Struct { fields, .. } => self.fields(out, page, "Field", fields, docs),
            Unit::Enum { variants, .. } => {
                out.push_str("<p>Variants:</p>\n<ul>\n");
                for variant in variants {
                    let _ = writeln!(out, "<li>{}</li>", code(variant));
                }
                out.push_str("</ul>\n");
            }
            Unit::Error { ordinal, message, fields, .. } => {
                let _ = writeln!(out, "<p>Ordinal {}. Message: {}</p>", code(&ordinal.to_string()), code(message));
                self.fields(out, page, "Field", fields, docs);
            }
            Unit::Validator { targets, params, asserts, .. } => {
                let targets: Vec<String> = targets.iter().map(|t| self.ty(page, t)).collect();
                let _ = writeln!(out, "<p>Applies to: {}</p>", targets.join(", "));
                self.fields(out, page, "Parameter", params, docs);
                if !asserts.is_empty() {
                    let rows: Vec<Vec<String>> =
                        asserts.iter().map(|a| vec![code(&a.condition), esc(&a.message)]).collect();
                    table(out, &["Assert", "Message"], &rows);
                }
            }
            Unit::Constant { name, ty, value, .. } => {
                let _ = writeln!(out, "<pre class=\"idl signature\"><code>{}</code></pre>", self.constant(page, name, ty, value.as_deref()));
            }
            Unit::TypeAlias { target, .. } => {
                let _ = writeln!(out, "<p>Alias of {}</p>", self.ty(page, target));
            }
            Unit::Settings { values, .. } => {
                if !values.is_empty() {
                    let rows: Vec<Vec<String>> = values.iter().map(|v| vec![code(&v.key), code(&v.value)]).collect();
                    table(out, &["Key", "Value"], &rows);
                }
            }
            Unit::Protocol { functions, wire, .. } => {
                for function in functions {
                    self.function(out, page, name, function);
                }
                if let Some(wire) = wire {
                    wire_summary(out, wire);
                }
            }
            Unit::Unknown => {}
        }
        out.push_str("</section>\n");
    }

    /// A constant as one highlighted IDL line, `const MAX: u8 = 1`.
    fn constant(&self, page: &str, name: &str, ty: &Type, value: Option<&str>) -> String {
        let mut out = format!("{}{}{}{}", idl("const "), idl_name(name), idl(": "), self.ty_idl(page, ty));
        if let Some(value) = value {
            let _ = write!(out, "{}{}", idl(" = "), idl(value));
        }
        out
    }

    /// A unit's type, for the module table's "Type" column: a constant's
    /// type, an alias's target; highlighted, linked where it can be.
    fn type_cell(&self, page: &str, unit: &Unit) -> Option<String> {
        let line = match unit {
            Unit::Constant { ty, .. } => self.ty_idl(page, ty),
            Unit::TypeAlias { target, .. } => self.ty_idl(page, target),
            _ => return None,
        };
        Some(format!("<code class=\"idl\">{line}</code>"))
    }

    /// A unit's value, for the module table's "Value" column: a constant's,
    /// highlighted.
    fn value_cell(&self, unit: &Unit) -> Option<String> {
        match unit {
            Unit::Constant { value: Some(value), .. } => Some(format!("<code class=\"idl\">{}</code>", idl(value))),
            _ => None,
        }
    }

    fn fields(&self, out: &mut String, page: &str, what: &str, fields: &[Field], parent: Option<&Doc>) {
        if fields.is_empty() {
            return;
        }
        let rows: Vec<Vec<String>> = fields
            .iter()
            .map(|f| {
                let mut ty = self.ty(page, &f.ty);
                if f.optional {
                    ty.push_str(" (optional)");
                }
                if let Some(default) = &f.default {
                    let _ = write!(ty, " = {}", code(default));
                }
                let mut text = markdown_inline(&param_doc(f.docs.as_ref(), parent, &f.name));
                for a in &f.annotations {
                    if !text.is_empty() {
                        text.push(' ');
                    }
                    text.push_str(&annotation(a));
                }
                vec![code(&f.name), ty, text]
            })
            .collect();
        described_table(out, &[what, "Type"], rows);
    }

    fn function(&self, out: &mut String, page: &str, protocol: &str, f: &Function) {
        let id = esc(&format!("{}-{}", anchor(protocol), anchor(&f.name)));
        let _ = write!(
            out,
            "<div class=\"function\" id=\"{id}\">\n<h3><a class=\"self\" href=\"#{id}\">function {}</a></h3>\n",
            code(&f.name)
        );
        let _ = writeln!(out, "<pre class=\"idl signature\"><code>{}</code></pre>", self.signature(page, f));
        if let Some(docs) = &f.docs {
            if !docs.text.trim().is_empty() {
                out.push_str(&markdown(&docs.text));
            }
        }
        if !f.annotations.is_empty() {
            let list: Vec<String> = f.annotations.iter().map(annotation).collect();
            let _ = writeln!(out, "<p>Annotations: {}</p>", list.join(", "));
        }
        if !f.arguments.is_empty() {
            let rows: Vec<Vec<String>> = f
                .arguments
                .iter()
                .map(|a| {
                    vec![
                        code(&a.name),
                        self.ty(page, &a.ty),
                        markdown_inline(&param_doc(None, f.docs.as_ref(), &a.name)),
                    ]
                })
                .collect();
            described_table(out, &["Argument", "Type"], rows);
        }
        out.push_str("</div>\n");
    }

    /// A function as one highlighted IDL line, `function greet(name: string)
    /// -> Greeting ! Rude;`, its type names linked where they can be.
    fn signature(&self, page: &str, f: &Function) -> String {
        let mut out = format!("{}{}{}", idl("function "), idl_name(&f.name), idl("("));
        for (i, a) in f.arguments.iter().enumerate() {
            if i > 0 {
                out.push_str(&idl(", "));
            }
            let _ = write!(out, "{}{}{}", idl_name(&a.name), idl(": "), self.ty_idl(page, &a.ty));
        }

        out.push_str(&idl(")"));
        if let Some(returns) = &f.returns {
            let _ = write!(out, "{}{}", idl(" -> "), self.ty_idl(page, returns));
        }
        
        for (i, t) in f.throws.iter().enumerate() {
            out.push_str(&idl(if i == 0 { " ! " } else { ", " }));
            out.push_str(&self.ty_idl(page, t));
        }
        
        out.push_str(&idl(";"));
        out
    }

    /// A type as highlighted IDL, each name linked where it can be.
    fn ty_idl(&self, page: &str, ty: &Type) -> String {
        match ty {
            Type::Primitive { name } => idl(name),
            Type::Unit => idl("()"),
            Type::Named { name, target } => {
                let name = format!("<span class=\"t\">{}</span>", esc(name));
        
                match target.as_ref().and_then(|t| self.link(page, t)) {
                    Some(url) => format!("<a href=\"{}\">{name}</a>", esc(&url)),
                    None => name,
                }
            }
            Type::Array { element, length, max } => {
                format!("{}{}", self.ty_idl(page, element), idl(&array_suffix(*length, *max)))
            }
            Type::Union { members } => {
                let members: Vec<String> = members.iter().map(|m| self.ty_idl(page, m)).collect();
                format!("{}{}{}", idl("union("), members.join(" "), idl(")"))
            }
        }
    }

    /// A type as HTML, each name linked where it can be.
    fn ty(&self, page: &str, ty: &Type) -> String {
        match ty {
            Type::Primitive { name } => code(name),
            Type::Unit => code("()"),
            Type::Named { name, target } => match target.as_ref().and_then(|t| self.link(page, t)) {
                Some(url) => format!("<a href=\"{}\">{}</a>", esc(&url), code(name)),
                None => code(name),
            },
            Type::Array { element, length, max } => {
                format!("{}{}", self.ty(page, element), code(&array_suffix(*length, *max)))
            }
            Type::Union { members } => {
                let members: Vec<String> = members.iter().map(|m| self.ty(page, m)).collect();
                format!("union({})", members.join(" "))
            }
        }
    }

    fn link(&self, page: &str, target: &UnitRef) -> Option<String> {
        if target.package == self.model.package.name {
            let to = page_of(&target.schema);
            let to = if to == page { String::new() } else { relative(page, &to) };
            return Some(format!("{to}#{}", anchor(&target.name)));
        }
        
        if let Some(base) = dependency_link(self.links, &target.package) {
            return Some(external_url(base, &target.schema, Some(&target.name)));
        }
        
        // An unlinked dependency's page, when the package reaches the unit.
        let documented = self.model.dependencies.iter().any(|d| {
            d.package == target.package
                && d.modules.iter().any(|m| {
                    m.path == target.schema && Self::units(m).any(|u| u.name() == Some(target.name.as_str()))
                })
        });
        if !documented {
            return None;
        }
        let to = dependency_page(&target.package, &target.schema, "html");
        let to = if to == page { String::new() } else { relative(page, &to) };
        Some(format!("{to}#{}", anchor(&target.name)))
    }

    /// The changelog page: a release's changes since the previous release,
    /// or a dev build's step from the build before it, with a link to
    /// everything since the last release.
    fn changelog(&self) -> String {
        let mut body = String::from("<h1>Changelog</h1>\n");
        let since = self.model.since_release();
        for log in self.model.shown_changelogs() {
            let _ = writeln!(body, "<h2>{} to {}</h2>", esc(&log.from), esc(&log.to));
            for range in &since {
                let _ = writeln!(
                    body,
                    "<p class=\"since-release\">Everything since the last release: \
                     <a href=\"#since-{0}\">{0} to {1}</a>.</p>",
                    esc(&range.from),
                    esc(&range.to)
                );
            }
            self.changes(&mut body, log, "h3");
        }
        for range in since {
            let _ = writeln!(
                body,
                "<details class=\"since-release\" id=\"since-{0}\"><summary>Since the last release: {0} to {1}</summary>",
                esc(&range.from),
                esc(&range.to)
            );
            self.changes(&mut body, range, "h4");
            body.push_str("</details>\n");
        }
        self.page("changelog.html", &page_title("Changelog", &self.model.package.name), &body)
    }

    /// One changelog's entries, by severity under `heading`s.
    fn changes(&self, body: &mut String, log: &Changelog, heading: &str) {
        if log.is_empty() {
            body.push_str("<p>No changes.</p>\n");
            return;
        }

        let entries = entries(log);
        for (title, severity) in [("Breaking", "major"), ("Added", "minor"), ("Changed", "patch")] {
            let list: Vec<&Entry> = entries.iter().filter(|e| e.severity == severity).collect();
            
            if list.is_empty() { continue; }

            let _ = write!(body, "<{heading}>{title}</{heading}>\n<ul class=\"entries\">\n");
            for e in list {
                let href = unit_target(self.model, e, "html");
                let _ = write!(body, "<li>{}</li>\n", entry_html(e, href.as_deref()));
            }
            
            body.push_str("</ul>\n");
        }
    }

    /// `search.js`: the index as data, then the search box's script.
    fn search(&self) -> String {
        let mut entries = vec![];
        for module in &self.model.modules {
            let page = page_of(&module.path);
            
            for unit in Self::units(module) {
                let name = unit.name().unwrap_or_default();
                entries.push(serde_json::json!({
                    "n": name,
                    "k": unit.kind(),
                    "m": module.path,
                    "s": unit.docs().map(|d| summary(&d.text)).unwrap_or(""),
                    "u": format!("{page}#{}", anchor(name)),
                }));
            }
        }

        let mut out = String::from("/* The search index: generated by comline-doc-html. */\nvar INDEX = [\n");
        for (i, entry) in entries.iter().enumerate() {
            let sep = if i + 1 == entries.len() { "" } else { "," };
            let _ = writeln!(out, "  {entry}{sep}");
        }
        
        out.push_str("];\n");
        out.push_str(SEARCH);
        
        out
    }
}

/// The latest version, which a site's `index.html` points at: the newest
/// release, else the newest dev build, else the unreleased state.
pub fn latest(versions: &[SiteVersion]) -> Option<&SiteVersion> {
    [VersionKind::Release, VersionKind::Dev, VersionKind::Unreleased]
        .into_iter()
        .find_map(|kind| versions.iter().rev().find(|v| v.kind == kind))
}

/// A multi-version site's root: `index.html`, `versions.js`, `compare.html`,
/// `compare.js` and the shared `style.css`.
pub fn site_index(versions: &[SiteVersion], links: &BTreeMap<String, String>) -> Result<Vec<GeneratedFile>> {
    let mut models = vec![];
    for version in versions {
        let model: DocModel = serde_json::from_str(&version.model)
            .map_err(|e| eyre!("version `{}`'s model doesn't parse: {e}", version.id))?;
        models.push(model);
    }
    let name = models.last().map(|m| m.package.name.clone()).unwrap_or_default();
    let latest = latest(versions).map(|v| v.id.clone()).unwrap_or_default();

    // `versions.js`: each version's pages and the anchors on them, so the
    // picker knows whether the page it's on exists in another version.
    let mut list = vec![];
    for (version, model) in versions.iter().zip(&models) {
        let mut pages = serde_json::Map::new();
        pages.insert("index.html".into(), serde_json::json!([]));
        for module in &model.modules {
            let mut anchors = vec![];
            for unit in Site::units(module) {
                let name = unit.name().unwrap_or_default();
                anchors.push(anchor(name));
                if let Unit::Protocol { functions, .. } = unit {
                    for f in functions {
                        anchors.push(format!("{}-{}", anchor(name), anchor(&f.name)));
                    }
                }
            }
            pages.insert(page_of(&module.path), serde_json::json!(anchors));
        }
        for dependency in model.dependencies.iter().filter(|d| dependency_link(links, &d.package).is_none()) {
            for module in &dependency.modules {
                let anchors: Vec<String> =
                    Site::units(module).filter_map(|u| u.name()).map(anchor).collect();
                pages.insert(dependency_page(&dependency.package, &module.path, "html"), serde_json::json!(anchors));
            }
        }
        if !model.changelog.is_empty() {
            pages.insert("changelog.html".into(), serde_json::json!([]));
        }
        list.push(serde_json::json!({
            "id": version.id, "release": version.release, "kind": version.kind.as_str(), "pages": pages,
        }));
    }
    let mut versions_js = String::from("/* The site's versions: generated by comline-doc-html. */\nvar VERSIONS = [\n");
    for (i, entry) in list.iter().enumerate() {
        let sep = if i + 1 == list.len() { "" } else { "," };
        let _ = writeln!(versions_js, "  {entry}{sep}");
    }
    let _ = writeln!(versions_js, "];\nvar LATEST = {};", serde_json::json!(latest));
    versions_js.push_str(PICKER);

    // `compare.js`: per version, its structure and the changes since the
    // version before it, labelled by the changelog list core put them in.
    let mut compare = vec![];
    for (version, model) in versions.iter().zip(&models) {
        let mut changes = vec![];
        for log in model.steps() {
            for e in entries(log) {
                let href = unit_target(model, &e, "html").map(|to| format!("{}/{to}", version.id));
                changes.push(serde_json::json!({
                    "unit": e.unit, "severity": e.severity, "title": e.title(),
                    "html": entry_html(&e, href.as_deref()),
                }));
            }
        }
        compare.push(serde_json::json!({
            "id": version.id, "release": version.release, "kind": version.kind.as_str(),
            "rows": structure(model), "changes": changes,
        }));
    }
    let mut compare_js = String::from("/* Each version's structure and changes: generated by comline-doc-html. */\nvar COMPARE = [\n");
    for (i, entry) in compare.iter().enumerate() {
        let sep = if i + 1 == compare.len() { "" } else { "," };
        let _ = writeln!(compare_js, "  {entry}{sep}");
    }
    compare_js.push_str("];\n");
    compare_js.push_str(COMPARE);

    let head = |title: &str, extra: &str| {
        format!(
            "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
             <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n{extra}\
             <title>{}</title>\n{THEME_EARLY}<link rel=\"stylesheet\" href=\"style.css\">\n</head>\n<body>\n\
             <header class=\"top\">\n<a class=\"brand\" href=\"index.html\">{}</a>\n\
             <nav class=\"site-links\" aria-label=\"Site\"><a href=\"compare.html\">Compare versions</a></nav>\n{THEME_BUTTON}</header>\n",
            esc(title),
            esc(&name)
        )
    };

    let mut index = head(
        &page_title("", &name),
        &if latest.is_empty() {
            String::new()
        } else {
            format!("<meta http-equiv=\"refresh\" content=\"0; url={}/index.html\">\n", esc(&latest))
        },
    );
    index.push_str("<main class=\"wide\">\n");
    let _ = writeln!(index, "<h1>{}: versions</h1>", esc(&name));
    if !latest.is_empty() {
        let _ = writeln!(index, "<p>The latest is <a href=\"{0}/index.html\">{0}</a>.</p>", esc(&latest));
    }
    let mut groups: Vec<(&str, Vec<&SiteVersion>)> = vec![];
    for version in versions.iter().rev() {
        match groups.iter_mut().find(|(release, _)| *release == version.release) {
            Some((_, members)) => members.push(version),
            None => groups.push((&version.release, vec![version])),
        }
    }
    for (release, members) in groups {
        let _ = write!(index, "<h2>{}</h2>\n<ul>\n", esc(release));
        for version in members {
            let what = match version.kind {
                VersionKind::Release => "release",
                VersionKind::Dev => "dev build",
                VersionKind::Unreleased => "the working tree&#39;s changes since the last build",
            };
            let _ = writeln!(index, "<li><a href=\"{0}/index.html\">{0}</a>: {what}</li>", esc(&version.id));
        }
        index.push_str("</ul>\n");
    }
    index.push_str("</main>\n");
    index.push_str(&theme_script());
    index.push_str("</body>\n</html>\n");

    let mut compare_html = head(&page_title("Compare", &name), "");
    compare_html.push_str(
        "<main class=\"wide\">\n<h1>Compare versions</h1>\n\
         <p>Choose two versions to see what changed between them, or more for every unit and member side by side. \
         The labels are the changelogs core computed between each version and the one before it.</p>\n\
         <fieldset class=\"choose\">\n<legend>Versions</legend>\n<div id=\"choices\"></div>\n</fieldset>\n\
         <div id=\"comparison\" aria-live=\"polite\"><p>This page needs JavaScript.</p></div>\n</main>\n\
         <script src=\"compare.js\"></script>\n",
    );
    compare_html.push_str(&theme_script());
    compare_html.push_str("</body>\n</html>\n");

    Ok(vec![
        file("index.html", index),
        file("compare.html", compare_html),
        file("versions.js", versions_js),
        file("compare.js", compare_js),
        file("style.css", STYLE.to_string()),
    ])
}

/// The protocol's wire summary: the same rows as the Markdown renderer, the
/// language server's hover (`protocol_summary.rs`) and `comline inspect`.
fn wire_summary(out: &mut String, p: &ProtocolSummary) {
    out.push_str("<h3>On the wire</h3>\n");
    let rows: Vec<Vec<String>> = p
        .choices()
        .iter()
        .map(|row| {
            let mut value = code(row.value);
            if !row.params.is_empty() {
                let params: Vec<String> = row.params.iter().map(|(k, v)| format!("{k} = {v}")).collect();
                let _ = write!(value, " ({})", esc(&params.join(", ")));
            }
            let from = match &row.source {
                ChoiceSource::Annotation(key) => code(&format!("@{key}")),
                ChoiceSource::PackageDefault(key) => format!("config.idp {}", code(key)),
                ChoiceSource::CoreDefault => "core&#39;s default".to_string(),
                ChoiceSource::Envelope => "JSON-RPC&#39;s format".to_string(),
                ChoiceSource::Other(other) => esc(other),
            };
            vec![row.key.to_string(), value, from]
        })
        .collect();
    table(out, &["", "", "from"], &rows);

    out.push_str("<h3>Guarantees</h3>\n");
    let rows: Vec<Vec<String>> = p
        .guarantee_rows()
        .iter()
        .map(|row| {
            let state = if row.held { "held" } else { "<span class=\"given-up\">given up</span>" };
            let accepted = match row.accepted {
                Accepted::ByEachConsumer => "by each consumer".to_string(),
                Accepted::By(by) => format!("by {}", esc(by)),
                Accepted::NotAccepted => "<span class=\"not-accepted\">not accepted</span>".to_string(),
                Accepted::None => String::new(),
            };
            vec![esc(row.guarantee), state.to_string(), esc(&row.causes), accepted]
        })
        .collect();
    table(out, &["guarantee", "", "why", "accepted"], &rows);
    if let Some(reason) = p.waives_reason() {
        let _ = writeln!(out, "<p>{}: &quot;{}&quot;</p>", code("@waives"), esc(reason));
    }
}

/// A name in an IDL line, highlighted as a name whatever its spelling.
fn idl_name(name: &str) -> String {
    format!("<span class=\"n\">{}</span>", esc(name))
}

/// An IDL line, highlighted: a span per piece, classed by
/// [`Token::class`].
fn idl(line: &str) -> String {
    let mut out = String::new();
    for (token, text) in tokens(line) {
        match token.class() {
            Some(class) => {
                let _ = write!(out, "<span class=\"{class}\">{}</span>", esc(text));
            }
            None => out.push_str(&esc(text)),
        }
    }
    out
}

/// One changelog entry: its severity, its title (the subject linked to
/// `href`), then its old and new IDL lines, or a sentence.
fn entry_html(e: &Entry, href: Option<&str>) -> String {
    let mut out = format!("<div class=\"entry\">\n<p class=\"entry-head\"><span class=\"badge {0}\">{0}</span> ", e.severity);
    if e.subject.is_empty() {
        out.push_str(&esc(&e.title()));
    } else {
        let subject = code(&e.subject);
        match href {
            Some(href) => {
                let _ = write!(out, "<a href=\"{}\">{subject}</a>", esc(href));
            }
            None => out.push_str(&subject),
        }
        let _ = write!(out, ": {}", esc(&e.what));
    }
    out.push_str("</p>\n");
    if e.old.is_some() || e.new.is_some() {
        out.push_str("<pre class=\"idl change\"><code>");
        let mut lines = vec![];
        if let Some(old) = &e.old {
            lines.push(format!(
                "<span class=\"del\"><span class=\"sign\" aria-label=\"before\">\u{2212}</span> {}</span>",
                idl(old)
            ));
        }
        if let Some(new) = &e.new {
            lines.push(format!(
                "<span class=\"add\"><span class=\"sign\" aria-label=\"after\">+</span> {}</span>",
                idl(new)
            ));
        }
        // Each line is its own block, so no newline between them.
        out.push_str(&lines.concat());
        out.push_str("</code></pre>\n");
    } else if let Some(sentence) = &e.sentence {
        let _ = writeln!(out, "<p class=\"entry-text\">{}</p>", esc(sentence));
    }
    out.push_str("</div>");
    out
}

fn file(path: &str, contents: String) -> GeneratedFile {
    GeneratedFile { path: PathBuf::from(path), contents }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_and_renders_markdown() {
        assert_eq!(esc("<a href=\"x\">&'"), "&lt;a href=&quot;x&quot;&gt;&amp;&#39;");
        assert_eq!(markdown("It sells **things**."), "<p>It sells <strong>things</strong>.</p>\n");
        assert_eq!(markdown("<script>x</script>"), "&lt;script&gt;x&lt;/script&gt;");
        assert_eq!(markdown_inline("A `b`."), "A <code>b</code>.");
    }
}

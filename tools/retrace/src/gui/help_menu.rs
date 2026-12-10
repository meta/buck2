/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The Help menu, and the window its pages open in.
//!
//! The pages are retrace's own documents, compiled into the program so that its help is
//! wherever the program is: the page to start with, the sections of the README, which is the
//! manual, and the reference documents.

use std::sync::Arc;
use std::sync::OnceLock;

use eframe::egui;

use super::Ready;
use super::markdown;
use super::markdown::Block;
use super::widgets;
use crate::build_id;
use crate::config;
use crate::ingest;

/// The Help window's key among the popups.
pub const KEY: &str = "Help";
const SIZE: [f32; 2] = [820.0, 720.0];

const README_FILE: &str = "README.md";
const README: &str = include_str!("../../README.md");

/// The documents under `docs/` that help someone use retrace, each by where it is in
/// retrace's source tree, as [`README_FILE`] is. The first is the page to start with and the
/// rest are reference.
const DOCS: [(&str, &str); 5] = [
    (
        "docs/getting-started.md",
        include_str!("../../docs/getting-started.md"),
    ),
    ("docs/stages.md", include_str!("../../docs/stages.md")),
    ("docs/contract.md", include_str!("../../docs/contract.md")),
    ("docs/execution.md", include_str!("../../docs/execution.md")),
    (
        "docs/integrations.md",
        include_str!("../../docs/integrations.md"),
    ),
];

/// The README's section for people who change retrace. It is not a help page.
const NOT_HELP: &str = "Build and test";

/// What the README's opening is called among the pages; it has no heading of its own kind.
const OVERVIEW: &str = "Overview";

const ABOUT: &str = "About retrace";

/// What retrace is, in a line.
const WHAT: &str = "A viewer for Buck2 build traces.";

/// What stands for a version until retrace has version numbers.
const VERSION: &str = "Beta";

/// Where Buck2, which retrace is a part of, is on the web: what the link is called, what it
/// shows and where it leads. The source is also where a bug is reported.
const LINKS: [(&str, &str, &str); 2] = [
    ("Buck2", "buck2.build", "https://buck2.build"),
    (
        "Source and bug reports",
        "github.com/facebook/buck2",
        "https://github.com/facebook/buck2",
    ),
];

/// The version line: [`VERSION`], with what the `build` is known by once that is known.
fn version(build: Option<&str>) -> String {
    match build {
        Some(build) => format!("{VERSION} ({build})"),
        None => format!("{VERSION} (the build is still being read)"),
    }
}

/// Which part of the documentation a page is, which is how the menu groups the pages.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    Start,
    Manual,
    Reference,
}

struct Page {
    title: String,
    /// The file the page is, or is a section of, by where it is in retrace's source tree.
    file: &'static str,
    part: Part,
    blocks: Vec<Block>,
}

/// The text of a run of spans.
fn text_of(spans: &[markdown::Span]) -> String {
    spans.iter().map(|span| span.text.as_str()).collect()
}

/// A document under `docs/` as a page. Its title is its first heading.
fn document(file: &'static str, text: &str, part: Part) -> Page {
    let blocks = markdown::parse(text);
    let title = blocks.iter().find_map(|block| match block {
        Block::Heading(1, spans) => Some(text_of(spans)),
        _ => None,
    });
    Page {
        title: title.unwrap_or_else(|| file.to_owned()),
        file,
        part,
        blocks,
    }
}

/// The README cut at its second-level headings: each section's title and text. The opening,
/// before the first of them, is the [`OVERVIEW`].
fn sections(readme: &str) -> Vec<(&str, &str)> {
    let starts: Vec<usize> = std::iter::once(0)
        .chain(readme.match_indices("\n## ").map(|(at, _)| at + 1))
        .collect();
    let ends = starts.iter().skip(1).copied().chain([readme.len()]);
    starts
        .iter()
        .zip(ends)
        .map(|(&start, end)| {
            let text = &readme[start..end];
            let title = text
                .strip_prefix("## ")
                .and_then(|rest| rest.lines().next())
                .map_or(OVERVIEW, str::trim);
            (title, text)
        })
        .collect()
}

fn pages() -> &'static [Page] {
    static PAGES: OnceLock<Vec<Page>> = OnceLock::new();
    PAGES.get_or_init(|| {
        let [(start, start_text), reference @ ..] = DOCS;
        let manual = sections(README)
            .into_iter()
            .filter(|(title, _)| *title != NOT_HELP)
            .map(|(title, text)| Page {
                title: title.to_owned(),
                file: README_FILE,
                part: Part::Manual,
                blocks: markdown::parse(text),
            });
        let reference = reference
            .into_iter()
            .map(|(file, text)| document(file, text, Part::Reference));
        std::iter::once(document(start, start_text, Part::Start))
            .chain(manual)
            .chain(reference)
            .collect()
    })
}

/// How a heading is written after the `#` of a link to it: in lower case, with a hyphen for
/// each space and nothing for any other mark.
fn anchor(heading: &str) -> String {
    heading
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            c if c.is_alphanumeric() || c == '-' || c == '_' => Some(c.to_ascii_lowercase()),
            _ => None,
        })
        .collect()
}

/// The file that a link's `path` names when the link is in the document at `from`: where it
/// is in retrace's source tree, as `from` says of its own document. A link with no path is to
/// its own document. `None` for a path that names nothing in the tree: one with a scheme, such
/// as `https:`, one that starts at a root, and one that climbs out of the tree.
fn named_by(from: &str, path: &str) -> Option<String> {
    if path.is_empty() {
        return Some(from.to_owned());
    }
    if path.contains(':') || path.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = from.split('/').collect();
    // a path goes from the directory its document is in
    parts.pop();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// The page that a link to `target` in the page `from` leads to. A link names a file by the
/// path to it from its own document, and may name a heading in it after a `#`. Only the
/// README's headings are pages of their own.
fn page_of(from: &Page, target: &str) -> Option<usize> {
    let (path, heading) = match target.split_once('#') {
        Some((path, heading)) => (path, Some(heading)),
        None => (target, None),
    };
    let file = named_by(from.file, path)?;
    let pages = pages();
    let section = heading.filter(|_| file == README_FILE).and_then(|heading| {
        pages
            .iter()
            .position(|page| page.file == file && anchor(&page.title) == heading)
    });
    section.or_else(|| pages.iter().position(|page| page.file == file))
}

/// What the Help window shows.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Topic {
    Page(usize),
    About,
}

impl Topic {
    fn title(self) -> &'static str {
        match self {
            Topic::Page(page) => &pages()[page].title,
            Topic::About => ABOUT,
        }
    }
}

/// The Help window's state. It is kept in the egui context rather than with an open command:
/// the menu is also on a window that has no command, and the page stays up while one loads.
#[derive(Clone, Copy, Debug, Default)]
struct Shown {
    topic: Option<Topic>,
    /// The topic has just been chosen, so the window is to start at its top.
    fresh: bool,
}

fn shown_id() -> egui::Id {
    egui::Id::new("help window")
}

fn shown(ctx: &egui::Context) -> Shown {
    ctx.data(|data| data.get_temp(shown_id()).unwrap_or_default())
}

fn show_topic(ctx: &egui::Context, topic: Topic) {
    let shown = Shown {
        topic: Some(topic),
        fresh: true,
    };
    ctx.data_mut(|data| data.insert_temp(shown_id(), shown));
    widgets::popup_raise(ctx, KEY);
}

/// Opens the Help window on the page to start with.
pub fn show_start(ctx: &egui::Context) {
    if let Some(start) = pages().iter().position(|page| page.part == Part::Start) {
        show_topic(ctx, Topic::Page(start));
    }
}

/// Closes the Help window.
pub fn close(ctx: &egui::Context) {
    ctx.data_mut(|data| data.remove_temp::<Shown>(shown_id()));
}

/// Closes the Help window if ⇧Esc was pressed, and says whether it was. This is for where no
/// open command is on screen to close every popup: the window with no command, and a command
/// that is loading. The press comes from the main window or, parked by `widgets::popup`, from
/// the Help window itself, and either way it is used up here.
pub fn close_on_shift_escape(ctx: &egui::Context) -> bool {
    let pressed = widgets::take_close_all(ctx)
        | ctx.input(|i| super::keys::ViewAct::CloseEveryPopup.is_pressed(i));
    if pressed {
        close(ctx);
    }
    pressed
}

/// The title of what the Help window shows, when it is open.
pub fn showing(ctx: &egui::Context) -> Option<&'static str> {
    shown(ctx).topic.map(Topic::title)
}

/// The Help menu's items. With a command open, `app`, the menu also has what explains that
/// command's window.
pub fn menu(ui: &mut egui::Ui, app: Option<&mut Ready>) {
    let mut chosen = None;
    let mut pages_of = |ui: &mut egui::Ui, part: Part| {
        for (n, page) in pages().iter().enumerate() {
            if page.part == part && ui.button(&page.title).clicked() {
                chosen = Some(Topic::Page(n));
            }
        }
    };
    pages_of(ui, Part::Start);
    if let Some(app) = app {
        // its key beside it, in the ink of the item's name, as in the View menu
        let key = egui::RichText::new("?").color(ui.visuals().widgets.inactive.text_color());
        let parts = egui::Button::new("Parts of the window, and keys").shortcut_text(key);
        if ui.add(parts).clicked() {
            app.panels.help = true;
            ui.close();
        }
        if ui
            .add_enabled(
                app.command_view.actions.is_some(),
                egui::Button::new("Stage glossary"),
            )
            .clicked()
        {
            app.panels.glossary = true;
            widgets::popup_raise(ui.ctx(), "Stage glossary");
            ui.close();
        }
    }
    let caption = |ui: &mut egui::Ui, text: &str| {
        ui.separator();
        ui.label(egui::RichText::new(text).weak().small());
    };
    caption(ui, "Manual");
    pages_of(ui, Part::Manual);
    caption(ui, "Reference");
    pages_of(ui, Part::Reference);
    ui.separator();
    if ui.button(ABOUT).clicked() {
        chosen = Some(Topic::About);
    }
    if let Some(topic) = chosen {
        show_topic(ui.ctx(), topic);
        ui.close();
    }
}

/// Where this retrace is and where it keeps things: each place's name and what it is.
fn places() -> Vec<(&'static str, String)> {
    let settings = match config::config_path() {
        Some(path) if path.exists() => path.display().to_string(),
        Some(path) => format!(
            "{} (no such file, so the built-in settings are in use)",
            path.display()
        ),
        None => "no place for one on this machine".to_owned(),
    };
    let program = std::env::current_exe().map_or_else(
        |_| "not known".to_owned(),
        |path| path.display().to_string(),
    );
    vec![
        ("Program", program),
        ("Settings file", settings),
        (
            "Local cache",
            ingest::default_out_dir().display().to_string(),
        ),
    ]
}

/// What this retrace is and where it keeps things, for someone asking for help with it. The
/// places are looked up when the page is opened, `fresh`, and not again on every frame.
fn about(ui: &mut egui::Ui, fresh: bool) {
    let id = egui::Id::new("about retrace");
    let looked_up: Option<Arc<Vec<(&'static str, String)>>> = ui.data(|data| data.get_temp(id));
    let places = match looked_up {
        Some(places) if !fresh => places,
        _ => {
            let places = Arc::new(places());
            ui.data_mut(|data| data.insert_temp(id, places.clone()));
            places
        }
    };
    // The build is known by a file that is read on a thread of its own, from when this page is
    // first shown. Nothing wakes the page when the file has been read, so it looks again.
    build_id::identify_in_background();
    let known = build_id::known();
    if build_id::ask_again(known.as_deref()) {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(300));
    }
    let version = version(known.as_deref());
    ui.label(egui::RichText::new("retrace").size(20.0).strong());
    ui.label(WHAT);
    ui.add_space(4.0);
    egui::Grid::new("about").num_columns(2).show(ui, |ui| {
        let rows = std::iter::once(("Version", &version))
            .chain(places.iter().map(|(name, place)| (*name, place)));
        for (name, value) in rows {
            ui.label(egui::RichText::new(name).strong());
            ui.add(egui::Label::new(value).wrap());
            ui.end_row();
        }
        for (name, shown, leads_to) in LINKS {
            ui.label(egui::RichText::new(name).strong());
            ui.hyperlink_to(shown, leads_to);
            ui.end_row();
        }
    });
}

/// Draws the Help window when it is open. `native` is whether popups are windows of their own.
pub fn window(ctx: &egui::Context, native: bool) {
    let was = shown(ctx);
    let Some(topic) = was.topic else {
        return;
    };
    let mut open = true;
    let mut chosen = None;
    let title = format!("{KEY} \u{2014} {}", topic.title());
    widgets::popup(ctx, native, KEY, &title, &mut open, SIZE, |ui| {
        if was.fresh {
            ui.scroll_to_cursor(Some(egui::Align::TOP));
        }
        egui::ComboBox::from_id_salt("help page")
            .selected_text(topic.title())
            .width(360.0)
            .height(600.0)
            .show_ui(ui, |ui| {
                let topics = (0..pages().len()).map(Topic::Page).chain([Topic::About]);
                for other in topics {
                    if ui.selectable_label(other == topic, other.title()).clicked() {
                        chosen = Some(other);
                    }
                }
            });
        ui.separator();
        match topic {
            Topic::Page(page) => {
                let from = &pages()[page];
                let leads = |target: &str| page_of(from, target).is_some();
                if let Some(target) = markdown::show(ui, &from.blocks, &leads) {
                    chosen = page_of(from, &target).map(Topic::Page);
                }
            }
            Topic::About => about(ui, was.fresh),
        }
    });
    let now = match (open, chosen) {
        (false, _) => Shown::default(),
        (true, Some(topic)) => Shown {
            topic: Some(topic),
            fresh: true,
        },
        (true, None) => Shown {
            fresh: false,
            ..was
        },
    };
    ctx.data_mut(|data| data.insert_temp(shown_id(), now));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn titles(part: Part) -> Vec<&'static str> {
        pages()
            .iter()
            .filter(|page| page.part == part)
            .map(|page| page.title.as_str())
            .collect()
    }

    #[test]
    fn the_pages_are_the_start_page_the_manual_and_the_reference() {
        assert_eq!(titles(Part::Start), ["Getting started"]);
        assert_eq!(
            titles(Part::Manual),
            [
                "Overview",
                "Input",
                "Running a command again with its graph recorded",
                "Loading concurrency",
                "Sequential critical-path experiments",
                "Timeline navigation",
                "Window title and version",
                "Settings",
            ],
            "the README's sections in its order, without the one for people who change retrace"
        );
        assert_eq!(
            titles(Part::Reference),
            [
                "The stage taxonomy",
                "The honesty contract",
                "Commands and output in action details",
                "Integration boundaries",
            ]
        );
        assert!(
            sections(README).iter().any(|(title, _)| *title == NOT_HELP),
            "the section that is left out should still be the README's"
        );
    }

    #[test]
    fn a_section_of_the_readme_starts_at_its_heading() {
        let readme = "# Title\n\nOpening.\n\n## One\n\nFirst.\n\n## Two\n\nSecond.\n";
        assert_eq!(
            sections(readme),
            [
                (OVERVIEW, "# Title\n\nOpening.\n\n"),
                ("One", "## One\n\nFirst.\n\n"),
                ("Two", "## Two\n\nSecond.\n"),
            ]
        );
    }

    /// Every run of every page, table cells and list items included.
    fn runs(page: &Page) -> Vec<&markdown::Span> {
        page.blocks
            .iter()
            .flat_map(|block| -> Vec<&markdown::Span> {
                match block {
                    Block::Heading(_, spans) | Block::Paragraph(spans) => spans.iter().collect(),
                    Block::List { items, .. } => items.iter().flatten().collect(),
                    Block::Table(rows) => rows.iter().flatten().flatten().collect(),
                    Block::Code(_) => Vec::new(),
                }
            })
            .collect()
    }

    #[test]
    fn every_link_in_a_page_leads_to_a_page() {
        let mut links = 0;
        for page in pages() {
            for span in runs(page) {
                let Some(target) = &span.link else { continue };
                links += 1;
                assert!(
                    page_of(page, target).is_some(),
                    "{}: the link to {target} leads to no page",
                    page.title
                );
            }
        }
        assert!(links > 4, "the pages should have links: found {links}");
    }

    #[test]
    fn a_link_names_a_file_by_the_path_from_its_own_document() {
        let named = |from, path| named_by(from, path);
        assert_eq!(
            named("README.md", "docs/execution.md").as_deref(),
            Some("docs/execution.md")
        );
        assert_eq!(
            named("docs/execution.md", "integrations.md").as_deref(),
            Some("docs/integrations.md")
        );
        assert_eq!(
            named("docs/execution.md", "../README.md").as_deref(),
            Some("README.md")
        );
        assert_eq!(
            named("docs/execution.md", "./stages.md").as_deref(),
            Some("docs/stages.md")
        );
        assert_eq!(
            named("README.md", "docs/../README.md").as_deref(),
            Some("README.md")
        );
        assert_eq!(
            named("docs/execution.md", "").as_deref(),
            Some("docs/execution.md")
        );
        // not in the tree: another site, a path from a root, a path that climbs out
        for path in [
            "https://github.com/facebook/buck2/blob/main/README.md",
            "mailto:someone@example.com",
            "/README.md",
            "../../other/README.md",
        ] {
            assert_eq!(named("docs/execution.md", path), None, "{path}");
        }
        assert_eq!(named("README.md", "../README.md"), None);
    }

    #[test]
    fn a_link_leads_to_the_page_it_names() {
        let from = |file: &str| {
            pages()
                .iter()
                .find(|page| page.file == file)
                .unwrap_or_else(|| panic!("no page is {file}"))
        };
        let title = |file: &str, target: &str| {
            page_of(from(file), target).map(|page| pages()[page].title.as_str())
        };
        let execution = "Commands and output in action details";
        assert_eq!(title(README_FILE, "docs/execution.md"), Some(execution));
        assert_eq!(
            title("docs/execution.md", "integrations.md"),
            Some("Integration boundaries")
        );
        assert_eq!(title("docs/execution.md", "../README.md"), Some(OVERVIEW));
        assert_eq!(
            title("docs/execution.md", "../README.md#settings"),
            Some("Settings")
        );
        assert_eq!(
            title(
                "docs/getting-started.md",
                "../README.md#window-title-and-version"
            ),
            Some("Window title and version")
        );
        assert_eq!(
            title("docs/execution.md", "../README.md#no-such-heading"),
            Some(OVERVIEW),
            "a heading that is not there leaves the file"
        );
        assert_eq!(
            title("docs/execution.md", "stages.md#the-stage-bands"),
            Some("The stage taxonomy")
        );
        assert_eq!(title(README_FILE, "#settings"), Some("Settings"));
        assert_eq!(
            title("docs/execution.md", "#recorded-versus-unavailable"),
            Some(execution),
            "a heading of its own document"
        );
    }

    /// A file's name alone does not make a link lead to a page: its path has to lead there.
    #[test]
    fn a_link_to_a_file_of_the_same_name_elsewhere_leads_to_no_page() {
        let from = |file: &str| {
            pages()
                .iter()
                .find(|page| page.file == file)
                .unwrap_or_else(|| panic!("no page is {file}"))
        };
        let leads = |file: &str, target: &str| page_of(from(file), target).is_some();
        assert!(!leads(
            "docs/execution.md",
            "https://github.com/facebook/buck2/blob/main/README.md"
        ));
        assert!(!leads("docs/execution.md", "../../other/README.md"));
        assert!(!leads(README_FILE, "integrations.md"));
        assert!(!leads("docs/execution.md", "README.md"));
        assert!(
            !leads("docs/execution.md", "validation.md"),
            "not a help page"
        );
        assert!(!leads(README_FILE, "https://example.com/"));
    }

    /// Markdown the viewer does not read would be drawn as the marks it is written with.
    #[test]
    fn the_pages_are_written_in_the_markdown_the_viewer_reads() {
        for page in pages() {
            for block in &page.blocks {
                if let Block::Paragraph(spans) = block
                    && spans[0].look != markdown::Look::Code
                {
                    let text = text_of(spans);
                    assert!(
                        !text.starts_with(['>', '#', '|', '<']) && !text.starts_with("---"),
                        "{}: this is drawn as it is written: {text}",
                        page.title
                    );
                }
                if let Block::Table(rows) = block {
                    let width = rows[0].len();
                    assert!(
                        rows.iter().all(|row| row.len() == width),
                        "{}: a table's rows should all have its {width} columns",
                        page.title
                    );
                }
            }
            for span in runs(page) {
                let marks = ["**", "`", "](", "!["];
                assert!(
                    span.look == markdown::Look::Code
                        || !marks.iter().any(|mark| span.text.contains(mark)),
                    "{}: marks are left in the text: {}",
                    page.title,
                    span.text
                );
            }
        }
    }

    #[test]
    fn the_version_line_is_beta_with_what_the_build_is_known_by() {
        assert_eq!(
            version(Some("build a9993e364706")),
            "Beta (build a9993e364706)"
        );
        assert_eq!(version(None), "Beta (the build is still being read)");
    }

    #[test]
    fn a_heading_is_linked_to_in_lower_case_with_hyphens() {
        assert_eq!(
            anchor("Window title and version"),
            "window-title-and-version"
        );
        assert_eq!(
            anchor("Sequential critical-path experiments"),
            "sequential-critical-path-experiments"
        );
        assert_eq!(
            anchor("Why there is no band called \"upload\""),
            "why-there-is-no-band-called-upload"
        );
    }
}

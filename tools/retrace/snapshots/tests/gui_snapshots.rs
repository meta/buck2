/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Headless GUI snapshots. Baselines live in tests/snapshots/;
//! validate through the portable Buck target:
//!   buck2 test fbcode//buck2/tools/retrace:gui_snapshots
//! For deliberate baseline updates, use the recipe in docs/validation.md.
//! The target supplies the selected platform's graphics libraries, fixture path
//! and GL backend. Do not copy an LD_LIBRARY_PATH from a different platform.
//! Cargo runs every semantic/interaction test on every OS. Linux/Mesa pixel
//! comparisons are enabled by Buck, or explicitly with RETRACE_PIXEL_SNAPSHOTS=1.
//! Pixel comparison is not portable to macOS/Windows renderer baselines.
//! After an approved update, delete the `.old.png` files kittest leaves beside the rewritten
//! baselines.
//!
//! These render through wgpu, not a CPU rasterizer. On a devserver wgpu
//! lands on Mesa's software GL (`libEGL_mesa.so.0` and `swrast_dri.so`),
//! there being no Vulkan loader installed; wgpu ranks Vulkan above GL, so a
//! host that has both would pick a different backend and shift pixels. The
//! buck target pins `WGPU_BACKEND=gl` and runs local-only for that reason.
//!
//! Analysis renders from synchronously computed state. Execution previews
//! settle their bounded local reader before a snapshot; no test fetches RE.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use egui_kittest::kittest::NodeT as _;
use egui_kittest::kittest::Queryable as _;
use retrace::analyses::fmt_when_utc;
use retrace::drive;
use retrace::drive::Outside;
use retrace::drive::Refused;
use retrace::drive::Request;
use retrace::execution;
use retrace::gui;
use retrace::gui::driver::Driven;
use retrace::gui::driver::Driver;
use retrace::gui::offscreen::Draws as _;
use retrace::parse;
use retrace::testdata;

/// kittest creates its output directory and clears stale `.new.png` and
/// `.diff.png` files in it on every run, pass or fail, so that directory has
/// to be writable. Under buck the baselines arrive as a read-only resource
/// named by `RETRACE_SNAPSHOTS`, so they are copied once into a scratch
/// directory and the comparison runs against the copy; a failure leaves its
/// `.diff.png` beside them and names the path.
///
/// Without that variable the checked-in `snapshots/tests/snapshots` is used directly,
/// which is what lets `UPDATE_SNAPSHOTS` rewrite the baselines in place.
struct SnapshotScratch {
    path: PathBuf,
    retain: std::cell::Cell<bool>,
}

thread_local! {
    static SCRATCH: std::cell::OnceCell<SnapshotScratch> = const { std::cell::OnceCell::new() };
}

impl Drop for SnapshotScratch {
    fn drop(&mut self) {
        // Only this test thread's unique scratch, never the source baselines.
        if !self.retain.get() && !std::thread::panicking() {
            std::fs::remove_dir_all(&self.path).ok();
        }
    }
}

fn snapshot_options() -> egui_kittest::SnapshotOptions {
    let opts = egui_kittest::SnapshotOptions::default();
    let Ok(baselines) = std::env::var("RETRACE_SNAPSHOTS") else {
        return opts.output_path(
            PathBuf::from(option_env!("CARGO_MANIFEST_DIR").unwrap_or("."))
                .join("snapshots/tests/snapshots"),
        );
    };
    let dir = SCRATCH.with(|scratch| {
        scratch
            .get_or_init(|| {
                static NEXT: AtomicU64 = AtomicU64::new(0);
                let epoch = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let dir = std::env::temp_dir().join(format!(
                    "retrace-snapshots-{}-{epoch}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                std::fs::create_dir(&dir).expect("create the unique scratch snapshot directory");
                for entry in
                    std::fs::read_dir(&baselines).expect("read the baseline resource directory")
                {
                    let src = entry.expect("baseline directory entry").path();
                    let name = src.file_name().expect("baseline file name");
                    std::fs::copy(&src, dir.join(name))
                        .expect("copy a baseline into the scratch directory");
                }
                SnapshotScratch {
                    path: dir,
                    retain: std::cell::Cell::new(false),
                }
            })
            .path
            .clone()
    });
    opts.output_path(dir)
}

/// Whether this run draws the scenes and compares them with their pictures.
fn pictures_are_compared() -> bool {
    let opted_in = match std::env::var("RETRACE_PIXEL_SNAPSHOTS").ok().as_deref() {
        None | Some("0") => false,
        Some("1") => true,
        Some(_) => panic!("RETRACE_PIXEL_SNAPSHOTS must be 0 or 1"),
    };
    cfg!(fbcode_build) || opted_in
}

fn snapshot<State>(h: &mut egui_kittest::Harness<'_, State>, name: &str) {
    if !pictures_are_compared() {
        static NOTICE: std::sync::Once = std::sync::Once::new();
        NOTICE.call_once(|| eprintln!("GUI semantic assertions are enabled; Linux/Mesa pixel comparisons require RETRACE_PIXEL_SNAPSHOTS=1 outside Buck."));
        return;
    }
    match std::env::consts::OS {
        "linux" => {
            if let Err(failure) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h.snapshot(name)))
            {
                SCRATCH.with(|scratch| {
                    if let Some(scratch) = scratch.get() {
                        scratch.retain.set(true);
                    }
                });
                std::panic::resume_unwind(failure);
            }
            every_word_reads(h, name);
        }
        _ => panic!(
            "Pixel baselines require Linux/Mesa; run the portable semantic tests without RETRACE_PIXEL_SNAPSHOTS."
        ),
    }
}

/// Something a scene painted, in the order it was painted.
enum Painted {
    Words(egui::Rect, egui::epaint::TextShape),
    /// A filled box. One that is not `solid` lets what is under it show, dimmed.
    Fill {
        rect: egui::Rect,
        solid: bool,
    },
}

fn painted_by(shape: &egui::Shape, clip: egui::Rect, all: &mut Vec<Painted>) {
    match shape {
        egui::Shape::Vec(shapes) => {
            for shape in shapes {
                painted_by(shape, clip, all);
            }
        }
        egui::Shape::Text(text) => all.push(Painted::Words(
            text.visual_bounding_rect().intersect(clip),
            text.clone(),
        )),
        egui::Shape::Rect(filled) if filled.fill.a() > 0 => all.push(Painted::Fill {
            rect: filled.rect.intersect(clip),
            solid: filled.fill.a() == 255,
        }),
        _ => {}
    }
}

thread_local! {
    /// How many scenes this test has had the words of read: see [`every_word_reads`].
    static SCENES_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Every word that the scene in `h` shows is read easily, in the dark look and in the light
/// one: see [`hard_to_read`].
fn every_word_reads<State>(h: &mut egui_kittest::Harness<'_, State>, name: &str) {
    SCENES_READ.set(SCENES_READ.get() + 1);
    let wrong = words_read(h).wrong_in(name);
    assert!(wrong.is_none(), "{}", wrong.unwrap_or_default());
}

/// What reading the words of a scene came to.
struct WordsRead {
    /// A line for each run of words that is hard to read, in each look.
    hard: Vec<String>,
    /// How many runs of words had their ink measured against their ground, in both looks
    /// together.
    measured: usize,
}

impl WordsRead {
    /// What is wrong with the scene called `name`, if anything is: words that are hard to
    /// read, or no words measured at all, which says nothing of the scene.
    fn wrong_in(&self, name: &str) -> Option<String> {
        if self.measured == 0 {
            return Some(format!(
                "In the scene \u{201c}{name}\u{201d} no words were measured: every one was \
                 left out, as hidden, dimmed or part of what takes no press. A scene that is \
                 put through this check has words to read."
            ));
        }
        (!self.hard.is_empty()).then(|| {
            format!(
                "In the scene \u{201c}{name}\u{201d} these words are hard to read: their ink \
                 is under {}:1 against the ground they are on. Give them an ink of the look \
                 (`gui::looks`), or one that is made for their ground (`gui::looks::on`, \
                 `gui::looks::ink`).\n{}",
                gui::looks::READABLE,
                self.hard.join("\n")
            )
        })
    }
}

/// The words of the scene in `h` whose ink is under [`gui::looks::READABLE`] against the
/// ground they are on, in the dark look and in the light one: a line for each.
///
/// The ink is the one the words were painted in. The ground is the most common color of
/// the picture inside the box of the words. Left out are words that something painted later
/// hides or dims, and the words of a part that takes no press now, which are faint to say
/// so.
fn hard_to_read<State>(h: &mut egui_kittest::Harness<'_, State>) -> Vec<String> {
    words_read(h).hard
}

/// The words of the scene in `h` that are hard to read, as [`hard_to_read`] says, and how
/// many were measured.
fn words_read<State>(h: &mut egui_kittest::Harness<'_, State>) -> WordsRead {
    use std::collections::HashMap;

    let was = h.ctx.theme();
    let mut hard = Vec::new();
    let mut measured = 0;
    for (look, theme) in [("dark", egui::Theme::Dark), ("light", egui::Theme::Light)] {
        h.ctx.set_theme(theme);
        h.run_steps(3);
        let picture = h.render().expect("the scene is drawn");
        let (width, height) = (picture.width() as usize, picture.height() as usize);
        let pixels = picture.as_raw();
        let scale = h.ctx.pixels_per_point();
        let mut all = Vec::new();
        for clipped in &h.output().shapes {
            painted_by(&clipped.shape, clipped.clip_rect, &mut all);
        }
        let takes_no_press: Vec<egui::Rect> = h
            .query_all(egui_kittest::kittest::By::new().include_labels())
            .filter(|part| part.accesskit_node().is_disabled())
            .map(|part| part.rect())
            .collect();
        for (index, piece) in all.iter().enumerate() {
            let Painted::Words(rect, text) = piece else {
                continue;
            };
            if !rect.is_positive() {
                continue;
            }
            let under = |least: f32, solid_only: bool| {
                all[index + 1..].iter().any(|later| match later {
                    Painted::Fill { rect: over, solid } => {
                        (*solid || !solid_only)
                            && over.intersect(*rect).area() >= least * rect.area()
                    }
                    Painted::Words(..) => false,
                })
            };
            // hidden for a quarter or more, or dimmed for half or more
            if under(0.25, true) || under(0.5, false) {
                continue;
            }
            if takes_no_press
                .iter()
                .any(|part| part.contains(rect.center()))
            {
                continue;
            }
            let x0 = (rect.min.x * scale).floor().max(0.0) as usize;
            let y0 = (rect.min.y * scale).floor().max(0.0) as usize;
            let x1 = ((rect.max.x * scale).ceil().max(0.0) as usize).min(width);
            let y1 = ((rect.max.y * scale).ceil().max(0.0) as usize).min(height);
            if x1 <= x0 + 2 || y1 <= y0 + 2 {
                continue;
            }
            let mut colors: HashMap<[u8; 3], usize> = HashMap::new();
            for y in y0..y1 {
                for x in x0..x1 {
                    let at = (y * width + x) * 4;
                    *colors
                        .entry([pixels[at], pixels[at + 1], pixels[at + 2]])
                        .or_default() += 1;
                }
            }
            let [red, green, blue] = colors
                .iter()
                .max_by_key(|(color, pixels)| (**pixels, **color))
                .map(|(color, _)| *color)
                .expect("the box has pixels");
            let ground = egui::Color32::from_rgb(red, green, blue);
            for section in &text.galley.job.sections {
                let range = section.byte_range.start.0..section.byte_range.end.0;
                let said = text.galley.job.text.get(range).unwrap_or_default().trim();
                // a square of color is not a word
                if !said.chars().any(char::is_alphanumeric) {
                    continue;
                }
                let mut ink = text.override_text_color.unwrap_or(section.format.color);
                if ink == egui::Color32::PLACEHOLDER {
                    ink = text.fallback_color;
                }
                let [r, g, b, a] = ink
                    .gamma_multiply(text.opacity_factor)
                    .to_srgba_unmultiplied();
                // an ink that lets the ground through is the two mixed
                let mixed = |ink: u8, ground: u8| {
                    let alpha = f32::from(a) / 255.0;
                    (f32::from(ink) * alpha + f32::from(ground) * (1.0 - alpha)).round() as u8
                };
                let ink = egui::Color32::from_rgb(mixed(r, red), mixed(g, green), mixed(b, blue));
                let contrast = retrace::config::contrast(ink, ground);
                measured += 1;
                if contrast < gui::looks::READABLE {
                    let said: String = said.chars().take(60).collect();
                    hard.push(format!(
                        "  {look}: {contrast:.2}:1  \u{201c}{said}\u{201d}  ink {:?} on {:?}, at {:.0},{:.0}",
                        ink.to_array(),
                        ground.to_array(),
                        rect.min.x,
                        rect.min.y,
                    ));
                }
            }
        }
    }
    h.ctx.set_theme(was);
    h.run_steps(3);
    WordsRead { hard, measured }
}

/// A scene of words that are read easily in both looks. With `faint` it also has words
/// that are hard to read in one look each, and words that only seem to be: a square of
/// color, a button that takes no press, and words that something is painted over.
fn scene_of_words(faint: bool) -> egui_kittest::Harness<'static> {
    let pale = egui::Color32::from_rgb(0xf1, 0xce, 0x63);
    let dim = egui::Color32::from_gray(95);
    let h = egui_kittest::Harness::builder()
        .with_size(egui::vec2(360.0, 170.0))
        .with_options(snapshot_options())
        .build_ui(move |ui| {
            egui::Frame::central_panel(ui.style()).show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                ui.label("read easily in both looks");
                ui.weak("an aside, read easily too");
                if !faint {
                    return;
                }
                ui.label(egui::RichText::new("faint in the dark look").color(dim));
                ui.label(egui::RichText::new("faint in the light look").color(pale));
                ui.label(egui::RichText::new("\u{25a0}").color(pale));
                ui.add_enabled(false, egui::Button::new("takes no press"));
                let hidden = ui.label(egui::RichText::new("under something").color(dim));
                ui.painter()
                    .rect_filled(hidden.rect.expand(2.0), 0.0, ui.visuals().panel_fill);
            });
        });
    gui::set_up(&h.ctx);
    h
}

/// The check that every picture is put through finds the words that are hard to read, in
/// the look they are hard to read in, and nothing else.
#[test]
fn the_check_of_every_word_finds_the_words_that_are_hard_to_read() {
    if !pictures_are_compared() {
        return;
    }
    let mut h = scene_of_words(true);
    h.run();
    let hard = hard_to_read(&mut h);
    let found = |look: &str, said: &str| {
        hard.iter()
            .filter(|line| line.starts_with(&format!("  {look}: ")) && line.contains(said))
            .count()
    };
    assert_eq!(found("dark", "faint in the dark look"), 1, "{hard:#?}");
    assert_eq!(found("light", "faint in the light look"), 1, "{hard:#?}");
    assert_eq!(hard.len(), 2, "{hard:#?}");
    assert_eq!(h.ctx.theme(), egui::Theme::Dark, "the look is as it was");
    // and without them, nothing
    let mut h = scene_of_words(false);
    h.run();
    let read = words_read(&mut h);
    assert_eq!(read.hard, Vec::<String>::new());
    assert_eq!(
        read.measured, 4,
        "two lines of words, in each of the two looks"
    );
    assert_eq!(read.wrong_in("a scene"), None);
}

/// A scene whose words are all left out of the check has had nothing read, and is not passed
/// as one that reads easily.
#[test]
fn a_scene_with_no_words_that_are_measured_is_not_passed() {
    if !pictures_are_compared() {
        return;
    }
    let mut h = egui_kittest::Harness::builder()
        .with_size(egui::vec2(360.0, 170.0))
        .with_options(snapshot_options())
        .build_ui(|ui| {
            egui::Frame::central_panel(ui.style()).show(ui, |ui| {
                ui.add_enabled(false, egui::Button::new("takes no press"));
                ui.label("\u{25a0} \u{2014}");
            });
        });
    gui::set_up(&h.ctx);
    h.run();
    let read = words_read(&mut h);
    assert_eq!(read.measured, 0);
    assert_eq!(read.hard, Vec::<String>::new());
    let wrong = read.wrong_in("nothing to read").unwrap_or_default();
    assert!(
        wrong.contains("no words were measured"),
        "the scene is passed, or is failed for another reason: {wrong}"
    );
}

/// Every scene that is compared with its picture has its words read too: no picture is
/// passed of a scene that was not looked at.
#[test]
fn a_scene_that_is_compared_with_its_picture_has_its_words_read() {
    if !pictures_are_compared() {
        return;
    }
    let mut h = scene_of_words(false);
    h.run();
    let read = SCENES_READ.get();
    snapshot(&mut h, "words_read_easily");
    assert_eq!(SCENES_READ.get(), read + 1);
}

/// The picture of the scene in `h` in the light look, which is what a person whose system
/// is set to light sees. The other pictures are of the dark look.
fn snapshot_in_light<State>(h: &mut egui_kittest::Harness<'_, State>, name: &str) {
    h.ctx.set_theme(egui::Theme::Light);
    h.run_steps(3);
    snapshot(h, name);
    h.ctx.set_theme(egui::Theme::Dark);
    h.run_steps(3);
}

/// A deterministic Ready over the smoke fixture: graph + DAG loaded
/// synchronously, analysis computed inline, embedded popups.
fn ready() -> gui::Ready {
    ready_over("smoke")
}

fn ready_over(stem: &str) -> gui::Ready {
    ready_over_files(
        &testdata(&format!("{stem}-trace.json")),
        &testdata(&format!("{stem}-graph.jsonl")),
    )
}

/// A window over the trace file at `trace` and the graph file at `graph`, which are of the
/// run that the fixtures are of.
fn ready_over_files(trace: &str, graph: &str) -> gui::Ready {
    let mut tr = parse::parse(trace).unwrap();
    // the health panel prints these, and on a fixture this small they are
    // whatever the machine did in the sub-millisecond range
    tr.parse_ms = 7;
    tr.index_ms = 3;
    let g = retrace::graph::load_graph(graph).unwrap();
    let run_id = Some("aaaa-bbbb".to_owned());
    let mut quality = retrace::quality::Quality::assess(&tr, run_id.as_deref(), Some(&g));
    let dag = retrace::dag::build_full(&tr, &g, run_id.as_deref()).map(|(b, st)| {
        quality = quality.stitched(&st);
        Arc::new(b)
    });
    let mut app = gui::Ready::new(tr, run_id.clone());
    if let Some(b) = &dag {
        let d = &b.dag;
        app.cp_list = d
            .cp_path
            .iter()
            .map(|&n| d.act_of_node[n as usize] as usize)
            .collect();
        app.cp_set = Some(app.cp_list.iter().copied().collect());
    }
    app.an = Some(Box::new(
        gui::compute_analysis(&app.tr, Some(&g), dag.as_deref(), run_id.as_deref())
            .expect("analysis"),
    ));
    app.gstate = gui::GState::Ready {
        g: Arc::new(gui::GraphSummary::new(
            &g,
            dag.as_ref()
                .map(|b| retrace::dag::chain_from_bundle(b, &Default::default())),
        )),
        dag,
        quality: Box::new(quality),
    };
    app.native_popups = false;
    app
}

fn harness(app: gui::Ready) -> egui_kittest::Harness<'static, gui::Ready> {
    harness_sized(app, egui::vec2(1450.0, 900.0))
}

fn harness_sized(app: gui::Ready, size: egui::Vec2) -> egui_kittest::Harness<'static, gui::Ready> {
    harness_on(app, size, 1.0)
}

/// [`harness_sized`], on a screen that draws `pixels` to a point: 2 is a dense screen, and
/// 1.1 is what a window zoomed to 110% draws at.
fn harness_on(
    app: gui::Ready,
    size: egui::Vec2,
    pixels: f32,
) -> egui_kittest::Harness<'static, gui::Ready> {
    let mut h = harness_before_its_first_frames(app, size, pixels);
    // a few frames: windows lay out on the second pass
    h.run();
    h
}

/// [`harness_on`] before the window has drawn the frames in which it lays itself out.
fn harness_before_its_first_frames(
    app: gui::Ready,
    size: egui::Vec2,
    pixels: f32,
) -> egui_kittest::Harness<'static, gui::Ready> {
    let h = egui_kittest::Harness::builder()
        .with_size(size)
        .with_pixels_per_point(pixels)
        .with_options(snapshot_options())
        .build_ui_state(|ui, app| gui::update_ready(app, ui), app);
    // kittest builds its own context, so it does not pass through the
    // window's setup and would render arrows as the replacement square
    gui::set_up(&h.ctx);
    h
}

/// A window 1,200 points wide with all of the command in view, on a screen that draws
/// `pixels` to a point, over bars with so many stretches that reading them can take the
/// window more frames than a test usually gives one: it is given as many as it asks for.
fn harness_over_bars_of_many_stretches(
    app: gui::Ready,
    pixels: f32,
) -> egui_kittest::Harness<'static, gui::Ready> {
    let mut h = harness_before_its_first_frames(app, egui::vec2(1200.0, 300.0), pixels);
    settle(&mut h);
    let width = h.state().canvas_w;
    h.state_mut().fit(width);
    settle(&mut h);
    h
}

fn select_fixture_action(stem: &str, name: &str) -> gui::Ready {
    let mut app = ready_over(stem);
    let idx = app
        .tr
        .acts
        .iter()
        .position(|a| app.tr.names[a.name as usize] == name)
        .unwrap_or_else(|| panic!("{stem} fixture has no action named {name}"));
    app.select(idx);
    app
}

/// A person's click on the part that says `label`, and the frames that follow it.
#[track_caller]
fn click<State>(h: &mut egui_kittest::Harness<'_, State>, label: &str) {
    h.get_by_label(label).click();
    h.run();
}

/// [`click`], on the button that says `label`: for words that another part says too.
#[track_caller]
fn click_button<State>(h: &mut egui_kittest::Harness<'_, State>, label: &str) {
    h.get_by_role_and_label(egui::accesskit::Role::Button, label)
        .click();
    h.run();
}

/// [`click`], in a window that asks for frames until a worker thread is done: see [`settle`].
#[track_caller]
fn click_and_settle<State>(h: &mut egui_kittest::Harness<'_, State>, label: &str) {
    h.get_by_label(label).click();
    settle(h);
}

/// [`click_button`], in a window that asks for frames until a worker thread is done.
#[track_caller]
fn click_button_and_settle<State>(h: &mut egui_kittest::Harness<'_, State>, label: &str) {
    h.get_by_role_and_label(egui::accesskit::Role::Button, label)
        .click();
    settle(h);
}

fn click_disclosure(h: &mut egui_kittest::Harness<'_, gui::Ready>, label: &str) {
    click_button(h, label);
    // A hover tooltip must not become part of a layout snapshot.
    h.event(egui::Event::PointerGone);
    h.run();
}

const STAGE_BODY_EXPLANATION: &str =
    "Stage totals are not event order. Counters can overlap; the remainder is not a measured wait.";

fn assert_compact_detail_order(h: &egui_kittest::Harness<'_, gui::Ready>) {
    let mut rows = [
        "Target",
        "Category",
        "Started",
        "Wall time",
        "Chronological activity",
        "Stage totals",
    ]
    .map(|label| (label, h.get_by_label(label).rect().center().y))
    .to_vec();
    rows.push((
        "stage totals bar",
        h.get_by_label("Stage totals — show stages")
            .rect()
            .center()
            .y,
    ));
    rows.push((
        "Stages",
        h.get_by_role_and_label(egui::accesskit::Role::Button, "Stages")
            .rect()
            .center()
            .y,
    ));
    for label in ["Execution", "Graph & context"] {
        rows.push((label, h.get_by_label(label).rect().center().y));
    }
    for pair in rows.windows(2) {
        assert!(
            pair[0].1 < pair[1].1,
            "{} must precede {}: {rows:?}",
            pair[0].0,
            pair[1].0,
        );
    }
    assert!(h.query_by_label("Recorded client-clock activity").is_none());
    assert!(h.query_by_label("Observation").is_none());
    assert!(h.query_by_label("Copy RE diagnostics").is_none());
    assert!(h.query_by_label(STAGE_BODY_EXPLANATION).is_none());
}

/// The bare shell: menu bar, class legend, health chips.
#[test]
fn shell_smoke() {
    let app = ready();
    assert_eq!(app.n_events, 3);
    assert_eq!(app.tr.n_hits, 1);
    assert_eq!(app.an.as_ref().unwrap().stall.with_stages, 2);
    let mut h = harness(app);
    h.run();
    snapshot(&mut h, "shell_smoke");
}

/// A conversion that warned says so above the menu bar until dismissed. One that did not adds
/// nothing there.
#[test]
fn conversion_warnings_show_until_dismissed() {
    let mut h = harness(ready());
    assert!(h.query_by_label("Event-log warnings").is_none());

    let warning = "the log stopped decoding 7 records in: fixture";
    h.state_mut().open_warnings = vec![warning.to_owned()];
    h.run();
    h.get_by_label("Event-log warnings");
    h.get_by_label(warning);
    click_button(&mut h, "Dismiss");
    assert!(h.query_by_label("Event-log warnings").is_none());
    assert!(h.state().open_warnings.is_empty());
}

#[test]
fn command_timeline_without_profile_does_not_claim_whole_command_duration() {
    let mut app = ready();
    assert_eq!(
        app.command_view.actions.map(|(start, end)| end - start),
        Some(900)
    );
    app.panels.command = true;
    let mut h = harness(app);
    h.run();
    h.get_by_label("Whole-command evidence is not available in this trace");
    h.get_by_label(&format!(
        "Recorded action window: {}. This is not the whole command.",
        retrace::humanize::dur(900.0)
    ));
}

#[test]
fn command_timeline_without_positions_has_no_fabricated_axis() {
    use retrace::command_profile::BuckCriticalPath;
    use retrace::command_profile::CommandProfile;
    use retrace::command_profile::CriticalPathEntry;
    let profile = CommandProfile {
        critical_path: Some(BuckCriticalPath {
            entries: vec![CriticalPathEntry {
                duration_us: Some(100),
                total_us: Some(100),
                ..Default::default()
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut h = egui_kittest::Harness::builder()
        .with_size(egui::vec2(1100.0, 900.0))
        .build_ui_state(
            |ui, (profile, state)| {
                gui::command_ui::contents(ui, profile, state, None);
            },
            (profile, gui::command_ui::State::default()),
        );
    gui::set_up(&h.ctx);
    h.run();
    h.get_by_label("Recorded window unavailable");
    h.get_by_label(
        "No positioned path entries were recorded; browse the path table for model weights.",
    );
    assert!(
        h.query_by_label(&format!("0 → {}", retrace::humanize::dur(1.0)))
            .is_none()
    );
}

#[test]
fn command_timeline_discloses_cropped_observations_and_unpositioned_phases() {
    use retrace::command_profile::CommandProfile;
    use retrace::command_profile::ObservedInterval;
    use retrace::command_profile::PhaseSummary;
    let profile = CommandProfile {
        lifecycle: vec![ObservedInterval {
            kind: "FileWatcher".into(),
            start_offset_us: -10,
            duration_us: 20,
            ..Default::default()
        }],
        phases: vec![PhaseSummary {
            kind: "Analysis".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut h = egui_kittest::Harness::builder()
        .with_size(egui::vec2(1100.0, 900.0))
        .build_ui_state(
            |ui, (profile, state)| {
                gui::command_ui::contents(ui, profile, state, None);
            },
            (profile, gui::command_ui::State::default()),
        );
    gui::set_up(&h.ctx);
    h.run();
    h.get_by_label("Some observations predate the recorded origin. They are cropped at zero in this chart; their original offsets remain in the evidence tables.");
    assert!(h.state().0.phases[0].union_intervals.is_empty());
}

fn command_only_ready(failed: bool) -> gui::Ready {
    let mut tr = parse::parse(&testdata("command-only-trace.json")).unwrap();
    assert!(tr.acts.is_empty());
    let run = &mut tr.runs[0];
    if failed {
        run.outcome = retrace::types::Outcome::Failed;
        run.argv = Some("buck2 uquery fbcode//demo:target unused-argument".into());
        let p = run.command_profile.as_mut().unwrap();
        p.command_kind = Some("uquery".into());
        p.result_outcome = Some("failed".into());
        p.result_error =
            Some("Query args supplied without any `%s` placeholder in the query".into());
        p.phases.clear();
        p.snapshots.clear();
        p.lifecycle.clear();
        p.command_start_offset_us = Some(0);
        p.command_end_offset_us = Some(4189);
    }
    let id = run.run.clone();
    let mut app = gui::Ready::new(tr, Some(id));
    app.native_popups = false;
    app
}

#[test]
fn command_only_profile_is_main_content_without_action_controls() {
    let mut h = command_only_harness(false);
    h.get_by_label("Command profile");
    if cfg!(fbcode_build) {
        h.get_by_label("Open build page");
    } else {
        assert!(
            h.query_by_label("Open build page").is_none(),
            "the open-source build has no built-in build page"
        );
    }
    assert!(!h.state().panels.command);
    assert!(h.query_by_label("Build timeline").is_none());
    assert!(h.query_by_label("Action window").is_none());
    snapshot(&mut h, "command_only_profile");
    h.query_all_by_role_and_label(egui::accesskit::Role::Button, "Analysis")
        .into_iter()
        .max_by(|a, b| a.rect().center().y.total_cmp(&b.rect().center().y))
        .unwrap()
        .click();
    h.run();
    assert!(h.query_by_label("Longest recorded examples").is_some());
    click(&mut h, "Copy command ID");
    click(&mut h, "Help");
    click(&mut h, "Parts of the window, and keys ?");
    assert!(h.state().panels.help);
}

#[test]
fn command_only_failure_shows_recorded_diagnostic() {
    let mut h = command_only_harness(true);
    h.get_by_label("Recorded command diagnostic");
    h.get_by_label("Query args supplied without any `%s` placeholder in the query");
    click(&mut h, "Copy diagnostic");
    h.event(egui::Event::PointerGone);
    h.run();
    snapshot(&mut h, "command_only_failure");
}

fn command_only_harness(failed: bool) -> egui_kittest::Harness<'static, gui::Ready> {
    let mut h = egui_kittest::Harness::builder()
        .with_size(egui::vec2(1450.0, 900.0))
        .with_options(snapshot_options())
        .build_ui_state(
            |ui, app| gui::update_ready(app, ui),
            command_only_ready(failed),
        );
    gui::set_up(&h.ctx);
    h.run();
    h
}

fn command_profile_example() -> retrace::command_profile::CommandProfile {
    use retrace::command_profile::*;
    let span = |kind: &str, start, dur, name: &str| ObservedInterval {
        kind: kind.into(),
        label: Some(name.into()),
        start_offset_us: start,
        duration_us: dur,
        ..Default::default()
    };
    let mut profile = CommandProfile {
        origin_us: 1_000_000,
        command_start_offset_us: Some(3_000_000),
        command_end_offset_us: Some(181_500_000),
        command_kind: Some("install".into()),
        result_outcome: Some("failed".into()),
        ..Default::default()
    };
    for (kind, a, b, count) in [
        ("LoadPackage", 4_000_000, 75_000_000, 9200),
        ("Analysis", 5_000_000, 172_000_000, 329738),
        ("Materialization", 72_000_000, 176_000_000, 12000),
    ] {
        profile.phases.push(PhaseSummary {
            kind: kind.into(),
            count,
            completed: count,
            total_duration_us: (b - a) * 3,
            union_intervals: vec![[a, b]],
            union_complete: true,
            top: vec![span(kind, a, 2_400_000, "fb4a · sample recorded target")],
            ..Default::default()
        });
    }
    profile.lifecycle = vec![
        span(
            "FileWatcher",
            3_000_000,
            1_000_000,
            "synchronize source changes",
        ),
        span(
            "InstallEventInfo",
            160_000_000,
            21_000_000,
            "fb4a · file-ready RPC",
        ),
    ];
    profile.critical_path = Some(BuckCriticalPath {
        entries: vec![
            CriticalPathEntry {
                kind: "GenericEntry".into(),
                label: "buckd_command_init".into(),
                start_offset_us: Some(0),
                duration_us: Some(1_000_000),
                total_us: Some(1_000_000),
                ..Default::default()
            },
            CriticalPathEntry {
                kind: "Analysis".into(),
                label: "fb4a analysis".into(),
                start_offset_us: Some(5_000_000),
                duration_us: Some(35_000_000),
                total_us: Some(40_000_000),
                ..Default::default()
            },
            CriticalPathEntry {
                kind: "ActionExecution".into(),
                label: "fb4a cached artifacts".into(),
                start_offset_us: Some(80_000_000),
                duration_us: Some(50_500_000),
                total_us: Some(50_500_000),
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    profile.snapshots = (0..=18)
        .map(|i| SnapshotSample {
            offset_us: i * 10_000_000,
            cpu_us: Some(i as u64 * 240_000_000),
            rss_bytes: Some((4 + i as u64 * 3) << 30),
            download_bytes: Some((i as u64) << 29),
            ..Default::default()
        })
        .collect();
    profile
}

#[test]
fn command_timeline_and_phase_selection() {
    use retrace::gui::command_ui;
    let state = (
        command_profile_example(),
        command_ui::State {
            actions: Some((69_400_000, 176_200_000)),
            ..Default::default()
        },
    );
    let mut h = egui_kittest::Harness::builder()
        .with_size(egui::vec2(1100.0, 900.0))
        .with_options(snapshot_options())
        .build_ui_state(
            |ui, (profile, state)| {
                command_ui::contents(ui, profile, state, Some(50_492_169));
            },
            state,
        );
    gui::set_up(&h.ctx);
    h.run();
    snapshot(&mut h, "command_timeline");
    click_button(&mut h, "Analysis");
    assert_eq!(h.state().1.selection, command_ui::Selection::Phase(1));
    assert!(h.query_by_label("Longest recorded examples").is_some());
    h.event(egui::Event::PointerGone);
    h.run();
    snapshot(&mut h, "command_analysis_phase");
    // a span of the command's own work is called what its bar on the timeline is called
    click_button(&mut h, "file watcher sync");
    assert_eq!(h.state().1.selection, command_ui::Selection::Lifecycle(0));
    h.get_by_label("synchronize source changes");
    click_button(&mut h, "install: send");
    assert_eq!(h.state().1.selection, command_ui::Selection::Lifecycle(1));
    h.get_by_label("This is an installer file-ready RPC, not total device installation time. Artifact production and installer activity may overlap.");
}

#[test]
fn command_path_inspection_keeps_clock_scope() {
    use retrace::gui::command_ui;
    let state = (
        command_profile_example(),
        command_ui::State {
            path_table: true,
            ..Default::default()
        },
    );
    let mut h = egui_kittest::Harness::builder()
        .with_size(egui::vec2(1100.0, 1100.0))
        .with_options(snapshot_options())
        .build_ui_state(
            |ui, (profile, state)| {
                command_ui::contents(ui, profile, state, None);
            },
            state,
        );
    gui::set_up(&h.ctx);
    h.run();
    assert_eq!(h.state().1.selection, command_ui::Selection::Command);
    click_button(&mut h, "Next step");
    assert_eq!(h.state().1.selection, command_ui::Selection::Entry(0));
    h.get_by_label("buckd_command_init");
    click_button(&mut h, "Next step");
    assert_eq!(h.state().1.selection, command_ui::Selection::Entry(1));
    assert!(
        h.query_by_label("Reported critical path · Buck command clock")
            .is_some()
    );
    assert!(h.query_by_label("Path cost").is_some());
    h.event(egui::Event::PointerGone);
    h.run();
    snapshot(&mut h, "command_reported_path");
}

#[test]
fn incomplete_command_keeps_cancellation_partial_coverage_and_missing_end() {
    use retrace::command_profile::*;
    use retrace::gui::command_ui;
    let profile = CommandProfile {
        origin_us: 1_000_000,
        command_start_offset_us: Some(2_000_000),
        lifecycle: vec![ObservedInterval {
            kind: "FileWatcher".into(),
            label: Some("watcher canceled while synchronizing changes".into()),
            start_offset_us: 3_000_000,
            duration_us: 2_000_000,
            cancelled: true,
            ..Default::default()
        }],
        phases: vec![PhaseSummary {
            kind: "Analysis".into(),
            count: 3,
            completed: 1,
            open_at_eof: 2,
            total_duration_us: 1_000_000,
            union_intervals: vec![[6_000_000, 7_000_000]],
            union_complete: false,
            top: vec![ObservedInterval {
                kind: "Analysis".into(),
                label: Some("one completed analysis; two starts remain open".into()),
                start_offset_us: 6_000_000,
                duration_us: 1_000_000,
                ..Default::default()
            }],
            ..Default::default()
        }],
        snapshots: vec![
            SnapshotSample {
                offset_us: 0,
                cpu_us: Some(0),
                ..Default::default()
            },
            SnapshotSample {
                offset_us: 10_000_000,
                cpu_us: Some(10_000_000),
                ..Default::default()
            },
        ],
        warnings: vec![
            "Only a readable prefix was retained; open spans have no invented end.".into(),
        ],
        ..Default::default()
    };
    profile.validate().unwrap();
    assert_eq!(
        command_ui::extent(&profile, None),
        10_000_000,
        "the latest snapshot is later than any completed interval"
    );
    let marker_only = CommandProfile {
        origin_us: 1_000_000,
        command_start_offset_us: Some(2_000_000),
        ..Default::default()
    };
    assert_eq!(command_ui::extent(&marker_only, None), 2_000_000);
    assert_eq!(profile.phases[0].active_us(), None);
    assert_eq!(profile.phases[0].retained_active_us(), Some(1_000_000));
    let mut h = egui_kittest::Harness::builder()
        .with_size(egui::vec2(1100.0, 950.0))
        .with_options(snapshot_options())
        .build_ui_state(
            |ui, (profile, state)| {
                command_ui::contents(ui, profile, state, None);
            },
            (profile, command_ui::State::default()),
        );
    gui::set_up(&h.ctx);
    h.run();
    h.get_by_label("Command end was not recorded. The chart ends at the latest retained observation, not a claimed command completion.");
    assert!(h.query_by_label("Command end marker").is_none());
    assert!(
        h.query_by_label("Reported critical path · Buck command clock")
            .is_none()
    );
    assert!(h.query_by_label("Buck reported path").is_none());
    click_button(&mut h, "file watcher sync");
    assert_eq!(h.state().1.selection, command_ui::Selection::Lifecycle(0));
    h.get_by_label("Canceled");
    h.get_by_label("watcher canceled while synchronizing changes");
    h.event(egui::Event::PointerGone);
    h.run();
    snapshot(&mut h, "command_incomplete_lifecycle");

    // The label carries a partial-coverage indicator; select this model row
    // directly so the assertion is about evidence, not indicator wording.
    h.state_mut().1.selection = command_ui::Selection::Phase(0);
    h.run();
    h.get_by_label(&format!(
        "at least {} (partial interval coverage)",
        retrace::humanize::dur(1_000_000.0)
    ));
    snapshot(&mut h, "command_incomplete_phase");
    click_button(&mut h, "Browse reported path");
    assert!(
        !h.state().1.path_table,
        "missing path control must remain disabled"
    );
    assert!(h.query_by_label("Path cost").is_none());
}

#[test]
fn command_timeline_is_visible_inside_the_actual_shell() {
    use retrace::command_profile::*;
    let mut app = ready();
    let profile = CommandProfile {
        origin_us: 1_000_000,
        run: app.run_id.clone(),
        command_start_offset_us: Some(0),
        command_end_offset_us: Some(1500),
        command_kind: Some("build".into()),
        result_outcome: Some("failed".into()),
        lifecycle: vec![ObservedInterval {
            kind: "FileWatcher".into(),
            start_offset_us: 0,
            duration_us: 100,
            label: Some("synchronize fixture inputs".into()),
            ..Default::default()
        }],
        phases: vec![PhaseSummary {
            kind: "Analysis".into(),
            count: 1,
            completed: 1,
            total_duration_us: 200,
            union_intervals: vec![[50, 250]],
            union_complete: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    profile.validate().unwrap();
    Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .runs[0]
        .command_profile = Some(profile);
    app.command_view = gui::command_ui::State::new(&app.tr, app.run_id.as_deref());
    app.panels.command = true;
    let mut h = harness(app);
    h.get_by_label("Build timeline — whole command");
    h.get_by_label("Where the command spent time");
    assert!(
        h.query_by_label("Whole-command evidence is not available in this trace")
            .is_none()
    );
    assert!(
        h.query_by_label("Reported critical path · Buck command clock")
            .is_none()
    );
    snapshot(&mut h, "command_timeline_shell");
}

#[test]
fn analysis_menu_order_and_command_timeline_is_opt_in() {
    let mut app = ready();
    Arc::get_mut(&mut app.tr).unwrap().runs[0].command_profile = Some(command_profile_example());
    let mut loaded = gui::Ready::new(Arc::try_unwrap(app.tr).ok().unwrap(), app.run_id);
    loaded.gstate = app.gstate;
    loaded.cp_list = app.cp_list;
    loaded.an = app.an;
    loaded.native_popups = false;
    assert!(!loaded.panels.command);
    let mut h = harness(loaded);
    assert!(h.query_by_label("Where the command spent time").is_none());
    click_button(&mut h, "Analysis");
    let y = ["Build Overview", "Critical Path", "Build Timeline"]
        .map(|label| h.get_by_label(label).rect().center().y);
    assert!(y[0] < y[1] && y[1] < y[2]);
    assert!(h.query_by_label("Greedy CP cascade").is_none());
    click(&mut h, "Build Timeline");
    assert!(h.state().panels.command);
    h.get_by_label("Where the command spent time");
}

/// The critical path opens from the menu bar itself, without a trip through the Analysis menu.
#[test]
fn critical_path_opens_from_the_menu_bar() {
    let mut h = harness(ready());
    assert!(!h.state().panels.cp);
    click_button(&mut h, "Critical path");
    assert!(h.state().panels.cp && !h.state().panels.reported_cp);
}

/// Without a dependency graph the button opens the path buck2 reported, when the log has one.
#[test]
fn critical_path_button_falls_back_to_the_path_buck2_reported() {
    let mut app = ready();
    Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .runs[0]
        .command_profile = Some(command_profile_example());
    app.command_view = gui::command_ui::State::new(&app.tr, app.run_id.as_deref());
    app.gstate = gui::GState::Absent;
    let mut h = harness(app);
    click_button(&mut h, "Critical path");
    assert!(h.state().panels.reported_cp && !h.state().panels.cp);
}

/// With no dependency graph and no path reported by buck2, the button has nothing to open.
#[test]
fn critical_path_button_does_nothing_without_a_graph_or_a_reported_path() {
    let mut app = ready();
    app.gstate = gui::GState::Absent;
    let mut h = harness(app);
    click_button(&mut h, "Critical path");
    assert!(!h.state().panels.cp && !h.state().panels.reported_cp);
}

/// The commit the captures of the tests below were made at.
const MADE_UP_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

/// The smoke fixture's trace without its dependency graph, which it says was not recorded. Its
/// header says `line` was typed by a made-up person at the root of a checkout, with
/// uncommitted changes.
fn ready_without_a_graph(line: &[&str]) -> gui::Ready {
    let mut app = ready();
    let run = &mut Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .runs[0];
    run.dep_capture = Some(retrace::types::CaptureState::NotEnabled);
    run.user = Some("pexample".to_owned());
    run.hostname = Some("devvm7.example.com".to_owned());
    run.recorded = retrace::rerun::Recorded {
        line: line.iter().map(|word| (*word).to_owned()).collect(),
        commit: Some(retrace::rerun::Commit::Sapling(MADE_UP_COMMIT.to_owned())),
        local_changes: Some(true),
        project_root: Some("/repo".to_owned()),
    };
    app.cp_list.clear();
    app.cp_set = None;
    app.an = Some(Box::new(
        gui::compute_analysis(&app.tr, None, None, app.run_id.as_deref()).expect("analysis"),
    ));
    // the overview must not depend on the machine: see `shell_with_overview`
    if let Some(an) = &mut app.an {
        for r in &mut an.ov_rows {
            match r.key {
                "Date" => r.value = fmt_when_utc(1_000_000),
                "Trace file" => r.value = "<fixtures>/smoke-trace.json".to_owned(),
                _ => {}
            }
        }
    }
    app.gstate = gui::GState::Absent;
    app
}

/// The commands that run the fixture's build again with `line`, as the window shows them.
fn commands_that_run_it_again(line: &str) -> String {
    // the daemon that is stopped first is the one of the isolation directory `line` names
    let isolated = line
        .split_once("--isolation-dir ")
        .and_then(|(_, rest)| rest.split(' ').next())
        .map(|dir| format!(" --isolation-dir {dir}"))
        .unwrap_or_default();
    format!(
        "# It ran with uncommitted changes. No log holds those: this runs the commit alone.\n\
         sl goto {MADE_UP_COMMIT}\n\
         # Run from the root of the checkout.\n\
         # A Buck2 daemon that has built this before leaves a run nothing to record. This stops \
         it, and with it any other command it is running.\n\
         buck2 --client-metadata id=retrace{isolated} kill\n\
         {line}"
    )
}

/// How often the made-up way to run a command was asked to start one.
static MADE_UP_RUNS_STARTED: AtomicU64 = AtomicU64::new(0);

/// A made-up way to run a command on a machine of its own. It starts nothing.
fn made_up_runner() -> retrace::rerun::Runner {
    retrace::rerun::Runner {
        label: "Run it on a machine of its own",
        about: "A made-up way to run the command, for the tests. It starts nothing.",
        request: |again, fresh| Ok(format!("Please run:\n{}", again.script(fresh))),
        start: |_, _, _| {
            MADE_UP_RUNS_STARTED.fetch_add(1, Ordering::SeqCst);
            Ok(retrace::rerun::Started {
                says: "A machine is running it.".to_owned(),
                link: Some("https://example.com/runs/1".to_owned()),
            })
        },
    }
}

/// A build with no dependency graph is offered to be run again, from its overview. The window
/// shows the commands to copy. A build of retrace with no way to run them elsewhere, as the
/// open-source one is, shows nothing more.
#[test]
fn a_build_without_a_graph_is_offered_to_be_run_again_and_the_window_gives_the_commands() {
    let mut app = ready_without_a_graph(&["buck2", "build", "@mode/opt", "fbcode//x:y"]);
    app.panels.overview = true;
    let mut h = harness(app);
    h.run();
    h.get_by_label("This command was run without recording its action graph.");
    snapshot(&mut h, "overview_offers_to_run_again");
    click_button(&mut h, gui::rerun_ui::OFFER);
    assert!(h.state().panels.rerun);
    h.state_mut().panels.overview = false;
    h.run();
    h.get_by_label(&commands_that_run_it_again(
        "buck2 --client-metadata id=retrace build @mode/opt fbcode//x:y --log-action-graph",
    ));
    h.get_by_label("by pexample on devvm7.example.com");
    h.get_by_label("the root of the checkout");
    h.get_by_label(
        "It ran with uncommitted changes. No log holds those: running it again runs the commit \
         alone, which can build something else.",
    );
    h.get_by_role_and_label(egui::accesskit::Role::Button, gui::rerun_ui::COPY);
    assert!(
        h.query_by_label("What is sent, word for word").is_none(),
        "no test allows the window to reach outside the process"
    );

    // building everything again is the same command in an isolation directory of its own
    click(&mut h, "Build everything again");
    h.get_by_label(&commands_that_run_it_again(
        "buck2 --client-metadata id=retrace --isolation-dir retrace-aaaabbbb build @mode/opt \
         fbcode//x:y --log-action-graph",
    ));
}

/// A trace that was written before traces said whether the graph was recorded does not say.
/// Such a build is still offered to be run again, and nothing says that it was run without
/// its graph recorded: that is not known.
#[test]
fn a_build_whose_trace_does_not_say_is_not_said_to_be_run_without_its_graph() {
    let mut app = ready_without_a_graph(&["buck2", "build", "fbcode//x:y"]);
    Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .runs[0]
        .dep_capture = None;
    app.panels.overview = true;
    let mut h = harness(app);
    h.run();
    h.get_by_label("Retrace has no dependency graph of this command.");
    assert!(
        h.query_by_label_contains("run without").is_none(),
        "the overview does not say what is not known"
    );
    click_button(&mut h, gui::rerun_ui::OFFER);
    h.state_mut().panels.overview = false;
    h.run();
    h.get_by_label_contains(
        "Running this command again at the same commit with --log-action-graph records its \
         dependency graph.",
    );
    assert!(
        h.query_by_label_contains("run without").is_none(),
        "the window does not say what is not known"
    );
}

/// Where there is a way to run the command on a machine of its own, the window says what is
/// sent, word for word, and starts nothing until its button is pressed.
#[test]
fn the_window_says_what_is_sent_and_starts_a_run_only_when_asked() {
    let mut app = ready_without_a_graph(&["buck2", "build", "@mode/opt", "fbcode//x:y"]);
    app.rerun = gui::rerun_ui::State::running_with(made_up_runner());
    app.panels.rerun = true;
    let mut h = harness(app);
    settle(&mut h);
    h.get_by_label("A made-up way to run the command, for the tests. It starts nothing.");
    h.get_by_label(&format!(
        "Please run:\n{}",
        commands_that_run_it_again(
            "buck2 --client-metadata id=retrace build @mode/opt fbcode//x:y --log-action-graph"
        )
    ));
    assert_eq!(
        MADE_UP_RUNS_STARTED.load(Ordering::SeqCst),
        0,
        "showing the window starts nothing"
    );
    snapshot(&mut h, "rerun_window");

    click_button_and_settle(&mut h, "Run it on a machine of its own");
    h.get_by_label("A machine is running it.");
    h.get_by_label("https://example.com/runs/1");
    assert_eq!(MADE_UP_RUNS_STARTED.load(Ordering::SeqCst), 1);
    assert!(
        h.query_by_role_and_label(
            egui::accesskit::Role::Button,
            "Run it on a machine of its own"
        )
        .is_none(),
        "what is running is not started a second time"
    );

    // Building everything again is another request, which nothing was started for yet.
    click_and_settle(&mut h, "Build everything again");
    assert!(h.query_by_label("A machine is running it.").is_none());
    h.get_by_role_and_label(
        egui::accesskit::Role::Button,
        "Run it on a machine of its own",
    );
    assert_eq!(MADE_UP_RUNS_STARTED.load(Ordering::SeqCst), 1);

    // Back on the first request, what was started for it is still said: it is not started twice.
    click_and_settle(&mut h, "Build everything again");
    h.get_by_label("A machine is running it.");
    assert!(
        h.query_by_role_and_label(
            egui::accesskit::Role::Button,
            "Run it on a machine of its own"
        )
        .is_none()
    );
}

/// While a start is under way, the other run cannot be asked for: the answer that comes is
/// about the run that was started, and the window shows the request of the run it is on.
#[test]
fn the_other_run_cannot_be_asked_for_while_a_start_is_under_way() {
    static ANSWER: AtomicBool = AtomicBool::new(false);
    let runner = retrace::rerun::Runner {
        // answers once the test lets it, and says which run it was started for
        start: |_, fresh, _| {
            let since = Instant::now();
            while !ANSWER.load(Ordering::SeqCst) && since.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(retrace::rerun::Started {
                says: format!("A machine is running it. Everything again: {fresh}."),
                link: None,
            })
        },
        ..made_up_runner()
    };
    let mut app = ready_without_a_graph(&["buck2", "build", "fbcode//x:y"]);
    app.rerun = gui::rerun_ui::State::running_with(runner);
    app.panels.rerun = true;
    let mut h = harness(app);
    settle(&mut h);
    let request = format!(
        "Please run:\n{}",
        commands_that_run_it_again(
            "buck2 --client-metadata id=retrace build fbcode//x:y --log-action-graph"
        )
    );
    h.get_by_label(&request);
    assert!(
        !h.get_by_label("Build everything again")
            .accesskit_node()
            .is_disabled()
    );
    h.get_by_role_and_label(
        egui::accesskit::Role::Button,
        "Run it on a machine of its own",
    )
    .click();
    h.step();
    h.step();
    h.get_by_label("starting\u{2026}");
    let everything = h.get_by_label("Build everything again");
    assert!(
        everything.accesskit_node().is_disabled(),
        "the other run cannot be asked for while a start is under way"
    );
    everything.click();
    h.step();
    h.step();
    h.get_by_label(&request);

    ANSWER.store(true, Ordering::SeqCst);
    settle(&mut h);
    h.get_by_label("A machine is running it. Everything again: false.");
    h.get_by_label(&request);
    assert!(
        !h.get_by_label("Build everything again")
            .accesskit_node()
            .is_disabled(),
        "once the start has answered, the other run can be asked for"
    );
}

/// A start that fails says why, and can be tried again.
#[test]
fn a_run_that_does_not_start_says_why_and_can_be_tried_again() {
    static TRIED: AtomicU64 = AtomicU64::new(0);
    let runner = retrace::rerun::Runner {
        start: |_, _, _| {
            if TRIED.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(std::io::Error::other("no answer in 60 seconds").into());
            }
            Ok(retrace::rerun::Started {
                says: "A machine is running it.".to_owned(),
                link: None,
            })
        },
        ..made_up_runner()
    };
    let mut app = ready_without_a_graph(&["buck2", "test", "fbcode//x:y"]);
    app.rerun = gui::rerun_ui::State::running_with(runner);
    app.panels.rerun = true;
    let mut h = harness(app);
    settle(&mut h);
    click_button_and_settle(&mut h, "Run it on a machine of its own");
    h.get_by_label("It did not start: no answer in 60 seconds");
    click_button_and_settle(&mut h, "Run it on a machine of its own");
    h.get_by_label("A machine is running it.");
    assert_eq!(TRIED.load(Ordering::SeqCst), 2);
}

/// A way to run the command elsewhere that cannot send this command line says so, and has no
/// button to start it. The commands can still be copied.
#[test]
fn a_command_line_that_cannot_be_sent_has_no_button_to_send_it() {
    let runner = retrace::rerun::Runner {
        request: |_, _| Err(retrace::rerun::Unsendable::CommandLine),
        ..made_up_runner()
    };
    let mut app = ready_without_a_graph(&["buck2", "build", "fbcode//x:y"]);
    app.rerun = gui::rerun_ui::State::running_with(runner);
    app.panels.rerun = true;
    let mut h = harness(app);
    settle(&mut h);
    h.get_by_label(
        "A word of the command line holds a space, a backquote or a character outside \
         printable ASCII, which a request cannot hold safely. Copy the commands and run them \
         yourself.",
    );
    h.get_by_role_and_label(egui::accesskit::Role::Button, gui::rerun_ui::COPY);
    assert!(
        h.query_by_role_and_label(
            egui::accesskit::Role::Button,
            "Run it on a machine of its own"
        )
        .is_none()
    );
}

/// The window with the path buck2 reported, which a build without a graph falls back to, offers
/// it too.
#[test]
fn the_reported_path_offers_to_run_the_build_again() {
    let mut app = ready_without_a_graph(&["buck2", "build", "fbcode//x:y"]);
    Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .runs[0]
        .command_profile = Some(command_profile_example());
    app.command_view = gui::command_ui::State::new(&app.tr, app.run_id.as_deref());
    app.panels.reported_cp = true;
    let mut h = harness(app);
    h.run();
    click_button(&mut h, gui::rerun_ui::OFFER);
    assert!(h.state().panels.rerun);
}

/// Running again is offered for what it helps: not where the graph was recorded, and not for a
/// command whose second run would do more than build.
#[test]
fn running_again_is_not_offered_with_a_graph_or_for_a_command_that_is_not_a_build() {
    let offered = |app: gui::Ready| {
        let mut h = harness(app);
        h.run();
        h.query_by_role_and_label(egui::accesskit::Role::Button, gui::rerun_ui::OFFER)
            .is_some()
    };
    let mut with_a_graph = ready();
    with_a_graph.panels.overview = true;
    assert!(!offered(with_a_graph));

    let mut a_run = ready_without_a_graph(&["buck2", "run", "fbcode//x:y"]);
    a_run.panels.overview = true;
    assert!(!offered(a_run));

    let mut a_test = ready_without_a_graph(&["buck2", "test", "fbcode//x:y"]);
    a_test.panels.overview = true;
    assert!(offered(a_test));
}

/// Opens the Help menu of the window `h` drives and chooses `item` in it.
fn choose_help<State>(h: &mut egui_kittest::Harness<'_, State>, item: &str) {
    click_button(h, "Help");
    click(h, item);
}

/// Help is the last menu on the bar. It has the page to start with, what explains the window,
/// the manual's sections, the reference documents and what this retrace is. After it, at the
/// right end of the bar, come the button that starts a report and the version.
#[test]
fn the_help_menu_is_last_on_the_bar_and_lists_the_help_pages() {
    let mut h = harness(ready());
    let x = [
        "Open",
        "Analysis",
        "View",
        "Critical path",
        "Build timeline",
        "Help",
        "Report a problem",
        gui::help_menu::VERSION,
    ]
    .map(|label| {
        h.get_by_role_and_label(egui::accesskit::Role::Button, label)
            .rect()
            .center()
            .x
    });
    assert!(x.windows(2).all(|pair| pair[0] < pair[1]), "{x:?}");

    click_button(&mut h, "Help");
    let y = [
        "Getting started",
        "Parts of the window, and keys ?",
        "Stage glossary",
        "Overview",
        "Input",
        "Timeline navigation",
        "A window that a program can drive",
        "Settings",
        "The stage taxonomy",
        "The honesty contract",
        "Driving the window from a program",
        "Report a problem\u{2026}",
        "About retrace",
    ]
    .map(|item| h.get_by_label(item).rect().center().y);
    assert!(y.windows(2).all(|pair| pair[0] < pair[1]), "{y:?}");
    assert_eq!(gui::help_menu::showing(&h.ctx), None);

    click(&mut h, "Getting started");
    assert_eq!(gui::help_menu::showing(&h.ctx), Some("Getting started"));
    h.get_by_label("Open a command");
    h.get_by_label("retrace --last");
}

/// What explains an open command's window is under Help, and no longer under View.
#[test]
fn the_keys_and_the_stage_glossary_open_from_the_help_menu() {
    let mut view = harness(ready());
    click_button(&mut view, "View");
    view.get_by_label_contains("Find action");
    assert!(view.query_by_label("Stage glossary").is_none());
    assert!(
        view.query_by_label("Parts of the window, and keys ?")
            .is_none()
    );

    let mut h = harness(ready());
    choose_help(&mut h, "Stage glossary");
    assert!(h.state().panels.glossary);
    // a popup inside the main window can lie over the menu bar, so the first is closed
    h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Escape);
    h.run();
    choose_help(&mut h, "Parts of the window, and keys ?");
    assert!(h.state().panels.help);
}

/// A link in a page opens the page it names, and the box at the top of the window opens any
/// page.
#[test]
fn a_help_page_leads_to_the_others() {
    let mut h = harness(ready());
    choose_help(&mut h, "Getting started");
    // the link is near the end of the page, below what the window shows at first
    h.get_by_label("Settings").scroll_to_me();
    h.run();
    click(&mut h, "Settings");
    assert_eq!(gui::help_menu::showing(&h.ctx), Some("Settings"));
    h.get_by_label("$RETRACE_CONFIG");

    h.get_by_role(egui::accesskit::Role::ComboBox).click();
    h.run();
    click(&mut h, "Integration boundaries");
    assert_eq!(
        gui::help_menu::showing(&h.ctx),
        Some("Integration boundaries")
    );
    // a cell of that page's table
    h.get_by_label("Remote Command ID download");
}

/// The Help window says what this retrace is and where it keeps things.
#[test]
fn about_retrace_names_the_build_and_where_things_are_kept() {
    let mut h = harness(ready());
    choose_help(&mut h, "About retrace");
    assert_eq!(gui::help_menu::showing(&h.ctx), Some("About retrace"));
    h.get_by_label("A viewer for Buck2 build traces.");
    for name in [
        "Version",
        "Program",
        "Settings file",
        "Local cache",
        "Buck2",
        "Source",
        "Problems",
    ] {
        h.get_by_label(name);
    }
    // the links say where they lead
    h.get_by_label("buck2.build");
    h.get_by_label("github.com/facebook/buck2");
    h.get_by_label(retrace::report::place().shown);
}

/// What the window handed the system to copy in the frames that `steps` draws.
fn copied_in<State>(h: &mut egui_kittest::Harness<'_, State>, steps: usize) -> Option<String> {
    for _ in 0..steps {
        h.step();
        let copied = h
            .output()
            .platform_output
            .commands
            .iter()
            .find_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            });
        if copied.is_some() {
            return copied;
        }
    }
    None
}

/// What the windows of these tests are told their build is known by. Left to itself a window
/// reads the file that holds the program, and has the answer at a moment no test can choose.
const BUILD: &str = "build 0123456789ab";

fn build_known() -> Option<String> {
    Some(BUILD.to_owned())
}

fn build_not_known_yet() -> Option<String> {
    None
}

/// Chooses the page `title` in the box at the top of the Help window that `h` has open.
fn choose_help_page<State>(h: &mut egui_kittest::Harness<'_, State>, title: &str) {
    h.get_by_role(egui::accesskit::Role::ComboBox).click();
    h.run();
    // the box's list is drawn below whatever else has the page's name
    let lowest = h
        .query_all_by_label(title)
        .max_by(|a, b| a.rect().center().y.total_cmp(&b.rect().center().y));
    lowest
        .unwrap_or_else(|| panic!("no page is {title}"))
        .click();
    h.run();
}

/// The button at the end of the bar starts a report of a problem: the lines a report starts
/// with, which name this retrace and the command on screen, a button that copies them, and
/// where the report goes.
#[test]
fn report_a_problem_starts_a_report_that_names_this_retrace_and_the_command() {
    let version = gui::help_menu::VERSION;
    let mut h = harness(ready_over("chain"));
    // the lines can be copied once the build is known
    gui::help_menu::build_told_by(&h.ctx, build_known);
    h.run();
    assert_eq!(gui::help_menu::showing(&h.ctx), None);
    click_button(&mut h, gui::help_menu::REPORT);
    assert_eq!(
        gui::help_menu::showing(&h.ctx),
        Some(gui::help_menu::REPORT)
    );
    h.get_by_label_contains("What I did:\n\nWhat I expected:\n\nWhat happened:\n\n");
    h.get_by_label_contains(&format!("retrace {version} ("));
    h.get_by_label_contains(&format!(
        ", {} {}\nCommand ID: aaaa-bbbb",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    h.get_by_label("Then fill them in and send them to");
    h.get_by_label(retrace::report::place().shown);
    h.get_by_label("Read the lines over first, and take out what you would rather not share.");
    assert!(h.query_by_label("Copied.").is_none());

    h.get_by_label("Copy these lines").click();
    let copied = copied_in(&mut h, 5).expect("the lines are copied");
    assert!(
        copied.starts_with(&format!(
            "What I did:\n\nWhat I expected:\n\nWhat happened:\n\nretrace {version} ("
        )),
        "{copied}"
    );
    assert!(copied.ends_with("\nCommand ID: aaaa-bbbb\n"), "{copied}");
    h.run();
    h.get_by_label("Copied.");

    // opened again, the page starts over
    h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Escape);
    h.run();
    assert_eq!(gui::help_menu::showing(&h.ctx), None);
    choose_help(&mut h, "Report a problem\u{2026}");
    assert_eq!(
        gui::help_menu::showing(&h.ctx),
        Some(gui::help_menu::REPORT)
    );
    h.get_by_label_contains("Command ID: aaaa-bbbb");
    assert!(h.query_by_label("Copied.").is_none());
}

/// The version at the end of the bar opens the page that says what this retrace is.
#[test]
fn the_version_on_the_bar_opens_the_about_page() {
    let mut h = harness(ready_over("chain"));
    h.run();
    click_button(&mut h, gui::help_menu::VERSION);
    assert_eq!(gui::help_menu::showing(&h.ctx), Some("About retrace"));
    h.get_by_label("A viewer for Buck2 build traces.");

    // the chooser of pages at the top of the Help window has the page that starts a report
    h.get_by_role(egui::accesskit::Role::ComboBox).click();
    h.run();
    assert_eq!(
        h.query_all_by_label(gui::help_menu::REPORT).count(),
        2,
        "the button on the bar, and the page among the chooser's"
    );

    // a command that ran no actions has a bar of its own, which ends the same way
    let h = command_only_harness(false);
    for label in [gui::help_menu::REPORT, gui::help_menu::VERSION] {
        h.get_by_role_and_label(egui::accesskit::Role::Button, label);
    }
}

/// A command like the fixture's whose Command ID is `id`.
fn ready_with_command(id: &str) -> gui::Ready {
    let mut app = ready_over("chain");
    let tr = Arc::get_mut(&mut app.tr).expect("fixture trace is uniquely owned");
    for run in &mut tr.runs {
        run.run = id.to_owned();
    }
    tr.run_ids = vec![id.to_owned()];
    app.run_id = Some(id.to_owned());
    app
}

/// The page that starts a report names the command on screen whichever way the page was
/// reached: from the box at the top of the Help window too, which no press of "Report a
/// problem" came before.
#[test]
fn a_report_names_the_command_on_screen_when_its_page_is_chosen_in_the_help_window() {
    let mut h = harness(ready_over("chain"));
    gui::help_menu::build_told_by(&h.ctx, build_known);
    h.run();
    click_button(&mut h, gui::help_menu::VERSION);
    assert_eq!(gui::help_menu::showing(&h.ctx), Some("About retrace"));
    choose_help_page(&mut h, gui::help_menu::REPORT);
    assert_eq!(
        gui::help_menu::showing(&h.ctx),
        Some(gui::help_menu::REPORT)
    );
    h.get_by_label_contains("\nCommand ID: aaaa-bbbb");
    h.get_by_label("Copy these lines").click();
    let copied = copied_in(&mut h, 5).expect("the lines are copied");
    assert!(copied.ends_with("\nCommand ID: aaaa-bbbb\n"), "{copied}");
}

/// The page that starts a report stays up while another command is opened, and then names
/// that command: on the page, in what is copied, and in the link of a build that starts a
/// report with the lines in it.
#[test]
fn a_report_names_the_command_that_is_on_screen_now() {
    let mut h = harness(ready_over("chain"));
    gui::help_menu::build_told_by(&h.ctx, build_known);
    h.run();
    click_button(&mut h, gui::help_menu::REPORT);
    h.get_by_label_contains("\nCommand ID: aaaa-bbbb");

    *h.state_mut() = ready_with_command("cccc-dddd");
    h.run();
    assert_eq!(
        gui::help_menu::showing(&h.ctx),
        Some(gui::help_menu::REPORT)
    );
    h.get_by_label_contains("\nCommand ID: cccc-dddd");
    assert!(h.query_by_label_contains("aaaa-bbbb").is_none());
    h.get_by_label("Copy these lines").click();
    let copied = copied_in(&mut h, 5).expect("the lines are copied");
    assert!(copied.ends_with("\nCommand ID: cccc-dddd\n"), "{copied}");
    h.run();
    if let Some(start) = retrace::report::start() {
        h.get_by_label(start.shown).click();
        assert_eq!(opened_in(&mut h, 5), Some((start.link)(&copied)));
    }
}

/// "Copied." is said of a copy made since the page was chosen, whichever way it was chosen.
#[test]
fn copied_is_said_only_of_a_copy_since_the_page_that_starts_a_report_was_chosen() {
    let mut h = harness(ready_over("chain"));
    gui::help_menu::build_told_by(&h.ctx, build_known);
    h.run();
    click_button(&mut h, gui::help_menu::REPORT);
    h.get_by_label("Copy these lines").click();
    copied_in(&mut h, 5).expect("the lines are copied");
    h.run();
    h.get_by_label("Copied.");

    choose_help_page(&mut h, "About retrace");
    assert_eq!(gui::help_menu::showing(&h.ctx), Some("About retrace"));
    choose_help_page(&mut h, gui::help_menu::REPORT);
    assert_eq!(
        gui::help_menu::showing(&h.ctx),
        Some(gui::help_menu::REPORT)
    );
    h.get_by_label("Copy these lines");
    assert!(h.query_by_label("Copied.").is_none());
}

/// "Copied." is said of the lines on the page. Once another command is on screen the page
/// shows other lines, which nothing has copied.
#[test]
fn copied_is_not_said_of_lines_that_were_not_copied() {
    let mut h = harness(ready_over("chain"));
    gui::help_menu::build_told_by(&h.ctx, build_known);
    h.run();
    click_button(&mut h, gui::help_menu::REPORT);
    h.get_by_label("Copy these lines").click();
    copied_in(&mut h, 5).expect("the lines are copied");
    h.run();
    h.get_by_label("Copied.");

    *h.state_mut() = ready_with_command("cccc-dddd");
    h.run();
    h.get_by_label_contains("\nCommand ID: cccc-dddd");
    assert!(
        h.query_by_label("Copied.").is_none(),
        "the lines of this command were not copied"
    );
    h.get_by_label("Copy these lines").click();
    let copied = copied_in(&mut h, 5).expect("the lines are copied");
    assert!(copied.ends_with("\nCommand ID: cccc-dddd\n"), "{copied}");
    h.run();
    h.get_by_label("Copied.");
}

/// Until the build is known the lines say that it is still being read, which tells whoever
/// looks into a report nothing. So until then they cannot be copied, and the link of a build
/// that starts a report with the lines in it cannot be followed, on this page or on the About
/// page. A link that has no lines in it can.
#[test]
fn a_report_is_not_copied_or_sent_before_the_build_is_known() {
    const NOT_YET: &str = "They can be copied once this build has been read, which takes a moment.";
    let disabled = |h: &egui_kittest::Harness<'_, gui::Ready>, label: &str| {
        h.get_by_label(label).accesskit_node().is_disabled()
    };
    let start = retrace::report::start();
    let place = retrace::report::place();
    let mut h = harness(ready_over("chain"));
    gui::help_menu::build_told_by(&h.ctx, build_not_known_yet);
    h.run();
    click_button(&mut h, gui::help_menu::REPORT);
    h.get_by_label_contains("(the build is still being read)");
    h.get_by_label(NOT_YET);
    assert!(disabled(&h, "Copy these lines"));
    h.get_by_label("Copy these lines").click();
    assert_eq!(copied_in(&mut h, 3), None);
    assert!(h.query_by_label("Copied.").is_none());
    if let Some(start) = start {
        assert!(disabled(&h, start.shown));
        h.get_by_label(start.shown).click();
        assert_eq!(opened_in(&mut h, 3), None);
    }
    // the build's place has no lines in it
    assert!(!disabled(&h, place.shown));
    h.get_by_label(place.shown).click();
    assert_eq!(opened_in(&mut h, 5).as_deref(), Some(place.url));
    h.run();
    choose_help_page(&mut h, "About retrace");
    if let Some(start) = start {
        assert!(disabled(&h, start.shown));
    }
    for link in ["buck2.build", "github.com/facebook/buck2", place.shown] {
        assert!(!disabled(&h, link), "{link}");
    }

    gui::help_menu::build_told_by(&h.ctx, build_known);
    h.run();
    if let Some(start) = start {
        assert!(!disabled(&h, start.shown));
    }
    choose_help_page(&mut h, gui::help_menu::REPORT);
    assert!(h.query_by_label(NOT_YET).is_none());
    assert!(!disabled(&h, "Copy these lines"));
    if let Some(start) = start {
        assert!(!disabled(&h, start.shown));
    }
    h.get_by_label("Copy these lines").click();
    let copied = copied_in(&mut h, 5).expect("the lines are copied");
    let names_the_build = format!("\nretrace {} ({BUILD}), ", gui::help_menu::VERSION);
    assert!(copied.contains(&names_the_build), "{copied}");
}

/// The button that starts a report and the version are at the end of the bar only in a window
/// with room for them after the rest of the bar. In a narrower window with a command on screen
/// they are left off, so that they are drawn over nothing else on the bar and never outside
/// the window. Both are in the Help menu too.
#[test]
fn the_end_of_the_bar_is_drawn_only_where_there_is_room_for_it() {
    use egui::accesskit::Role;
    let ends = [gui::help_menu::REPORT, gui::help_menu::VERSION];
    let mut drawn = Vec::new();
    for width in (400..=1500).step_by(50) {
        let h = harness_sized(ready_over("chain"), egui::vec2(width as f32, 600.0));
        let window = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width as f32, 600.0));
        let bar = h.get_by_role_and_label(Role::Button, "Open").rect();
        let on_the_bar = |rect: &egui::Rect| bar.y_range().contains(rect.center().y);
        // everything else on the bar: its menus and buttons, and the chips after them
        let others: Vec<(String, egui::Rect)> = [Role::Button, Role::Label]
            .into_iter()
            .flat_map(|role| h.query_all_by_role(role))
            .filter_map(|node| {
                let said = node.accesskit_node();
                Some((said.label().or_else(|| said.value())?, node.rect()))
            })
            .filter(|(label, rect)| on_the_bar(rect) && !ends.contains(&label.as_str()))
            .collect();
        assert!(others.len() > 8, "{width}: the rest of the bar: {others:?}");
        let rects = ends.map(|end| {
            h.query_by_role_and_label(Role::Button, end)
                .map(|node| node.rect())
        });
        match rects {
            [Some(report), Some(version)] => {
                for (end, rect) in [(ends[0], report), (ends[1], version)] {
                    assert!(
                        window.contains_rect(rect),
                        "{width}: \"{end}\" is outside the window: {rect:?}"
                    );
                    for (label, other) in &others {
                        assert!(
                            !rect.intersects(*other),
                            "{width}: \"{end}\" at {rect:?} is drawn over \"{label}\" at {other:?}"
                        );
                    }
                }
                assert!(report.right() <= version.left(), "{width}");
                drawn.push(true);
            }
            [None, None] => {
                let rest_ends = others
                    .iter()
                    .map(|(_, rect)| rect.right())
                    .fold(0.0, f32::max);
                assert!(
                    width as f32 - rest_ends < 170.0,
                    "{width}: neither is drawn although the rest of the bar ends at {rest_ends}"
                );
                drawn.push(false);
            }
            _ => panic!("{width}: one of the two is drawn without the other"),
        }
    }
    assert_eq!(drawn.first(), Some(&false), "the narrowest has no room");
    assert_eq!(drawn.last(), Some(&true), "the widest has room");
    assert!(
        drawn.windows(2).all(|pair| pair[0] <= pair[1]),
        "a wider window has them where a narrower one has: {drawn:?}"
    );
}

/// The window with no command has both at the end of its bar. Its report names no command.
#[test]
fn the_window_with_no_command_starts_a_report_that_names_no_command() {
    use egui::accesskit::Role;
    let checkout = DemoCheckout::new();
    let mut h = empty_window_harness_sized(
        gui::open::Chooser::at_utc(demo_now()),
        checkout.root.clone(),
        None,
        egui::vec2(1100.0, 800.0),
    );
    settle(&mut h);
    let x = [
        "View",
        "Help",
        gui::help_menu::REPORT,
        gui::help_menu::VERSION,
    ]
    .map(|label| {
        h.get_by_role_and_label(Role::Button, label)
            .rect()
            .center()
            .x
    });
    assert!(x.windows(2).all(|pair| pair[0] < pair[1]), "{x:?}");

    click_button_and_settle(&mut h, gui::help_menu::REPORT);
    assert_eq!(
        gui::help_menu::showing(&h.ctx),
        Some(gui::help_menu::REPORT)
    );
    h.get_by_label_contains("What happened:");
    // the list of commands has a column of that name: the line of a report ends in a colon
    assert!(h.query_by_label_contains("Command ID:").is_none());
}

/// Where the window sent the system's browser in the frames that `steps` draws.
fn opened_in<State>(h: &mut egui_kittest::Harness<'_, State>, steps: usize) -> Option<String> {
    for _ in 0..steps {
        h.step();
        let opened = h
            .output()
            .platform_output
            .commands
            .iter()
            .find_map(|command| match command {
                egui::OutputCommand::OpenUrl(open) => Some(open.url.clone()),
                _ => None,
            });
        if opened.is_some() {
            return opened;
        }
    }
    None
}

/// Whether the link that shows `link` is on the line of `words`, after them.
#[cfg(fbcode_build)]
fn leads_to<State>(h: &egui_kittest::Harness<'_, State>, words: &str, link: &str) -> bool {
    let words = h.get_by_label(words).rect();
    let link = h.get_by_label(link).rect();
    words.right() <= link.left() && (words.center().y - link.center().y).abs() < 4.0
}

/// A build with a way of its own to start a report sends a report that way: the link on the
/// page that starts a report holds the lines the page shows, the page says what the link
/// opens and what is left for the person to do, and the build's place is where a question
/// goes.
#[cfg(fbcode_build)]
#[test]
fn a_build_with_its_own_way_to_start_a_report_offers_it_with_the_lines_in_it() {
    let start = retrace::report::start().expect("this build has a way to start a report");
    let place = retrace::report::place();
    let mut h = harness(ready_over("chain"));
    gui::help_menu::build_told_by(&h.ctx, build_known);
    h.run();
    click_button(&mut h, gui::help_menu::REPORT);
    let y = [
        "Copy these lines",
        "Then fill them in and send them to",
        start.says,
        "A question goes to",
        "Read the lines over first, and take out what you would rather not share.",
    ]
    .map(|label| h.get_by_label(label).rect().center().y);
    assert!(y.windows(2).all(|pair| pair[0] < pair[1]), "{y:?}");
    assert!(leads_to(
        &h,
        "Then fill them in and send them to",
        start.shown
    ));
    assert!(leads_to(&h, "A question goes to", place.shown));

    h.get_by_label("Copy these lines").click();
    let lines = copied_in(&mut h, 5).expect("the lines are copied");
    assert!(lines.ends_with("\nCommand ID: aaaa-bbbb\n"), "{lines}");
    h.run();
    h.get_by_label(start.shown).click();
    assert_eq!(opened_in(&mut h, 5), Some((start.link)(&lines)));
    h.run();
    h.get_by_label(place.shown).click();
    assert_eq!(opened_in(&mut h, 5).as_deref(), Some(place.url));
}

/// In such a build the About page starts a report too, in its row for problems: with lines
/// that name this retrace and no command. A row for questions leads to the build's place.
#[cfg(fbcode_build)]
#[test]
fn about_retrace_starts_a_report_in_a_build_with_its_own_way_to_start_one() {
    let start = retrace::report::start().expect("this build has a way to start a report");
    let place = retrace::report::place();
    let version = format!("{} ({BUILD})", gui::help_menu::VERSION);
    let lines = retrace::report::template(&version, None);
    let mut h = harness(ready_over("chain"));
    gui::help_menu::build_told_by(&h.ctx, build_known);
    choose_help(&mut h, "About retrace");
    let y = ["Source", "Problems", "Questions"].map(|row| h.get_by_label(row).rect().center().y);
    assert!(y.windows(2).all(|pair| pair[0] < pair[1]), "{y:?}");
    assert!(leads_to(&h, "Problems", start.shown));
    assert!(leads_to(&h, "Questions", place.shown));

    h.get_by_label(start.shown).click();
    assert_eq!(opened_in(&mut h, 5), Some((start.link)(&lines)));
    h.run();
    h.get_by_label(place.shown).click();
    assert_eq!(opened_in(&mut h, 5).as_deref(), Some(place.url));
}

/// ⇧Esc closes the Help window with the other popups.
#[test]
fn shift_escape_closes_the_help_window() {
    let mut h = harness(ready());
    choose_help(&mut h, "Getting started");
    assert!(gui::help_menu::showing(&h.ctx).is_some());
    h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Escape);
    h.run();
    assert_eq!(gui::help_menu::showing(&h.ctx), None);
}

/// A document with every kind of block the help pages are written in, and the link that was
/// clicked in it.
struct SamplePage {
    blocks: Vec<gui::markdown::Block>,
    followed: Option<String>,
}

const SAMPLE_PAGE: &str = "\
# A page

A paragraph with **strong** and *emphasized* words, `code`, a [link](other.md) and a
[reference](nowhere.md) that leads to no page. It is long enough to be wrapped where the
window ends, and goes on on the line below.

## A section

- A bullet.
- A bullet that goes on
  over a second line, with `code`.

1. First.
2. Second.

       indented --code

```
fenced code
```

| Stage | Measured by |
| --- | --- |
| `queue_us` | client |
| execution | **worker** |
";

/// Every kind of block is drawn, and a link that leads to a page can be followed.
#[test]
fn a_help_page_draws_every_kind_of_block() {
    let state = SamplePage {
        blocks: gui::markdown::parse(SAMPLE_PAGE),
        followed: None,
    };
    let mut h = egui_kittest::Harness::builder()
        .with_size(egui::vec2(620.0, 470.0))
        .with_options(snapshot_options())
        .build_ui_state(
            |ui, page: &mut SamplePage| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let leads = |target: &str| target == "other.md";
                    if let Some(target) = gui::markdown::show(ui, &page.blocks, &leads) {
                        page.followed = Some(target);
                    }
                });
            },
            state,
        );
    gui::set_up(&h.ctx);
    h.run();
    for text in [
        "A page",
        "strong",
        "emphasized",
        "A section",
        "A bullet.",
        "First.",
        "indented --code",
        "fenced code",
        "Measured by",
        "queue_us",
        "worker",
    ] {
        h.get_by_label(text);
    }
    snapshot(&mut h, "help_page_blocks");

    click(&mut h, "reference");
    assert_eq!(h.state().followed, None, "it leads to no page");
    click(&mut h, "link");
    assert_eq!(h.state().followed.as_deref(), Some("other.md"));
}

/// ⇧Esc closes every popup at once.
#[test]
fn shift_escape_closes_every_popup() {
    let mut app = ready();
    app.panels.cp = true;
    app.panels.command = true;
    let mut h = harness(app);
    assert!(h.state().panels.cp && h.state().panels.command);
    h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Escape);
    h.run();
    assert!(!h.state().panels.cp && !h.state().panels.command);
}

#[test]
fn timeline_canvas() {
    // no windows: the ruler, concurrency strip, gutter, bars with cache
    // outlines, minimap, scrollbars. `shell_smoke` compares the picture of this scene.
    let mut h = harness(ready());
    h.run();
    assert!(h.state().painted > 0);
    assert!(h.state().minimap.is_some());
    assert!(!h.state().conc.is_empty());
    assert!(h.state().canvas_w > 0.0 && h.state().canvas_h > 0.0);
}

#[test]
fn ranked_findings_disclose_that_scenario_overrides_are_not_applied() {
    let mut app = ready();
    app.panels.findings = true;
    app.cp_overrides.push(gui::CpOverride::Node {
        act: 0,
        w_us: 0,
        label: "removed".to_owned(),
    });
    let mut h = harness(app);
    h.run();
    h.get_by_label("Findings use recorded durations; what-if overrides are not applied.");
    h.get_by_label("▲ 1 what-if override(s) are active; these findings ignore them and may list actions your scenario already removed.");
}

#[test]
fn escape_closes_the_timeline_context_menu() {
    let mut h = harness(ready());
    let pos = egui::pos2(100.0, 150.0);
    let menu = gui::widgets::MenuAt::open(&h.ctx, pos);
    h.state_mut().ctx_menu = Some((0, menu));
    h.run();
    assert!(h.state().ctx_menu.is_some());
    h.event(egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::default(),
    });
    h.run();
    assert!(h.state().ctx_menu.is_none());
}

fn right_click_at(h: &mut egui_kittest::Harness<'_, gui::Ready>, pos: egui::Pos2) {
    h.event(egui::Event::PointerMoved(pos));
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
    }
    // Each queued event receives a frame. Do not settle animations while the
    // button is held: the default 250ms steps can exceed egui's click timeout.
    h.run();
}

#[test]
fn overview_context_menu_resets_view_without_clearing_filter_or_selection() {
    let mut app = ready();
    app.upp /= 4.0;
    app.row_h = gui::canvas::ROW_H_MAX;
    app.filter = "rustc".into();
    app.apply_filter();
    app.selected = Some(0);
    let mut h = harness(app);
    let before = (h.state().t_left, h.state().upp, h.state().row_h);
    let overview = h.get_by_label("Timeline overview").rect();
    right_click_at(&mut h, overview.center());
    assert_eq!(
        (h.state().t_left, h.state().upp, h.state().row_h),
        before,
        "opening the menu must not recenter or zoom the view",
    );
    for label in [
        "Time zoom in",
        "Time zoom out",
        "Lane zoom in",
        "Lane zoom out",
    ] {
        h.get_by_label(label);
    }
    h.event(egui::Event::PointerGone);
    h.run();
    snapshot(&mut h, "overview_zoom_menu");
    click(&mut h, "Reset view");
    let app = h.state();
    assert_eq!(app.t_left, 0.0);
    assert!((app.upp * f64::from(app.canvas_w) - app.tr.span as f64).abs() < 0.01);
    assert_eq!(app.scroll, 0.0);
    assert_eq!(
        app.row_h,
        retrace::config::get().appearance.row_height.unwrap_or(11.0)
    );
    assert_eq!(app.selected, Some(0));
    assert_eq!(app.filter, "rustc");
}

#[test]
fn shell_with_overview() {
    let mut app = ready();
    assert_eq!(
        app.an
            .as_ref()
            .unwrap()
            .breakdown
            .iter()
            .map(|r| r.count)
            .sum::<i64>(),
        3
    );
    assert_eq!(
        app.an
            .as_ref()
            .unwrap()
            .breakdown
            .iter()
            .map(|r| r.total_us)
            .sum::<i64>(),
        1600
    );
    // the overview must not depend on the machine: not on its zone
    // (Date), and not on where the fixtures happen to live (Trace file)
    if let Some(an) = &mut app.an {
        for r in &mut an.ov_rows {
            match r.key {
                "Date" => r.value = fmt_when_utc(1_000_000),
                "Trace file" => r.value = "<fixtures>/smoke-trace.json".to_owned(),
                _ => {}
            }
        }
    }
    app.panels.overview = true;
    let action_text = app
        .an
        .as_ref()
        .unwrap()
        .ov_rows
        .iter()
        .find(|r| r.key == "Actions run")
        .unwrap()
        .value
        .clone();
    let mut h = harness(app);
    h.run();
    h.get_by_label(&action_text);
    let window = h
        .ctx
        .memory(|memory| memory.area_rect(egui::Id::new(("popup", "Build overview"))))
        .expect("overview window");
    assert!(
        window.contains_rect(h.get_by_label("worst wait ▸").rect()),
        "queue navigation must be visible on first open"
    );
    snapshot(&mut h, "shell_overview");
}

#[test]
fn tables_breakdown_peers_stall() {
    let mut app = ready();
    let an = app.an.as_ref().unwrap();
    assert_eq!(an.stall.nacts, 3);
    assert_eq!(an.stall.with_stages, 2);
    assert_eq!(an.stall.total_dur, 1600);
    assert_eq!(
        an.breakdown
            .iter()
            .find(|r| r.ty == "library")
            .unwrap()
            .total_us,
        800
    );
    app.panels.breakdown = true;
    app.panels.peers = true;
    app.panels.stall = true;
    let mut h = harness(app);
    h.run();
    snapshot(&mut h, "tables_breakdown_peers_stall");
}

#[test]
fn health_window() {
    let mut app = ready();
    assert_eq!(app.n_events, 3);
    assert_eq!(app.tr.n_failed, 1);
    app.panels.health = true;
    let mut h = harness(app);
    h.run();
    snapshot(&mut h, "health");
}

#[test]
fn detail_popup_and_cp_walker() {
    // the cache-hit link action's detail popup (stable fixture index:
    // find by name) plus the CP walker
    let mut app = ready();
    let idx = (0..app.tr.acts.len())
        .find(|&i| app.tr.names[app.tr.acts[i].name as usize] == "z (cxx_link)")
        .unwrap();
    app.select(idx);
    app.panels.cp = true;
    let mut h = harness(app);
    h.run();
    snapshot(&mut h, "detail_and_walker");
}

/// The Critical Path window over the smoke fixture, with step `step` of the path, counted from
/// 0, made a failed action: the window, and the step's name. The window opens with the first
/// step selected.
fn critical_path_with_a_failed_step(
    step: usize,
) -> (egui_kittest::Harness<'static, gui::Ready>, String) {
    let mut app = ready();
    let step = app.cp_list[step];
    let tr = Arc::get_mut(&mut app.tr).expect("fixture trace is uniquely owned");
    tr.acts[step].flags |= retrace::types::F_FAILED;
    let name = tr.names[tr.acts[step].name as usize].clone();
    app.panels.cp = true;
    let mut h = harness(app);
    h.run();
    (h, name)
}

/// A failed action's name is in the failure color. The table fills the row under the pointer
/// with a color of its own, and the name is in an ink that is read on that too.
#[test]
fn a_failed_actions_name_is_read_on_the_row_under_the_pointer() {
    if !pictures_are_compared() {
        return;
    }
    let (mut h, name) = critical_path_with_a_failed_step(1);
    // The table fills the row that the pointer is over where no cell's words take the pointer
    // for themselves: here, to the right of the name.
    let named = h.get_by_label(&name).rect();
    let beside = egui::pos2(named.right() + 150.0, named.center().y);
    h.event(egui::Event::PointerMoved(beside));
    // the row is filled in the frame after the pointer came over it
    h.run_steps(4);
    snapshot(&mut h, "cp_failed_step_under_pointer");
}

/// A selected row is filled with the color of what is selected, and a failed action's name is
/// in an ink that is read on that.
#[test]
fn a_failed_actions_name_is_read_on_a_selected_row() {
    if !pictures_are_compared() {
        return;
    }
    let (mut h, name) = critical_path_with_a_failed_step(0);
    // the first step is the selected one: the line above the table names it too
    assert_eq!(h.query_all_by_label(&name).count(), 2);
    snapshot(&mut h, "cp_failed_step_selected");
}

/// A step of the reported path that is no action is written as an aside. It is read on the row
/// under the pointer and on a selected row, as on any other.
#[test]
fn the_asides_of_the_reported_path_are_read_on_the_row_under_the_pointer_and_when_selected() {
    if !pictures_are_compared() {
        return;
    }
    let mut app = ready();
    Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .runs[0]
        .command_profile = Some(command_profile_example());
    app.command_view = gui::command_ui::State::new(&app.tr, app.run_id.as_deref());
    app.gstate = gui::GState::Absent;
    let mut h = harness(app);
    click_button(&mut h, "Critical path");
    h.get_by_label("buckd_command_init").hover();
    h.run_steps(4);
    every_word_reads(
        &mut h,
        "the reported path, with the pointer over a step that is no action",
    );
    click(&mut h, "buckd_command_init");
    h.event(egui::Event::PointerGone);
    h.run();
    every_word_reads(
        &mut h,
        "the reported path, with a step that is no action selected",
    );
}

/// Gives the thread of the test that calls it the second color scheme, the one for color
/// vision deficiency. The scenes that the test then draws are in that scheme's colors, and
/// no other test's are.
fn under_the_second_scheme() {
    let (settings, warnings) =
        retrace::config::parse("[colors]\nscheme = \"color-vision-deficiency\"\n").unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    retrace::config::on_this_thread(settings);
    assert_eq!(
        retrace::config::get().scheme,
        retrace::config::Scheme::ColorVisionDeficiency
    );
}

/// Gives the thread of the test that calls it the first color scheme again, the built-in
/// one: for a test that draws its scenes under each scheme in turn.
fn under_the_first_scheme() {
    let (settings, warnings) = retrace::config::parse("").unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    retrace::config::on_this_thread(settings);
    assert_eq!(
        retrace::config::get().scheme,
        retrace::config::Scheme::Default
    );
}

/// A bar's name starts on its bar and runs on over what follows the bar on its row. Under the
/// second scheme the bars of one class are a blue that the usual dark ink is hard to read on,
/// and the part of a name that lies over such a bar is in the light ink, whichever bar the name
/// belongs to.
#[test]
fn a_bars_name_is_in_the_ink_for_what_is_under_it_past_the_end_of_its_bar() {
    const NAME: &str = "a_library_with_a_name_that_runs_on_past_its_bar";
    if !pictures_are_compared() {
        return;
    }
    under_the_second_scheme();
    let class = |name: &str| {
        retrace::types::CLASS_NAMES
            .iter()
            .position(|class| *class == name)
            .unwrap() as u8
    };
    let mut app = ready_over("chain");
    let tr = Arc::get_mut(&mut app.tr).expect("fixture trace is uniquely owned");
    assert!(tr.acts[..9].iter().all(|act| act.lane == 0));
    // The first bar of the row is wide enough to have its name on it. The eight after it
    // are of the blue class, end to end with it and with each other, and each too narrow to
    // have stages drawn in it: such a bar is its class's color all over.
    let (wide, narrow) = (250, 28);
    tr.acts[0].ts = 0;
    tr.acts[0].dur = wide;
    tr.acts[0].color = class("library");
    let name = tr.acts[0].name as usize;
    tr.names[name] = NAME.to_owned();
    for (nth, act) in tr.acts[1..9].iter_mut().enumerate() {
        act.ts = wide + narrow * nth as i64;
        act.dur = narrow;
        act.color = class("object");
    }
    let mut h = harness(app);
    h.run();

    let at = |ts: i64| {
        let app = h.state();
        app.canvas_x0 + ((ts as f64 - app.t_left) / app.upp) as f32
    };
    let blue = egui::Rangef::new(at(wide), at(wide + 8 * narrow));
    let mut painted = Vec::new();
    for clipped in &h.output().shapes {
        painted_by(&clipped.shape, clipped.clip_rect, &mut painted);
    }
    let mut runs: Vec<(egui::Rangef, egui::Color32)> = painted
        .iter()
        .filter_map(|piece| match piece {
            Painted::Words(rect, text) if text.galley.job.text == NAME => {
                Some((rect.x_range(), text.fallback_color))
            }
            _ => None,
        })
        .collect();
    runs.sort_by(|a, b| a.0.min.total_cmp(&b.0.min));
    let inks: Vec<egui::Color32> = runs.iter().map(|(_, ink)| *ink).collect();
    assert_eq!(
        inks,
        [
            egui::Color32::BLACK,
            egui::Color32::WHITE,
            egui::Color32::BLACK
        ],
        "the name is dark on its own bar, light over the blue bars, and dark past them: {runs:?}"
    );
    let light = runs[1].0;
    assert!(
        (light.min - blue.min).abs() <= 1.0 && (light.max - blue.max).abs() <= 1.0,
        "the light part of the name is {light:?}, and the blue bars are {blue:?}"
    );
    every_word_reads(
        &mut h,
        "the timeline under the second scheme, with a name that runs over bars after its own",
    );
}

/// A name that runs on past the end of its bar is cut where the next bar of its row that has
/// a name of its own starts, so that no two names lie over each other. It still runs on over
/// a bar that is too narrow to have a name.
#[test]
fn a_bars_name_is_cut_where_the_next_name_of_its_row_starts() {
    const LONG: &str =
        "a_library_with_a_name_that_runs_on_past_its_bar_and_on_past_the_bars_after_it";
    const NEXT: &str = "the_next_bar_with_a_name_that_runs_on_past_its_end_as_well";
    if !pictures_are_compared() {
        return;
    }
    let mut app = ready_over("chain");
    let tr = Arc::get_mut(&mut app.tr).expect("fixture trace is uniquely owned");
    assert!(tr.acts[..9].iter().all(|act| act.lane == 0));
    // The first bar of the row is wide enough to have its name on it, and the name is much
    // longer than the bar. A bar too narrow for a name follows it, then one as wide as the
    // first, and then six narrow ones. They are of a class whose colour the usual dark ink
    // is read on, so each name is of one ink from end to end.
    let other = retrace::types::CLASS_NAMES
        .iter()
        .position(|class| *class == "other")
        .unwrap() as u8;
    let (wide, narrow) = (250, 28);
    for (nth, act) in tr.acts[..9].iter_mut().enumerate() {
        act.color = other;
        (act.ts, act.dur) = match nth {
            0 => (0, wide),
            1 => (wide, narrow),
            2 => (wide + narrow, wide),
            nth => (2 * wide + narrow * (nth as i64 - 2), narrow),
        };
    }
    let (first, third) = (tr.acts[0].name as usize, tr.acts[2].name as usize);
    tr.names[first] = LONG.to_owned();
    tr.names[third] = NEXT.to_owned();
    let mut h = harness(app);
    h.run();

    let at = |ts: i64| {
        let app = h.state();
        app.canvas_x0 + ((ts as f64 - app.t_left) / app.upp) as f32
    };
    let mut painted = Vec::new();
    for clipped in &h.output().shapes {
        painted_by(&clipped.shape, clipped.clip_rect, &mut painted);
    }
    // where the words of the name `name` are painted, from their left end to their right
    let words_of = |name: &str| {
        let parts = painted.iter().filter_map(|piece| match piece {
            Painted::Words(rect, text) if text.galley.job.text == name => Some(rect.x_range()),
            _ => None,
        });
        parts.reduce(|all, part| egui::Rangef::new(all.min.min(part.min), all.max.max(part.max)))
    };
    let long = words_of(LONG).expect("the first bar has its name");
    let next = words_of(NEXT).expect("the third bar has its name");
    let (narrow_bar, named_bar) = (at(wide), at(wide + narrow));
    // the name runs on over the narrow bar, and ends where the bar with the next name starts
    assert!(
        long.max > narrow_bar + 1.0 && (long.max - named_bar).abs() <= 1.0,
        "the long name is at {long:?}; the narrow bar starts at {narrow_bar} and the next \
         bar with a name at {named_bar}"
    );
    assert!(next.min >= long.max, "{next:?} and {long:?}");
    // the last name of the row is cut nowhere: it runs on over the narrow bars after it
    assert!(next.max > at(2 * wide + narrow) + 1.0, "{next:?}");
}

/// The piece for the upload of inputs is painted darker where the upload waited for a slot,
/// and the name on the piece lies across both parts. Under the second scheme no one ink is
/// read on both, and each part of the name is in the ink for what is under it.
#[test]
fn a_name_on_a_piece_is_read_on_the_darker_part_of_the_piece_too() {
    if !pictures_are_compared() {
        return;
    }
    under_the_second_scheme();
    let mut app = select_fixture_action("activity", "input_setup (cxx_compile)");
    let detail = app.detail.as_mut().expect("the action's detail is open");
    // 200 s of the action went to the upload of its inputs, and 120 s of that to a wait
    detail.rec["args"]["stages"]["input_upload_us"] = 200_000_000.into();
    detail.rec["args"]["re"]["iu_sem_wait_us"] = 120_000_000.into();
    let mut h = harness(app);
    h.run();
    let bar = h
        .get_by_label("Stage totals \u{2014} show stages")
        .value()
        .unwrap_or_default();
    assert!(
        bar.contains("inputs upload 31%"),
        "the piece is wide enough to be named: {bar}"
    );
    every_word_reads(
        &mut h,
        "an action's detail under the second scheme, with a wait in its upload of inputs",
    );
}

/// The overview says in its corner how long the build was and how many lanes it has. The
/// words lie over the picture of the build, which can be any color there: they are read over
/// a busy stretch of it as over an empty one.
#[test]
fn what_the_overview_says_of_its_size_is_read_over_a_busy_stretch_of_the_build() {
    if !pictures_are_compared() {
        return;
    }
    // A build of 64 lanes, each with one action that runs through its second half: the
    // corner of the overview that the words are in is all of that action's color, as it is
    // for a build that is busy to its end.
    const LANES: usize = 64;
    let mut tr = parse::parse(&testdata("chain-trace.json")).unwrap();
    tr.parse_ms = 7;
    tr.index_ms = 3;
    let prototype = tr.acts[0];
    let half = tr.span / 2;
    tr.names = (0..LANES).map(|lane| format!("busy {lane:02}")).collect();
    tr.acts = (0..LANES)
        .map(|lane| retrace::types::Act {
            name: lane as u32,
            lane: lane as u32,
            ts: half,
            dur: half,
            color: 0,
            seq: lane as u32,
            ..prototype
        })
        .collect();
    tr.lanes = (0..LANES)
        .map(|lane| retrace::types::Lane {
            start: lane as u32,
            end: lane as u32 + 1,
            max_dur: half,
        })
        .collect();
    for band in &mut tr.bands {
        band.base = 0;
        band.nrows = LANES as u32;
    }
    tr.bands.truncate(1);
    let app = gui::Ready::new(tr, Some("aaaa-bbbb".to_owned()));
    let mut h = harness(app);
    h.run();
    h.get_by_label_contains("overview");
    every_word_reads(&mut h, "the overview of a build that is busy to its end");
}

/// A settings file can make the gutter and the ground of the strip of warnings any color.
/// What is written on them is then in inks that are read there.
#[test]
fn what_is_written_on_a_ground_that_a_settings_file_set_is_read() {
    if !pictures_are_compared() {
        return;
    }
    let (settings, warnings) =
        retrace::config::parse("[colors.ui]\ngutter = \"#303030\"\ncaution_fill = \"#808080\"\n")
            .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    retrace::config::on_this_thread(settings);
    let mut app = ready();
    Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .health
        .warnings
        .push("2 lines of the log could not be read".to_owned());
    let mut h = harness(app);
    h.run();
    h.get_by_label("\u{25b2} capture: 2 lines of the log could not be read");
    every_word_reads(
        &mut h,
        "a timeline with a dark gutter and a strip of warnings on a mid gray",
    );
}

/// A command in the list has asides: its Command ID, the size of its log, where it was
/// started. The list fills the row under the pointer, and they are read there too.
#[test]
fn the_asides_of_a_listed_command_are_read_on_the_row_under_the_pointer() {
    if !pictures_are_compared() {
        return;
    }
    let checkout = DemoCheckout::new();
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    h.get_by_label(DEMO_BUILD).hover();
    settle(&mut h);
    every_word_reads(&mut h, "the list of commands, with the pointer over one");
}

/// An action's name is drawn on its bar, over stretches of the bar's own colour and over the
/// paler stretches between them. The usual dark ink is hard to read on some class colours, and
/// over a stretch of such a colour the name is drawn in white.
#[test]
fn a_bars_name_is_readable_over_its_own_colour() {
    let mut h = harness(ready_over("activity"));
    h.run();
    snapshot(&mut h, "bar_name_over_its_own_colour");
}

/// Schematic client-state fixtures, not additional production measurements.
/// Expand the optional chronological view to show cancellation overlapping
/// local work; the default summary keeps the totals bar immediately available.
#[test]
fn detail_observed_remote_local_overlap() {
    let app = select_fixture_action("activity", "fallback (rustc)");
    let d = app.detail.as_ref().unwrap();
    assert_eq!(d.activity.uncovered_us, Some(1_000));
    assert!(d.activity.spans.iter().any(|s| s.cancelled));
    assert!(d.activity.spans.iter().any(|remote| {
        remote.cancelled
            && d.activity.spans.iter().any(|local| {
                local.lane == retrace::activity::Lane::Local
                    && local.start_us < remote.end_us
                    && remote.start_us < local.end_us
            })
    }));
    assert!(d.diagnostics.contains("reSessionID-fixture"));
    let mut h = harness(app);
    assert_compact_detail_order(&h);
    click_disclosure(&mut h, "Chronological activity");
    h.get_by_label("Recorded client-clock activity");
    h.get_by_label("Observation");
    assert!(h.query_all_by_label("Canceled").next().is_some());
    h.get_by_label("Stage totals — show stages");
    snapshot(&mut h, "detail_observed_overlap");
}

#[test]
fn detail_input_preparation_is_not_network_speed() {
    let app = select_fixture_action("activity", "input_setup (cxx_compile)");
    let d = app.detail.as_ref().unwrap();
    assert_eq!(
        d.activity
            .spans
            .iter()
            .filter(|s| s.name == "Re.WorkerDownload")
            .count(),
        1
    );
    let mut h = harness(app);
    assert_compact_detail_order(&h);
    snapshot(&mut h, "detail_input_preparation");
}

/// Activating the totals bar opens the numeric detail; it is not a second
/// toggle, and a retained selection must not force a closed disclosure open.
#[test]
fn detail_stage_totals_click_and_disclosure_toggle() {
    let mut h = harness(select_fixture_action(
        "activity",
        "input_setup (cxx_compile)",
    ));
    assert_compact_detail_order(&h);
    for _ in 0..2 {
        click(&mut h, "Stage totals — show stages");
        h.event(egui::Event::PointerGone);
        h.run();
        h.get_by_label(STAGE_BODY_EXPLANATION);
        assert!(h.query_by_label("Recorded client-clock activity").is_none());
    }
    // The input-preparation segment dominates this schematic action. A click
    // near the bar center should visibly highlight that selected stage row.
    snapshot(&mut h, "detail_stage_totals_expanded");
    click_disclosure(&mut h, "Stages");
    h.run();
    assert!(h.query_by_label(STAGE_BODY_EXPLANATION).is_none());
    h.get_by_label("Stage totals — show stages");
    click_disclosure(&mut h, "Stages");
    h.get_by_label(STAGE_BODY_EXPLANATION);
    click_disclosure(&mut h, "Chronological activity");
    h.get_by_label("Recorded client-clock activity");
    // Opening another action starts with the compact view, independently of
    // the previous action's expanded sections and selected stage.
    let next = {
        let app = h.state();
        app.tr
            .acts
            .iter()
            .position(|a| app.tr.names[a.name as usize] == "fallback (rustc)")
            .unwrap()
    };
    h.state_mut().select(next);
    h.run();
    assert_compact_detail_order(&h);
}

#[test]
fn detail_legacy_timing_unavailable() {
    let app = select_fixture_action("smoke", "y (rustc emit)");
    let d = app.detail.as_ref().unwrap();
    assert_eq!(d.activity.evidence, retrace::activity::Evidence::Missing);
    assert!(d.activity_rows.is_empty());
    assert!(d.activity.spans.is_empty());
    assert!(d.activity.gaps.is_empty());
    assert_eq!(d.activity.covered_us, None);
    assert_eq!(d.activity.uncovered_us, None);
    let mut h = harness(app);
    assert_compact_detail_order(&h);
    click_disclosure(&mut h, "Chronological activity");
    h.get_by_label("Copy RE diagnostics");
    h.get_by_label("Stage totals — show stages");
    assert!(h.query_by_label("Observation").is_none());
    assert!(
        h.query_by_label_contains("Times count from the start of this bar")
            .is_none(),
        "duration-only totals must not fabricate a chronological axis",
    );
    snapshot(&mut h, "detail_legacy_timing_unavailable");
}

const EXECUTION_RUN: &str = "06331c48-75f3-446b-8874-dc0769ab836b";
const EXECUTION_CAPTURE: &str =
    "retrace-v2-1111111111111111111111111111111111111111111111111111111111111111";
const EXECUTION_COMMAND: &str =
    "fixture-cc --input 'path with spaces.cc' '--define=quoted'\"'\"'value'";
const EXECUTION_STDOUT: &str = "captured stdout\nfixture stdout only\n";
const EXECUTION_STDERR_HEAD: &str = "captured stderr (ANSI stays text): \u{1b}[31merror\u{1b}[0m\n";

/// A tiny real store/trace pair, built through the public writer rather than
/// injecting private GUI state. The directory they are in goes when this is dropped.
struct ExecutionFixture {
    _directory: tempfile::TempDir,
    /// The conversion file of the build.
    trace: PathBuf,
    stderr_bytes: u64,
}

impl ExecutionFixture {
    fn create() -> Self {
        #[cfg_attr(
            not(unix),
            expect(unused_mut, reason = "only Unix sets the directory mode")
        )]
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir().unwrap();
        // What the actions ran, in a file of its own, and then the rows that point into it:
        // the conversion file is made of the two.
        let store = directory.path().join("execution.bin");
        let rows = directory.path().join("execution-trace.json");
        let mut fixture = Self {
            trace: directory.path().join("execution.retrace"),
            _directory: directory,
            stderr_bytes: 0,
        };
        let mut writer =
            execution::DetailWriter::in_part(std::fs::File::create(&store).unwrap()).unwrap();
        let stdout = writer.append_text(EXECUTION_STDOUT).unwrap();
        let mut stderr = EXECUTION_STDERR_HEAD.to_owned();
        while stderr.len() <= execution::PREVIEW_BYTES {
            stderr.push_str("stderr detail line\n");
        }
        stderr.push_str("TAIL_AFTER_PREVIEW_MUST_NOT_BE_DISPLAYED\n");
        let stderr = writer.append_text(&stderr).unwrap();
        fixture.stderr_bytes = stderr.len;
        let failed = writer
            .append(&execution::Record::Attempt(execution::Attempt {
                index: 0,
                status: "Failure".into(),
                executor: "local".into(),
                command: Some(execution::Command {
                    argv: vec!["failed-fixture-cc".into()],
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .unwrap();
        let success = writer
            .append(&execution::Record::Attempt(execution::Attempt {
                index: 1,
                status: "Success".into(),
                executor: "local".into(),
                // The button is present, but even an accidental auto-fetch
                // must be refused locally instead of reaching a real service.
                action_digest: Some("not-a-real-cas-digest".into()),
                use_case: Some("fixture-only".into()),
                command: Some(execution::Command {
                    argv: vec![
                        "fixture-cc".into(),
                        "--input".into(),
                        "path with spaces.cc".into(),
                        "--define=quoted'value".into(),
                    ],
                    env: vec![("FIXTURE_MODE".into(), "recorded-only".into())],
                    ..Default::default()
                }),
                stdout: execution::Output {
                    state: execution::OutputState::Recorded,
                    content: Some(stdout),
                    note: None,
                },
                stderr: execution::Output {
                    state: execution::OutputState::Recorded,
                    content: Some(stderr),
                    note: None,
                },
                ..Default::default()
            }))
            .unwrap();
        let first = writer
            .append(&execution::Record::Action(execution::ActionManifest {
                span_id: 42,
                reports: vec![failed, success],
                observations: vec![],
            }))
            .unwrap();
        let other = writer
            .append(&execution::Record::Attempt(execution::Attempt {
                index: 0,
                status: "Success".into(),
                executor: "local".into(),
                command: Some(execution::Command {
                    argv: vec!["fixture-gen".into(), "--second-action".into()],
                    ..Default::default()
                }),
                stdout: execution::Output {
                    state: execution::OutputState::Empty,
                    ..Default::default()
                },
                ..Default::default()
            }))
            .unwrap();
        let second = writer
            .append(&execution::Record::Action(execution::ActionManifest {
                span_id: 43,
                reports: vec![other],
                observations: vec![],
            }))
            .unwrap();
        let info = writer.finish().unwrap();
        let trace = format!(
            r#"[
{{"ph":"M","cat":"run","name":"run_start","ts":1000000,"pid":1,"args":{{"v":1,"run":"{EXECUTION_RUN}","capture":"{EXECUTION_CAPTURE}","execution_store":{{"bytes":{bytes}}},"tool":"buck2","cwd":"/fixture","argv":["buck2","build","fbcode//fixture:one"]}}}},
{{"ph":"X","cat":"recipe","name":"command-one (genrule)","ts":1100000,"dur":1000000,"pid":1,"tid":0,"args":{{"v":1,"run":"{EXECUTION_RUN}","span_id":42,"target":"fbcode//fixture:one","src":"genrule","kind":"local","exit":0,"sig":0,"dir":"/fixture","stages":{{"execute_us":900000}},"execution":{{"schema":1,"reference":{{"offset":{first_offset},"len":{first_len}}}}}}}}},
{{"ph":"X","cat":"recipe","name":"command-two (genrule)","ts":2200000,"dur":500000,"pid":1,"tid":0,"args":{{"v":1,"run":"{EXECUTION_RUN}","span_id":43,"target":"fbcode//fixture:two","src":"genrule","kind":"local","exit":0,"sig":0,"dir":"/fixture","stages":{{"execute_us":450000}},"execution":{{"schema":1,"reference":{{"offset":{second_offset},"len":{second_len}}}}}}}}},
{{"ph":"M","cat":"run","name":"run_end","ts":3000000,"pid":1,"args":{{"v":1,"run":"{EXECUTION_RUN}","exit":0}}}}
]
"#,
            bytes = info.bytes,
            first_offset = first.offset,
            first_len = first.len,
            second_offset = second.offset,
            second_len = second.len,
        );
        std::fs::write(&rows, trace).unwrap();
        retrace::ingest::testlog::conversion_of(&rows, None, Some(&store), &fixture.trace);
        fixture
    }

    fn ready(&self) -> gui::Ready {
        let mut tr = retrace::ingest::testlog::trace_of(&self.trace);
        tr.parse_ms = 7;
        tr.index_ms = 3;
        let run = Some(EXECUTION_RUN.to_owned());
        let mut app = gui::Ready::new(tr, run.clone());
        app.an = Some(Box::new(
            gui::compute_analysis(&app.tr, None, None, run.as_deref()).unwrap(),
        ));
        app.native_popups = false;
        app.select(0);
        app
    }
}

fn execution_preview(h: &egui_kittest::Harness<'_, gui::Ready>) -> String {
    h.get_by_role(egui::accesskit::Role::MultilineTextInput)
        .value()
        .expect("the execution preview exposes its displayed text")
}

fn assert_no_execution_fetch(h: &egui_kittest::Harness<'_, gui::Ready>) {
    for label in [
        "Cancel fetch",
        "Copy metadata",
        "Copy manual fetch command",
        "CAS action definition (not execution output)",
        "current Action Cache — historical match unverified",
    ] {
        assert!(
            h.query_by_label(label).is_none(),
            "selecting an action/tab must not fetch remote evidence: {label}",
        );
    }
}

fn click_execution_tab(h: &mut egui_kittest::Harness<'_, gui::Ready>, label: &str) {
    h.get_by_label(label).click();
    // Pump the actual local reader, rather than snapshotting a scheduling
    // accident or reaching into private ExecutionUi state. The deadline is a
    // failure bound, not a fixed delay added to every test.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        h.step();
        assert_no_execution_fetch(h);
        if h.query_by_label("Reading recorded output…").is_none() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "local execution preview did not settle"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    h.event(egui::Event::PointerGone);
    h.run();
}

#[test]
fn detail_execution_command_defaults_to_final_report() {
    let fixture = ExecutionFixture::create();
    let mut h = harness(fixture.ready());
    h.get_by_label("Source: command report in event log");
    h.get_by_label("Environment (1 recorded entries)");
    h.get_by_label("Copy command");
    // Report 1 has only `failed-fixture-cc`; this exact command therefore
    // proves final-report selection without relying on ComboBox labels.
    assert_eq!(execution_preview(&h), EXECUTION_COMMAND);
    assert!(h.query_by_label("Recorded stdout").is_none());
    assert!(h.query_by_label("Recorded stderr").is_none());
    assert_eq!(
        h.get_by_label("Fetch command metadata (no inputs)")
            .accesskit_node()
            .is_disabled(),
        !cfg!(fbcode_build),
        "remote metadata lookup requires the Meta integration",
    );
    assert_no_execution_fetch(&h);
    snapshot(&mut h, "detail_execution_command");
}

#[test]
fn detail_execution_output_tabs_are_bounded_and_reset_for_another_action() {
    let fixture = ExecutionFixture::create();
    let mut h = harness(fixture.ready());
    click_execution_tab(&mut h, "stdout");
    h.get_by_label("Recorded stdout");
    h.get_by_label("Copy text");
    assert_eq!(execution_preview(&h), EXECUTION_STDOUT);
    assert!(h.query_by_label_contains("Preview:").is_none());
    snapshot(&mut h, "detail_execution_stdout");

    click_execution_tab(&mut h, "stderr");
    h.get_by_label("Recorded stderr");
    h.get_by_label("Copy preview");
    h.get_by_label("Save preserves the entire recorded value.");
    let preview = execution_preview(&h);
    assert_eq!(preview.len(), execution::PREVIEW_BYTES);
    assert!(preview.starts_with(EXECUTION_STDERR_HEAD));
    assert!(!preview.contains("TAIL_AFTER_PREVIEW_MUST_NOT_BE_DISPLAYED"));
    h.get_by_label(&format!(
        "Preview: {} of {} available bytes. Search covers only this prefix.",
        execution::PREVIEW_BYTES,
        fixture.stderr_bytes,
    ));
    snapshot(&mut h, "detail_execution_stderr_truncated");

    // Filter the old stderr, then switch actions. A private new detail must
    // reset both the active tab and its search, not show the old stream.
    let tabs_y = h.get_by_label("Command").rect().bottom();
    let search = h
        .query_all_by_role(egui::accesskit::Role::TextInput)
        .find(|node| node.rect().top() > tabs_y)
        .expect("execution preview search field");
    search.focus();
    search.type_text("stderr detail");
    h.run();
    assert!(!execution_preview(&h).contains("ANSI stays text"));
    h.get_by_label_contains("matching line(s) in this preview");
    h.state_mut().select(1);
    h.run();
    h.get_by_label("Copy command");
    assert_eq!(execution_preview(&h), "fixture-gen --second-action");
    assert!(h.query_by_label_contains("matching line(s)").is_none());
    assert!(h.query_by_label("Copy preview").is_none());
    assert_no_execution_fetch(&h);
    click_execution_tab(&mut h, "stdout");
    h.get_by_label("Recorded stdout is empty.");
    assert_eq!(execution_preview(&h), "");
    h.state_mut().select(0);
    h.run();
    h.get_by_label("Copy command");
    assert_eq!(execution_preview(&h), EXECUTION_COMMAND);
    click_execution_tab(&mut h, "stderr");
    assert!(execution_preview(&h).starts_with(EXECUTION_STDERR_HEAD));
    assert!(h.query_by_label_contains("matching line(s)").is_none());
}

#[test]
fn detail_execution_legacy_output_is_unknown_not_empty() {
    let mut h = harness(select_fixture_action("smoke", "y (rustc emit)"));
    h.get_by_label("Source: legacy trace record");
    assert_eq!(execution_preview(&h), "rustc lib.rs");
    for tab in ["stdout", "stderr"] {
        click_execution_tab(&mut h, tab);
        h.get_by_label("No output is attributed to this selection. Select a recorded command report when available.");
        assert!(
            h.query_by_role(egui::accesskit::Role::MultilineTextInput)
                .is_none()
        );
        assert!(
            h.query_by_label(&format!("Recorded {tab} is empty."))
                .is_none()
        );
        assert!(h.get_by_label("Copy text").accesskit_node().is_disabled());
        assert!(
            h.get_by_label("Inspect current cached result")
                .accesskit_node()
                .is_disabled(),
        );
    }
    snapshot(&mut h, "detail_execution_legacy_output");
}

/// Run the scenario worker to completion on this thread. It streams the
/// replay and then one marginal per override, so a snapshot taken while
/// it is in flight would pin whichever rows happened to have landed.
fn settle_cp_sim(app: &mut gui::Ready) {
    let rx = app.cp_sim_rx.take().expect("a scenario worker is running");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match rx.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "scenario worker timed out"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
                continue;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                panic!("scenario worker disconnected before completion")
            }
            Ok(gui::CpSimMsg::Complete) => break,
            Ok(gui::CpSimMsg::View(v)) => app.cp_sim = Some(v),
            Ok(gui::CpSimMsg::Margin(k, m)) => app.cp_margins[k] = Some(m),
        }
    }
}

/// What the window calls input preparation: on workers, on the build machine, and on both.
const INPUT_PREPARATION_NAMES: [&str; 3] = ["worker input prep", "local input prep", "input prep"];

/// What the Critical Path window over `app` calls input preparation in its legend, and what its
/// composition bar says it shows.
fn cp_input_preparation(mut app: gui::Ready) -> (Vec<&'static str>, String) {
    app.panels.cp = true;
    let mut h = harness(app);
    h.run();
    let in_legend = INPUT_PREPARATION_NAMES
        .into_iter()
        .filter(|name| h.query_by_label(&format!("\u{25a0} {name}")).is_some())
        .collect();
    let bar = h
        .get_by_label("Counter composition of the critical path")
        .value()
        .unwrap_or_default();
    (in_legend, bar)
}

/// A worker has no part in the inputs of a step that ran on the build machine, and the Critical
/// Path window does not say it had: the legend and the composition bar name input preparation
/// by where the path's steps had it done.
#[test]
fn cp_names_input_preparation_by_where_it_was_done() {
    // The one step of this path that prepared inputs ran on the build machine.
    let (in_legend, bar) = cp_input_preparation(ready());
    assert_eq!(in_legend, ["local input prep"]);
    assert_eq!(
        bar,
        "cache lookup 7%, RE queue 3%, local input prep 2%, execution 30%, unaccounted 55%"
    );

    // No step of this path records the time: the stage keeps its usual name, and the bar has
    // no piece for it.
    let (in_legend, bar) = cp_input_preparation(ready_over("chain"));
    assert_eq!(in_legend, ["worker input prep"]);
    assert!(!bar.contains("input prep"), "{bar}");

    // The same path as the first, with a step that a worker prepared inputs for.
    let mut app = ready();
    let on_a_worker = (0..app.tr.acts.len())
        .find(|&i| app.tr.names[app.tr.acts[i].name as usize] == "z (cxx_link)")
        .unwrap();
    assert!(app.cp_list.contains(&on_a_worker));
    let mut stages = [0; retrace::detail::STAGE_N];
    stages[retrace::detail::STAGE_FETCH_IDX] = 300;
    app.stage_cache.insert(on_a_worker, Some(stages));
    app.cp_evidence.insert(
        on_a_worker,
        retrace::detail::StepEvidence {
            ran: retrace::detail::Ran::Remote,
            ..Default::default()
        },
    );
    let (in_legend, bar) = cp_input_preparation(app);
    assert_eq!(in_legend, ["input prep"]);
    assert!(bar.contains(", input prep "), "{bar}");
    assert!(!bar.contains("local input prep"), "{bar}");

    // An edited step no longer has the duration its record gives. What it recorded is left
    // out, and with it the only input preparation of this path.
    let mut app = ready();
    let edited = (0..app.tr.acts.len())
        .find(|&i| app.tr.names[app.tr.acts[i].name as usize] == "y (rustc emit)")
        .unwrap();
    app.set_cp_override(edited, 1, "edited".to_owned());
    settle_cp_sim(&mut app);
    let (in_legend, bar) = cp_input_preparation(app);
    assert_eq!(in_legend, ["worker input prep"]);
    assert!(!bar.contains("input prep"), "{bar}");

    // What the legend's entry explains follows its name.
    let mut app = ready();
    app.panels.cp = true;
    let mut h = harness(app);
    h.run();
    h.get_by_label("\u{25a0} local input prep").hover();
    h.run_steps(8);
    h.get_by_label_contains("local input preparation (CAS): making the action's inputs present");
}

/// The stage bar of an action says in words what it shows, and names input preparation by where
/// the action ran.
#[test]
fn an_actions_stage_bar_names_input_preparation_by_where_the_action_ran() {
    let stage_bar = |stem: &str, action: &str| {
        let h = harness(select_fixture_action(stem, action));
        h.get_by_label("Stage totals \u{2014} show stages")
            .value()
            .unwrap_or_default()
    };
    // It ran on the build machine.
    let local = stage_bar("activity", "fallback (rustc)");
    assert!(local.contains("local input prep "), "{local}");
    assert!(!local.contains("worker input prep"), "{local}");
    // It ran on a worker.
    let remote = stage_bar("activity", "input_setup (cxx_compile)");
    assert!(remote.contains("worker input prep "), "{remote}");
    assert!(!remote.contains("local input prep"), "{remote}");
}

/// A piece of an action's own stage bar shows the same kind of box as a piece of the path's bar.
#[test]
fn a_piece_of_an_actions_stage_bar_shows_its_box() {
    let mut app = select_fixture_action("activity", "fallback (rustc)");
    name_the_build_machine(&mut app, "my-laptop");
    let mut h = harness(app);
    h.run();
    let bar = h.get_by_label("Stage totals \u{2014} show stages").rect();
    // along the bar, until the pointer is over the piece of input preparation
    let mut x = bar.left() + 1.0;
    let found = loop {
        h.event(egui::Event::PointerMoved(egui::pos2(x, bar.center().y)));
        // a tooltip comes up a few frames after the pointer stops
        h.run_steps(10);
        if h.query_by_label_contains("Input preparation: ").is_some() {
            break true;
        }
        x += 4.0;
        if x >= bar.right() {
            break false;
        }
    };
    assert!(
        found,
        "no piece of the bar showed the box of input preparation"
    );
    h.get_by_label_contains("% of this bar)");
    h.get_by_label("Getting each step's input files in place before it runs.");
    h.get_by_label("Where the step ran");
    // the action ran on the build machine, which the trace names
    h.get_by_label("On my-laptop");
    assert!(
        h.query_by_label_contains("Longest: ").is_none(),
        "one action has no longest step"
    );
    h.get_by_label("Click to show the stages. The pieces are not in the order things happened.");

    // Most of this action's time is in none of its stages. That piece says so in plain words.
    h.event(egui::Event::PointerMoved(bar.center()));
    h.run_steps(10);
    let (name, says) = retrace::detail::BOX_REMAINDER;
    h.get_by_label_contains(&format!("{name}: "));
    h.get_by_label(says);
}

const STAGE_TOTALS_BAR: &str = "Stage totals \u{2014} show stages";

/// The view of the stage totals bar of the action whose window is open.
fn stage_view(h: &egui_kittest::Harness<'_, gui::Ready>) -> gui::stagebar::BarState {
    let detail = h
        .state()
        .detail
        .as_ref()
        .expect("an action's window is open");
    detail.stage_view().clone()
}

/// How many times as wide as with all of it in view the stage totals bar of the action whose
/// window is open is drawn.
fn stage_zoom(h: &egui_kittest::Harness<'_, gui::Ready>) -> f32 {
    let detail = h
        .state()
        .detail
        .as_ref()
        .expect("an action's window is open");
    detail.stage_zoom() as f32
}

/// Turns the wheel by `delta` points where the pointer is, and lets the turn come to rest.
fn turn_the_wheel(h: &mut egui_kittest::Harness<'_, gui::Ready>, delta: f32) {
    turn_a_wheel(h, egui::vec2(0.0, delta));
}

/// Turns a wheel by `delta` points where the pointer is, and lets the turn come to rest. A
/// wheel under the thumb turns sideways, as two fingers swiped across a trackpad do.
fn turn_a_wheel(h: &mut egui_kittest::Harness<'_, gui::Ready>, delta: egui::Vec2) {
    h.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta,
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
    });
    h.run_steps(10);
}

/// The window of the fixture's action whose time is nearly all input preparation, with the
/// pointer over its stage totals bar at `along` of the bar's width.
fn pointing_at_the_stage_bar(along: f32) -> egui_kittest::Harness<'static, gui::Ready> {
    let mut h = harness(select_fixture_action(
        "activity",
        "input_setup (cxx_compile)",
    ));
    let bar = h.get_by_label(STAGE_TOTALS_BAR).rect();
    h.event(egui::Event::PointerMoved(egui::pos2(
        bar.left() + bar.width() * along,
        bar.center().y,
    )));
    h.run();
    h
}

/// The wheel zooms an action's stage totals bar about the pointer. A piece that was a sliver
/// has its name once it is wide enough to hold it, and what the pointer is told is of the piece
/// that is drawn under it.
#[test]
fn the_wheel_zooms_an_actions_stage_bar_and_a_sliver_gets_its_name() {
    let mut app = select_fixture_action("activity", "input_setup (cxx_compile)");
    // The first half of the action's 2.4 s of inputs upload was a wait for an upload slot.
    let detail = app.detail.as_mut().expect("the action's window is open");
    detail.rec["args"]["re"]["iu_sem_wait_us"] = 1_211_449_i64.into();
    let mut h = harness(app);
    // How the bar is moved is said in the line above it.
    h.get_by_label("Wheel or pinch to zoom, drag to pan, double-click to fit.");
    assert!(
        stage_view(&h).vw.is_none(),
        "the bar should start out with all of it in view"
    );
    let bar = h.get_by_label(STAGE_TOTALS_BAR);
    let (told, bar) = (bar.value(), bar.rect());
    let point_at = |h: &mut egui_kittest::Harness<'_, gui::Ready>, from_left: f32| {
        h.event(egui::Event::PointerMoved(egui::pos2(
            bar.left() + from_left,
            bar.center().y,
        )));
        // a tooltip comes up a few frames after the pointer stops
        h.run_steps(10);
    };

    // The first piece is the cache lookup: 89 ms of the action's 433 s, drawn three points wide.
    point_at(&mut h, 1.5);
    h.get_by_label_contains("Cache lookup: ");
    turn_the_wheel(&mut h, 4_000.0);
    turn_the_wheel(&mut h, 400.0);
    let times = stage_zoom(&h);
    assert!(
        times > 10.0,
        "the wheel over the bar should zoom it in a long way, not {times} times"
    );
    // The sliver has grown: it is as many times its three points as the bar is zoomed, about
    // the pointer in its middle. So it ends this far along the bar.
    let ends = 1.5 + 1.5 * times;
    assert!(ends > 30.0, "the sliver ends {ends} points along the bar");
    point_at(&mut h, ends - 2.0);
    h.get_by_label_contains("Cache lookup: ");
    // The inputs upload is the next piece. Its darker first half is the wait for a slot.
    point_at(&mut h, ends + 2.0);
    h.get_by_label_contains("waiting for an upload slot");
    assert!(h.query_by_label_contains("Cache lookup: ").is_none());
    // The rest of that piece is further along. How wide the piece is drawn is not this test's
    // to know: it goes along the piece until the wait for a slot is behind it.
    let mut at = ends + 2.0;
    while h
        .query_by_label_contains("waiting for an upload slot")
        .is_some()
    {
        at += times;
        assert!(at < bar.width(), "the wait for a slot runs past the bar");
        point_at(&mut h, at);
    }
    h.get_by_label_contains("Inputs upload: ");
    // What a screen reader is told of the bar is of the whole bar, zoomed or not.
    assert_eq!(h.get_by_label(STAGE_TOTALS_BAR).value(), told);
    h.event(egui::Event::PointerGone);
    h.run();
    snapshot(&mut h, "detail_stage_bar_zoomed");
    snapshot_in_light(&mut h, "detail_stage_bar_zoomed_light");
}

/// All of the bar can be pointed at in a window that scrolls: the window's scroll bar, which
/// takes the pointer where it is, is clear of the bar's right end. The action's last pieces
/// are there.
#[test]
fn the_right_end_of_an_actions_stage_bar_is_clear_of_the_windows_scroll_bar() {
    use egui::accesskit::Role;

    let mut h = harness(select_fixture_action(
        "activity",
        "input_setup (cxx_compile)",
    ));
    // With its stages shown the window holds more than it has room for, and scrolls.
    h.get_by_label(STAGE_TOTALS_BAR).click();
    h.run();
    let bar = h.get_by_label(STAGE_TOTALS_BAR).rect();
    let beside: Vec<egui::Rect> = h
        .query_all_by_role(Role::ScrollBar)
        .map(|scroll_bar| scroll_bar.rect())
        .filter(|scroll_bar| scroll_bar.y_range().contains(bar.center().y))
        .collect();
    assert!(
        !beside.is_empty(),
        "the window has a scroll bar beside the bar"
    );
    for scroll_bar in beside {
        assert!(
            bar.right() <= scroll_bar.left(),
            "the bar ends at {} and the scroll bar begins at {}",
            bar.right(),
            scroll_bar.left()
        );
    }
    // The last point of the bar tells the pointer of the piece that is drawn there.
    h.event(egui::Event::PointerMoved(
        bar.right_center() - egui::vec2(1.0, 0.0),
    ));
    h.run_steps(10);
    h.get_by_label_contains("Remainder: ");
}

const STAGE_VIEW_STRIP: &str = "Stage totals \u{2014} part in view";

/// A zoomed bar has a strip under it whose mark shows which part of the bar is in view: a view
/// inside one large piece looks the same wherever it is. A drag along the strip moves the
/// view, a press on it brings that part of the bar into view, and a wheel turned sideways
/// over the bar pans it. With all of the bar in view there is no strip.
#[test]
fn a_zoomed_stage_bar_has_a_strip_that_shows_and_moves_what_is_in_view() {
    let mut h = pointing_at_the_stage_bar(0.5);
    assert!(
        h.query_by_label(STAGE_VIEW_STRIP).is_none(),
        "all of the bar is in view: there is nothing for a strip to show"
    );
    turn_the_wheel(&mut h, 4_000.0);
    let whole = 1_000_000.0;
    let in_view = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        let view = stage_view(h);
        let wide = view.vw.expect("the bar is zoomed");
        (view.v0, view.v0 + wide)
    };
    let says = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        h.get_by_label(STAGE_VIEW_STRIP)
            .value()
            .expect("the strip says where the view is")
    };
    let bar = h.get_by_label(STAGE_TOTALS_BAR).rect();
    let strip = h.get_by_label(STAGE_VIEW_STRIP).rect();
    assert_eq!(
        (strip.left(), strip.right()),
        (bar.left(), bar.right()),
        "the strip stands for the bar: it is as wide"
    );
    assert!(strip.top() >= bar.bottom(), "and it is under the bar");
    // Zoomed about the middle of the bar, as much is out of view on either side. All that is
    // in view is the action's one large piece: the strip is what says where in it.
    let (from, to) = in_view(&h);
    assert!((from - (whole - to)).abs() < 1.0, "{from} to {to}");
    let percent = |units: f64| (100.0 * units / whole).round();
    assert_eq!(
        says(&h),
        format!("{}% to {}% across the bar", percent(from), percent(to))
    );

    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let point_at = |h: &mut egui_kittest::Harness<'_, gui::Ready>, at: egui::Pos2| {
        h.event(egui::Event::PointerMoved(at));
        // a tooltip comes up a few frames after the pointer stops
        h.run_steps(10);
    };

    // The mark is in the middle of the strip. A drag of it to the strip's right end, and
    // past it, brings the right end of the bar into view, where the action's last piece is.
    let past = strip.right_center() + egui::vec2(40.0, 0.0);
    h.event(egui::Event::PointerMoved(strip.center()));
    h.step();
    h.event(button(strip.center(), true));
    h.step();
    for part in [0.5, 1.0] {
        h.event(egui::Event::PointerMoved(strip.center().lerp(past, part)));
        h.step();
    }
    h.event(button(past, false));
    h.run();
    let (from, to) = in_view(&h);
    assert_eq!(to, whole, "the view should end where the bar does");
    assert_eq!(
        says(&h),
        format!("{}% to 100% across the bar", percent(from))
    );
    point_at(&mut h, bar.right_center() - egui::vec2(2.0, 0.0));
    h.get_by_label_contains("Remainder: ");

    // A press at the left end of the strip brings the left end of the bar into view.
    let left = strip.left_center() + egui::vec2(2.0, 0.0);
    h.event(egui::Event::PointerMoved(left));
    h.step();
    h.input_mut()
        .events
        .extend([button(left, true), button(left, false)]);
    h.step();
    h.run();
    let (from, to) = in_view(&h);
    assert_eq!(from, 0.0, "the view should begin where the bar does");
    assert_eq!(says(&h), format!("0% to {}% across the bar", percent(to)));
    point_at(&mut h, bar.left_center() + egui::vec2(2.0, 0.0));
    h.get_by_label_contains("Cache lookup: ");

    // A wheel turned sideways over the bar pans it: to the left brings what is to the right
    // into view, as far as it is turned, and the strip follows.
    h.event(egui::Event::PointerMoved(bar.center()));
    h.run();
    turn_a_wheel(&mut h, egui::vec2(-300.0, 0.0));
    let (panned, _) = in_view(&h);
    assert!(panned > 0.0, "the wheel should pan the bar");
    assert_eq!(
        stage_view(&h).vw,
        Some(to - from),
        "a pan does not zoom the bar"
    );
    assert!(
        h.get_by_label(STAGE_VIEW_STRIP).rect() == strip,
        "the strip stays where it is"
    );
    turn_a_wheel(&mut h, egui::vec2(600.0, 0.0));
    assert_eq!(in_view(&h).0, 0.0, "and back, as far as the bar goes");

    // Zoomed all the way out again, all of the bar is in view and the strip goes.
    turn_the_wheel(&mut h, -8_000.0);
    assert_eq!(stage_zoom(&h), 1.0);
    assert!(h.query_by_label(STAGE_VIEW_STRIP).is_none());
}

/// The wheel over the bar zooms the bar, and does not also scroll the window around it.
#[test]
fn the_wheel_over_an_actions_stage_bar_does_not_scroll_its_window() {
    let mut h = harness(select_fixture_action(
        "activity",
        "input_setup (cxx_compile)",
    ));
    // With its stages shown the window holds more than it has room for, and scrolls.
    click(&mut h, STAGE_TOTALS_BAR);
    let top =
        |h: &egui_kittest::Harness<'_, gui::Ready>| h.get_by_label(STAGE_TOTALS_BAR).rect().top();
    let at_first = top(&h);

    // Elsewhere in the window the wheel scrolls it, and the bar goes up with the rest.
    let elsewhere = h.get_by_label("Target").rect().center();
    h.event(egui::Event::PointerMoved(elsewhere));
    h.run();
    turn_the_wheel(&mut h, -40.0);
    let scrolled = top(&h);
    assert!(
        scrolled < at_first - 20.0,
        "the wheel over the window should scroll it: the bar was at {at_first} and is at {scrolled}"
    );

    // Over the bar, the wheel turned the other way would scroll the window back. It zooms
    // the bar, which stays where it is.
    let bar = h.get_by_label(STAGE_TOTALS_BAR).rect();
    h.event(egui::Event::PointerMoved(bar.center()));
    h.run();
    turn_the_wheel(&mut h, 40.0);
    let zoomed_in = stage_view(&h)
        .vw
        .expect("the wheel over the bar should zoom it");
    assert_eq!(top(&h), scrolled, "the window should not scroll back");

    // Turned back by less, the wheel zooms out, and the window does not scroll on.
    turn_the_wheel(&mut h, -20.0);
    let zoomed_out = stage_view(&h).vw.expect("the bar is still zoomed");
    assert!(zoomed_out > zoomed_in, "{zoomed_out} and {zoomed_in}");
    assert_eq!(top(&h), scrolled, "the window should not scroll on");
}

/// A drag pans the zoomed bar and is not a click, and a double-click brings all of the bar
/// back into view.
#[test]
fn a_drag_pans_an_actions_stage_bar_and_a_double_click_fits_it_again() {
    let mut h = pointing_at_the_stage_bar(0.5);
    turn_the_wheel(&mut h, 4_000.0);
    let zoomed = stage_view(&h);
    assert!(zoomed.vw.is_some(), "the wheel should zoom the bar");

    let bar = h.get_by_label(STAGE_TOTALS_BAR).rect();
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    // A drag to the left brings what is to the right into view.
    let to = bar.center() - egui::vec2(120.0, 0.0);
    h.event(button(bar.center(), true));
    h.event(egui::Event::PointerMoved(to));
    h.event(button(to, false));
    h.run();
    let panned = stage_view(&h);
    assert!(
        panned.v0 > zoomed.v0,
        "the view should move right from {} and is at {}",
        zoomed.v0,
        panned.v0
    );
    assert_eq!(panned.vw, zoomed.vw, "a drag does not zoom");
    assert!(
        h.query_by_label(STAGE_BODY_EXPLANATION).is_none(),
        "a drag is not a click: the stages should not be shown"
    );

    // A click shows the stages, and leaves the view as it is.
    let click = |h: &mut egui_kittest::Harness<'_, gui::Ready>| {
        // a press and a release in one frame
        h.input_mut()
            .events
            .extend([button(to, true), button(to, false)]);
        h.step();
    };
    click(&mut h);
    // long enough for the next click to be a new one
    h.run_steps(8);
    h.get_by_label(STAGE_BODY_EXPLANATION);
    assert_eq!(stage_view(&h).vw, panned.vw, "a click does not zoom");

    click(&mut h);
    click(&mut h);
    h.run();
    assert!(
        stage_view(&h).vw.is_none(),
        "a double-click should bring all of the bar into view"
    );
}

/// The view of the bar belongs to the action whose window is open: another action's bar starts
/// with all of it in view.
#[test]
fn another_actions_stage_bar_starts_with_all_of_it_in_view() {
    let mut h = pointing_at_the_stage_bar(0.5);
    turn_the_wheel(&mut h, 4_000.0);
    assert!(stage_view(&h).vw.is_some(), "the wheel should zoom the bar");
    let next = {
        let app = h.state();
        app.tr
            .acts
            .iter()
            .position(|a| app.tr.names[a.name as usize] == "fallback (rustc)")
            .expect("the fixture has the action")
    };
    h.state_mut().select(next);
    h.run();
    assert!(stage_view(&h).vw.is_none());
}

fn assert_cp_legend_is_visible(h: &egui_kittest::Harness<'_, gui::Ready>) {
    let window = h
        .ctx
        .memory(|memory| {
            memory.area_rect(egui::Id::new(("popup", "Critical path (dependency graph)")))
        })
        .expect("CP window");
    let visible = window.intersect(h.ctx.content_rect());
    // Input preparation is named by where the path's steps had it done: the legend has one of
    // its three names.
    let fetch_names = INPUT_PREPARATION_NAMES
        .iter()
        .map(|name| format!("\u{25a0} {name}"))
        .filter(|label| h.query_by_label(label).is_some())
        .collect::<Vec<_>>();
    assert_eq!(
        fetch_names.len(),
        1,
        "the legend names input preparation once: {fetch_names:?}"
    );
    let mut labels = retrace::detail::STAGES
        .iter()
        .enumerate()
        .map(|(si, stage)| {
            if si == retrace::detail::STAGE_FETCH_IDX {
                fetch_names[0].clone()
            } else {
                format!("\u{25a0} {}", stage.chip)
            }
        })
        .collect::<Vec<_>>();
    labels.extend([
        "\u{25a0} unaccounted".to_owned(),
        "\u{25a7} not measured".to_owned(),
    ]);
    if h.state().cp_sim.is_some() {
        labels.push("\u{25a0} simulated".to_owned());
    }
    let chip_height = h.get_by_label("\u{25a0} cache lookup").rect().height();
    for label in labels {
        let rect = h.get_by_label(&label).rect();
        assert!(
            visible.contains_rect(rect),
            "CP legend chip must fit inside the visible popup: {label}",
        );
        assert!(
            rect.height() <= chip_height + 1.0,
            "CP legend color and name must stay on one row: {label}",
        );
    }
}

#[test]
fn cp_walker_scenario_list_scrolls() {
    // chain fixture: core(100) -> 7 chain steps(1500..200) -> tree(50),
    // with query_impl(900) and events(200) hanging off core in parallel.
    // CP = 100 + 5700 + 50 = 5850.
    let mut app = ready_over("chain");
    let act = |app: &gui::Ready, needle: &str| -> usize {
        (0..app.tr.acts.len())
            .find(|&i| app.tr.names[app.tr.acts[i].name as usize].contains(needle))
            .unwrap_or_else(|| panic!("fixture has no action matching {needle}"))
    };
    // eight overrides: more than the box shows at once, so the snapshot
    // pins the scrollbar as well as the rows
    for needle in [
        "buck2_build_api",
        "buck2_server_commands",
        "buck2_execute_impl",
        "buck2_action_impl",
        "buck2_client",
        "buck2_daemon",
        "rustc link bin/buck2",
        "buck2_events",
    ] {
        app.set_cp_override(act(&app, needle), 0, "removed".to_owned());
    }
    settle_cp_sim(&mut app);

    let sim = app.cp_sim.as_ref().expect("replay");
    assert_eq!(sim.base_cp_us, 5850);
    // every chain step gone, so the 900us query_impl branch gates
    assert_eq!(sim.cp_us, 1050);
    // Marginals, in row order. The first three still poke above the
    // 900us shadow branch; everything below it is worth exactly nothing
    // once the rest of the scenario is applied — including `buck2_events`,
    // which was never on the critical path to begin with.
    assert_eq!(
        app.cp_margins,
        [600, 300, 100, 0, 0, 0, 0, 0].map(Some).to_vec()
    );
    // 1000 != 4800: the reason the box carries a footer
    let summed: i64 = app.cp_margins.iter().flatten().sum();
    assert_eq!(summed, 1000);
    assert_eq!(sim.base_cp_us - sim.cp_us, 4800);

    app.panels.cp = true;
    let mut h = harness(app);
    h.run();
    assert_cp_legend_is_visible(&h);
    let window = h
        .ctx
        .memory(|memory| {
            memory.area_rect(egui::Id::new(("popup", "Critical path (dependency graph)")))
        })
        .expect("CP window");
    assert!(
        window.contains_rect(h.get_by_label("Open detail ▸").rect()),
        "scenario rows must not hide the step controls"
    );
    snapshot(&mut h, "cp_scenario_list");
    snapshot_in_light(&mut h, "cp_scenario_list_light");
}

#[test]
fn cp_step_navigation_follows_sorted_rows_and_opens_cascade_without_editing() {
    let mut app = ready_over("chain");
    app.panels.cp = true;
    app.sorts.insert("cp", (2, true));
    let last_step = app.cp_list.len() - 1;
    let mut h = harness_sized(app, egui::vec2(1400.0, 600.0));
    assert_cp_legend_is_visible(&h);
    assert!(
        h.get_by_role_and_label(egui::accesskit::Role::Button, "Previous step")
            .accesskit_node()
            .is_disabled()
    );
    for step in 1..=last_step {
        click_button(&mut h, "Next step");
        assert_eq!(h.state().cp_step, step);
    }
    assert!(
        h.get_by_role_and_label(egui::accesskit::Role::Button, "Next step")
            .accesskit_node()
            .is_disabled()
    );
    let selected = h.state().cp_list[last_step];
    let name = h.state().tr.names[h.state().tr.acts[selected].name as usize].clone();
    let row = h.get_by_role_and_label(egui::accesskit::Role::Button, &name);
    assert_eq!(
        row.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );
    assert!(row.rect().top() > h.get_by_label("Open detail ▸").rect().bottom());
    assert!(row.rect().bottom() < 600.0);
    let window = h
        .ctx
        .memory(|memory| {
            memory.area_rect(egui::Id::new(("popup", "Critical path (dependency graph)")))
        })
        .expect("CP window");
    let footer = h
        .query_by_label_contains("Bar shares of")
        .expect("counter composition explanation")
        .rect();
    assert!(
        footer.bottom() + 30.0 <= window.bottom(),
        "counter composition and its bar must fit below the step table"
    );
    assert!(
        h.query_by_label_contains("gap after previous step:")
            .is_none()
    );
    h.event(egui::Event::PointerGone);
    h.run();
    snapshot(&mut h, "cp_selected_step");
    // Sorting relocates the selected action but must not follow it. The last
    // visible row remains at the same position after reversing the order.
    let old_bottom_row_y = h
        .get_by_role_and_label(egui::accesskit::Role::Button, &name)
        .rect()
        .center()
        .y;
    let longest = *h
        .state()
        .cp_list
        .iter()
        .max_by_key(|&&act| h.state().tr.acts[act].dur)
        .expect("nonempty critical path");
    let longest_name = h.state().tr.names[h.state().tr.acts[longest].name as usize].clone();
    h.get_by_label_contains("Duration").click();
    h.run();
    assert_eq!(h.state().cp_step, last_step);
    assert_eq!(h.state().cp_selected, Some(selected));
    let new_bottom_row_y = h
        .get_by_role_and_label(egui::accesskit::Role::Button, &longest_name)
        .rect()
        .center()
        .y;
    assert!(
        (new_bottom_row_y - old_bottom_row_y).abs() < 1.0,
        "sorting must retain the body scroll offset instead of following the selected action"
    );
    // Explicit navigation, unlike sorting, must reveal the selected row.
    for label in ["Previous step", "Next step"] {
        click_button(&mut h, label);
    }
    assert_eq!(h.state().cp_step, last_step);
    let row = h.get_by_role_and_label(egui::accesskit::Role::Button, &name);
    assert_eq!(
        row.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );
    let pos = row.rect().center();
    right_click_at(&mut h, pos);
    assert!(
        h.get_by_label("Cascade…").rect().top()
            > h.get_by_label("Simulate as cache hit").rect().bottom()
    );
    let before = h.state().cp_overrides.clone();
    click(&mut h, "Cascade…");
    assert!(h.state().panels.cp && h.state().panels.cascade);
    assert_eq!(h.state().cp_overrides, before);
    assert!(!h.state().cascade.is_running());
    assert!(h.state().cascade.steps.is_empty());
}

/// Exercise the action table without the timeline or graph workers. Its rows
/// have unique names and durations so reversing the sort moves the selection
/// well outside the viewport in both the ordinary and large-table cases.
struct ActionTableHarness {
    tr: retrace::types::Trace,
    items: Vec<usize>,
    sort: (u8, bool),
    selected: usize,
    reveal: Option<usize>,
}

fn action_table_harness(rows: usize) -> egui_kittest::Harness<'static, ActionTableHarness> {
    let mut tr = parse::parse(&testdata("chain-trace.json")).unwrap();
    let prototype = tr.acts[0];
    tr.names = (0..rows).map(|i| format!("table action {i:04}")).collect();
    tr.acts = (0..rows)
        .map(|i| retrace::types::Act {
            name: i as u32,
            ts: i as i64,
            dur: i as i64 + 1,
            ..prototype
        })
        .collect();
    let app = ActionTableHarness {
        tr,
        items: (0..rows).collect(),
        sort: (2, false),
        selected: rows / 4,
        reveal: None,
    };
    let mut h = egui_kittest::Harness::builder()
        .with_size(egui::vec2(1000.0, 400.0))
        .build_ui_state(
            |ui, app| {
                const TABLE_ID: &str = "scroll-regression";
                let mut nav = None;
                if let Some(sort) = gui::widgets::act_table(
                    ui,
                    &app.tr,
                    &app.items,
                    TABLE_ID,
                    app.sort,
                    &mut nav,
                    gui::widgets::ActTableOpts {
                        selected: Some(app.selected),
                        reveal: app.reveal.take(),
                        max_height: Some(240.0),
                        ..Default::default()
                    },
                ) {
                    app.sort = sort;
                }
                ui.label("After action table");
            },
            app,
        );
    gui::set_up(&h.ctx);
    h.run();
    h.state_mut().reveal = Some(h.state().selected);
    h.run();
    h
}

fn table_action_y(h: &egui_kittest::Harness<'_, ActionTableHarness>, action: usize) -> f32 {
    let name = format!("table action {action:04}");
    h.get_by_role_and_label(egui::accesskit::Role::Button, &name)
        .rect()
        .center()
        .y
}

fn assert_selected_table_row_visible(h: &egui_kittest::Harness<'_, ActionTableHarness>) {
    let name = format!("table action {:04}", h.state().selected);
    let row = h.get_by_role_and_label(egui::accesskit::Role::Button, &name);
    assert_eq!(
        row.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True),
        "revealing a row must preserve its selected styling"
    );
    assert!(row.rect().top() >= h.get_by_label_contains("Duration").rect().bottom());
    assert!(row.rect().bottom() <= h.get_by_label("After action table").rect().top());
}

fn check_action_table_scroll_and_sort(rows: usize) {
    let mut h = action_table_harness(rows);
    assert_selected_table_row_visible(&h);
    let selected = h.state().selected;
    let headers = ["#", "Start", "Duration", "Action"];
    let header_positions = headers.map(|label| h.get_by_label_contains(label).rect().min);
    let before_sort = table_action_y(&h, selected);
    h.get_by_label_contains("Duration").click();
    h.run();
    assert_eq!(h.state().sort, (2, true));
    assert_eq!(h.state().selected, selected);
    // Ascending row k becomes action (rows - 1 - k) when reversed. Its
    // visible position must remain unchanged, without depending on the
    // table implementation's private scroll-state IDs.
    let same_position_action = rows - 1 - selected;
    assert!(
        (table_action_y(&h, same_position_action) - before_sort).abs() < 1.0,
        "sorting must not reveal the selected action or reset body scrolling"
    );

    let point = egui::pos2(
        h.get_by_label("Action").rect().center().x,
        h.get_by_label("Action").rect().bottom() + 40.0,
    );
    h.event(egui::Event::PointerMoved(point));
    h.run();
    h.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -100.0),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
    });
    // Scrolling changes the hovered row, so allow delayed tooltips to repaint.
    h.run_steps(10);
    // Virtualized row positions are rounded to the pixel grid on each frame.
    assert!(
        (before_sort - table_action_y(&h, same_position_action) - 100.0).abs() < 3.0,
        "mouse wheel must move the row body by the requested distance: before={before_sort}, after={}",
        table_action_y(&h, same_position_action)
    );
    for (label, expected) in headers.into_iter().zip(header_positions) {
        let actual = h.get_by_label_contains(label).rect().min;
        assert!(
            actual.distance(expected) < 1.0,
            "column header {label} must stay fixed when sorting or scrolling rows"
        );
    }

    // Follow requests must still work across a large distance in either
    // direction, even when the selected row was not rendered in this frame.
    h.event(egui::Event::PointerGone);
    h.run();
    for selected in [rows - 1, 0] {
        h.state_mut().selected = selected;
        h.state_mut().reveal = Some(selected);
        h.run();
        assert_selected_table_row_visible(&h);
    }
}

#[test]
fn action_table_sort_preserves_scroll_and_headers_stay_fixed() {
    check_action_table_scroll_and_sort(80);
}

#[test]
fn virtualized_action_table_sort_preserves_scroll_and_headers_stay_fixed() {
    check_action_table_scroll_and_sort(1200);
}

#[test]
fn cp_greedy_cascade() {
    // Compute the tiny fixture synchronously: the screenshot must not depend
    // on how many streamed rows the background worker delivered this frame.
    let mut app = ready_over("chain");
    let gui::GState::Ready { dag: Some(b), .. } = &app.gstate else {
        panic!("chain fixture must have a DAG");
    };
    let cascade = retrace::sim::GreedyCascade::new(
        &b.dag,
        b.dag.weight_us.clone(),
        retrace::sim::MAX_CASCADE_STEPS,
    );
    app.cascade.measured_cp_us = Some(cascade.base_cp_us());
    app.cascade.start_cp_us = Some(cascade.start_cp_us());
    app.cascade.steps = cascade.collect();
    app.cascade.prefix = 3;
    app.cascade.status = gui::cascade::Status::Complete;
    assert!(!app.cascade.steps.is_empty());
    assert_eq!(
        app.cascade
            .steps
            .iter()
            .map(|s| s.marginal_saved_us)
            .sum::<i64>(),
        app.cascade.steps.last().unwrap().cumulative_saved_us,
    );
    app.panels.cascade = true;
    let mut h = harness(app);
    h.run();
    snapshot(&mut h, "cp_greedy_cascade");
    let original = h.state().cascade.steps.clone();
    let mut by_saving = original.clone();
    by_saving.sort_by(|a, b| {
        b.marginal_saved_us
            .cmp(&a.marginal_saved_us)
            .then(a.index.cmp(&b.index))
    });
    click(&mut h, "Marginal saving");
    assert_eq!(h.state().cascade.steps, original);
    assert_eq!(h.state().cascade.prefix, 3);
    let y: Vec<_> = by_saving
        .iter()
        .map(|step| h.get_by_label(&step.index.to_string()).rect().center().y)
        .collect();
    assert!(y.windows(2).all(|pair| pair[0] < pair[1]));
    click(&mut h, "2");
    assert_eq!(h.state().cascade.prefix, 2);
    h.get_by_label("Apply first 2 removal(s) in experiment order");
}

/// Steps that ran side by side: forty-four removals that save next to nothing between
/// them, the removals that then shorten the path, and a long tail that saves little. The
/// table has a row for each run that saves little, and a row for every other removal.
#[test]
fn cp_cascade_folded() {
    let mut app = ready_over("chain");
    let actions = app.tr.acts.len() as u32;
    let start = 401_736_748_i64;
    let saved = [66_000_i64; 44]
        .into_iter()
        .chain([
            71_350_000, 98_700_000, 40_000, 32_980_000, 11_960_000, 11_730_000, 3_690_000,
            9_030_000, 5_600_000, 6_170_000,
        ])
        .chain([150_000; 30]);
    let mut cp = start;
    app.cascade.steps = saved
        .enumerate()
        .map(|(at, saved)| {
            let before = cp;
            cp -= saved;
            retrace::sim::CascadeStep {
                index: at + 1,
                node: at as u32 % actions,
                act: at as u32 % actions,
                duration_us: saved.max(7_000_000),
                cp_before_us: before,
                cp_after_us: cp,
                marginal_saved_us: saved,
                cumulative_saved_us: start - cp,
                total_saved_us: start - cp,
                path_changed: true,
                entered_actions: 1,
                exited_actions: 1,
            }
        })
        .collect();
    app.cascade.measured_cp_us = Some(start);
    app.cascade.start_cp_us = Some(start);
    app.cascade.prefix = 45;
    app.cascade.status = gui::cascade::Status::Complete;
    app.panels.cascade = true;
    let mut h = harness(app);
    h.run();
    // 44 removals save 2.9 s of 401.7 between them: one row. The tail's 30 save 4.5 s, so
    // they are two rows: no row hides 1% of the path, which is 4.0 s.
    h.get_by_label("1 to 44");
    h.get_by_label("55 to 80");
    h.get_by_label("81 to 84");
    assert!(h.query_by_label("7").is_none(), "removal 7 is in the fold");
    // the row of a run: what its removals are, the longest duration that one of them took
    // out, which is not added up, and what they save between them
    h.get_by_label("44 removals: 36 rustc, 4 cxx_compile, 4 more");
    assert_eq!(h.query_all_by_label("up to 7.000s").count(), 3);
    assert_eq!(h.query_all_by_label("2.904s").count(), 3);
    // every removal that shortens the path has its row, and so has the one between two of
    // them that saves 0.04 s: a run is three removals or more
    for alone in 45..=54 {
        h.get_by_label(&alone.to_string());
    }
    snapshot(&mut h, "cp_cascade_folded");
    snapshot_in_light(&mut h, "cp_cascade_folded_light");
    // a run's arrow lists its removals under it, and folds them again
    click(&mut h, "List these removals: 81 to 84");
    let run = h.get_by_label("81 to 84").rect();
    let listed = h.get_by_label("82").rect();
    assert!(run.bottom() <= listed.top() && run.left() < listed.left());
    click(&mut h, "Fold these removals into one row: 81 to 84");
    assert!(h.query_by_label("82").is_none());
    // a click on a run selects the removals through its last
    click(&mut h, "1 to 44");
    assert_eq!(h.state().cascade.prefix, 44);
    h.get_by_label("Apply first 44 removal(s) in experiment order");
    // in another order nothing is folded: the removals of a run are apart there
    click(&mut h, "Marginal saving");
    assert!(h.query_by_label("1 to 44").is_none());
    click(&mut h, "Step");
    h.get_by_label("1 to 44");
    // and with the box unchecked every removal has its row
    click(&mut h, "Fold runs that save little");
    assert!(h.query_by_label("1 to 44").is_none());
    h.get_by_label("7");
    // and the box stays as it is for the next experiment, which here is over the fixture
    click_and_settle(&mut h, "Run experiment");
    assert!(!h.state().cascade.fold);
    assert_eq!(h.state().cascade.status, gui::cascade::Status::Complete);
    assert!(h.state().cascade.steps.len() < 84);
}

/// The color of each box that the scene in `h` filled inside `within`, and of each run of
/// words there that starts with a mark (`■`), in the order they were painted.
fn colors_within(
    h: &egui_kittest::Harness<'_, gui::Ready>,
    within: egui::Rect,
) -> (Vec<egui::Color32>, Vec<egui::Color32>) {
    fn of(
        shape: &egui::Shape,
        clip: egui::Rect,
        within: egui::Rect,
        fills: &mut Vec<egui::Color32>,
        marks: &mut Vec<egui::Color32>,
    ) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    of(shape, clip, within, fills, marks);
                }
            }
            egui::Shape::Rect(filled) => {
                let seen = filled.rect.intersect(clip);
                if seen.is_positive() && within.contains_rect(seen) {
                    fills.push(filled.fill);
                }
            }
            egui::Shape::Text(text) if text.galley.job.text.starts_with('\u{25a0}') => {
                let seen = text.visual_bounding_rect().intersect(clip);
                if seen.is_positive() && within.contains_rect(seen) {
                    marks.push(text.galley.job.sections[0].format.color);
                }
            }
            _ => {}
        }
    }
    let (mut fills, mut marks) = (Vec::new(), Vec::new());
    for clipped in &h.output().shapes {
        of(
            &clipped.shape,
            clipped.clip_rect,
            within.expand(1.0),
            &mut fills,
            &mut marks,
        );
    }
    (fills, marks)
}

/// Where the detail of the selected action is drawn.
fn detail_window(h: &egui_kittest::Harness<'_, gui::Ready>) -> egui::Rect {
    h.ctx
        .memory(|memory| memory.area_rect(egui::Id::new(("popup", "detail"))))
        .expect("the detail's window")
}

/// Where the chart of the chronology is drawn in the detail: between the line that says how
/// to read it and the list of what was observed.
fn chart_of_the_chronology(h: &egui_kittest::Harness<'_, gui::Ready>) -> egui::Rect {
    let above = h.get_by_label_contains("hatching means").rect();
    let below = h.get_by_label("Observation").rect();
    let window = detail_window(h);
    assert!(above.bottom() < below.top() && below.top() < window.bottom());
    egui::Rect::from_min_max(
        egui::pos2(window.left(), above.bottom()),
        egui::pos2(window.right(), below.top()),
    )
}

/// Where the bar of the action at `index` is drawn on the timeline.
fn bar_on_the_timeline(app: &gui::Ready, index: usize) -> egui::Rect {
    let action = app.tr.acts[index];
    let x = |us: f64| app.canvas_x0 + ((us - app.t_left) / app.upp) as f32;
    let top = app.canvas_y0 + action.lane as f32 * app.row_h - app.scroll;
    egui::Rect::from_min_max(
        egui::pos2(x(action.ts as f64), top),
        egui::pos2(x((action.ts + action.dur) as f64), top + app.row_h),
    )
}

/// An action's execution is one green in its stage bar and in the line of its stages,
/// whatever the class of the action: the color of the class is for the bar on the timeline.
#[test]
fn execution_is_one_green_in_the_detail_of_an_action_of_every_class() {
    let green = retrace::config::ui_color(retrace::config::UI_EXECUTION_TOTAL);
    assert_eq!(green, egui::Color32::from_rgb(0x2e, 0x8b, 0x57));
    for (class, class_name) in retrace::types::CLASS_NAMES.into_iter().enumerate() {
        let mut app = ready_over("activity");
        let action = app
            .tr
            .acts
            .iter()
            .position(|a| app.tr.names[a.name as usize] == "input_setup (cxx_compile)")
            .expect("the fixture has the action");
        let tr = Arc::get_mut(&mut app.tr).expect("fixture trace is uniquely owned");
        tr.acts[action].color = class as u8;
        app.select(action);
        let mut h = harness(app);
        let of_class = retrace::config::class_color(class);
        assert_ne!(of_class, green);

        let bar = h.get_by_label("Stage totals \u{2014} show stages");
        let said = bar.value().unwrap_or_default();
        assert!(said.contains("execution"), "{said}");
        let (pieces, _) = colors_within(&h, bar.rect());
        assert!(
            pieces.contains(&green),
            "{class_name}: the bar should have execution in its one green: {pieces:?}"
        );
        assert!(
            !pieces.contains(&of_class),
            "{class_name}: no piece of the bar should be in the color of the class"
        );

        // the lines of the stages, each after a mark in the color of its piece
        click(&mut h, "Stage totals \u{2014} show stages");
        h.get_by_label(STAGE_BODY_EXPLANATION);
        let (_, marks) = colors_within(&h, detail_window(&h));
        assert!(
            marks.contains(&green),
            "{class_name}: the line of execution should have a mark in its one green: {marks:?}"
        );
        assert!(!marks.contains(&of_class), "{class_name}: {marks:?}");
    }
}

/// A test of a `buck2 test` command has a stage bar and a chronology as an action has, and
/// the run of its process is the same green in both.
#[test]
fn the_run_of_a_test_is_the_green_of_execution_in_its_stage_bar_and_its_chronology() {
    let green = retrace::config::ui_color(retrace::config::UI_EXECUTION_TOTAL);
    let scratch = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::memory_pressure_log(scratch.path());
    let (mut app, _scratch) = ready_over_the_log(log, scratch);
    let retried = test_named(&app, "alpha_test (test: Alpha.retried)");
    assert_eq!(app.tr.acts[retried].color, retrace::types::CLASS_TEST);
    let of_tests = retrace::config::class_color(usize::from(retrace::types::CLASS_TEST));
    app.select(retried);
    let mut h = harness(app);
    settle(&mut h);

    let bar = h.get_by_label("Stage totals \u{2014} show stages").rect();
    let (pieces, _) = colors_within(&h, bar);
    assert!(pieces.contains(&green), "{pieces:?}");
    assert!(!pieces.contains(&of_tests), "{pieces:?}");

    // The stage bar is under the chart of the chronology.
    click_disclosure(&mut h, "Chronological activity");
    h.get_by_label("Recorded client-clock activity")
        .scroll_to_me();
    h.run();
    let (runs, _) = colors_within(&h, chart_of_the_chronology(&h));
    assert!(
        runs.contains(&green),
        "the chronology should have the run that counted in the green of execution: {runs:?}"
    );
    assert!(!runs.contains(&of_tests), "{runs:?}");
}

/// The glossary has a square in each stage's color before its name: execution's is its one
/// green, as every stage bar has it.
#[test]
fn the_glossary_has_execution_in_the_green_that_every_stage_bar_has_it_in() {
    let mut app = ready();
    app.panels.glossary = true;
    let mut h = harness(app);
    let execution = retrace::detail::STAGE_EXEC_IDX;
    h.get_by_label(retrace::detail::STAGES[execution].label)
        .scroll_to_me();
    h.run();
    let name = h
        .get_by_label(retrace::detail::STAGES[execution].label)
        .rect();
    let square = h
        .query_all_by_label("\u{25a0}")
        .map(|square| square.rect())
        .find(|square| (square.center().y - name.center().y).abs() < 4.0)
        .expect("the stage has a square of its color");
    let (_, marks) = colors_within(&h, square.expand(2.0));
    assert_eq!(
        marks,
        [retrace::config::ui_color(
            retrace::config::UI_EXECUTION_TOTAL
        )]
    );
}

/// A line of hatching in a scene.
struct HatchLine {
    /// Where the line starts.
    from: egui::Pos2,
    /// What the line is clipped to: the box that is hatched, where it is in view.
    hatched: egui::Rect,
    color: egui::Color32,
    /// The color of what is under the middle of the line: of the last box that was filled
    /// there before the line was drawn.
    under: egui::Color32,
    /// That box.
    over: egui::Rect,
}

/// Each line of hatching that is seen within `within` in the scene in `h`. A line whose
/// middle a later box was filled over is not seen. A line of hatching is one point wide
/// and rises to the right by as much as it goes to the right; so do the lines of the corner
/// that a window is resized by, which `within` has to leave out.
fn hatching_within(
    h: &egui_kittest::Harness<'_, gui::Ready>,
    within: egui::Rect,
) -> Vec<HatchLine> {
    fn of(
        shape: &egui::Shape,
        clip: egui::Rect,
        filled: &mut Vec<(egui::Rect, egui::Color32)>,
        lines: &mut Vec<(egui::Pos2, HatchLine)>,
    ) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    of(shape, clip, filled, lines);
                }
            }
            egui::Shape::Rect(rect) if rect.fill.a() == 255 => {
                let seen = rect.rect.intersect(clip);
                lines.retain(|(middle, _)| !seen.contains(*middle));
                filled.push((seen, rect.fill));
            }
            egui::Shape::LineSegment {
                points: [from, to],
                stroke,
            } if stroke.width == 1.0
                && to.x > from.x
                && ((to.x - from.x) - (from.y - to.y)).abs() < 0.01 =>
            {
                let middle = from.lerp(*to, 0.5);
                if !clip.contains(middle) {
                    return;
                }
                let under = filled.iter().rev().find(|(rect, _)| rect.contains(middle));
                if let Some((over, under)) = under {
                    let line = HatchLine {
                        from: *from,
                        hatched: clip,
                        color: stroke.color,
                        under: *under,
                        over: *over,
                    };
                    lines.push((middle, line));
                }
            }
            _ => {}
        }
    }
    let (mut filled, mut lines) = (Vec::new(), Vec::new());
    for clipped in &h.output().shapes {
        of(&clipped.shape, clipped.clip_rect, &mut filled, &mut lines);
    }
    lines
        .into_iter()
        .filter(|(middle, _)| within.contains(*middle))
        .map(|(_, line)| line)
        .collect()
}

/// The colors that the scene in `h` has hatching over within `within`. Each line of the
/// hatching is held to three things. It is in the stroke for the color that is under it,
/// which is easy to tell on that color. It runs through the middles of the pixels, where a
/// slanted line is drawn at its full strength: there its x and its y add up to a whole
/// number of pixels. And it is a whole number of steps from the other lines of its box, a
/// step being 4 points to the nearest pixel, so that the gaps between the lines are equal.
#[track_caller]
fn hatched_and_told(
    h: &egui_kittest::Harness<'_, gui::Ready>,
    within: egui::Rect,
) -> Vec<egui::Color32> {
    let scale = h.ctx.pixels_per_point();
    let step = (4.0 * scale).round();
    let mut hatched = Vec::new();
    // the first line of each box that is hatched, in pixels along the slant
    let mut firsts: Vec<(egui::Rect, f32)> = Vec::new();
    for line in hatching_within(h, within) {
        let HatchLine { from, under, .. } = line;
        let pixels = (from.x + from.y) * scale;
        assert!(
            (pixels - pixels.round()).abs() < 0.01,
            "a line of the hatching over {under:?} starts at {from:?}, between the pixels"
        );
        let first = match firsts.iter().find(|(of, _)| *of == line.hatched) {
            Some((_, first)) => *first,
            None => {
                firsts.push((line.hatched, pixels));
                pixels
            }
        };
        let steps = (pixels - first) / step;
        assert!(
            (steps - steps.round()).abs() < 0.01,
            "the lines of the hatching over {under:?} are not {step} pixels apart: one is \
             {} pixels from the first",
            pixels - first
        );
        assert_eq!(
            line.color,
            gui::colors::hatch_on(under),
            "the hatching over {under:?}"
        );
        let apart = retrace::config::contrast(line.color, under);
        assert!(
            apart >= 2.5,
            "hatching in {:?} over {under:?} is only {apart:.2}:1 from it",
            line.color
        );
        if !hatched.contains(&under) {
            hatched.push(under);
        }
    }
    hatched
}

/// The color of a stage, by the stage's key.
fn color_of_stage(key: &str) -> egui::Color32 {
    let at = retrace::detail::STAGES
        .iter()
        .position(|stage| stage.key == key)
        .expect("a stage has the key");
    retrace::config::stage_color(at)
}

/// Hatching says that a state was cancelled, that a run was discarded or that buck2 held a
/// command back. It is easy to tell on whatever it is drawn over: on the blue of the bar of a
/// compiler and on execution's green as on the pale tint of a discarded run. And it is so
/// on any screen: on one that draws a pixel to a point, on a dense one, and in a window that
/// is zoomed, which draws 1.1 pixels to a point.
#[test]
fn hatching_is_easy_to_tell_on_whatever_it_is_drawn_over() {
    use retrace::config;
    let size = egui::vec2(1450.0, 900.0);
    for pixels in [1.0, 1.1, 1.5, 2.0] {
        // A state that was cancelled while the action went on: on the timeline it is
        // hatched over the color of the action's class, and in the chronology over its
        // stage's color.
        let app = select_fixture_action("activity", "fallback (rustc)");
        let action = app.selected.expect("the action is selected");
        let of_class = config::class_color(usize::from(app.tr.acts[action].color));
        assert_eq!(
            of_class,
            config::class_color(0),
            "a compiler makes an object"
        );
        let mut h = harness_on(app, size, pixels);
        assert_eq!(h.ctx.pixels_per_point(), pixels);
        let bar = bar_on_the_timeline(h.state(), action);
        assert_eq!(hatched_and_told(&h, bar), [of_class], "at {pixels}");
        click_disclosure(&mut h, "Chronological activity");
        h.get_by_label("Recorded client-clock activity");
        let chart = chart_of_the_chronology(&h);
        assert_eq!(
            hatched_and_told(&h, chart),
            [color_of_stage("materialize_us")],
            "at {pixels}"
        );

        // A run that buck2 killed and discarded, and the hold after it: on the timeline
        // over a pale tint of the bar's color and over the color of a hold, and in the
        // chronology over execution's green.
        let scratch = tempfile::tempdir().unwrap();
        let log = retrace::ingest::testlog::memory_pressure_log(scratch.path());
        let (mut app, _scratch) = ready_over_the_log(log, scratch);
        let retried = test_named(&app, "alpha_test (test: Alpha.retried)");
        let of_tests = config::class_color(usize::from(app.tr.acts[retried].color));
        let tint = gui::colors::not_at_work(of_tests, config::ui_color(config::UI_STAGE_TAIL));
        app.select(retried);
        let mut h = harness_on(app, size, pixels);
        settle(&mut h);
        let bar = bar_on_the_timeline(h.state(), retried);
        assert_eq!(
            hatched_and_told(&h, bar),
            [tint, color_of_stage("memory_hold_us")],
            "the run that was discarded, and then the hold, at {pixels}"
        );
        click_disclosure(&mut h, "Chronological activity");
        h.get_by_label("Recorded client-clock activity")
            .scroll_to_me();
        h.run();
        let chart = chart_of_the_chronology(&h);
        assert_eq!(
            hatched_and_told(&h, chart),
            [color_of_stage("execute_us")],
            "at {pixels}"
        );
    }
}

/// Nothing of hatching is drawn outside the box that is hatched. A line of it has a width
/// and soft edges, and its ends are on the edges of the box: with a stroke that is near
/// white they would show as dots along the box, on the dark ground of a chronology.
///
/// So in the picture of a chronology with a discarded run, the row of pixels above the
/// hatched run and the row below it are each of one color from end to end, and so are the
/// column to its left and the column to its right.
#[test]
fn hatching_stays_inside_what_is_hatched() {
    if !pictures_are_compared() {
        return;
    }
    for scale in [1.0, 1.5] {
        let scratch = tempfile::tempdir().unwrap();
        let log = retrace::ingest::testlog::memory_pressure_log(scratch.path());
        let (mut app, _scratch) = ready_over_the_log(log, scratch);
        let retried = test_named(&app, "alpha_test (test: Alpha.retried)");
        app.select(retried);
        let mut h = harness_on(app, egui::vec2(1450.0, 900.0), scale);
        settle(&mut h);
        click_disclosure(&mut h, "Chronological activity");
        h.get_by_label("Recorded client-clock activity")
            .scroll_to_me();
        h.run();
        let green = color_of_stage("execute_us");
        // the run is the box that was filled in the green under the hatching
        let run = hatching_within(&h, chart_of_the_chronology(&h))
            .into_iter()
            .find(|line| line.under == green)
            .expect("the discarded run is hatched over the green of execution")
            .over;
        let lines = gui::colors::hatch_on(green);
        assert!(retrace::config::contrast(lines, green) > 3.0);

        let picture = h.render().expect("the scene is drawn");
        let width = picture.width() as usize;
        let pixels = picture.as_raw();
        let at = |x: usize, y: usize| {
            let at = (y * width + x) * 4;
            [pixels[at], pixels[at + 1], pixels[at + 2]]
        };
        // the run in pixels, as the window cuts a clip to whole pixels
        let whole = |points: f32| (points * scale).round() as usize;
        let (left, right) = (whole(run.left()), whole(run.right()));
        let (top, bottom) = (whole(run.top()), whole(run.bottom()));
        assert!(right - left > 40 && bottom - top > 6, "{run:?}");
        // The corners are left out: the neighbours of the run meet there.
        let along = left + 2..right - 2;
        let down = top + 2..bottom - 2;
        let row = |y: usize| along.clone().map(|x| at(x, y)).collect::<Vec<_>>();
        let column = |x: usize| down.clone().map(|y| at(x, y)).collect::<Vec<_>>();
        let of_one_color = |pixels: &[[u8; 3]]| pixels.iter().all(|pixel| *pixel == pixels[0]);
        // The run itself is hatched: the rows and columns just inside it are not of one color.
        for inside in [
            row(top + 1),
            row(bottom - 2),
            column(left + 1),
            column(right - 2),
        ] {
            assert!(!of_one_color(&inside), "at {scale}: {run:?} is not hatched");
        }
        let around = [
            ("the row above", row(top - 1)),
            ("the row below", row(bottom)),
            ("the column to the left of", column(left - 1)),
            ("the column to the right of", column(right)),
        ];
        for (which, outside) in around {
            assert!(
                of_one_color(&outside),
                "at {scale}: {which} the hatched run has pixels of the hatching: {:?}",
                outside
                    .iter()
                    .filter(|pixel| **pixel != outside[0])
                    .take(4)
                    .collect::<Vec<_>>()
            );
        }
    }
}

/// The critical path's window hatches what was not measured in two places: the share of its
/// composition bar that is of steps with no counters, and such a step in the strip of its
/// steps, under a scheme in which the step's own color is a stage's too. Both are hatched
/// over the color of what was not measured, in the stroke for that color.
#[test]
fn the_critical_path_hatches_what_was_not_measured_in_the_stroke_for_its_color() {
    let not_measured = retrace::config::ui_color(retrace::config::UI_UNMEASURED);
    let window = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        h.ctx
            .memory(|memory| {
                memory.area_rect(egui::Id::new(("popup", "Critical path (dependency graph)")))
            })
            .expect("the critical path's window")
    };
    // The smoke fixture with its last action made the longest: the critical path then ends
    // in that action, which has no counters.
    let scratch = tempfile::tempdir().unwrap();
    let trace = std::fs::read_to_string(testdata("smoke-trace.json")).unwrap();
    let brief = r#""name":"w (genrule)","ts":1000450,"dur":300,"#;
    let long = r#""name":"w (genrule)","ts":1000450,"dur":3000,"#;
    assert!(trace.contains(brief));
    let path = scratch.path().join("slow-trace.json");
    std::fs::write(&path, trace.replace(brief, long)).unwrap();
    let over_the_path = || {
        let mut app = ready_over_files(path.to_str().unwrap(), &testdata("smoke-graph.jsonl"));
        let last = *app.cp_list.last().expect("the build has a critical path");
        assert_eq!(app.tr.names[app.tr.acts[last].name as usize], "w (genrule)");
        app.panels.cp = true;
        let mut h = harness(app);
        h.run();
        let bar = h
            .get_by_label("Counter composition of the critical path")
            .rect();
        // the strip of steps is above the bar
        let window = window(&h);
        let strip = egui::Rect::from_min_max(window.min, egui::pos2(window.right(), bar.top()));
        (h, bar, strip)
    };

    let (h, bar, strip) = over_the_path();
    assert_eq!(
        hatched_and_told(&h, bar),
        [not_measured],
        "the share of the composition bar"
    );
    // In the built-in scheme a step with no counters is drawn in the color of its class.
    assert_eq!(hatched_and_told(&h, strip), [], "the strip of steps");

    under_the_second_scheme();
    let (h, bar, strip) = over_the_path();
    assert_eq!(
        hatched_and_told(&h, strip),
        [not_measured],
        "the step with no counters, in the strip of steps"
    );
    assert_eq!(hatched_and_told(&h, bar), [not_measured]);
}

#[test]
fn stage_glossary() {
    let mut app = ready();
    app.panels.glossary = true;
    let mut h = harness(app);
    h.run();
    // Each stage's name is beside a square of its color, and is not written in that color:
    // the check of every picture finds a name in a pale color hard to read in the light look.
    for stage in [0, retrace::detail::STAGE_N - 1] {
        let name = h.get_by_label(retrace::detail::STAGES[stage].label).rect();
        let square = h
            .query_all_by_label("■")
            .map(|square| square.rect())
            .find(|square| (square.center().y - name.center().y).abs() < 4.0)
            .expect("the stage has a square of its color");
        assert!(square.right() <= name.left(), "{square:?} {name:?}");
    }
    assert!(h.state().panels.glossary);
    snapshot(&mut h, "stage_glossary");
    snapshot_in_light(&mut h, "stage_glossary_light");
}

/// The head — time ruler and in-flight strip — is fixed, and the plot below
/// it scrolls under it.
///
/// Pinned because the two used to be painted into the same unclipped
/// painter. A row is only flush with the top of the plot when the scroll
/// offset is a whole number of rows; the rest of the time the topmost row
/// starts above it, and its bar painted straight over the strip. At the tall
/// row heights this scene uses, that hid the strip completely.
#[test]
fn scrolled_lanes_stay_under_the_head() {
    let mut app = ready();
    // A short window and the tallest rows the app allows, so the fixture's
    // five lanes overflow the plot with room to scroll. At 1.7 rows down,
    // the topmost row starts 33.6 points above the plot -- more than the
    // 30-point strip is tall, so an unclipped bar covers it outright.
    app.row_h = gui::canvas::ROW_H_MAX;
    app.scroll = app.row_h * 1.7;
    let mut h = harness_sized(app, egui::vec2(1000.0, 230.0));
    h.run();
    let app = h.state();
    let intended_scroll = app.row_h * 1.7;
    assert!(app.tr.lanes.len() as f32 * app.row_h - app.canvas_h >= intended_scroll);
    assert!((app.scroll - intended_scroll).abs() < 0.01);
    // The pixel baseline verifies that the overflowing bars are clipped.
    snapshot(&mut h, "scrolled_head");
}

#[test]
fn longest_actions_show_the_data_each_action_moved() {
    let mut h = harness(ready());
    h.query_all_by_role_and_label(egui::accesskit::Role::Button, "Analysis")
        .into_iter()
        .min_by(|a, b| a.rect().center().y.total_cmp(&b.rect().center().y))
        .expect("the Analysis menu")
        .click();
    h.run();
    click_button(&mut h, "What took longest");
    h.get_by_label_contains("Inputs");
    h.get_by_label_contains("Outputs");
    // `y (rustc emit)` recorded 5,000,000 bytes of inputs and ran locally, so it shows its
    // logical input size and no RE transfer.
    h.get_by_label("4.8 MiB");
}

/// Runs frames until the window stops asking for more. While a worker thread is still reading
/// for it, a screen asks again every frame, which `Harness::run` gives up on after a few.
fn settle<State>(h: &mut egui_kittest::Harness<'_, State>) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while h.try_run().is_err() {
        assert!(
            Instant::now() < deadline,
            "the window never stopped asking for another frame"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// What the empty window's harness holds: the chooser, the checkout it lists, why the window is
/// empty, and the last thing it asked to open.
struct EmptyWindow {
    chooser: gui::open::Chooser,
    root: PathBuf,
    notice: Option<gui::open::Notice>,
    req: Option<gui::open::Request>,
}

/// The moment the chooser's tests take it to be: 18:00 on 2026-11-21, UTC. The table names
/// days and tells times of day, so a picture of it would otherwise depend on when and where the
/// test ran.
fn demo_now() -> std::time::SystemTime {
    std::time::UNIX_EPOCH + Duration::from_secs(1_795_284_000)
}

/// The empty window over the checkout at `root`, 1100 by 400.
fn empty_window_harness(
    root: PathBuf,
    notice: Option<gui::open::Notice>,
) -> egui_kittest::Harness<'static, EmptyWindow> {
    empty_window_harness_with(gui::open::Chooser::at_utc(demo_now()), root, notice)
}

/// The empty window with `chooser` in it, over the checkout at `root`, 1100 by 400.
fn empty_window_harness_with(
    chooser: gui::open::Chooser,
    root: PathBuf,
    notice: Option<gui::open::Notice>,
) -> egui_kittest::Harness<'static, EmptyWindow> {
    empty_window_harness_sized(chooser, root, notice, egui::vec2(1100.0, 400.0))
}

/// The empty window with `chooser` in it, over the checkout at `root`, as large as `size`.
fn empty_window_harness_sized(
    chooser: gui::open::Chooser,
    root: PathBuf,
    notice: Option<gui::open::Notice>,
    size: egui::Vec2,
) -> egui_kittest::Harness<'static, EmptyWindow> {
    let state = EmptyWindow {
        chooser,
        root,
        notice,
        req: None,
    };
    let h = egui_kittest::Harness::builder()
        .with_size(size)
        .with_options(snapshot_options())
        .build_ui_state(
            |ui, w: &mut EmptyWindow| {
                let req = gui::open::empty_screen(&mut w.chooser, w.notice.as_ref(), &w.root, ui);
                if req.is_some() {
                    w.req = req;
                }
            },
            state,
        );
    gui::set_up(&h.ctx);
    h
}

/// What a made-up record of commands answers: two of the asker's own commands, on other
/// machines, or for a search one command of someone else's.
fn made_up_record(query: &retrace::remote::Query, _: &AtomicBool) -> retrace::remote::Answer {
    use retrace::types::Outcome;
    let command = |id: &str, user: &str, host: &str, minutes_ago: u64, outcome: Outcome| {
        retrace::remote::Command {
            id: id.to_owned(),
            command: "build".to_owned(),
            args: ["build", "@fbcode//mode/opt", "fbcode//elsewhere:target"]
                .map(str::to_owned)
                .to_vec(),
            started: Some(demo_now() - Duration::from_secs(60 * minutes_ago)),
            took: Some(Duration::from_secs(95)),
            outcome,
            host: host.to_owned(),
            checkout: "/data/checkout".to_owned(),
            user: user.to_owned(),
            log_bytes: 3 * 1024 * 1024,
        }
    };
    let commands = if query.text.is_empty() {
        vec![
            command(
                "1a2b3c4d-0000-4000-8000-000000000001",
                "me",
                "devvm7.example.com",
                30,
                Outcome::Success,
            ),
            command(
                "1a2b3c4d-0000-4000-8000-000000000002",
                "me",
                "laptop.example.com",
                300,
                Outcome::Failed,
            ),
        ]
    } else {
        vec![command(
            SOMEONES,
            "someone",
            "devvm9.example.com",
            45,
            Outcome::Success,
        )]
    };
    Ok(commands.into())
}

/// The Command ID of the command that a search of the made-up record finds.
const SOMEONES: &str = "9f8e7d6c-0000-4000-8000-000000000003";

/// Where there is a record of commands to ask, the list also has the commands the same person
/// ran elsewhere, on any machine, and Enter in the box searches everyone's for its text. Such a
/// command opens by its Command ID: it has no log on this machine.
#[test]
fn the_empty_window_lists_commands_from_other_machines_and_enter_searches_everyones() {
    let checkout = DemoCheckout::new();
    let chooser = gui::open::Chooser::at_utc(demo_now()).asking(made_up_record);
    let mut h = empty_window_harness_with(chooser, checkout.root.clone(), None);
    settle(&mut h);
    h.get_by_label(DEMO_BUILD);
    h.get_by_label_contains("devvm7: /data/checkout");
    h.get_by_label_contains("laptop: /data/checkout");
    h.get_by_label(
        "your invocations of the last 7 days, on every machine \u{00b7} type to narrow the list, \
         Enter to search everyone's invocations",
    );
    assert!(
        h.query_by_label("Search everyone's invocations").is_none()
            && h.query_by_label("Recent commands").is_none(),
        "the box searches, and the list says what it shows: neither has a button or a heading"
    );
    snapshot(&mut h, "empty_window_commands_from_elsewhere");

    let input = h.get_by_role(egui::accesskit::Role::TextInput);
    input.focus();
    input.type_text("elsewhere");
    settle(&mut h);
    assert!(
        h.query_by_label_contains(", someone, ").is_none(),
        "nobody else's commands are listed until they are searched for"
    );
    h.get_by_label(
        "your invocations that have this text \u{00b7} Enter searches everyone's invocations",
    );
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    h.get_by_label("1 of everyone's invocations of the last 7 days");
    h.get_by_label_contains("devvm9: /data/checkout");
    h.get_by_label_contains(", someone, build, ").click();
    settle(&mut h);
    match h.state_mut().req.take() {
        Some(gui::open::Request::Ingest(retrace::ingest::Source::TraceId(id), _)) => {
            assert_eq!(id, SOMEONES);
        }
        _ => panic!("a command from elsewhere should open by its Command ID"),
    }
}

/// How often the record that fails at first was searched.
static SEARCHES_OF_THE_RECORD_THAT_FAILS_AT_FIRST: AtomicU64 = AtomicU64::new(0);

/// A record of commands whose first search fails, and whose later ones find nothing.
fn record_that_fails_at_first(
    query: &retrace::remote::Query,
    _: &AtomicBool,
) -> retrace::remote::Answer {
    if !query.text.is_empty()
        && SEARCHES_OF_THE_RECORD_THAT_FAILS_AT_FIRST.fetch_add(1, Ordering::SeqCst) == 0
    {
        return Err(std::io::Error::other("no answer in 45 seconds").into());
    }
    Ok(retrace::remote::Found::default())
}

/// A search that failed is asked again by Enter, with the same text. A search that found
/// nothing says how a person is found, and Enter does not ask again for what the list shows.
#[test]
fn a_search_that_failed_can_be_asked_again() {
    let checkout = DemoCheckout::new();
    let chooser = gui::open::Chooser::at_utc(demo_now()).asking(record_that_fails_at_first);
    let mut h = empty_window_harness_with(chooser, checkout.root.clone(), None);
    settle(&mut h);
    let input = h.get_by_role(egui::accesskit::Role::TextInput);
    input.focus();
    input.type_text("some person");
    settle(&mut h);
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    h.get_by_label("the search failed: no answer in 45 seconds \u{00b7} Enter asks again");

    // the box still has the keyboard: whoever searches goes on typing, or presses Enter again
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    h.get_by_label(
        "nothing found in everyone's invocations of the last 7 days: a person is found by login \
         name, or by first and last name",
    );

    h.key_press(egui::Key::Enter);
    settle(&mut h);
    assert_eq!(
        SEARCHES_OF_THE_RECORD_THAT_FAILS_AT_FIRST.load(Ordering::SeqCst),
        2,
        "the record was asked once for each search, and not for what the list already shows"
    );
    assert!(h.state().req.is_none(), "there is no command to open");
}

/// Where there is a record of commands to ask, Enter still opens what the text names outright:
/// a Command ID is not searched for.
#[test]
fn where_there_is_a_record_enter_still_opens_the_command_id_in_the_box() {
    let checkout = DemoCheckout::new();
    let chooser = gui::open::Chooser::at_utc(demo_now()).asking(made_up_record);
    let mut h = empty_window_harness_with(chooser, checkout.root.clone(), None);
    settle(&mut h);
    let id = "3d4e5f60-7182-493a-a4b5-c6d7e8f9012a";
    let input = h.get_by_role(egui::accesskit::Role::TextInput);
    input.focus();
    input.type_text(id);
    settle(&mut h);
    h.get_by_label("your invocations that have this text \u{00b7} Enter opens it");
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    assert!(
        matches!(
            h.state_mut().req.take(),
            Some(gui::open::Request::Ingest(retrace::ingest::Source::TraceId(typed), _)) if typed == id
        ),
        "Enter should open the Command ID in the box"
    );
}

/// Where there is a record of commands to ask, Enter searches everyone's commands for the text
/// even when the text leaves one of the listed commands. The Open button takes that one.
#[test]
fn enter_searches_everyones_commands_even_when_the_text_leaves_one_listed() {
    let checkout = DemoCheckout::new();
    let chooser = gui::open::Chooser::at_utc(demo_now()).asking(made_up_record);
    let mut h = empty_window_harness_with(chooser, checkout.root.clone(), None);
    settle(&mut h);
    let input = h.get_by_role(egui::accesskit::Role::TextInput);
    input.focus();
    input.type_text("LIB-unit");
    settle(&mut h);
    h.get_by_label(DEMO_TEST);
    assert!(
        !h.get_by_role_and_label(egui::accesskit::Role::Button, "Open")
            .accesskit_node()
            .is_disabled(),
        "the Open button takes the one command the text leaves"
    );
    h.get_by_label(
        "your invocations that have this text \u{00b7} Enter searches everyone's invocations",
    );
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    assert!(
        h.state().req.is_none(),
        "Enter searched everyone's invocations, and opened nothing"
    );
    h.get_by_label("1 of everyone's invocations of the last 7 days");
    h.get_by_label(DEMO_TEST);
    h.get_by_label_contains(", someone, build, ");
}

/// What a record that knows people by name answers a search: one command, of the person that
/// the words of the search name.
fn record_that_knows_a_name(
    query: &retrace::remote::Query,
    unwanted: &AtomicBool,
) -> retrace::remote::Answer {
    if query.text.is_empty() {
        return Ok(retrace::remote::Found::default());
    }
    let mut found = made_up_record(query, unwanted)?;
    for command in &mut found.commands {
        command.user = "pexample".to_owned();
    }
    found.named = vec![retrace::remote::Named {
        words: query.text.clone(),
        people: vec![retrace::remote::Person {
            login: "pexample".to_owned(),
            name: "Pat Example".to_owned(),
        }],
    }];
    Ok(found)
}

/// A search by a person's name lists what that person ran, and says who the words were read
/// as. In a window too narrow for all the list says to fit on one line, it goes on below.
/// Once the list shows what the text finds, Enter opens the one command left.
#[test]
fn a_search_by_a_persons_name_says_who_the_words_were_read_as() {
    let checkout = DemoCheckout::new();
    let chooser = gui::open::Chooser::at_utc(demo_now()).asking(record_that_knows_a_name);
    // wide enough for the box and its buttons, and not for all the list says on one line
    let size = egui::vec2(700.0, 400.0);
    let mut h = empty_window_harness_sized(chooser, checkout.root.clone(), None, size);
    // a blinking caret in the box would be in the picture on some runs and not on others
    h.ctx
        .all_styles_mut(|style| style.visuals.text_cursor.blink = false);
    settle(&mut h);
    let input = h.get_by_role(egui::accesskit::Role::TextInput);
    input.focus();
    input.type_text("pat example");
    settle(&mut h);
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    let said = h
        .get_by_label(
            "1 of everyone's invocations of the last 7 days; \"pat example\" was read as Pat \
             Example (pexample) \u{00b7} Enter opens it",
        )
        .rect();
    assert!(
        said.max.x <= size.x,
        "all that the list says should be inside the window: {said:?}"
    );
    h.get_by_label_contains(", pexample, build, ");
    snapshot(&mut h, "empty_window_search_by_name");

    // The list shows what the text finds, and one command is left: Enter opens it.
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    match h.state_mut().req.take() {
        Some(gui::open::Request::Ingest(retrace::ingest::Source::TraceId(id), _)) => {
            assert_eq!(id, SOMEONES);
        }
        _ => panic!("Enter should open the one command the search left, by its Command ID"),
    }
}

/// The window with no command in it has the Help menu too, without what explains an open
/// command's window.
#[test]
fn the_window_with_no_command_has_the_help_menu() {
    let checkout = DemoCheckout::new();
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    click_button(&mut h, "Help");
    h.get_by_label("Getting started");
    assert!(h.query_by_label("Stage glossary").is_none());
    assert!(
        h.query_by_label("Parts of the window, and keys ?")
            .is_none()
    );
    click(&mut h, "About retrace");
    assert_eq!(gui::help_menu::showing(&h.ctx), Some("About retrace"));
    h.get_by_label("Settings file");

    h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Escape);
    h.run();
    assert_eq!(
        gui::help_menu::showing(&h.ctx),
        None,
        "⇧Esc should close it"
    );
}

/// A checkout with two commands in its log directory, for the chooser to list. Removed when
/// dropped.
struct DemoCheckout {
    root: PathBuf,
    logs: PathBuf,
    /// `buck2 build --show-output @fbcode//mode/opt fbcode//demo:lib`, started in `fbcode` the
    /// evening before [`demo_now`]. It failed after 12 minutes and left a 5 MiB log. The chooser
    /// calls it [`DEMO_BUILD`].
    build: PathBuf,
    /// `buck2 test fbcode//demo:lib-unittest -- --regex smoke`, started in the checkout's root
    /// six minutes before [`demo_now`]. It passed after 45 seconds and left a 300 KiB log. The
    /// chooser calls it [`DEMO_TEST`].
    test: PathBuf,
    /// Removes the checkout when this is dropped.
    _scratch: tempfile::TempDir,
}

const DEMO_BUILD: &str = "Yesterday 9:18 PM, me, build, Failed, 12 minutes, 8f1c0e2a\u{2026}, \
                          fbcode//demo:lib, opt, 5.0 MiB, fbcode";
const DEMO_TEST: &str = "6 min ago, me, test, Success, 45 s, 9a2d1f3b\u{2026}, \
                         fbcode//demo:lib-unittest, 300.0 KiB, checkout root";

impl DemoCheckout {
    /// A checkout whose logs say that `me` ran their commands.
    fn new() -> Self {
        Self::run_by(Some("me"))
    }

    /// A checkout whose logs say that `user` ran their commands, or do not say who did.
    fn run_by(user: Option<&str>) -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().to_path_buf();
        let logs = root.join("buck-out/v2/log");
        std::fs::create_dir_all(&logs).unwrap();
        retrace::ingest::testlog::checkout(&root);
        let build =
            logs.join("20261120-090000_build_8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83_events.pb");
        let test = logs.join("20261120-100000_test_9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94_events.pb");
        // Fixed sizes, and times fixed against `demo_now`, so the listing draws the same text
        // on every run.
        let build_args = [
            "buck2",
            "build",
            "--show-output",
            "@fbcode//mode/opt",
            "fbcode//demo:lib",
        ];
        let test_args = [
            "buck2",
            "test",
            "fbcode//demo:lib-unittest",
            "--",
            "--regex",
            "smoke",
        ];
        for (log, args, started_in, succeeded, bytes, age, took) in [
            (
                &build,
                build_args.as_slice(),
                root.join("fbcode"),
                false,
                5 << 20,
                Duration::from_secs(20 * 3600 + 30 * 60),
                Duration::from_secs(12 * 60),
            ),
            (
                &test,
                test_args.as_slice(),
                root.clone(),
                true,
                300 << 10,
                Duration::from_secs(5 * 60 + 30),
                Duration::from_secs(45),
            ),
        ] {
            let ended = demo_now() - age;
            retrace::ingest::testlog::finished_log(
                log,
                retrace::ingest::testlog::RUN_ID,
                &retrace::ingest::testlog::Start {
                    args,
                    working_dir: &started_in.to_string_lossy(),
                    at: ended - took,
                    user,
                },
                &retrace::ingest::testlog::End { succeeded, bytes },
            );
            let file = std::fs::OpenOptions::new().write(true).open(log).unwrap();
            file.set_modified(ended).unwrap();
        }
        Self {
            root,
            logs,
            build,
            test,
            _scratch: scratch,
        }
    }

    /// Writes an empty log for `command`, as a command run after the listing was read would.
    fn run_later(&self, command: &str, uuid: &str) {
        let name = format!("20261120-110000_{command}_{uuid}_events.pb.zst");
        std::fs::write(self.logs.join(name), b"").unwrap();
    }
}

/// What opens the file dialog is called, on the start page and in the popup over a command.
const FILE_DIALOG: &str = "Local log or trace file\u{2026}";

thread_local! {
    /// The file dialogs that a test on this thread had shown: where each was to start, and
    /// what keeps it up.
    static DIALOGS_SHOWN: std::cell::RefCell<
        Vec<(Option<PathBuf>, std::sync::mpsc::Sender<Option<PathBuf>>)>,
    > = const { std::cell::RefCell::new(Vec::new()) };
}

/// A file dialog for a test: nothing is shown, and it stays up.
fn no_dialog(start: Option<PathBuf>) -> gui::open::Dialog {
    let (up, dialog) = std::sync::mpsc::channel();
    DIALOGS_SHOWN.with(|shown| shown.borrow_mut().push((start, up)));
    dialog
}

/// Where the file dialogs that this test had shown were to start.
fn dialogs_started_in() -> Vec<Option<PathBuf>> {
    DIALOGS_SHOWN.with(|shown| {
        shown
            .borrow()
            .iter()
            .map(|(start, _)| start.clone())
            .collect()
    })
}

/// The file dialog starts among the event logs of the checkout, where the newest log is the
/// last file it lists: from the start page's tile, and from the button beside the box of the
/// list over a command.
#[test]
fn the_file_dialog_starts_among_the_logs_of_the_checkout() {
    use egui::accesskit::Role;

    let checkout = DemoCheckout::new();
    let logs = checkout.root.join("buck-out/v2/log");
    let chooser = gui::open::Chooser::at_utc(demo_now()).showing(no_dialog);
    let mut h = empty_window_harness_with(chooser, checkout.root.clone(), None);
    settle(&mut h);
    h.get_by_role_and_label(Role::Button, FILE_DIALOG).click();
    // While a dialog is up the window asks for another frame every tenth of a second, so it
    // is stepped: it does not settle.
    h.run_steps(4);
    assert_eq!(dialogs_started_in(), [Some(logs.clone())]);
    drop(h);

    let mut h = commands_popup_harness(&checkout);
    h.state_mut().open.chooser = Some(gui::open::Chooser::at_utc(demo_now()).showing(no_dialog));
    settle(&mut h);
    h.get_by_role_and_label(Role::Button, FILE_DIALOG).click();
    h.run_steps(4);
    assert_eq!(dialogs_started_in(), [Some(logs.clone()), Some(logs)]);
}

/// The Open menu has the list of invocations and the local cache. What opens a file is in
/// the list's window, and nothing reads the command on screen again.
#[test]
fn the_open_menu_has_the_list_of_invocations_and_the_cache() {
    let mut h = harness(ready());
    click_button(&mut h, "Open");
    h.get_by_label("Buck2 invocations\u{2026}");
    h.get_by_label("Local cache\u{2026}");
    for gone in ["trace file", "Newest local", "Reload"] {
        assert!(h.query_by_label_contains(gone).is_none(), "{gone}");
    }
    snapshot(&mut h, "open_menu");
}

/// The window with no command in it starts with what there is to do: a tile for each way to
/// open a command, above the list of them.
#[test]
fn the_start_page_has_a_tile_for_each_way_to_open_a_command() {
    use egui::accesskit::Role;

    let checkout = DemoCheckout::new();
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    h.get_by_label("Start");
    assert!(
        h.query_by_label_contains("tile").is_none(),
        "nothing on the page is called a tile, so its words do not speak of one"
    );

    // The first tile says which command it opens: the newest one listed.
    let latest = h.get_by_role_and_label(Role::Button, "Latest invocation");
    assert_eq!(
        latest.value().as_deref(),
        Some("6 min ago \u{00b7} test fbcode//demo:lib-unittest")
    );
    // a command run since the list was read: it is listed once something is opened
    checkout.run_later("audit", "1b2c3d4e-5f60-4718-8293-a4b5c6d7e8f9");
    latest.click();
    settle(&mut h);
    match h.state_mut().req.take() {
        Some(gui::open::Request::Ingest(retrace::ingest::Source::Path(path), root)) => {
            assert_eq!(path, checkout.test, "the command the tile named");
            assert_eq!(root, checkout.root);
        }
        _ => panic!("the tile did not open the newest command's log"),
    }
    // as after any Open, the list is read again for whoever comes back to it
    h.get_by_label_contains("audit, ");

    // The second puts the keyboard in the box, where a Command ID is pasted.
    assert!(!h.get_by_role(Role::TextInput).is_focused());
    click_button_and_settle(&mut h, "Invocation by its ID");
    assert!(h.get_by_role(Role::TextInput).is_focused());

    // The third opens the file dialog. The page has the one button for it: the row of the box
    // has none of its own.
    assert_eq!(
        h.query_all_by_role_and_label(Role::Button, FILE_DIALOG)
            .count(),
        1
    );

    // The last opens the page of the Help window that a newcomer starts with.
    assert_eq!(gui::help_menu::showing(&h.ctx), None);
    click_button_and_settle(&mut h, "New to retrace?");
    assert_eq!(gui::help_menu::showing(&h.ctx), Some("Getting started"));
}

/// One file dialog at a time: the start page's tile waits for the one that is up. An event log
/// picked in it is opened as a log, and not taken for a trace.
#[test]
fn the_start_pages_file_tile_waits_for_the_dialog_and_opens_the_log_picked_in_it() {
    use egui::accesskit::Role;

    let checkout = DemoCheckout::new();
    let (dialog, picking) = std::sync::mpsc::channel();
    let chooser = gui::open::Chooser::at_utc(demo_now()).with_dialog_up(picking);
    let mut h = empty_window_harness_with(chooser, checkout.root.clone(), None);
    let waits = |h: &egui_kittest::Harness<'_, EmptyWindow>| {
        h.get_by_role_and_label(Role::Button, FILE_DIALOG)
            .accesskit_node()
            .is_disabled()
    };
    // While a dialog is up the window asks for another frame every tenth of a second, so it
    // is stepped: it does not settle.
    h.run_steps(4);
    assert!(waits(&h));
    // It says why to whoever rests the pointer on it.
    h.get_by_role_and_label(Role::Button, FILE_DIALOG).hover();
    h.run_steps(10);
    h.get_by_label("a file dialog is already open");
    h.event(egui::Event::PointerGone);

    dialog.send(Some(checkout.build.clone())).unwrap();
    settle(&mut h);
    match h.state_mut().req.take() {
        Some(gui::open::Request::Ingest(retrace::ingest::Source::Path(path), root)) => {
            assert_eq!(path, checkout.build);
            assert_eq!(root, checkout.root);
        }
        _ => panic!("an event log picked in the dialog was not opened as a log"),
    }
    assert!(!waits(&h));
}

/// A dialog that the list over a command put up stays up once the list is closed. An event
/// log picked in it then is opened as a log.
#[test]
fn a_log_picked_in_a_dialog_that_outlived_its_list_opens_as_a_log() {
    let checkout = DemoCheckout::new();
    let mut h = harness(ready());
    let (dialog, picking) = std::sync::mpsc::channel();
    h.state_mut().open.picking = Some(picking);
    dialog.send(Some(checkout.build.clone())).unwrap();
    h.run();
    match &h.state().open.req {
        Some(gui::open::Request::Ingest(retrace::ingest::Source::Path(path), _)) => {
            assert_eq!(*path, checkout.build);
        }
        _ => panic!("an event log picked in the dialog was not opened as a log"),
    }
}

/// With no command to offer, the first tile says so and cannot be pressed.
#[test]
fn the_start_page_says_when_there_is_no_command_to_open_yet() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("buck-out/v2/log")).unwrap();
    retrace::ingest::testlog::checkout(root.path());
    let mut h = empty_window_harness(root.path().to_path_buf(), None);
    settle(&mut h);
    let latest = h.get_by_role_and_label(egui::accesskit::Role::Button, "Latest invocation");
    assert!(latest.accesskit_node().is_disabled());
    assert_eq!(latest.value().as_deref(), Some("none listed yet"));
    drop(h);

    // Outside a checkout no command will be listed, however long the window is open.
    std::fs::remove_file(root.path().join(".buckconfig")).unwrap();
    let mut h = empty_window_harness(root.path().to_path_buf(), None);
    settle(&mut h);
    let latest = h.get_by_role_and_label(egui::accesskit::Role::Button, "Latest invocation");
    assert!(latest.accesskit_node().is_disabled());
    assert_eq!(
        latest.value().as_deref(),
        Some("no Buck checkout here to list the invocations of")
    );
    drop(h);
}

/// A dialog that is cancelled opens nothing, and the start page's tile for it is free again in
/// the very frame the dialog is done: with nothing else going on, no later frame is drawn.
#[test]
fn the_start_pages_file_tile_is_free_again_in_the_frame_its_dialog_is_cancelled() {
    use egui::accesskit::Role;

    let checkout = DemoCheckout::new();
    let (dialog, picking) = std::sync::mpsc::channel();
    let chooser = gui::open::Chooser::at_utc(demo_now()).with_dialog_up(picking);
    let mut h = empty_window_harness_with(chooser, checkout.root.clone(), None);
    let waits = |h: &egui_kittest::Harness<'_, EmptyWindow>| {
        h.get_by_role_and_label(Role::Button, FILE_DIALOG)
            .accesskit_node()
            .is_disabled()
    };
    h.run_steps(4);
    assert!(waits(&h));

    dialog.send(None).unwrap();
    h.step();
    assert!(!waits(&h), "free in the frame that took the cancel in");
    settle(&mut h);
    assert!(h.state().req.is_none(), "nothing was picked");
    assert!(!waits(&h));
}

/// A file picked on the start page that is neither an event log nor a trace is not opened: the
/// page says so in a sentence, under the box.
#[test]
fn the_start_page_says_when_a_picked_file_is_neither_a_log_nor_a_trace() {
    let checkout = DemoCheckout::new();
    let notes = checkout.root.join("notes.txt");
    std::fs::write(&notes, "a list of things to do\n").unwrap();
    let (dialog, picking) = std::sync::mpsc::channel();
    let chooser = gui::open::Chooser::at_utc(demo_now()).with_dialog_up(picking);
    let mut h = empty_window_harness_with(chooser, checkout.root.clone(), None);
    h.run_steps(4);
    dialog.send(Some(notes)).unwrap();
    settle(&mut h);
    assert!(h.state().req.is_none(), "there is nothing in it to open");
    h.get_by_label("notes.txt is neither an event log nor a retrace trace.");
    snapshot(&mut h, "empty_window_file_not_opened");
}

/// Picked in a dialog that outlived the list it was opened from, such a file gets the same
/// sentence, in the window that says why an Open did not happen.
#[test]
fn a_file_that_is_neither_a_log_nor_a_trace_is_not_opened_over_a_command() {
    let checkout = DemoCheckout::new();
    let notes = checkout.root.join("notes.txt");
    std::fs::write(&notes, "a list of things to do\n").unwrap();
    let mut h = harness(ready());
    let (dialog, picking) = std::sync::mpsc::channel();
    h.state_mut().open.picking = Some(picking);
    dialog.send(Some(notes)).unwrap();
    h.run();
    assert!(h.state().open.req.is_none(), "nothing is loaded");
    h.get_by_label("notes.txt is neither an event log nor a retrace trace.");
    h.get_by_label("The command already open is untouched.");
}

/// Whether the record that answers late may answer.
static THE_LATE_RECORD_MAY_ANSWER: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());

/// A record of commands that answers only once it may: with one command of the asker's own,
/// run on another machine a minute before [`demo_now`].
fn record_that_answers_late(
    query: &retrace::remote::Query,
    unwanted: &AtomicBool,
) -> retrace::remote::Answer {
    let (may, told) = &THE_LATE_RECORD_MAY_ANSWER;
    let mut may = may.lock().unwrap();
    while !*may {
        may = told.wait(may).unwrap();
    }
    drop(may);
    let mut found = made_up_record(query, unwanted)?;
    found.commands.truncate(1);
    for command in &mut found.commands {
        command.started = Some(demo_now() - Duration::from_secs(60));
    }
    Ok(found)
}

/// A press on the tile for the latest command opens the command the tile showed when it was
/// pressed, and not one that became the newest in what was read after the tile was drawn.
#[test]
fn a_press_on_the_latest_command_opens_the_one_its_tile_showed() {
    use egui::accesskit::Role;

    let checkout = DemoCheckout::new();
    let chooser = gui::open::Chooser::at_utc(demo_now()).asking(record_that_answers_late);
    let mut h = empty_window_harness_with(chooser, checkout.root.clone(), None);
    let tile_says = |h: &egui_kittest::Harness<'_, EmptyWindow>| {
        h.get_by_role_and_label(Role::Button, "Latest invocation")
            .value()
            .unwrap_or_default()
    };
    // Draws frames until `done`: the window does not settle while it waits for the record.
    let draw_until =
        |h: &mut egui_kittest::Harness<'_, EmptyWindow>,
         done: &dyn Fn(&egui_kittest::Harness<'_, EmptyWindow>) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                h.step();
                if done(h) {
                    return;
                }
                assert!(Instant::now() < deadline, "the window never got there");
            }
        };
    let local = "6 min ago \u{00b7} test fbcode//demo:lib-unittest";
    draw_until(&mut h, &|h| tile_says(h) == local);

    // The record answers. The frame that takes its answer in had drawn the tile before that.
    let (may, told) = &THE_LATE_RECORD_MAY_ANSWER;
    *may.lock().unwrap() = true;
    told.notify_all();
    draw_until(&mut h, &|h| {
        h.query_by_label_contains("your invocations of the last 7 days")
            .is_some()
    });
    assert_eq!(tile_says(&h), local);

    // The press comes in the next frame, where the newest command is the record's. It is
    // one event, so that it takes one frame: a pointer's press is three.
    h.get_by_role_and_label(Role::Button, "Latest invocation")
        .click_accesskit();
    h.step();
    match h.state_mut().req.take() {
        Some(gui::open::Request::Ingest(retrace::ingest::Source::Path(path), _)) => {
            assert_eq!(path, checkout.test, "the command the tile showed");
        }
        Some(other) => panic!("the press opened {}", other.label()),
        None => panic!("the press opened nothing"),
    }
    // The list was read again for the Open, and the tile now has the record's command: it
    // says which machine that ran on.
    draw_until(&mut h, &|h| tile_says(h).contains(" on devvm7 "));
    assert_eq!(
        tile_says(&h),
        "1 min ago on devvm7 \u{00b7} build fbcode//elsewhere:target"
    );
}

/// The names of the start page's four tiles, in the order they are drawn.
const TILES: [&str; 4] = [
    "Latest invocation",
    "Invocation by its ID",
    FILE_DIALOG,
    "New to retrace?",
];

/// Four tiles that share a row stay in one row, whatever fraction of a point is left over:
/// their widths and the gaps between them never add up to more than the row.
#[test]
fn four_tiles_that_fill_their_row_stay_in_one_row() {
    use egui::accesskit::Role;

    let checkout = DemoCheckout::new();
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    let mut wrapped = Vec::new();
    // every tenth of a point, from the narrowest window that has four tiles across
    for tenths in 7820..=8400_u16 {
        let width = f32::from(tenths) / 10.0;
        h.set_size(egui::vec2(width, 400.0));
        h.run();
        let tops: Vec<f32> = TILES
            .iter()
            .map(|name| h.get_by_role_and_label(Role::Button, name).rect().top())
            .collect();
        if tops.iter().any(|top| *top != tops[0]) {
            wrapped.push(width);
        }
    }
    assert!(wrapped.is_empty(), "not in one row at {wrapped:?}");
}

/// What a tile has no room for in its two lines is said in full to whoever rests the pointer
/// on the tile. A tile that shows all its words says nothing more.
#[test]
fn a_tile_says_the_words_it_cut_off_under_the_pointer() {
    use egui::accesskit::Role;

    let whole = "Getting started: how to open an invocation and read the window";
    let checkout = DemoCheckout::new();
    let hovered = |width: f32| {
        let size = egui::vec2(width, 400.0);
        let chooser = gui::open::Chooser::at_utc(demo_now());
        let mut h = empty_window_harness_sized(chooser, checkout.root.clone(), None, size);
        settle(&mut h);
        h.get_by_role_and_label(Role::Button, "New to retrace?")
            .hover();
        h.run_steps(10);
        h.query_by_label(whole).is_some()
    };
    assert!(
        hovered(782.0),
        "four narrow tiles across: the words are cut"
    );
    assert!(!hovered(1100.0), "all the words are on the tile");
}

/// A bare `retrace` at a terminal opens on this window. Each recent command is a row of the
/// table: when it started, its subcommand, how it ended, its Command ID, mode and target, how
/// long it took, the size of its log and where it was started, without its options.
/// Clicking a row opens that command's log, and a Command ID typed into the box opens that build.
/// The list picks up logs written while it was on screen on Refresh, and after an Open.
#[test]
fn the_empty_window_opens_a_recent_command_or_a_typed_one() {
    let checkout = DemoCheckout::new();
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    assert!(h.state().req.is_none(), "drawing the window opens nothing");
    h.get_by_label(DEMO_TEST);
    h.get_by_label(DEMO_BUILD);
    assert!(
        h.get_by_role_and_label(egui::accesskit::Role::Button, "Open")
            .accesskit_node()
            .is_disabled(),
        "with nothing typed there is nothing for Open to open"
    );
    // With no record of commands to ask, the list says whose commands it shows, and nothing
    // of a search.
    h.get_by_label("invocations run in this checkout");
    assert!(
        h.query_by_label_contains("everyone's").is_none(),
        "there is no record of commands to search here"
    );
    snapshot(&mut h, "empty_window");

    // Resting the pointer on a row pops nothing up. A pop-up here would name the log's file,
    // which nothing else on screen does.
    let on_a_row = h
        .get_by_label_contains("fbcode//demo:lib-unittest")
        .rect()
        .center();
    h.event(egui::Event::PointerMoved(on_a_row));
    // a tooltip would come up a few frames after the pointer stops
    h.run_steps(10);
    assert!(
        h.query_by_label_contains("_events.pb").is_none(),
        "a row of the list should have no hover text"
    );
    h.event(egui::Event::PointerGone);
    settle(&mut h);

    checkout.run_later("audit", "1b2c3d4e-5f60-4718-8293-a4b5c6d7e8f9");
    settle(&mut h);
    assert!(
        h.query_by_label_contains("audit, ").is_none(),
        "the listing is not re-read every frame"
    );
    click_button_and_settle(&mut h, "Refresh");
    // an empty file has no header to read, so it keeps the name its file gives it
    h.get_by_label_contains("audit, ");

    checkout.run_later("query", "2c3d4e5f-6071-4829-93a4-b5c6d7e8f901");
    settle(&mut h);
    assert!(h.query_by_label_contains("query, ").is_none());
    click_and_settle(&mut h, DEMO_BUILD);
    match h.state_mut().req.take() {
        Some(gui::open::Request::Ingest(retrace::ingest::Source::Path(path), root)) => {
            assert_eq!(path, checkout.build);
            assert_eq!(root, checkout.root);
        }
        _ => panic!("clicking a recent command did not open its log"),
    }
    h.get_by_label_contains("query, ");

    let id = "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83";
    let input = h.get_by_role(egui::accesskit::Role::TextInput);
    input.focus();
    input.type_text(id);
    settle(&mut h);
    click_button_and_settle(&mut h, "Open");
    match h.state_mut().req.take() {
        Some(gui::open::Request::Ingest(retrace::ingest::Source::TraceId(typed), _)) => {
            assert_eq!(typed, id);
        }
        _ => panic!("a typed Command ID did not open that build"),
    }
}

/// The empty window over `checkout` with `text` typed into its box.
fn empty_window_with_typed(
    checkout: &DemoCheckout,
    text: &str,
) -> egui_kittest::Harness<'static, EmptyWindow> {
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    let input = h.get_by_role(egui::accesskit::Role::TextInput);
    input.focus();
    input.type_text(text);
    settle(&mut h);
    h
}

/// Typing in the box narrows the list to the commands the text is found in, and Enter opens the
/// command when one is left.
#[test]
fn typing_narrows_the_list_and_enter_opens_the_one_command_left() {
    let checkout = DemoCheckout::new();
    let mut h = empty_window_with_typed(&checkout, "LIB-unit");
    h.get_by_label(DEMO_TEST);
    assert!(
        h.query_by_label(DEMO_BUILD).is_none(),
        "a command the text is not found in should leave the list"
    );
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    match h.state_mut().req.take() {
        Some(gui::open::Request::Ingest(retrace::ingest::Source::Path(path), _)) => {
            assert_eq!(path, checkout.test);
        }
        _ => panic!("Enter did not open the one command left in the list"),
    }
}

/// Text found in no listed command, and naming nothing else, opens nothing. The list says so.
#[test]
fn text_that_matches_nothing_says_so_and_opens_nothing() {
    let checkout = DemoCheckout::new();
    let mut h = empty_window_with_typed(&checkout, "no such target");
    h.get_by_label("no listed invocation matches");
    assert!(
        h.get_by_role_and_label(egui::accesskit::Role::Button, "Open")
            .accesskit_node()
            .is_disabled()
    );
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    assert!(h.state().req.is_none());
}

/// A link to a command opens the command it names, whether or not that command is listed.
#[test]
fn a_pasted_link_opens_the_command_it_names() {
    let checkout = DemoCheckout::new();
    let id = "3d4e5f60-7182-493a-a4b5-c6d7e8f9012a";
    let link = format!("https://example.com/commands/{id}?tab=timeline");
    let mut h = empty_window_with_typed(&checkout, &link);
    h.get_by_label_contains("not in this list");
    click_button_and_settle(&mut h, "Open");
    match h.state_mut().req.take() {
        Some(gui::open::Request::Ingest(retrace::ingest::Source::TraceId(linked), _)) => {
            assert_eq!(linked, id);
        }
        _ => panic!("a pasted link did not open the command it names"),
    }
}

/// Enter acts on the text as it stands after the keys that came with it. A paste and the Enter
/// after it can reach the window in one frame.
#[test]
fn enter_in_the_same_frame_as_the_text_opens_what_the_text_names() {
    let checkout = DemoCheckout::new();
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    h.get_by_role(egui::accesskit::Role::TextInput).focus();
    settle(&mut h);
    let id = "3d4e5f60-7182-493a-a4b5-c6d7e8f9012a";
    // straight into the next frame's input: the harness gives each queued event a frame of its own
    h.input_mut().events.extend([
        egui::Event::Text(id.to_owned()),
        egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    settle(&mut h);
    assert!(
        matches!(
            h.state_mut().req.take(),
            Some(gui::open::Request::Ingest(retrace::ingest::Source::TraceId(typed), _)) if typed == id
        ),
        "Enter should open the Command ID that arrived in the same frame"
    );
}

/// A link to a listed command, or the path of its log, narrows the list to that command. The
/// list does not say of a command it holds that it is not in it.
#[test]
fn a_pasted_link_or_log_path_shows_the_listed_command_it_names() {
    let checkout = DemoCheckout::new();
    let link = "https://example.com/commands/8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83?tab=timeline";
    let path = checkout.build.to_string_lossy().into_owned();
    for pasted in [link, path.as_str()] {
        let h = empty_window_with_typed(&checkout, pasted);
        h.get_by_label(DEMO_BUILD);
        assert!(
            h.query_by_label(DEMO_TEST).is_none(),
            "{pasted} should narrow the list to the command it names"
        );
        assert!(
            h.query_by_label_contains("not in this list").is_none(),
            "{pasted} names a command that is in the list"
        );
    }
}

/// `retrace --last` shows this instead of a command that ran no actions: the reason, which
/// names that command by its Command ID, then the same list.
#[test]
fn a_newest_command_with_no_actions_gives_way_to_the_list_with_the_reason() {
    let checkout = DemoCheckout::new();
    let mut h = empty_window_harness(
        checkout.root.clone(),
        Some(gui::open::Notice::NothingToShow {
            command_id: Some("9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94".to_owned()),
        }),
    );
    settle(&mut h);
    h.get_by_label_contains(
        "The newest invocation, 9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94, ran no actions",
    );
    h.get_by_label(DEMO_TEST);
    snapshot(&mut h, "empty_window_nothing_to_show");
}

/// Outside a checkout there are no commands to list. The window says what to do instead, and the
/// box still opens a Command ID.
#[test]
fn outside_a_checkout_the_empty_window_says_what_to_do_instead() {
    let nowhere = tempfile::tempdir().unwrap();
    let mut h = empty_window_harness(nowhere.path().to_path_buf(), None);
    settle(&mut h);
    h.get_by_label_contains("no Buck checkout here");
    assert!(
        h.query_by_label("invocations run in this checkout")
            .is_none(),
        "there is no checkout, and no commands to say anything of"
    );

    let id = "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83";
    let input = h.get_by_role(egui::accesskit::Role::TextInput);
    input.focus();
    input.type_text(id);
    settle(&mut h);
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    assert!(matches!(
        h.state_mut().req.take(),
        Some(gui::open::Request::Ingest(retrace::ingest::Source::TraceId(typed), _)) if typed == id
    ));
}

/// A harness over a build that came from `checkout`, with the command list open over it, as
/// Open → Buck2 invocations… leaves it.
fn commands_popup_harness(checkout: &DemoCheckout) -> egui_kittest::Harness<'static, gui::Ready> {
    let mut app = ready();
    // the list is of the checkout the build on screen came from
    Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .path = checkout
        .root
        .join("demo-trace.json")
        .to_string_lossy()
        .into_owned();
    let mut h = harness(app);
    // a blinking caret in the box would be in the picture on some runs and not on others
    h.ctx
        .all_styles_mut(|style| style.visuals.text_cursor.blink = false);
    assert!(h.state().open.chooser.is_none());
    click_button(&mut h, "Open");
    click_and_settle(&mut h, "Buck2 invocations\u{2026}");
    assert!(
        h.state().open.chooser.is_some(),
        "the list's item of the Open menu should open it"
    );
    // the popup the menu opened goes by this machine's clock, and a picture needs a fixed one
    h.state_mut().open.chooser = Some(gui::open::Chooser::at_utc(demo_now()));
    settle(&mut h);
    h
}

/// Open → Buck2 invocations… lists the checkout's commands in a popup over the build on
/// screen. Choosing one asks for it and closes the popup.
#[test]
fn the_open_menu_lists_this_checkouts_commands_over_the_build_on_screen() {
    let checkout = DemoCheckout::new();
    let mut h = commands_popup_harness(&checkout);
    h.get_by_label(DEMO_TEST);
    snapshot(&mut h, "commands_window");
    snapshot_in_light(&mut h, "commands_window_light");

    click_and_settle(&mut h, DEMO_BUILD);
    match h.state_mut().open.req.take() {
        Some(gui::open::Request::Ingest(retrace::ingest::Source::Path(path), root)) => {
            assert_eq!(path, checkout.build);
            assert_eq!(root, checkout.root);
        }
        _ => panic!("choosing a command in the list did not ask for its log"),
    }
    assert!(
        h.state().open.chooser.is_none(),
        "choosing a command should close the popup"
    );
}

/// One file dialog at a time: while the window has one up, the popup's button for one waits.
#[test]
fn the_commands_popup_opens_no_file_dialog_while_another_is_up() {
    let checkout = DemoCheckout::new();
    let mut h = commands_popup_harness(&checkout);
    let waits = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        h.get_by_role_and_label(egui::accesskit::Role::Button, FILE_DIALOG)
            .accesskit_node()
            .is_disabled()
    };
    assert!(!waits(&h));
    // a dialog that an earlier list left up: its sender is alive and has sent nothing
    let (_dialog, picking) = std::sync::mpsc::channel();
    h.state_mut().open.picking = Some(picking);
    settle(&mut h);
    assert!(
        waits(&h),
        "the popup should not open a second file dialog over the first"
    );
}

/// Escape closes the popup and opens nothing.
#[test]
fn escape_closes_the_commands_popup_without_opening_anything() {
    let checkout = DemoCheckout::new();
    let mut h = commands_popup_harness(&checkout);
    assert!(h.state().open.chooser.is_some());
    h.key_press(egui::Key::Escape);
    settle(&mut h);
    assert!(h.state().open.chooser.is_none());
    assert!(h.state().open.req.is_none());
}

/// A command with more targets than fit across the window is not cut short. Its row runs past the
/// window's edge, where scrolling sideways reaches it.
#[test]
fn a_row_wider_than_the_window_runs_past_its_edge_instead_of_being_cut_short() {
    let checkout = DemoCheckout::new();
    let targets: Vec<String> = (0..12)
        .map(|n| format!("fbcode//demo/a/long/path/to/package/number/{n}:target"))
        .collect();
    let args: Vec<&str> = ["buck2", "build"]
        .into_iter()
        .chain(targets.iter().map(String::as_str))
        .collect();
    retrace::ingest::testlog::invocation_only_log(
        &checkout
            .logs
            .join("20261120-110000_build_3d4e5f60-7182-493a-a4b5-c6d7e8f9012a_events.pb"),
        retrace::ingest::testlog::RUN_ID,
        &retrace::ingest::testlog::Start {
            args: &args,
            working_dir: &checkout.root.to_string_lossy(),
            at: std::time::SystemTime::now(),
            user: Some("me"),
        },
    );
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    let row = h.get_by_label_contains(&targets.join(" ")).rect();
    assert!(
        row.right() > 1100.0,
        "a row with every target in it should be wider than the 1100-point window, not {row:?}"
    );
    assert_eq!(
        h.get_by_label(DEMO_TEST).rect().right(),
        row.right(),
        "every row is as wide as the widest, so the columns line up"
    );
}

/// Who ran a command is beside when it started, how long it took is beside how it ended, and
/// the mode follows the target it was built in.
#[test]
fn the_columns_are_in_the_order_a_command_is_read_in() {
    let checkout = DemoCheckout::new();
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    let left = |title: &str| {
        h.get_by_role_and_label(egui::accesskit::Role::Button, title)
            .rect()
            .left()
    };
    let titles = [
        "Timestamp",
        "User",
        "Command",
        "Outcome",
        "Duration",
        "Command ID",
        "Target",
        "Mode",
        "Size",
        "Started in",
    ];
    for pair in titles.windows(2) {
        assert!(
            left(pair[0]) < left(pair[1]),
            "`{}` should be to the left of `{}`",
            pair[0],
            pair[1]
        );
    }
}

/// Logs that do not say who ran their commands, as those of an open-source build of buck2 do
/// not, leave the table without the column for it.
#[test]
fn a_table_of_commands_that_do_not_say_who_ran_them_has_no_column_for_it() {
    let checkout = DemoCheckout::run_by(None);
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    h.get_by_label_contains("fbcode//demo:lib-unittest");
    assert!(
        h.query_by_role_and_label(egui::accesskit::Role::Button, "User")
            .is_none(),
        "no row has anything to put under the heading"
    );
    let left = |title: &str| {
        h.get_by_role_and_label(egui::accesskit::Role::Button, title)
            .rect()
            .left()
    };
    assert!(
        left("Command") - left("Timestamp") < 200.0,
        "the column takes no room either: {} and {}",
        left("Timestamp"),
        left("Command")
    );
}

/// The button beside the Command and Outcome headings opens a filter: a box to tick for each
/// value the column has. A value whose box is not ticked is left out of the table, and the
/// filter stays open while boxes are ticked.
#[test]
fn a_filter_on_a_heading_chooses_which_commands_are_listed() {
    use egui::accesskit::Role;
    let checkout = DemoCheckout::new();
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    h.get_by_role_and_label(Role::Button, "Filter Outcome");
    click_button_and_settle(&mut h, "Filter Command");
    h.get_by_label("build (1)");
    click_and_settle(&mut h, "test (1)");
    h.get_by_label(DEMO_BUILD);
    assert!(
        h.query_by_label(DEMO_TEST).is_none(),
        "the test is left out once its box is not ticked"
    );
    h.get_by_role_and_label(Role::Button, "Filter Command: 1 left out");
    h.get_by_label("test (1)");
    h.event(egui::Event::PointerGone);
    settle(&mut h);
    snapshot(&mut h, "empty_window_filter");

    click_and_settle(&mut h, "build (1)");
    assert!(h.query_by_label(DEMO_BUILD).is_none());
    h.get_by_label("the filters on the headings leave out all 2 invocations");
    h.get_by_role_and_label(Role::Button, "Timestamp");
    h.get_by_role_and_label(Role::Button, "Filter Command: 2 left out");

    click_button_and_settle(&mut h, "Select all");
    h.get_by_label(DEMO_BUILD);
    h.get_by_label(DEMO_TEST);
    h.get_by_role_and_label(Role::Button, "Filter Command");

    h.get_by_label("build (1)").click();
    click_and_settle(&mut h, "test (1)");
    click_button_and_settle(&mut h, "Clear filters");
    h.get_by_label(DEMO_BUILD);
    h.get_by_label(DEMO_TEST);
}

/// Whether the button called `label` is greyed out, and takes no press.
fn is_greyed_out<State>(h: &egui_kittest::Harness<'_, State>, label: &str) -> bool {
    h.get_by_role_and_label(egui::accesskit::Role::Button, label)
        .accesskit_node()
        .is_disabled()
}

/// The empty window over `checkout`, with the filter of its Command heading open.
fn command_filter_harness(checkout: &DemoCheckout) -> egui_kittest::Harness<'static, EmptyWindow> {
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    click_button_and_settle(&mut h, "Filter Command");
    h
}

/// "Select all" and "Clear" are in one row above the boxes of a filter, so that they are in
/// view however many values the filter offers.
#[test]
fn select_all_and_clear_are_in_one_row_above_the_boxes_of_a_filter() {
    let checkout = DemoCheckout::new();
    let h = command_filter_harness(&checkout);
    let at = |label: &str| h.get_by_label(label).rect();
    let (select_all, clear) = (at("Select all"), at("Clear"));
    assert_eq!(
        select_all.center().y,
        clear.center().y,
        "the two buttons are in one row"
    );
    assert!(select_all.right() <= clear.left(), "Select all comes first");
    for value in ["build (1)", "test (1)"] {
        assert!(
            clear.bottom() <= at(value).top(),
            "the buttons are above the box of {value}: {clear:?} and {:?}",
            at(value)
        );
    }
}

/// "Clear" unticks every value of a filter, which leaves the table with no command, and the
/// filter stays open. One tick then lists the commands of that value alone: someone who wants
/// only the builds presses "Clear" and ticks "build".
#[test]
fn clear_unticks_every_value_and_one_tick_then_lists_that_value_alone() {
    use egui::accesskit::Role;
    let checkout = DemoCheckout::new();
    let mut h = command_filter_harness(&checkout);
    click_button_and_settle(&mut h, "Clear");
    // the filter is still open: its boxes are there to be asked
    assert!(!is_ticked(&h, "build (1)"), "Clear unticks every value");
    assert!(!is_ticked(&h, "test (1)"), "Clear unticks every value");
    assert!(h.query_by_label(DEMO_BUILD).is_none());
    assert!(h.query_by_label(DEMO_TEST).is_none());
    h.get_by_label("the filters on the headings leave out all 2 invocations");
    h.get_by_role_and_label(Role::Button, "Clear filters");
    h.get_by_role_and_label(Role::Button, "Filter Command: 2 left out");
    h.event(egui::Event::PointerGone);
    settle(&mut h);
    snapshot(&mut h, "empty_window_filter_cleared");

    click_and_settle(&mut h, "build (1)");
    assert!(is_ticked(&h, "build (1)"));
    h.get_by_label(DEMO_BUILD);
    assert!(
        h.query_by_label(DEMO_TEST).is_none(),
        "only the value that was ticked after Clear is listed"
    );
    h.get_by_role_and_label(Role::Button, "Filter Command: 1 left out");
}

/// After "Clear", what is ticked is listed alone: a kind of command that turns up later is
/// not listed, and its box is in the filter, not ticked. A filter that "Select all" has
/// ticked every box of lists a kind that turns up later, whatever is unticked after it.
#[test]
fn a_kind_of_command_that_turns_up_after_clear_is_not_listed() {
    let checkout = DemoCheckout::new();
    let mut h = command_filter_harness(&checkout);
    click_button_and_settle(&mut h, "Clear");
    click_and_settle(&mut h, "build (1)");

    checkout.run_later("audit", "1b2c3d4e-5f60-4718-8293-a4b5c6d7e8f9");
    click_button_and_settle(&mut h, "Refresh");
    h.get_by_label(DEMO_BUILD);
    assert!(h.query_by_label(DEMO_TEST).is_none());
    assert!(
        h.query_by_label_contains("audit, ").is_none(),
        "only the builds were asked for"
    );
    // the press of Refresh closed the filter: its button says what it leaves out
    click_button_and_settle(&mut h, "Filter Command: 2 left out");
    assert!(is_ticked(&h, "build (1)"));
    assert!(!is_ticked(&h, "test (1)"));
    assert!(!is_ticked(&h, "audit (1)"), "its box is there, not ticked");

    click_button_and_settle(&mut h, "Select all");
    h.get_by_label_contains("audit, ");
    click_and_settle(&mut h, "test (1)");
    checkout.run_later("query", "2c3d4e5f-6071-4829-93a4-b5c6d7e8f901");
    click_button_and_settle(&mut h, "Refresh");
    h.get_by_label_contains("query, ");
    assert!(h.query_by_label(DEMO_TEST).is_none());
}

/// "Select all" ticks every value of a filter again, which lists every command, and the filter
/// stays open.
#[test]
fn select_all_ticks_every_value_of_a_filter_again() {
    use egui::accesskit::Role;
    let checkout = DemoCheckout::new();
    let mut h = command_filter_harness(&checkout);
    click_button_and_settle(&mut h, "Clear");
    assert!(h.query_by_label(DEMO_BUILD).is_none());

    click_button_and_settle(&mut h, "Select all");
    // the filter is still open: its boxes are there to be asked
    assert!(is_ticked(&h, "build (1)"), "Select all ticks every value");
    assert!(is_ticked(&h, "test (1)"), "Select all ticks every value");
    h.get_by_label(DEMO_BUILD);
    h.get_by_label(DEMO_TEST);
    h.get_by_role_and_label(Role::Button, "Filter Command");
}

/// A button of a filter that would change nothing is greyed out: "Select all" while every
/// value is ticked, "Clear" while none is.
#[test]
fn select_all_and_clear_are_greyed_out_when_they_would_change_nothing() {
    let checkout = DemoCheckout::new();
    let mut h = command_filter_harness(&checkout);
    assert!(
        is_greyed_out(&h, "Select all"),
        "every value is ticked already"
    );
    assert!(!is_greyed_out(&h, "Clear"));

    click_and_settle(&mut h, "test (1)");
    assert!(
        !is_greyed_out(&h, "Select all"),
        "one value is ticked and one is not, so each button would change something"
    );
    assert!(!is_greyed_out(&h, "Clear"));

    click_and_settle(&mut h, "build (1)");
    assert!(is_greyed_out(&h, "Clear"), "no value is ticked any more");
    assert!(!is_greyed_out(&h, "Select all"));

    click_button_and_settle(&mut h, "Select all");
    assert!(is_greyed_out(&h, "Select all"));
    assert!(!is_greyed_out(&h, "Clear"));
}

/// A value that is left out stays on offer while the text in the box leaves no command that
/// has it. "Clear" leaves it unticked beside the others, and is greyed out while such values
/// are the only ones on offer. "Select all" ticks it, and then it is no longer on offer.
#[test]
fn select_all_and_clear_take_in_a_value_that_no_listed_command_has() {
    use egui::accesskit::Role;
    let checkout = DemoCheckout::new();
    let mut h = command_filter_harness(&checkout);
    click_and_settle(&mut h, "test (1)");
    // the text leaves the build alone in the list
    let input = h.get_by_role(Role::TextInput);
    input.focus();
    input.type_text("8f1c0e2a");
    settle(&mut h);
    assert!(is_ticked(&h, "build (1)"));
    assert!(!is_ticked(&h, "test (0)"), "left out, and still on offer");
    assert!(!is_greyed_out(&h, "Select all"));
    assert!(!is_greyed_out(&h, "Clear"));

    click_button_and_settle(&mut h, "Clear");
    assert!(!is_ticked(&h, "build (1)"));
    assert!(
        !is_ticked(&h, "test (0)"),
        "Clear leaves a value that was left out as it was"
    );
    assert!(is_greyed_out(&h, "Clear"));
    h.get_by_role_and_label(Role::Button, "Filter Command: 2 left out");

    click_and_settle(&mut h, "build (1)");
    click_button_and_settle(&mut h, "Select all");
    assert!(is_ticked(&h, "build (1)"));
    assert!(
        h.query_by_label("test (0)").is_none(),
        "a value that is ticked and that no command has is not on offer"
    );
    assert!(is_greyed_out(&h, "Select all"));
    h.get_by_role_and_label(Role::Button, "Filter Command");
}

/// "Clear" is greyed out while the only values on offer are left out, whatever is ticked
/// among the commands that the text in the box leaves out of the list.
#[test]
fn clear_is_greyed_out_when_every_value_on_offer_is_left_out() {
    use egui::accesskit::Role;
    let checkout = DemoCheckout::new();
    let mut h = command_filter_harness(&checkout);
    click_and_settle(&mut h, "build (1)");
    assert!(!is_greyed_out(&h, "Clear"), "the tests are still ticked");
    // the text leaves the build alone in the list, and the build is left out
    let input = h.get_by_role(Role::TextInput);
    input.focus();
    input.type_text("8f1c0e2a");
    settle(&mut h);
    assert!(!is_ticked(&h, "build (1)"));
    assert!(h.query_by_label("test (1)").is_none());
    assert!(
        is_greyed_out(&h, "Clear"),
        "no value on offer is ticked, so Clear would change nothing"
    );
    assert!(!is_greyed_out(&h, "Select all"));
}

/// With no value ticked the table has no command, says that the filters leave them all out,
/// and offers "Clear filters", which lists every command again.
#[test]
fn clear_filters_lists_every_command_again_after_clear_unticked_every_value() {
    use egui::accesskit::Role;
    let checkout = DemoCheckout::new();
    let mut h = command_filter_harness(&checkout);
    click_button_and_settle(&mut h, "Clear");
    h.get_by_label("the filters on the headings leave out all 2 invocations");
    click_button_and_settle(&mut h, "Clear filters");
    h.get_by_label(DEMO_BUILD);
    h.get_by_label(DEMO_TEST);
    h.get_by_role_and_label(Role::Button, "Filter Command");
}

/// The steps of the path buck2 reported are a table: each column has a heading, and a click on
/// a heading puts the steps in that column's order.
#[test]
fn the_reported_critical_path_is_a_table_that_a_heading_puts_in_order() {
    use egui::accesskit::Role;
    let mut app = ready();
    Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .runs[0]
        .command_profile = Some(command_profile_example());
    app.command_view = gui::command_ui::State::new(&app.tr, app.run_id.as_deref());
    // the trace says that no graph was recorded, which is what the window then says
    Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .runs[0]
        .dep_capture = Some(retrace::types::CaptureState::NotEnabled);
    app.gstate = gui::GState::Absent;
    let mut h = harness(app);
    click_button(&mut h, "Critical path");
    for title in ["Step", "Start", "Weight", "Could save", "Kind", "What"] {
        h.get_by_role_and_label(Role::Button, title);
    }
    let steps = [
        "buckd_command_init",
        "fb4a analysis",
        "fb4a cached artifacts",
    ];
    let tops = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        steps.map(|step| h.get_by_label(step).rect().top())
    };
    let [first, second, third] = tops(&h);
    assert!(
        first < second && second < third,
        "the steps are in the path's order to begin with"
    );
    click_button(&mut h, "Weight");
    let [light, middling, heavy] = tops(&h);
    assert!(
        heavy < middling && middling < light,
        "a click on Weight puts the heaviest step first"
    );
    click_button(&mut h, "Weight");
    let [light, middling, heavy] = tops(&h);
    assert!(
        light < middling && middling < heavy,
        "a second click turns the order round"
    );
    h.get_by_role_and_label(Role::Button, "Weight").click();
    h.event(egui::Event::PointerGone);
    h.run();
    snapshot(&mut h, "reported_path_table");
}

/// The dependency graph of a large build takes a while to read. Until it is read, Critical
/// path opens the path that buck2 reported, in a window that says the graph is still being
/// read. Once the graph is in, that window gives way to the path through the graph.
#[test]
fn the_reported_path_stands_in_while_the_graph_is_read_and_then_gives_way() {
    use egui::accesskit::Role;
    let mut app = ready();
    Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .runs[0]
        .command_profile = Some(command_profile_example());
    app.command_view = gui::command_ui::State::new(&app.tr, app.run_id.as_deref());
    let mut h = harness(app);
    // The graph is being read, and is not in yet.
    let (graph_read, reading, _) = gui::Worker::channel();
    h.state_mut().gstate = gui::GState::Loading(reading);
    h.run_steps(3);
    h.get_by_role_and_label(Role::Button, "Critical path")
        .click();
    h.run_steps(3);
    h.get_by_label("The critical path buck2 reported");
    h.get_by_label_contains("still reading this build's dependency graph");
    assert!(
        h.query_by_label_contains("recorded without").is_none(),
        "nothing says that the build was recorded without its graph"
    );
    assert!(
        h.query_by_label_contains("dependency-model duration")
            .is_none(),
        "there is no path through the graph to show yet"
    );
    h.event(egui::Event::PointerGone);
    h.run_steps(3);
    snapshot(&mut h, "reported_path_graph_being_read");

    // The graph is in: the window gives way to the path through it.
    let graph = retrace::graph::load_graph(&testdata("smoke-graph.jsonl")).unwrap();
    graph_read
        .send(Ok(graph))
        .expect("the window waits for the graph");
    settle(&mut h);
    assert!(
        h.query_by_label("The critical path buck2 reported")
            .is_none(),
        "the window that stood in has gone"
    );
    h.get_by_label_contains("dependency-model duration");
}

/// The path through the graph is up in the very frame that the graph is in: no frame shows
/// neither window.
#[test]
fn critical_path_is_up_in_the_frame_that_the_graph_is_in() {
    use egui::accesskit::Role;
    let mut app = ready();
    Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .runs[0]
        .command_profile = Some(command_profile_example());
    app.command_view = gui::command_ui::State::new(&app.tr, app.run_id.as_deref());
    let graph = Arc::new(retrace::graph::load_graph(&testdata("smoke-graph.jsonl")).unwrap());
    let joined = retrace::dag::build_full(&app.tr, &graph, app.run_id.as_deref())
        .map(|(bundle, stats)| (Arc::new(bundle), stats));
    assert!(joined.is_some(), "the fixture's graph joins its actions");
    let mut h = harness(app);
    // The graph is read, and is being joined to the actions.
    let (graph_joined, joining, _) = gui::Worker::channel();
    h.state_mut().gstate = gui::GState::Building(joining);
    h.run_steps(3);
    h.get_by_role_and_label(Role::Button, "Critical path")
        .click();
    h.run_steps(3);
    h.get_by_label("The critical path buck2 reported");

    graph_joined
        .send((graph, joined))
        .expect("the window waits for the graph");
    h.step();
    assert!(
        matches!(h.state().gstate, gui::GState::Ready { dag: Some(_), .. }),
        "the graph is in"
    );
    assert!(
        h.query_by_label("The critical path buck2 reported")
            .is_none(),
        "the window that stood in has gone"
    );
    h.get_by_label_contains("dependency-model duration");
}

/// The graph beside a trace can turn out to be another build's after the window said that it
/// is still being read. The window then says that the graph was not used, and why. Nothing
/// says that the build was recorded without its graph, and running the build again is not
/// offered: the build has a graph.
#[test]
fn a_graph_that_is_not_used_after_it_was_being_read_is_not_said_to_be_unrecorded() {
    use egui::accesskit::Role;
    let mut app = ready_without_a_graph(&["buck2", "build", "fbcode//x:y"]);
    let run = &mut Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .runs[0];
    // a trace from before traces said whether the graph was recorded
    run.dep_capture = None;
    run.command_profile = Some(command_profile_example());
    app.command_view = gui::command_ui::State::new(&app.tr, app.run_id.as_deref());
    let mut h = harness(app);
    let (graph_read, reading, _) = gui::Worker::channel();
    h.state_mut().gstate = gui::GState::Loading(reading);
    h.run_steps(3);
    h.get_by_role_and_label(Role::Button, "Critical path")
        .click();
    h.run_steps(3);
    h.get_by_label_contains("still reading this build's dependency graph");

    // The graph is read whole, and is of another build.
    let another = retrace::graph::load_graph(&testdata("review-mismatched-run-graph.jsonl"));
    graph_read
        .send(another)
        .expect("the window waits for the graph");
    settle(&mut h);
    assert!(matches!(h.state().gstate, gui::GState::Absent));
    h.get_by_label("The critical path buck2 reported");
    h.get_by_label_contains(
        "Retrace has no dependency graph for this build (ignoring the graph beside this trace: \
         the graph is for build another-run",
    );
    for unrecorded in ["recorded without", "run without"] {
        assert!(
            h.query_by_label_contains(unrecorded).is_none(),
            "nothing says that the build was {unrecorded} its graph"
        );
    }
    assert!(
        h.query_by_role_and_label(Role::Button, gui::rerun_ui::OFFER)
            .is_none(),
        "the build has a graph: running it again is not what it takes"
    );
    h.event(egui::Event::PointerGone);
    h.run_steps(3);
    snapshot(&mut h, "reported_path_graph_not_used");
}

/// A click on a heading puts the table in that column's order, and a second click turns the
/// order round.
#[test]
fn a_click_on_a_heading_reorders_the_table() {
    let checkout = DemoCheckout::new();
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    let build_is_first = |h: &egui_kittest::Harness<'_, EmptyWindow>| {
        h.get_by_label(DEMO_BUILD).rect().top() < h.get_by_label(DEMO_TEST).rect().top()
    };
    assert!(
        !build_is_first(&h),
        "the newest command should be first to begin with"
    );
    click_button_and_settle(&mut h, "Size");
    assert!(
        build_is_first(&h),
        "the command with the largest log should be first"
    );
    click_button_and_settle(&mut h, "Size");
    assert!(
        !build_is_first(&h),
        "a second click should turn the order round"
    );
}

/// The commands buck2 runs for its own housekeeping are left out of the list until the box asks
/// for them.
#[test]
fn housekeeping_commands_are_listed_only_when_searched_for() {
    let checkout = DemoCheckout::new();
    checkout.run_later("clean-stale", "4e5f6071-8293-4a4b-b5c6-d7e8f9012a3b");
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    h.get_by_label(DEMO_TEST);
    assert!(h.query_by_label_contains("clean-stale").is_none());
    let input = h.get_by_role(egui::accesskit::Role::TextInput);
    input.focus();
    input.type_text("stale");
    settle(&mut h);
    h.get_by_label_contains("clean-stale");
}

/// A checkout whose only logs are of buck2's own housekeeping has logs. The list says what they
/// are and how to see them, not that there are none.
#[test]
fn a_checkout_with_nothing_but_housekeeping_says_so() {
    let checkout = DemoCheckout::new();
    std::fs::remove_file(&checkout.build).unwrap();
    std::fs::remove_file(&checkout.test).unwrap();
    checkout.run_later("clean-stale", "4e5f6071-8293-4a4b-b5c6-d7e8f9012a3b");
    let mut h = empty_window_harness(checkout.root.clone(), None);
    settle(&mut h);
    h.get_by_label_contains("only buck2's own housekeeping so far");
    assert!(h.query_by_label_contains("no local logs").is_none());

    let input = h.get_by_role(egui::accesskit::Role::TextInput);
    input.focus();
    input.type_text("stale");
    settle(&mut h);
    h.get_by_label_contains("clean-stale, 4e5f6071");
}

/// The timeline of the chain fixture, zoomed in and with taller rows, so that fitting it again
/// is seen.
fn zoomed_timeline() -> egui_kittest::Harness<'static, gui::Ready> {
    let mut h = harness(ready_over("chain"));
    h.run();
    h.key_press(egui::Key::Plus);
    h.key_press(egui::Key::CloseBracket);
    h.run();
    h
}

/// What a screen reader, and a test, calls an item of the View menu: its name, then its key.
fn view_item(act: gui::keys::ViewAct) -> String {
    format!("{} {}", act.name(), act.key())
}

/// What of the timeline its keys move.
#[derive(Clone, Copy, Debug, PartialEq)]
struct TimelineView {
    /// How much time a point across stands for: less of it is a closer look.
    time_per_point: f64,
    left: f64,
    row_height: f32,
    scroll: f32,
    outlined: bool,
}

fn timeline_view(h: &egui_kittest::Harness<'_, gui::Ready>) -> TimelineView {
    let app = h.state();
    TimelineView {
        time_per_point: app.upp,
        left: app.t_left,
        row_height: app.row_h,
        scroll: app.scroll,
        outlined: app.cp_on,
    }
}

/// The View menu offers what the timeline does at a key: each of its items leaves the timeline
/// as its key does.
#[test]
fn the_view_menu_does_what_the_timelines_keys_do() {
    use gui::keys::ViewAct;
    let (plain, shift) = (egui::Modifiers::NONE, egui::Modifiers::SHIFT);
    // each with what it does to the timeline: `(before, after)`
    type Does = fn(TimelineView, TimelineView) -> bool;
    let closer: Does = |before, after| after.time_per_point < before.time_per_point;
    let further: Does = |before, after| after.time_per_point > before.time_per_point;
    let taller: Does = |before, after| after.row_height > before.row_height;
    let shorter: Does = |before, after| after.row_height < before.row_height;
    let fits_time: Does = |before, after| {
        after.time_per_point > before.time_per_point
            && after.left == 0.0
            && after.row_height == before.row_height
    };
    let fits_all: Does = |before, after| {
        after.time_per_point > before.time_per_point
            && after.left == 0.0
            && after.row_height == gui::canvas::ROW_H_MAX
            && after.row_height != before.row_height
            && after.scroll == 0.0
    };
    let outlines: Does = |before, after| after.outlined != before.outlined;
    for (act, modifiers, key, does) in [
        (ViewAct::ZoomIn, plain, egui::Key::Plus, closer),
        (ViewAct::ZoomOut, plain, egui::Key::Minus, further),
        (ViewAct::TallerRows, plain, egui::Key::CloseBracket, taller),
        (ViewAct::ShorterRows, plain, egui::Key::OpenBracket, shorter),
        (ViewAct::FitTime, plain, egui::Key::F, fits_time),
        (ViewAct::FitAll, shift, egui::Key::F, fits_all),
        (ViewAct::OutlineCriticalPath, plain, egui::Key::C, outlines),
    ] {
        let mut by_key = zoomed_timeline();
        let before = timeline_view(&by_key);
        by_key.key_press_modifiers(modifiers, key);
        by_key.run();
        let after = timeline_view(&by_key);
        assert!(
            does(before, after),
            "{act:?} by its key: {before:?} became {after:?}"
        );

        let mut by_menu = zoomed_timeline();
        assert_eq!(timeline_view(&by_menu), before);
        click(&mut by_menu, "View");
        click(&mut by_menu, &view_item(act));
        assert_eq!(timeline_view(&by_menu), timeline_view(&by_key), "{act:?}");
    }
}

/// The View menu steps through the matches of Find and goes back, as the keys do.
#[test]
fn the_view_menu_steps_through_find_matches_and_goes_back() {
    use gui::keys::ViewAct;
    let (plain, shift) = (egui::Modifiers::NONE, egui::Modifiers::SHIFT);
    // three matches of a Find, and an action that was selected before
    let with_matches = || {
        let mut app = ready_over("chain");
        app.match_list = vec![0, 2, 4];
        app.hist.push(3);
        let mut h = harness(app);
        h.run();
        h
    };
    for (act, modifiers, key, selected) in [
        (ViewAct::NextMatch, plain, egui::Key::N, 2),
        (ViewAct::PreviousMatch, shift, egui::Key::N, 4),
        (ViewAct::Back, plain, egui::Key::Backspace, 3),
    ] {
        let mut by_key = with_matches();
        by_key.key_press_modifiers(modifiers, key);
        by_key.run();
        assert_eq!(
            by_key.state().selected,
            Some(selected),
            "{act:?} by its key"
        );

        let mut by_menu = with_matches();
        click(&mut by_menu, "View");
        click(&mut by_menu, &view_item(act));
        assert_eq!(
            by_menu.state().selected,
            Some(selected),
            "{act:?} from the menu"
        );
    }
}

/// Each item of the View menu has its key beside it, and the keys page of Help lists the same
/// names by the same keys.
#[test]
fn the_view_menu_shows_each_key_beside_what_it_does() {
    use gui::keys::ViewAct;
    let mut app = ready_over("chain");
    app.panels.help = true;
    let mut h = harness(app);
    h.run();
    // on the keys page, with the menu shut
    for act in ViewAct::ALL {
        h.get_by_label(act.name());
        assert!(h.query_all_by_label(act.key()).count() >= 1, "{act:?}");
    }
    h.state_mut().panels.help = false;
    h.run();
    click(&mut h, "View");
    for act in ViewAct::ALL {
        h.get_by_label(&view_item(act));
    }
    h.get_by_label_contains("Find action\u{2026} ");
    snapshot(&mut h, "view_menu");
}

/// An item of the View menu is offered only when what it does can be done.
#[test]
fn the_view_menu_offers_only_what_can_be_done() {
    use gui::keys::ViewAct;
    let offered = |h: &egui_kittest::Harness<'_, gui::Ready>, act: ViewAct| {
        !h.get_by_label(&view_item(act))
            .accesskit_node()
            .is_disabled()
    };
    let outline = ViewAct::OutlineCriticalPath;
    let close = ViewAct::CloseEveryPopup;
    let steps = [ViewAct::NextMatch, ViewAct::PreviousMatch];
    let back = ViewAct::Back;
    let with_all = || {
        let mut app = ready_over("chain");
        app.match_list = vec![0, 2, 4];
        app.hist.push(3);
        app
    };

    // A command with actions and a critical path, matches of a Find and an action that was
    // selected before: every item.
    let mut h = harness(with_all());
    h.run();
    click(&mut h, "View");
    for act in ViewAct::ALL {
        assert!(offered(&h, act), "{act:?}");
    }

    // No critical path: nothing to outline.
    let mut app = with_all();
    app.cp_set = None;
    let mut h = harness(app);
    h.run();
    click(&mut h, "View");
    for act in ViewAct::ALL {
        assert_eq!(offered(&h, act), act != outline, "{act:?}");
    }

    // No match of a Find: none to step to.
    let mut app = with_all();
    app.match_list.clear();
    let mut h = harness(app);
    h.run();
    click(&mut h, "View");
    for act in ViewAct::ALL {
        assert_eq!(offered(&h, act), !steps.contains(&act), "{act:?}");
    }

    // No action was selected before: none to go back to.
    let mut app = with_all();
    app.hist.clear();
    let mut h = harness(app);
    h.run();
    click(&mut h, "View");
    for act in ViewAct::ALL {
        assert_eq!(offered(&h, act), act != back, "{act:?}");
    }

    // A command with no actions has no timeline, but its popups can still be closed.
    let mut h = command_only_harness(false);
    h.run();
    click(&mut h, "View");
    for act in ViewAct::ALL {
        assert_eq!(offered(&h, act), act == close, "{act:?}");
    }
}

/// The View menu's item for the outline of the critical path is ticked while the outline is on.
#[test]
fn the_view_menu_ticks_the_outline_while_it_is_on() {
    let item = view_item(gui::keys::ViewAct::OutlineCriticalPath);
    let ticked = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        h.get_by_label(&item).accesskit_node().toggled()
    };
    let mut h = harness(ready_over("chain"));
    h.run();
    click(&mut h, "View");
    assert_eq!(ticked(&h), Some(egui::accesskit::Toggled::False));
    click(&mut h, &item);
    assert!(h.state().cp_on, "the item turns the outline on");
    click(&mut h, "View");
    assert_eq!(ticked(&h), Some(egui::accesskit::Toggled::True));
    click(&mut h, &item);
    assert!(!h.state().cp_on, "the item turns the outline off again");
}

/// The Find box names the keys that step through its matches as the View menu shows them.
#[test]
fn the_find_box_names_the_keys_that_the_view_menu_shows() {
    use gui::keys::ViewAct;
    let keys = format!(
        "{} / {} cycle",
        ViewAct::NextMatch.key(),
        ViewAct::PreviousMatch.key()
    );
    let mut app = ready_over("chain");
    app.find_open = true;
    let mut h = harness(app);
    h.run();
    h.get_by_label(&format!("type to match action names; {keys} matches"));

    let app = h.state_mut();
    app.filter = app.tr.names[app.tr.acts[0].name as usize].clone();
    app.apply_filter();
    h.run();
    h.get_by_label_contains(&format!("Enter jumps to the first, {keys}"));
}

/// The timeline's keys with what each press could change: three matches of a Find, an action
/// that was selected before, and a timeline that is zoomed in.
fn timeline_with_something_for_every_key() -> egui_kittest::Harness<'static, gui::Ready> {
    let mut h = zoomed_timeline();
    h.state_mut().match_list = vec![0, 2, 4];
    h.state_mut().hist.push(3);
    h.run();
    h
}

/// A key that is typed into a box is not also taken by the timeline.
#[test]
fn a_key_typed_into_the_find_box_leaves_the_timeline_as_it_is() {
    let (plain, shift) = (egui::Modifiers::NONE, egui::Modifiers::SHIFT);
    let mut h = timeline_with_something_for_every_key();
    click(&mut h, "View");
    h.get_by_label_contains("Find action\u{2026} ").click();
    h.run();
    assert!(
        h.ctx.memory(|memory| memory.focused().is_some()),
        "the Find box has the keyboard"
    );
    let before = (timeline_view(&h), h.state().selected);
    for (modifiers, key) in [
        (plain, egui::Key::Plus),
        (plain, egui::Key::Minus),
        (plain, egui::Key::CloseBracket),
        (plain, egui::Key::OpenBracket),
        (plain, egui::Key::F),
        (shift, egui::Key::F),
        (plain, egui::Key::C),
        (plain, egui::Key::N),
        (shift, egui::Key::N),
        (plain, egui::Key::Backspace),
    ] {
        h.key_press_modifiers(modifiers, key);
        h.run();
        assert_eq!(
            (timeline_view(&h), h.state().selected),
            before,
            "{modifiers:?} {key:?}"
        );
    }
}

/// Ctrl or Command with F opens Find. It does not also fit the timeline, as F by itself does.
#[test]
fn the_key_for_find_does_not_fit_the_timeline() {
    for held in [egui::Modifiers::COMMAND, egui::Modifiers::CTRL] {
        let mut h = zoomed_timeline();
        let before = timeline_view(&h);
        h.key_press_modifiers(held, egui::Key::F);
        h.run();
        assert!(h.state().find_open, "{held:?} with F opens Find");
        assert_eq!(timeline_view(&h), before, "{held:?}");
    }
}

/// A key with Ctrl or Command asks for something else than the timeline's own. Alt is left
/// alone.
#[test]
fn a_key_with_ctrl_or_command_leaves_the_timeline_as_it_is() {
    for held in [
        egui::Modifiers::CTRL,
        egui::Modifiers::COMMAND,
        egui::Modifiers::MAC_CMD,
    ] {
        let mut h = timeline_with_something_for_every_key();
        let before = (timeline_view(&h), h.state().selected);
        for key in [
            egui::Key::CloseBracket,
            egui::Key::OpenBracket,
            egui::Key::C,
            egui::Key::N,
            egui::Key::Backspace,
        ] {
            h.key_press_modifiers(held, key);
            h.run();
            assert_eq!(
                (timeline_view(&h), h.state().selected),
                before,
                "{held:?} {key:?}"
            );
        }
    }

    let mut h = timeline_with_something_for_every_key();
    h.key_press_modifiers(egui::Modifiers::ALT, egui::Key::N);
    h.run();
    assert_eq!(h.state().selected, Some(2), "Alt with N");
}

/// The View menu's last item closes every popup, as Shift+Esc does.
#[test]
fn the_view_menu_closes_every_popup() {
    let mut h = harness(ready_over("chain"));
    h.run();
    click(&mut h, "View");
    // Opened under the menu: a popup drawn inside the window lies over the menu bar.
    h.state_mut().panels.cp = true;
    h.run();
    click(&mut h, &view_item(gui::keys::ViewAct::CloseEveryPopup));
    assert!(
        !h.state().panels.cp,
        "the Critical Path popup is still open"
    );
}

/// The chips on the bar say what is wrong with a capture in a few words each, on a ground that
/// says how bad it is: a warning's, a plain one, a failure's. A capture with warnings has them
/// in a strip across the window too, on the ground of a warning.
#[test]
fn the_bar_has_a_chip_on_its_own_ground_for_each_thing_wrong_with_the_capture() {
    let mut app = ready();
    Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .health
        .warnings
        .push("2 lines of the log could not be read".to_owned());
    app.gstate = gui::GState::Failed("no such file".to_owned());
    let mut h = harness_sized(app, egui::vec2(1450.0, 150.0));
    h.get_by_label("\u{25b2} capture: 2 lines of the log could not be read");
    let x = [
        "\u{25b2} 1 warning(s)",
        "stages 2/3",
        "graph: failed (no such file)",
    ]
    .map(|chip| h.get_by_label(chip).rect().center().x);
    assert!(x.windows(2).all(|pair| pair[0] < pair[1]), "{x:?}");
    snapshot(&mut h, "bar_chips");
}

/// Presses the "i" that is about `about`, and checks that words that hold `says` show then,
/// and did not before.
fn press_the_i<State>(h: &mut egui_kittest::Harness<'_, State>, about: &str, says: &str) {
    assert!(
        h.query_by_label_contains(says).is_none(),
        "{says} shows before it is asked for"
    );
    click_and_settle(h, &format!("About {about}"));
    h.get_by_label_contains(says);
}

/// An "i" after a label shows what the label means when it is pressed, until a press elsewhere
/// or a second press of it.
#[test]
fn an_i_beside_a_label_says_what_the_label_means_when_it_is_pressed() {
    const SAYS: &str =
        "The sum of what the steps of the path took. It is not the time the command took.";
    let mut h = egui_kittest::Harness::builder()
        .with_size(egui::vec2(520.0, 150.0))
        .with_options(snapshot_options())
        .build_ui(|ui| {
            ui.horizontal(|ui| {
                ui.label("Path cost 12 s");
                gui::widgets::info(ui, "the path cost", SAYS);
            });
            ui.add_space(70.0);
            ui.label("something else");
        });
    gui::set_up(&h.ctx);
    h.run();
    press_the_i(&mut h, "the path cost", SAYS);
    snapshot(&mut h, "info_pressed");

    click(&mut h, "something else");
    assert!(
        h.query_by_label(SAYS).is_none(),
        "a press elsewhere takes it away"
    );
    press_the_i(&mut h, "the path cost", SAYS);
    click(&mut h, "About the path cost");
    assert!(
        h.query_by_label(SAYS).is_none(),
        "a second press takes it away"
    );
}

/// A window that holds a label and, after it, an "i" that says `says`. Once its state is true
/// it has a line above them too.
fn an_i_in_a_window(size: egui::Vec2, says: &'static str) -> egui_kittest::Harness<'static, bool> {
    let mut h = egui_kittest::Harness::builder()
        .with_size(size)
        .build_ui_state(
            move |ui, line_above: &mut bool| {
                if *line_above {
                    ui.label("a line that came later");
                }
                ui.horizontal(|ui| {
                    ui.label("Path cost 12 s");
                    gui::widgets::info(ui, "the path cost", says);
                });
            },
            false,
        );
    gui::set_up(&h.ctx);
    h.run();
    h
}

/// The box of an "i" stays open while the lines above it come and go: the "i" is known by what
/// it is about, and not by where it is drawn.
#[test]
fn the_box_of_an_i_stays_open_while_what_is_above_it_changes() {
    const SAYS: &str = "The sum of what the steps of the path took.";
    let mut h = an_i_in_a_window(egui::vec2(520.0, 200.0), SAYS);
    press_the_i(&mut h, "the path cost", SAYS);
    for line_above in [true, false] {
        *h.state_mut() = line_above;
        h.run();
        assert_eq!(
            h.query_by_label("a line that came later").is_some(),
            line_above
        );
        assert!(
            h.query_by_label(SAYS).is_some(),
            "the box closed when the line above it {}",
            if line_above { "came" } else { "went" }
        );
    }
}

/// Two labels about the same thing, in two windows, have a box each.
#[test]
fn an_i_about_the_same_thing_in_two_windows_has_a_box_in_each() {
    const WINDOWS: [(&str, f32, &str); 2] = [
        ("One", 20.0, "what the first window says"),
        ("Two", 500.0, "what the second window says"),
    ];
    let mut h = egui_kittest::Harness::builder()
        .with_size(egui::vec2(1000.0, 300.0))
        .build_ui(|ui| {
            for (title, left, says) in WINDOWS {
                egui::Window::new(title)
                    .default_pos([left, 20.0])
                    .show(ui.ctx(), |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Path cost 12 s");
                            gui::widgets::info(ui, "the path cost", says);
                        });
                    });
            }
        });
    gui::set_up(&h.ctx);
    h.run();
    for (pressed, other) in [(0, 1), (1, 0)] {
        let mut each: Vec<_> = h.query_all_by_label("About the path cost").collect();
        each.sort_by(|a, b| a.rect().left().total_cmp(&b.rect().left()));
        assert_eq!(each.len(), 2, "each window has an \u{201c}i\u{201d}");
        each[pressed].click();
        settle(&mut h);
        h.get_by_label(WINDOWS[pressed].2);
        assert!(
            h.query_by_label(WINDOWS[other].2).is_none(),
            "a press in one window opened the box of the other"
        );
    }
}

/// In a window with less room than the box of an "i" takes, the box is as wide as the window,
/// and none of it is cut off.
#[test]
fn the_box_of_an_i_is_never_wider_than_its_window() {
    const SAYS: &str = "The sum of what the steps of the path took. It is not the time the \
                        command took, and it is not what the command would take with one step \
                        less.";
    let window = egui::vec2(300.0, 200.0);
    let mut h = an_i_in_a_window(window, SAYS);
    press_the_i(&mut h, "the path cost", SAYS);
    let words = h.get_by_label(SAYS).rect();
    // the box is the words and a margin around them
    let margin = egui::Frame::popup(&h.ctx.global_style()).total_margin();
    let (left, right) = (words.left() - margin.left, words.right() + margin.right);
    assert!(
        left >= 0.0 && right <= window.x,
        "the box is from {left} to {right}, in a window {} wide",
        window.x
    );
    assert!(
        words.width() > window.x / 2.0,
        "the box has the room of the window to use, and its words are {} wide",
        words.width()
    );
}

/// A press in another window of the program's takes the box away too. The window with the box
/// sees no such press: it loses the focus by it.
#[test]
fn the_box_of_an_i_goes_when_its_window_loses_the_focus() {
    const SAYS: &str = "The sum of what the steps of the path took.";
    let mut h = an_i_in_a_window(egui::vec2(520.0, 200.0), SAYS);
    press_the_i(&mut h, "the path cost", SAYS);
    h.event(egui::Event::WindowFocused(false));
    h.run();
    assert!(
        h.query_by_label(SAYS).is_none(),
        "the box stayed when the focus went to another window"
    );
    h.event(egui::Event::WindowFocused(true));
    h.run();
    press_the_i(&mut h, "the path cost", SAYS);
}

/// What used to show only while the pointer rested on a label is said by an "i" beside it.
#[test]
fn labels_that_need_explaining_have_an_i_beside_them() {
    // the Critical Path window: what the path's duration is, and how its time is counted
    let mut app = ready_over("chain");
    app.panels.cp = true;
    let mut h = harness(app);
    h.run();
    press_the_i(
        &mut h,
        "the path's duration",
        "Longest weighted chain in the recorded dependency model.",
    );
    press_the_i(
        &mut h,
        "the path's residual and excess",
        "Residual is summed after clamping wall minus stage counters",
    );

    // an action's detail: its stage totals, and the remainder once that piece is pressed
    let mut h = harness(select_fixture_action("activity", "fallback (rustc)"));
    h.run();
    press_the_i(
        &mut h,
        "the stage totals",
        "Counters can overlap and come from different measurement sources.",
    );
    // its box lies over the bar below it: a second press takes it away
    click(&mut h, "About the stage totals");
    // nearly all of this action's bar is its counter remainder
    click(&mut h, "Stage totals \u{2014} show stages");
    h.get_by_label_contains("Counter remainder: wall time not covered by these totals");
    press_the_i(
        &mut h,
        "the counter remainder",
        retrace::detail::UNACCOUNTED_HELP,
    );
}

/// The command profile says what the Buck path cost is when its "i" is pressed.
#[test]
fn the_buck_path_cost_has_an_i_beside_it() {
    use retrace::command_profile::BuckCriticalPath;
    use retrace::command_profile::CommandProfile;
    use retrace::command_profile::CriticalPathEntry;
    let profile = CommandProfile {
        critical_path: Some(BuckCriticalPath {
            entries: vec![CriticalPathEntry {
                duration_us: Some(100),
                total_us: Some(100),
                ..Default::default()
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut h = egui_kittest::Harness::builder()
        .with_size(egui::vec2(1100.0, 900.0))
        .build_ui_state(
            |ui, (profile, state)| {
                gui::command_ui::contents(ui, profile, state, None);
            },
            (profile, gui::command_ui::State::default()),
        );
    gui::set_up(&h.ctx);
    h.run();
    h.get_by_label_contains("Buck path cost ");
    press_the_i(
        &mut h,
        "the Buck path cost",
        "Sum of the reported CriticalPathEntry2 duration weights.",
    );
}

/// What each question of the record of commands that counts was asked for at most: the newest
/// last.
static LIMITS_ASKED: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// A record of commands that keeps how many commands it was asked for, and answers with that
/// many of the asker's own, up to twelve: the newest first, a minute apart.
fn record_that_counts(query: &retrace::remote::Query, _: &AtomicBool) -> retrace::remote::Answer {
    LIMITS_ASKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(query.limit);
    let commands: Vec<retrace::remote::Command> = (0..query.limit.min(12))
        .map(|nth| retrace::remote::Command {
            id: format!("5e6f7a8b-0000-4000-8000-0000000000{nth:02}"),
            command: "build".to_owned(),
            args: ["build", "fbcode//counted:target"]
                .map(str::to_owned)
                .to_vec(),
            started: Some(demo_now() - Duration::from_secs(60 * (nth as u64 + 2))),
            took: Some(Duration::from_secs(10)),
            outcome: retrace::types::Outcome::Success,
            host: format!("machine{nth}.example.com"),
            checkout: "/data/checkout".to_owned(),
            user: "me".to_owned(),
            log_bytes: 1024,
        })
        .collect();
    Ok(commands.into())
}

/// The list asks the record of commands for as many of the person's commands as the settings
/// say, and for as many of what a search finds. A list that got as many as it asked for says
/// that these are the newest. Saving another number in the Preferences reads the list again,
/// as Refresh does, and it then asks for that number: the command it was opened over stays.
///
/// The settings are the test's own, and say 10. Those of the process, which no test changes,
/// say 1,000: a list that went by them, or by no settings, would ask for 1,000.
#[test]
fn the_list_asks_for_as_many_commands_as_the_settings_say() {
    let asked = || {
        LIMITS_ASKED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    };
    let rows_from_the_record = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        h.query_all_by_label_contains(": /data/checkout").count()
    };
    let checkout = DemoCheckout::new();
    let ten = "[commands]\nmax_listed = 10\n";
    let settings = SettingsFile::new(Some(ten));
    put_in_use(retrace::config::parse(ten).unwrap().0);
    let mut app = ready_from(&checkout);
    // popups inside the window: what a popup shows is then the window's to find
    app.native_popups = false;
    let mut h = harness(app);
    settings.used_in(&h.ctx);
    // Opened once the window is up: the list reads the logs on a thread of its own, which
    // `settle` waits for.
    h.state_mut().open.chooser = Some(
        gui::open::Chooser::at_utc(demo_now())
            .asking(record_that_counts)
            .going_by(settings_in_use),
    );
    settle(&mut h);
    assert_eq!(
        asked(),
        [10],
        "as many as the settings say, not the built-in 1,000"
    );
    assert_eq!(rows_from_the_record(&h), 10);
    h.get_by_label_contains("your newest 10 invocations of the last 7 days, on every machine");
    press_the_i(
        &mut h,
        "what a search finds",
        "The list asks for 10 invocations at most, the newest first",
    );

    // A search is asked for as many as the list was.
    let input = h.get_by_role(egui::accesskit::Role::TextInput);
    input.focus();
    input.type_text("counted");
    settle(&mut h);
    h.get_by_label_contains("those of your newest 10 invocations that have this text");
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    assert_eq!(asked(), [10, 10]);
    h.get_by_label_contains("the newest 10 found in everyone's invocations of the last 7 days");

    // A save of another number has the list read again, and it asks for the number that the
    // settings now say. A save of another setting leaves the list as it is.
    // (opened as the View menu's item opens it: the list is over the menu here)
    gui::prefs_ui::open(&h.ctx);
    settle(&mut h);
    type_in_place(&mut h, "Limit", "5");
    click_and_settle(&mut h, "Save");
    assert_eq!(
        settings.text(),
        "[commands]\nmax_listed = 10\n\n[cache]\nmax_gb = 5.0\n"
    );
    assert_eq!(
        asked(),
        [10, 10],
        "another setting is saved, and the list is left as it is"
    );
    type_in_place(&mut h, gui::prefs_ui::ASK_FOR, "20");
    click_and_settle(&mut h, "Save");
    assert_eq!(
        settings.text(),
        "[commands]\nmax_listed = 20\n\n[cache]\nmax_gb = 5.0\n"
    );
    assert_eq!(settings_in_use().commands.listed(), 20);
    assert_eq!(
        asked(),
        [10, 10, 20],
        "the list is read again, and asks for as many as the settings say now"
    );
    assert_eq!(
        rows_from_the_record(&h),
        12,
        "every command that the record has"
    );

    // A list that is given no settings goes by those of the process, as a person's does:
    // 1,000, which no test changes.
    h.state_mut().open.chooser =
        Some(gui::open::Chooser::at_utc(demo_now()).asking(record_that_counts));
    settle(&mut h);
    assert_eq!(asked(), [10, 10, 20, 1000]);
    assert_eq!(rows_from_the_record(&h), 12);
    h.get_by_label_contains("your invocations of the last 7 days, on every machine");
}

/// The list of commands says what a search finds, and the Local cache popup where the cache
/// is, each when its "i" is pressed.
#[test]
fn the_list_and_the_local_cache_say_more_when_asked() {
    let checkout = DemoCheckout::new();
    let chooser = gui::open::Chooser::at_utc(demo_now()).asking(made_up_record);
    let mut h = empty_window_harness_with(chooser, checkout.root.clone(), None);
    settle(&mut h);
    press_the_i(
        &mut h,
        "what a search finds",
        "A search finds the invocations anyone ran in the last week",
    );

    let cache = DemoCache::new();
    let mut h = local_cache_harness(&cache);
    h.get_by_label("12.2 MiB in 3 commands");
    press_the_i(
        &mut h,
        "where the cache is",
        &cache.dir.display().to_string(),
    );
}

thread_local! {
    /// The settings that a Preferences window of this thread's test has put in use.
    static PUT_IN_USE: std::cell::RefCell<Vec<retrace::config::Settings>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Keeps the settings a Preferences window would put in use. A test never puts settings in use
/// for its process: every window drawn in the process reads them.
fn put_in_use(settings: retrace::config::Settings) {
    PUT_IN_USE.with(|kept| kept.borrow_mut().push(settings));
}

fn settings_put_in_use() -> Vec<retrace::config::Settings> {
    PUT_IN_USE.with(|kept| kept.borrow().clone())
}

/// The settings that are in use as this thread's test has it: the last that a Preferences
/// window put in use, and the built-in ones until then.
fn settings_in_use() -> retrace::config::Settings {
    settings_put_in_use()
        .pop()
        .unwrap_or_else(retrace::config::Settings::builtin)
}

/// A settings file of the test's own, in a directory that is removed when this is dropped.
struct SettingsFile {
    dir: tempfile::TempDir,
    file: PathBuf,
}

impl SettingsFile {
    /// A settings file that holds `text`, or none yet.
    fn new(text: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        if let Some(text) = text {
            std::fs::write(&file, text).unwrap();
        }
        Self { dir, file }
    }

    /// Has the Preferences window of `ctx` save to this file and keep what it would put in use.
    fn used_in(&self, ctx: &egui::Context) {
        gui::prefs_ui::save_to(
            ctx,
            gui::prefs_ui::Target {
                file: Some(self.file.clone()),
                in_use: settings_in_use,
                install: put_in_use,
            },
        );
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.file).unwrap()
    }
}

/// A window over the chain fixture with the Preferences window open on `settings`.
fn preferences_over(
    app: gui::Ready,
    settings: &SettingsFile,
) -> egui_kittest::Harness<'static, gui::Ready> {
    let mut h = harness(app);
    settings.used_in(&h.ctx);
    h.run();
    click(&mut h, "View");
    click(&mut h, gui::prefs_ui::ITEM);
    h
}

fn is_ticked<State>(h: &egui_kittest::Harness<'_, State>, label: &str) -> bool {
    h.get_by_label(label).accesskit_node().toggled() == Some(egui::accesskit::Toggled::True)
}

fn is_offered(h: &egui_kittest::Harness<'_, gui::Ready>, label: &str) -> bool {
    !h.get_by_label(label).accesskit_node().is_disabled()
}

/// Types `text` in the box named `label`, in place of what is in it.
fn type_in_place(h: &mut egui_kittest::Harness<'_, gui::Ready>, label: &str, text: &str) {
    h.get_by_label(label).focus();
    h.run();
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.get_by_label(label).type_text(text);
    h.run();
}

const FOR_COLOR_VISION: &str = "For color vision deficiency";
const IN_FLIGHT_STRIP: &str = "In-flight strip under the ruler";
const LANE_GUTTER: &str = "Lane gutter, the numbered column at the left";
const POPUPS_INSIDE: &str = "Inside the main window";

/// The Preferences window opens from the View menu on what the settings file says.
#[test]
fn the_preferences_window_shows_what_the_settings_file_says() {
    let settings = SettingsFile::new(Some(
        "[colors]\nscheme = \"color-vision-deficiency\"\n[appearance]\nrow_height = 20.0\n\
         lane_gutter = false\n[cache]\nmax_gb = 2.5\n",
    ));
    let mut h = preferences_over(ready_over("chain"), &settings);
    assert!(gui::prefs_ui::is_open(&h.ctx));
    assert!(is_ticked(&h, FOR_COLOR_VISION));
    assert!(!is_ticked(&h, "Built-in"));
    assert_eq!(h.get_by_label("Row height").value().as_deref(), Some("20"));
    assert_eq!(h.get_by_label("Limit").value().as_deref(), Some("2.5"));
    // the file does not say how many commands are listed: as many as the list asks for then
    assert_eq!(
        h.get_by_label(gui::prefs_ui::ASK_FOR).value().as_deref(),
        Some("1000")
    );
    assert!(is_ticked(&h, IN_FLIGHT_STRIP));
    assert!(!is_ticked(&h, LANE_GUTTER));
    // the file does not say where popups go, so they are windows of their own
    assert!(!is_ticked(&h, POPUPS_INSIDE));
    // nothing differs from the file yet
    assert!(!is_offered(&h, "Save"));
    assert!(!is_offered(&h, "Undo changes"));
    h.get_by_label("Save writes to the settings file.");
    snapshot(&mut h, "preferences");
    // where the file is differs from machine to machine: it is said when it is asked for
    press_the_i(
        &mut h,
        "where the settings file is",
        &settings.file.display().to_string(),
    );
}

/// A save writes the lines that changed, puts the file's settings in use, and the window takes
/// up what changed.
#[test]
fn saving_preferences_writes_the_file_and_puts_the_settings_in_use() {
    let settings = SettingsFile::new(Some("# mine\n[appearance]\nrow_height = 12.0 # tall\n"));
    let mut h = preferences_over(ready_over("chain"), &settings);
    let overview = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        h.state().minimap.as_ref().map(egui::TextureHandle::id)
    };
    let overview_before = overview(&h);
    assert!(overview_before.is_some());
    assert!(h.state().show_gutter);

    type_in_place(&mut h, "Row height", "20");
    h.get_by_label(LANE_GUTTER).click();
    click(&mut h, FOR_COLOR_VISION);
    assert!(is_offered(&h, "Save"));
    assert!(
        settings_put_in_use().is_empty(),
        "nothing is in use before a save"
    );
    click(&mut h, "Save");

    assert_eq!(
        settings.text(),
        "# mine\n[appearance]\nrow_height = 20.0 # tall\nlane_gutter = false\n\n[colors]\n\
         scheme = \"color-vision-deficiency\"\n"
    );
    let in_use = settings_put_in_use();
    assert_eq!(in_use.len(), 1);
    assert_eq!(
        in_use[0].scheme,
        retrace::config::Scheme::ColorVisionDeficiency
    );
    assert_eq!(in_use[0].appearance.row_height, Some(20.0));
    assert_eq!(in_use[0].appearance.lane_gutter, Some(false));
    assert_eq!(in_use[0].source.as_deref(), Some(settings.file.as_path()));

    // the window takes up what the save changed
    assert_eq!(h.state().row_h, 20.0);
    assert!(!h.state().show_gutter);
    assert!(h.state().show_conc, "what was not changed stays");
    assert_ne!(
        overview(&h),
        overview_before,
        "the overview is to be drawn again in the scheme's colors"
    );
    h.get_by_label("Saved, and in use from now on.");
    assert!(
        !is_offered(&h, "Save"),
        "the file now says what the window shows"
    );
    assert_eq!(h.get_by_label("Row height").value().as_deref(), Some("20"));
}

/// A settings file may also call the scheme `colorblind`. The window shows the scheme, and a
/// save that does not change the scheme leaves the file calling it that.
#[test]
fn a_settings_file_that_calls_the_scheme_colorblind_is_left_to_say_so() {
    let settings = SettingsFile::new(Some(
        "[colors]\nscheme = \"colorblind\" # mine\n[appearance]\nrow_height = 12.0\n",
    ));
    let mut h = preferences_over(ready_over("chain"), &settings);
    assert!(is_ticked(&h, FOR_COLOR_VISION));
    assert!(!is_ticked(&h, "Built-in"));
    assert!(
        !is_offered(&h, "Save"),
        "the window shows what the file says, so there is nothing to save"
    );

    type_in_place(&mut h, "Row height", "20");
    click(&mut h, "Save");
    assert_eq!(
        settings.text(),
        "[colors]\nscheme = \"colorblind\" # mine\n[appearance]\nrow_height = 20.0\n"
    );
    let in_use = settings_put_in_use();
    assert_eq!(in_use.len(), 1);
    assert_eq!(
        in_use[0].scheme,
        retrace::config::Scheme::ColorVisionDeficiency
    );
    assert!(is_ticked(&h, FOR_COLOR_VISION));

    // a scheme that is changed is written by its name
    click(&mut h, "Built-in");
    click(&mut h, "Save");
    click(&mut h, FOR_COLOR_VISION);
    click(&mut h, "Save");
    assert_eq!(
        settings.text(),
        "[colors]\nscheme = \"color-vision-deficiency\" # mine\n[appearance]\n\
         row_height = 20.0\n"
    );
}

/// A settings file that cannot be read at all is said to be that, and not to have an error:
/// the window offers nothing to change, and nothing to save.
#[test]
fn a_settings_file_that_cannot_be_read_is_said_to_be_that() {
    let settings = SettingsFile::new(None);
    std::fs::write(&settings.file, [b'[', 0xff, 0xfe, b']']).unwrap();
    let h = preferences_over(ready_over("chain"), &settings);
    h.get_by_label(
        "The settings file cannot be read, so it is left as it is: it holds something that is \
         not text. Put that right, or remove the file, and open Preferences again.",
    );
    assert!(!is_offered(&h, "Row height"));
    assert!(!is_offered(&h, "Save"));
}

/// A setting that a save leaves alone stays as it is in the window: a row height set with the
/// keys is not put back because the cache limit was saved.
#[test]
fn a_save_leaves_what_it_did_not_change_as_it_is_in_the_window() {
    let settings = SettingsFile::new(None);
    let mut app = ready_over("chain");
    app.row_h = 30.0;
    app.native_popups = false;
    let mut h = preferences_over(app, &settings);
    h.get_by_label("Save makes the settings file.");
    type_in_place(&mut h, "Limit", "5");
    click(&mut h, "Save");
    assert_eq!(settings.text(), "[cache]\nmax_gb = 5.0\n");
    assert_eq!(settings_put_in_use()[0].cache.max_gb, Some(5.0));
    assert_eq!(h.state().row_h, 30.0);
    assert!(!h.state().native_popups);
    h.get_by_label("Save writes to the settings file.");

    // popups, which the file says the other way round
    click(&mut h, POPUPS_INSIDE);
    click(&mut h, "Save");
    assert_eq!(
        settings.text(),
        "[cache]\nmax_gb = 5.0\n\n[behavior]\nnative_popups = false\n"
    );
    assert!(!h.state().native_popups);
    assert_eq!(settings_put_in_use().len(), 2);
}

/// What a window takes up of a save, setting by setting: only what the save changed.
#[test]
fn a_window_takes_up_only_what_a_save_changed() {
    use retrace::prefs::Prefs;
    let before = Prefs::of(&retrace::config::Settings::builtin());
    let take_up = |now: Prefs| {
        let mut app = ready_over("chain");
        // as a person left the window: not as the settings file has it
        app.row_h = 30.0;
        app.show_conc = false;
        app.show_gutter = false;
        app.native_popups = false;
        app.take_up(&gui::prefs_ui::Applied {
            before,
            now,
            recolored: false,
        });
        (app.row_h, app.show_conc, app.show_gutter, app.native_popups)
    };
    let untouched = (30.0, false, false, false);
    assert_eq!(take_up(before), untouched);
    assert_eq!(
        take_up(Prefs {
            row_height: 20.0,
            ..before
        }),
        (20.0, false, false, false)
    );
    // the file's settings are taken up, whichever way they changed
    let off = Prefs {
        concurrency_strip: false,
        lane_gutter: false,
        popups_inside: true,
        ..before
    };
    assert_eq!(take_up(off), untouched);
    // and back: each is taken up from a window that has it the other way
    let mut app = ready_over("chain");
    app.show_conc = false;
    app.show_gutter = false;
    app.native_popups = false;
    app.take_up(&gui::prefs_ui::Applied {
        before: off,
        now: before,
        recolored: false,
    });
    assert!(app.show_conc, "the in-flight strip is drawn again");
    assert!(app.show_gutter, "the lane gutter is drawn again");
    assert!(app.native_popups, "popups are windows of their own again");
    // one of them alone
    let mut app = ready_over("chain");
    app.take_up(&gui::prefs_ui::Applied {
        before,
        now: Prefs {
            concurrency_strip: false,
            ..before
        },
        recolored: false,
    });
    assert!(!app.show_conc && app.show_gutter);
    let mut app = ready_over("chain");
    app.take_up(&gui::prefs_ui::Applied {
        before,
        now: Prefs {
            lane_gutter: false,
            ..before
        },
        recolored: false,
    });
    assert!(app.show_conc && !app.show_gutter);
    assert_eq!(
        take_up(Prefs {
            cache_max_gb: 5.0,
            max_listed: 250,
            scheme: retrace::config::Scheme::ColorVisionDeficiency,
            ..before
        }),
        untouched
    );
}

/// The settings file can say more than is in use: another retrace saved to it, or it was
/// changed by hand. A save puts all it says in use, and the window takes up all of that, and
/// not only what was changed in the Preferences window.
#[test]
fn a_save_takes_up_what_the_file_says_that_was_not_in_use() {
    let settings = SettingsFile::new(Some(
        "[appearance]\nrow_height = 20.0\n[colors.class]\nobject = \"#ff0000\"\n",
    ));
    let mut h = preferences_over(ready_over("chain"), &settings);
    let overview = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        h.state().minimap.as_ref().map(egui::TextureHandle::id)
    };
    let overview_before = overview(&h);
    assert!(overview_before.is_some());
    assert_eq!(h.get_by_label("Row height").value().as_deref(), Some("20"));
    assert_eq!(h.state().row_h, 11.0, "what the file says is not in use");

    type_in_place(&mut h, "Limit", "5");
    click(&mut h, "Save");
    assert_eq!(settings_put_in_use().len(), 1);
    assert_eq!(h.state().row_h, 20.0, "the file's row height is in use now");
    assert_ne!(
        overview(&h),
        overview_before,
        "the overview is to be drawn again: a class has another color, in the same scheme"
    );

    // a second save finds all of that in use, and changes the limit alone
    h.state_mut().row_h = 30.0;
    let overview_then = overview(&h);
    type_in_place(&mut h, "Limit", "6");
    click(&mut h, "Save");
    assert_eq!(settings_put_in_use().len(), 2);
    assert_eq!(h.state().row_h, 30.0);
    assert_eq!(overview(&h), overview_then);
}

/// A saved row height leaves the lane that is at the top of the view at its top: the person
/// goes on looking at the lanes they were looking at.
#[test]
fn a_saved_row_height_keeps_the_place_in_the_lanes() {
    use retrace::prefs::Prefs;
    let before = Prefs::of(&retrace::config::Settings::builtin());
    let mut app = ready_over("chain");
    // lane 40 is at the top of the view, in rows that the keys made lower than the file's
    app.row_h = 10.0;
    app.scroll = 400.0;
    app.take_up(&gui::prefs_ui::Applied {
        before,
        now: Prefs {
            row_height: 20.0,
            ..before
        },
        recolored: false,
    });
    assert_eq!(app.row_h, 20.0);
    assert_eq!(app.scroll, 800.0, "lane 40 is still at the top");

    // a save of something else leaves the place as it is
    app.take_up(&gui::prefs_ui::Applied {
        before,
        now: Prefs {
            cache_max_gb: 5.0,
            ..before
        },
        recolored: false,
    });
    assert_eq!((app.row_h, app.scroll), (20.0, 800.0));
}

/// With the window open, the View menu's item leaves it as it is: what was typed and not yet
/// saved is still there.
#[test]
fn the_menu_item_leaves_an_open_preferences_window_as_it_is() {
    let settings = SettingsFile::new(None);
    let mut h = preferences_over(ready_over("chain"), &settings);
    type_in_place(&mut h, "Row height", "20");
    click(&mut h, LANE_GUTTER);
    // the window lies over the menu bar here, so the menu is opened as a screen reader
    // opens it
    h.get_by_label("View").click_accesskit();
    h.run();
    click(&mut h, gui::prefs_ui::ITEM);
    assert!(gui::prefs_ui::is_open(&h.ctx));
    assert_eq!(h.get_by_label("Row height").value().as_deref(), Some("20"));
    assert!(!is_ticked(&h, LANE_GUTTER));
    assert!(is_offered(&h, "Save"));
}

/// A number that cannot be is said under the buttons, and is not saved.
#[test]
fn a_number_that_cannot_be_a_setting_is_said_and_not_saved() {
    let text = "[appearance]\nrow_height = 12.0\n";
    let settings = SettingsFile::new(Some(text));
    let mut h = preferences_over(ready_over("chain"), &settings);
    for (typed, said) in [
        ("100", "The row height is a number from 3 to 48."),
        ("2.9", "The row height is a number from 3 to 48."),
        ("tall", "The row height is a number from 3 to 48."),
        ("", "The row height is a number from 3 to 48."),
        (
            "12,5",
            "The row height is a number from 3 to 48. It is written without a comma: 2.5 for two \
             and a half.",
        ),
    ] {
        type_in_place(&mut h, "Row height", typed);
        h.get_by_label(said);
        assert!(!is_offered(&h, "Save"), "{typed}");
    }
    type_in_place(&mut h, "Row height", "48");
    assert!(is_offered(&h, "Save"));
    for typed in ["-1", "inf", "lots"] {
        type_in_place(&mut h, "Limit", typed);
        h.get_by_label("The cache limit is a number of GiB, 0 or more.");
        assert!(!is_offered(&h, "Save"), "{typed}");
    }
    type_in_place(&mut h, "Limit", "2,5");
    h.get_by_label(
        "The cache limit is a number of GiB, 0 or more. It is written without a comma: 2.5 for \
         two and a half.",
    );
    assert!(!is_offered(&h, "Save"));
    type_in_place(&mut h, "Limit", "0");
    assert!(is_offered(&h, "Save"));
    for typed in ["9", "5001", "0", "-3", "2.5", "many", "", "1,00", "5,001"] {
        type_in_place(&mut h, gui::prefs_ui::ASK_FOR, typed);
        h.get_by_label("The most commands to ask for is a whole number from 10 to 5000.");
        assert!(!is_offered(&h, "Save"), "{typed}");
    }
    // with its comma too, as the list itself writes the number
    for typed in ["10", "5000", "1,000", "5,000"] {
        type_in_place(&mut h, gui::prefs_ui::ASK_FOR, typed);
        assert!(is_offered(&h, "Save"), "{typed}");
    }
    assert_eq!(settings.text(), text);
    assert!(settings_put_in_use().is_empty());
}

/// A limit typed as "-0" is 0, which is no limit: it is written as 0 and shown as 0.
#[test]
fn a_limit_of_minus_zero_is_saved_as_zero() {
    let settings = SettingsFile::new(Some("[cache]\nmax_gb = 5\n"));
    let mut h = preferences_over(ready_over("chain"), &settings);
    type_in_place(&mut h, "Limit", "-0");
    click(&mut h, "Save");
    assert_eq!(settings.text(), "[cache]\nmax_gb = 0.0\n");
    assert_eq!(h.get_by_label("Limit").value().as_deref(), Some("0"));
    h.get_by_label("Saved, and in use from now on.");
}

/// Undo changes shows again what the file says, and what a save came to is said only until a
/// setting is changed again.
#[test]
fn undo_changes_shows_again_what_the_settings_file_says() {
    let settings = SettingsFile::new(None);
    let mut h = preferences_over(ready_over("chain"), &settings);
    h.get_by_label(LANE_GUTTER).click();
    type_in_place(&mut h, "Row height", "20");
    assert!(is_offered(&h, "Undo changes"));
    click(&mut h, "Undo changes");
    assert!(is_ticked(&h, LANE_GUTTER));
    assert_eq!(h.get_by_label("Row height").value().as_deref(), Some("11"));
    assert!(!is_offered(&h, "Save"));
    assert!(!settings.file.exists());

    click(&mut h, LANE_GUTTER);
    click(&mut h, "Save");
    h.get_by_label("Saved, and in use from now on.");
    click(&mut h, LANE_GUTTER);
    assert!(
        h.query_by_label("Saved, and in use from now on.").is_none(),
        "the window no longer shows what was saved"
    );
}

/// A settings file that has an error is shown as one, and nothing can be set over it.
#[test]
fn a_settings_file_with_an_error_cannot_be_saved_over() {
    let text = "[appearance\nrow_height = 12.0\n";
    let settings = SettingsFile::new(Some(text));
    let mut h = preferences_over(ready_over("chain"), &settings);
    // where the error is, on one line
    h.get_by_label(
        "The settings file has an error, so it is left as it is: TOML parse error at line 1, \
         column 12. Put that right, or remove the file, and open Preferences again.",
    );
    for control in [
        "Built-in",
        "Row height",
        LANE_GUTTER,
        "Limit",
        "Save",
        "Undo changes",
    ] {
        assert!(!is_offered(&h, control), "{control}");
    }
    assert_eq!(settings.text(), text);
    // why comes first: all the window has under it is greyed
    let why = h
        .get_by_label_contains("The settings file has an error")
        .rect();
    assert!(why.bottom() <= h.get_by_label("Colors").rect().top());
    // the window opens taller by the room that takes: its last line is in view all the same
    let window = h
        .ctx
        .memory(|memory| memory.area_rect(egui::Id::new(("popup", gui::prefs_ui::TITLE))))
        .expect("the Preferences window");
    let inside = window.bottom() - f32::from(h.ctx.global_style().spacing.window_margin.bottom);
    let last = h.get_by_label("Undo changes").rect();
    assert!(
        last.bottom() <= inside,
        "the buttons are cut off by the end of the window: {last:?} in {window:?}"
    );
    h.remove_cursor();
    h.run();
    snapshot(&mut h, "preferences_file_with_an_error");
}

/// A settings file that is read-only is left as it is, and the window says why.
#[test]
fn a_read_only_settings_file_is_left_alone_and_the_window_says_why() {
    let text = "[cache]\nmax_gb = 5\n";
    let mut settings = SettingsFile::new(None);
    // in a directory whose name makes what the window says of the file several lines long
    let long = "with-my-other-settings-".repeat(9);
    settings.file = settings.dir.path().join(long).join("config.toml");
    std::fs::create_dir_all(settings.file.parent().unwrap()).unwrap();
    std::fs::write(&settings.file, text).unwrap();
    let mut read_only = std::fs::metadata(&settings.file).unwrap().permissions();
    read_only.set_readonly(true);
    std::fs::set_permissions(&settings.file, read_only).unwrap();
    let mut h = preferences_over(ready_over("chain"), &settings);
    type_in_place(&mut h, "Limit", "6");
    click(&mut h, "Save");
    h.get_by_label(&format!(
        "The settings file could not be written: {}: it is read-only.",
        settings.file.display()
    ));
    // all of it is in view, though it is longer than the window was made for
    let said = h.get_by_label_contains("could not be written").rect();
    let window = h
        .get_by_role_and_label(egui::accesskit::Role::Window, gui::prefs_ui::TITLE)
        .rect();
    assert!(
        window.contains_rect(said),
        "{said:?} is not all in {window:?}"
    );
    assert_eq!(settings.text(), text);
    assert!(settings_put_in_use().is_empty());
    assert!(
        is_offered(&h, "Save"),
        "what was asked is still there to save"
    );
}

/// A settings file that says what this retrace does not use is not a file with an error. The
/// window shows what the rest of the file says and takes changes, says each thing that is not
/// used, and a save leaves those lines as they are. Where the file gives a setting a number
/// that the setting cannot take, the window says so and shows the built-in number.
#[test]
fn the_preferences_say_what_the_settings_file_says_that_is_not_used() {
    let text = "[cache]\nmax_gb = 40\n[later]\nmost = 250\n[commands]\nmax_listed = 7\n";
    let later = "this retrace knows no section `[later]` (it knows the sections colors, \
                 appearance, behavior, links, cache, commands), so it is not used";
    let seven = "[commands] max_listed: 7 is outside 10 to 5000, so it is not used";
    let settings = SettingsFile::new(Some(text));
    let mut h = preferences_over(ready_over("chain"), &settings);
    h.get_by_label(gui::prefs_ui::NOT_USED);
    h.get_by_label(later);
    h.get_by_label(seven);
    assert_eq!(h.get_by_label("Limit").value().as_deref(), Some("40"));
    assert_eq!(
        h.get_by_label(gui::prefs_ui::ASK_FOR).value().as_deref(),
        Some("1000"),
        "the built-in number, in place of one that is not used"
    );
    for control in ["Built-in", "Row height", "Limit", gui::prefs_ui::ASK_FOR] {
        assert!(is_offered(&h, control), "{control}");
    }
    h.event(egui::Event::PointerGone);
    h.run();
    snapshot(&mut h, "preferences_not_used");

    type_in_place(&mut h, gui::prefs_ui::ASK_FOR, "2,500");
    click(&mut h, "Save");
    h.get_by_label("Saved, and in use from now on.");
    assert_eq!(
        settings.text(),
        "[cache]\nmax_gb = 40\n[later]\nmost = 250\n[commands]\nmax_listed = 2500\n",
        "the section that is not used is as it was"
    );
    let in_use = settings_in_use();
    assert_eq!(in_use.cache.max_gb, Some(40.0));
    assert_eq!(in_use.commands.listed(), 2500);
    assert_eq!(
        h.get_by_label(gui::prefs_ui::ASK_FOR).value().as_deref(),
        Some("2500")
    );
    h.get_by_label(later);
    assert!(
        h.query_by_label(seven).is_none(),
        "the file's number is one that the setting takes now"
    );
}

/// With nothing in the settings file that is not used, the window has no line about it.
#[test]
fn the_preferences_say_nothing_of_a_settings_file_that_is_used_whole() {
    let settings = SettingsFile::new(Some("[cache]\nmax_gb = 40\n"));
    let h = preferences_over(ready_over("chain"), &settings);
    assert_eq!(h.get_by_label("Limit").value().as_deref(), Some("40"));
    assert!(h.query_by_label(gui::prefs_ui::NOT_USED).is_none());
}

/// Shift+Esc closes the Preferences window with the other popups.
#[test]
fn shift_escape_closes_the_preferences_window() {
    let settings = SettingsFile::new(None);
    let mut h = preferences_over(ready_over("chain"), &settings);
    assert!(gui::prefs_ui::is_open(&h.ctx));
    h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Escape);
    h.run();
    assert!(!gui::prefs_ui::is_open(&h.ctx));
    assert!(h.query_by_label("Row height").is_none());
}

/// The window with no command has the Preferences window too, under the same menu.
#[test]
fn the_window_with_no_command_has_the_preferences_window() {
    let settings = SettingsFile::new(None);
    let checkout = DemoCheckout::new();
    // tall enough for the whole Preferences window: a click on what is off the screen does
    // nothing
    let mut h = empty_window_harness_sized(
        gui::open::Chooser::at_utc(demo_now()),
        checkout.root.clone(),
        None,
        egui::vec2(1100.0, 800.0),
    );
    settings.used_in(&h.ctx);
    settle(&mut h);
    click_and_settle(&mut h, "View");
    click_and_settle(&mut h, gui::prefs_ui::ITEM);
    assert!(gui::prefs_ui::is_open(&h.ctx));
    click_and_settle(&mut h, FOR_COLOR_VISION);
    click_and_settle(&mut h, "Save");
    assert_eq!(
        settings.text(),
        "[colors]\nscheme = \"color-vision-deficiency\"\n"
    );
    let in_use = settings_put_in_use();
    assert_eq!(in_use.len(), 1);
    assert_eq!(
        in_use[0].scheme,
        retrace::config::Scheme::ColorVisionDeficiency
    );
    h.get_by_label("Saved, and in use from now on.");

    h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Escape);
    settle(&mut h);
    assert!(!gui::prefs_ui::is_open(&h.ctx));
}

/// Gives the fixture's run the name of the machine it ran on, as the trace of a real build has.
fn name_the_build_machine(app: &mut gui::Ready, machine: &str) {
    let tr = Arc::get_mut(&mut app.tr).expect("nothing else holds the trace yet");
    let run = tr
        .run_ids
        .first()
        .cloned()
        .unwrap_or_else(|| "aaaa-bbbb".to_owned());
    match tr.runs.iter_mut().find(|info| info.run == run) {
        Some(info) => info.hostname = Some(machine.to_owned()),
        None => tr.runs.push(retrace::types::RunInfo {
            run,
            hostname: Some(machine.to_owned()),
            ..Default::default()
        }),
    }
}

/// The composition bar under the critical path zooms under the wheel as the strip of steps
/// does, names a piece once it is wide enough to hold the name, and shows the piece's box when
/// it is pointed at.
#[test]
fn the_composition_bar_zooms_names_and_explains_its_pieces() {
    // chain fixture: its critical path is 16% RE queue and 83% execution
    let mut app = ready_over("chain");
    name_the_build_machine(&mut app, "my-laptop");
    app.panels.cp = true;
    let mut h = harness(app);
    h.run();
    let bar = h
        .get_by_label("Counter composition of the critical path")
        .rect();
    assert!(
        h.state().cp_shares_view.vw.is_none(),
        "the bar should start out with all of it in view"
    );

    let over_execution = egui::pos2(bar.left() + bar.width() * 0.6, bar.center().y);
    h.event(egui::Event::PointerMoved(over_execution));
    // a tooltip comes up a few frames after the pointer stops
    h.run_steps(10);
    // The box of the piece: what it is, then its time by where the path's steps ran.
    h.get_by_label("Execution: 4.9 ms (83% of this bar)");
    h.get_by_label("Running each step's command.");
    h.get_by_label("Where the step ran");
    h.get_by_label("On RE workers");
    // the machine by its name, which the trace gives
    h.get_by_label("On my-laptop");
    // The fixture's log has no CPU time, and each line says so.
    assert_eq!(h.query_all_by_label("not recorded").count(), 2);
    h.get_by_label_contains("Longest: ");
    // How the bar is moved is said in the line above it, and not in the box.
    h.get_by_label_contains("Wheel or pinch to zoom, drag to pan, double-click to fit.");
    assert!(h.query_by_label_contains("measured by").is_none());

    h.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, 600.0),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
    });
    h.run_steps(10);
    let zoomed = h
        .state()
        .cp_shares_view
        .vw
        .expect("the wheel over the bar should zoom it");
    assert!(
        zoomed < 5_850.0,
        "the view should hold less than the whole 5.85 ms path, not {zoomed}"
    );
    snapshot(&mut h, "cp_shares_zoomed");
}

/// A directory laid out as the local cache is, with three commands in it. Removed when dropped.
struct DemoCache {
    dir: PathBuf,
    _scratch: tempfile::TempDir,
}

const CACHED_BUILD: &str = "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83";
const CACHED_TEST: &str = "9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94";
const CACHED_OLD: &str = "3d4e5f60-7182-493a-a4b5-c6d7e8f9012a";

impl DemoCache {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let cache = Self {
            dir: scratch.path().to_path_buf(),
            _scratch: scratch,
        };
        // sizes, and times fixed against `demo_now`, so the popup draws the same on every run
        let day = 24 * 3600;
        cache.command(
            CACHED_BUILD,
            // as in real traces: the program by its path, and options before the subcommand
            Some(&[
                "/usr/local/bin/buck2",
                "--agent-context",
                "reason=demo",
                "build",
                "--show-output",
                "@fbcode//mode/opt",
                "fbcode//demo:lib",
            ]),
            3 << 20,
            2 * 3600,
        );
        cache.command(
            CACHED_TEST,
            Some(&["buck2", "test", "fbcode//demo:lib-unittest"]),
            200 << 10,
            3 * day,
        );
        cache.command(CACHED_OLD, None, 9 << 20, 60 * day);
        cache
    }

    /// A command of `bytes` bytes in all, last written `age` seconds before [`demo_now`]:
    /// its conversion, whose note has the command line `args`, or with none a file of that
    /// name that is no conversion.
    fn command(&self, id: &str, args: Option<&[&str]>, bytes: usize, age: u64) {
        let conversion = self.dir.join(format!("{id}.retrace"));
        match args {
            Some(args) => {
                let made =
                    retrace::ingest::testlog::conversion_file(&self.dir, id, args, bytes as u64);
                assert_eq!(made, conversion);
            }
            None => std::fs::write(&conversion, vec![b' '; bytes]).unwrap(),
        }
        assert_eq!(std::fs::metadata(&conversion).unwrap().len(), bytes as u64);
        let lock = self.dir.join(format!("{id}-ingest.lock"));
        std::fs::write(&lock, b"").unwrap();
        for path in [conversion, lock] {
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(demo_now() - Duration::from_secs(age))
                .unwrap();
        }
    }

    fn has(&self, id: &str) -> bool {
        self.dir.join(format!("{id}.retrace")).exists()
    }
}

/// A harness over a build with the Local cache popup open over it on `cache`, as Open → Local
/// cache… leaves it.
fn local_cache_harness(cache: &DemoCache) -> egui_kittest::Harness<'static, gui::Ready> {
    local_cache_harness_over(ready(), cache)
}

/// [`local_cache_harness`], over the build `app` has on screen.
fn local_cache_harness_over(
    mut app: gui::Ready,
    cache: &DemoCache,
) -> egui_kittest::Harness<'static, gui::Ready> {
    app.open.cache_dir = Some(cache.dir.clone());
    let mut h = harness(app);
    assert!(h.state().open.cache.is_none());
    click_button(&mut h, "Open");
    h.get_by_label("Local cache\u{2026}").click();
    // the popup has a worker thread list the cache, and asks for frames until that is in
    settle(&mut h);
    assert!(
        h.state().open.cache.is_some(),
        "the Local cache item of the Open menu should open the popup"
    );
    // the popup the menu opened tells ages by this machine's clock, and a picture needs a fixed one
    h.state_mut().open.cache = Some(gui::cache_ui::CacheView::open_at(
        cache.dir.clone(),
        Some(demo_now()),
    ));
    settle(&mut h);
    h
}

/// Open → Local cache… lists what the cache holds, largest first, and Remove takes one command
/// out of it.
#[test]
fn the_local_cache_popup_lists_the_cache_and_removes_a_command() {
    let cache = DemoCache::new();
    let mut h = local_cache_harness(&cache);
    h.get_by_label("12.2 MiB in 3 commands");
    h.get_by_label("build fbcode//demo:lib");
    h.get_by_label("command line not recorded");
    // the pointer is drawn where the menu item was clicked, which is on top of the list
    h.event(egui::Event::PointerMoved(egui::pos2(700.0, 300.0)));
    h.run();
    snapshot(&mut h, "local_cache");

    click_and_settle(&mut h, &format!("Remove {CACHED_OLD}"));
    assert!(!cache.has(CACHED_OLD), "the command's files should be gone");
    assert!(cache.has(CACHED_BUILD) && cache.has(CACHED_TEST));
    h.get_by_label("3.2 MiB in 2 commands");
    h.get_by_label_contains("9.0 MiB");

    // Another retrace can take a command out of the cache while the popup still lists it.
    for file in [".retrace", "-ingest.lock"] {
        std::fs::remove_file(cache.dir.join(format!("{CACHED_TEST}{file}"))).unwrap();
    }
    click_and_settle(&mut h, &format!("Remove {CACHED_TEST}"));
    h.get_by_label(&format!("{CACHED_TEST} was no longer in the cache."));
    h.get_by_label("3.0 MiB in 1 command");

    h.key_press(egui::Key::Escape);
    h.run();
    assert!(
        h.state().open.cache.is_none(),
        "Escape should close the popup"
    );
}

/// Open in a row asks the window for that command as the cache holds it, so that whoever is
/// clearing the cache out can see what it is. The popup stays, for the next one.
#[test]
fn the_local_cache_popup_opens_a_command_to_show_what_it_is() {
    let cache = DemoCache::new();
    let mut h = local_cache_harness(&cache);
    assert!(h.state().open.req.is_none());
    click(&mut h, &format!("Open {CACHED_TEST}"));
    let conversion = cache.dir.join(format!("{CACHED_TEST}.retrace"));
    assert!(
        matches!(&h.state().open.req, Some(gui::open::Request::Trace(path)) if *path == conversion),
        "Open should ask for the conversion the cache holds, with nothing converted or fetched"
    );
    assert!(
        h.state().open.cache.is_some(),
        "the popup should stay open: the next command is looked at from it"
    );

    // A command the cache has no conversion of is opened by its Command ID.
    h.state_mut().open.req = None;
    std::fs::remove_file(cache.dir.join(format!("{CACHED_OLD}.retrace"))).unwrap();
    click(&mut h, &format!("Open {CACHED_OLD}"));
    assert!(
        matches!(
            &h.state().open.req,
            Some(gui::open::Request::Ingest(retrace::ingest::Source::TraceId(id), _))
                if id == CACHED_OLD
        ),
        "with no conversion in the cache the command is opened by its Command ID"
    );

    // So is a command whose conversion another version of the converter made: its file is
    // listed, and is not opened as it is.
    h.state_mut().open.req = None;
    let mut bytes = std::fs::read(&conversion).unwrap();
    let version = b"\"conversion_version\":";
    let at = bytes
        .windows(version.len())
        .position(|part| part == version);
    bytes[at.unwrap() + version.len()] += 1;
    std::fs::write(&conversion, bytes).unwrap();
    click(&mut h, &format!("Open {CACHED_TEST}"));
    assert!(
        matches!(
            &h.state().open.req,
            Some(gui::open::Request::Ingest(retrace::ingest::Source::TraceId(id), _))
                if id == CACHED_TEST
        ),
        "a conversion of another version is converted again from the command's log"
    );
}

/// The command the window shows is one of the cache's when it was opened by its Command ID. It
/// is not opened over itself.
#[test]
fn the_local_cache_popup_does_not_open_the_command_on_screen_over_itself() {
    let cache = DemoCache::new();
    let mut app = ready();
    let on_screen = cache.dir.join(format!("{CACHED_BUILD}.retrace"));
    Arc::get_mut(&mut app.tr)
        .expect("nothing else should hold the trace before the window is drawn")
        .path = on_screen.display().to_string();
    let h = local_cache_harness_over(app, &cache);
    assert!(
        h.get_by_label(&format!("Open {CACHED_BUILD}"))
            .accesskit_node()
            .is_disabled(),
        "the command on screen should have no Open to click"
    );
    assert!(
        !h.get_by_label(&format!("Open {CACHED_TEST}"))
            .accesskit_node()
            .is_disabled(),
        "every other command should have one"
    );
}

/// A command that a retrace window has open cannot be removed, one at a time or all at once.
#[test]
fn the_local_cache_popup_leaves_a_command_that_is_open_alone() {
    let cache = DemoCache::new();
    // what a window holds while the command is on screen
    let on_screen =
        std::fs::File::create(cache.dir.join(format!("{CACHED_BUILD}-view.lock"))).unwrap();
    on_screen.lock_shared().unwrap();
    let mut h = local_cache_harness(&cache);
    assert!(
        h.get_by_label(&format!("Remove {CACHED_BUILD}"))
            .accesskit_node()
            .is_disabled(),
        "a command in use should have no Remove to click"
    );

    click(&mut h, "Remove all\u{2026}");
    assert!(
        cache.has(CACHED_TEST) && cache.has(CACHED_OLD),
        "Remove all should ask before it removes anything"
    );
    h.get_by_label_contains("Remove all 2 commands that are not in use");
    click_and_settle(&mut h, "Remove them");
    assert!(!cache.has(CACHED_TEST) && !cache.has(CACHED_OLD));
    assert!(cache.has(CACHED_BUILD), "the command in use should stay");
    h.get_by_label("3.0 MiB in 1 command");
    drop(on_screen);
}

/// While another retrace is removing from the cache, the popup cannot list it. It says that it
/// is reading, goes on drawing, and starts nothing else; once the cache is free it lists it.
#[test]
fn the_local_cache_popup_does_not_stand_still_while_the_cache_is_busy() {
    let cache = DemoCache::new();
    // what a retrace holds for as long as it removes from the cache
    let busy = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(cache.dir.join("retrace-cache.lock"))
        .unwrap();
    busy.lock().unwrap();

    let mut h = harness(ready());
    h.state_mut().open.cache = Some(gui::cache_ui::CacheView::open_at(
        cache.dir.clone(),
        Some(demo_now()),
    ));
    // the listing cannot finish, and each of these frames is drawn all the same
    for _ in 0..5 {
        h.step();
    }
    h.get_by_label("Reading the cache\u{2026}");
    assert!(
        h.get_by_role_and_label(egui::accesskit::Role::Button, "Refresh")
            .accesskit_node()
            .is_disabled(),
        "nothing else should be started while a job is under way"
    );

    busy.unlock().unwrap();
    settle(&mut h);
    h.get_by_label("12.2 MiB in 3 commands");
    assert!(
        !h.get_by_role_and_label(egui::accesskit::Role::Button, "Refresh")
            .accesskit_node()
            .is_disabled()
    );
}

// ---- a window that a program can drive ----

/// A window over `app` that a program can drive, drawn as the real one is: the driver serves
/// the program first, then come its strip, the window itself, and the program's notes.
fn driven(app: gui::Ready) -> (egui_kittest::Harness<'static, gui::Ready>, Driver) {
    // a quarter of a second to a frame and a pixel to a point, as the other windows of these
    // tests have
    driven_on(app, 0.25, 1.0)
}

/// [`driven`], with `frame` seconds from each frame to the next, on a screen that draws
/// `pixels` to a point. At a sixtieth of a second, something that fades in is seen to: a
/// quarter of a second is longer than a fade.
fn driven_on(
    app: gui::Ready,
    frame: f32,
    pixels: f32,
) -> (egui_kittest::Harness<'static, gui::Ready>, Driver) {
    driven_with(app, frame, pixels, None)
}

/// [`driven_on`], for a window that draws pictures of itself. Its driver is given the
/// renderer that the harness paints with, as the driver of a real window is given the one
/// that paints the window.
fn driven_drawing(
    app: gui::Ready,
    frame: f32,
    pixels: f32,
) -> (egui_kittest::Harness<'static, gui::Ready>, Driver) {
    let renderer = egui_kittest::wgpu::create_render_state(
        egui_kittest::wgpu::default_wgpu_setup(),
        eframe::egui_wgpu::RendererOptions::PREDICTABLE,
    );
    driven_with(app, frame, pixels, Some(renderer))
}

fn driven_with(
    app: gui::Ready,
    frame: f32,
    pixels: f32,
    renderer: Option<eframe::egui_wgpu::RenderState>,
) -> (egui_kittest::Harness<'static, gui::Ready>, Driver) {
    let mut builder = egui_kittest::Harness::builder()
        .with_size(egui::vec2(1450.0, 900.0))
        .with_pixels_per_point(pixels)
        .with_options(snapshot_options())
        .with_step_dt(frame)
        // a second, as with the frames of a quarter of one
        .with_max_steps((1.0 / frame).ceil() as u64);
    if let Some(renderer) = &renderer {
        let paints = egui_kittest::wgpu::WgpuTestRenderer::from_render_state(renderer.clone());
        builder = builder.renderer(paints);
    }
    let mut h = builder.build_ui_state(
        |ui, app| {
            let driver = Driver::install(ui.ctx());
            driver.serve(ui.ctx(), app);
            driver.banner(ui);
            gui::update_ready(app, ui);
            driver.notes(ui.ctx(), app);
        },
        app,
    );
    gui::set_up(&h.ctx);
    // A window that opens with a list to read has a worker thread read it, and asks for
    // frames until that is done, however long a busy machine takes over it.
    settle(&mut h);
    // told its title as the real window is: what the title bar says of the command on screen
    let driver = gui::driver::of(&h.ctx)
        .expect("the window should have a driver")
        .titled(&h.state().title())
        // What the strip says once "Stop it" was pressed is looked at by these tests, however
        // long a slow machine takes to get to the looking. The test of the strip's going
        // says how long it stays.
        .strip_stays(Duration::from_secs(3600))
        // So is what the window does while it is in a program's hands, and what its strip
        // says then. A test that has the person act once the window is theirs again says
        // that it is.
        .hands_off(Duration::from_secs(3600));
    let driver = match renderer {
        // the harness paints the window over nothing
        Some(renderer) => driver.draws_with(gui::offscreen::WithRenderer {
            renderer,
            made_with: eframe::egui_wgpu::RendererOptions::PREDICTABLE,
            ground: [0.0; 4],
        }),
        None => driver,
    };
    (h, driver)
}

/// Asks the window for `request` as a program does, and draws frames until it answers.
fn ask(
    h: &mut egui_kittest::Harness<'_, gui::Ready>,
    driver: &Driver,
    request: Request,
) -> drive::Reply {
    let answer = driver.submit(request);
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        h.step();
        if let Ok(reply) = answer.try_recv() {
            return reply;
        }
    }
    panic!("the window did not answer");
}

/// Asks the window for `request`, which it is to carry out.
fn done(
    h: &mut egui_kittest::Harness<'_, gui::Ready>,
    driver: &Driver,
    request: Request,
) -> drive::Reply {
    let reply = ask(h, driver, request.clone());
    assert!(reply.ok, "{request:?} was not done: {reply:?}");
    reply
}

/// Asks the window for `request`, which it is not to carry out. Returns why it did not.
fn not_done(
    h: &mut egui_kittest::Harness<'_, gui::Ready>,
    driver: &Driver,
    request: Request,
) -> String {
    let reply = ask(h, driver, request.clone());
    assert!(!reply.ok, "{request:?} was done: {reply:?}");
    reply.error.expect("a request that is not done says why")
}

/// What `look` answers with when it is asked for everything.
fn look(h: &mut egui_kittest::Harness<'_, gui::Ready>, driver: &Driver) -> Vec<drive::Part> {
    looking(h, driver, None, None)
}

/// The parts `look` answers with, inside the popup `within` and with `find` in their words.
fn looking(
    h: &mut egui_kittest::Harness<'_, gui::Ready>,
    driver: &Driver,
    within: Option<&str>,
    find: Option<&str>,
) -> Vec<drive::Part> {
    let request = a_look(within, find);
    let mut seen = done(h, driver, request)
        .look()
        .expect("the answer to a look is the parts of the window");
    assert_eq!(seen.left_out, 0);
    seen.windows.remove(0).parts
}

/// The part of `parts` of the kind `role` that says `text`.
fn part<'a>(parts: &'a [drive::Part], role: &str, text: &str) -> &'a drive::Part {
    parts
        .iter()
        .find(|part| part.role == role && part.text == text)
        .unwrap_or_else(|| panic!("no {role} says {text}: {parts:#?}"))
}

/// A press of the part that says `text`, as the part itself takes one.
fn press(text: &str) -> Request {
    press_on(words(text))
}

/// A press of `target`, as the part itself takes one.
fn press_on(target: drive::Target) -> Request {
    press_as(target, drive::Press::Part)
}

/// A press of `target`, made as `how` says.
fn press_as(target: drive::Target, how: drive::Press) -> Request {
    Request::Click { target, how }
}

/// A request to put the pointer over `target`.
fn hover(target: drive::Target) -> Request {
    Request::Hover { target }
}

/// A request to type `text` into `target`, or into the box that has the keyboard. With `keep`
/// the text is added to what the box holds, and with `enter` Enter is pressed after it.
fn typing(text: &str, target: Option<drive::Target>, keep: bool, enter: bool) -> Request {
    Request::Type {
        target,
        text: text.to_owned(),
        keep,
        enter,
    }
}

/// A press of `keys`.
fn key(keys: &str) -> Request {
    Request::Key {
        keys: keys.to_owned(),
    }
}

/// A request to give the number box or the slider `target` the number `value`.
fn set(target: drive::Target, value: f64) -> Request {
    Request::Set { target, value }
}

/// A request to open what `what` names.
fn open(what: &str) -> Request {
    Request::Open {
        what: what.to_owned(),
    }
}

/// A request to select the action that `action` names.
fn select(action: &str) -> Request {
    Request::Select {
        action: action.to_owned(),
    }
}

/// A request to show the command from `from` to `to`, in seconds from its start.
fn show(from: f64, to: f64) -> Request {
    Request::Show { from, to }
}

/// A request to leave a note that says `note` at `target`.
fn point(target: drive::Target, note: &str) -> Request {
    Request::Point {
        target,
        note: note.to_owned(),
    }
}

/// A request to wait, `seconds` at most, until `text` is on screen or `gone` is gone: with
/// neither, until the window is at rest.
fn wait_for(text: Option<&str>, gone: Option<&str>, seconds: Option<f64>) -> Request {
    Request::Wait {
        text: text.map(str::to_owned),
        gone: gone.map(str::to_owned),
        seconds,
    }
}

/// A request to look at the parts inside the popup `within` that have `find` in their words.
fn a_look(within: Option<&str>, find: Option<&str>) -> Request {
    Request::Look {
        within: within.map(str::to_owned),
        find: find.map(str::to_owned),
        all: false,
        max: None,
    }
}

/// The part that says `text`.
fn words(text: &str) -> drive::Target {
    drive::Target {
        text: Some(text.to_owned()),
        ..drive::Target::default()
    }
}

/// The part that `look` gave the number `reference`.
fn numbered(reference: u32) -> drive::Target {
    drive::Target {
        reference: Some(reference),
        ..drive::Target::default()
    }
}

/// The part of the kind `role` that says `text`.
fn of_kind(role: &str, text: &str) -> drive::Target {
    drive::Target {
        role: Some(role.to_owned()),
        ..words(text)
    }
}

/// A place in the window, as a request names one.
fn place(x: f32, y: f32) -> drive::Target {
    drive::Target {
        at: Some([x, y]),
        ..drive::Target::default()
    }
}

/// The bar of the selected action on the timeline.
fn selection() -> drive::Target {
    drive::Target {
        selection: true,
        ..drive::Target::default()
    }
}

/// Where the middle of the bar of action `index` is on the timeline.
fn middle_of_bar(app: &gui::Ready, index: usize) -> [f32; 2] {
    let action = app.tr.acts[index];
    let middle = action.ts as f64 + action.dur as f64 / 2.0;
    [
        app.canvas_x0 + ((middle - app.t_left) / app.upp) as f32,
        app.canvas_y0 + (action.lane as f32 + 0.5) * app.row_h - app.scroll,
    ]
}

/// The action of the smoke fixture whose name has `text` in it.
fn action_named(app: &gui::Ready, text: &str) -> usize {
    app.tr
        .acts
        .iter()
        .position(|action| app.tr.names[action.name as usize].contains(text))
        .unwrap_or_else(|| panic!("the fixture has no action named {text}"))
}

/// `look` tells a program what is in the window: the bar across its top, and an open popup as
/// a window with its parts inside it.
#[test]
fn look_lists_the_bar_and_an_open_popup_with_its_parts() {
    let (mut h, driver) = driven(ready());
    let reply = done(&mut h, &driver, a_look(None, None));
    let seen = reply.look().expect("a look answers with the window");
    assert_eq!(
        seen.windows.len(),
        1,
        "every popup is inside the one window"
    );
    assert!(seen.windows[0].main);
    assert_eq!(seen.windows[0].size, [1450.0, 900.0]);
    let parts = &seen.windows[0].parts;
    let on_the_bar = [
        "Open",
        "Analysis",
        "View",
        "Critical path",
        "Build timeline",
        "Help",
    ];
    let buttons: Vec<&str> = parts
        .iter()
        .filter(|part| part.role == "button" && part.depth == 0 && part.pressable)
        .map(|part| part.text.as_str())
        .filter(|text| on_the_bar.contains(text))
        .collect();
    assert_eq!(buttons, on_the_bar, "the bar's buttons, in its order");
    assert!(
        !parts.iter().any(|part| part.role == "window"),
        "no popup is open"
    );
    let references: std::collections::BTreeSet<u32> =
        parts.iter().map(|part| part.reference).collect();
    assert_eq!(
        references.len(),
        parts.len(),
        "every part has a number of its own"
    );
    assert!(!references.contains(&0));
    let in_the_window = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1450.0, 900.0));
    let open = part(parts, "button", "Open");
    let [left, top, width, height] = open.rect;
    assert!(
        width > 10.0
            && height > 10.0
            && in_the_window.contains(egui::pos2(left + width, top + height)),
        "a part says where it is: {open:?}"
    );

    h.state_mut().panels.cp = true;
    // a worker thread works out what each step would save, however long that takes it
    settle(&mut h);
    let parts = look(&mut h, &driver);
    let window = parts
        .iter()
        .position(|part| part.role == "window" && part.text == "Critical Path")
        .expect("an open popup is a window among the parts");
    let steps = parts
        .iter()
        .position(|part| part.role == "label" && part.text.starts_with("2 steps"))
        .expect("what the popup says is among the parts");
    assert!(steps > window && parts[steps].depth > parts[window].depth);
    assert_eq!(
        parts
            .iter()
            .filter(|part| {
                part.text.starts_with("2 steps")
                    || part
                        .holds
                        .as_deref()
                        .is_some_and(|holds| holds.starts_with("2 steps"))
            })
            .count(),
        1,
        "a label is one part, however many runs of text it is drawn in"
    );

    // Only the popup with a title, whatever the title's case.
    let inside = looking(&mut h, &driver, Some("critical path"), None);
    assert_eq!(
        (
            inside[0].role.as_str(),
            inside[0].text.as_str(),
            inside[0].depth
        ),
        ("window", "Critical Path", 0)
    );
    assert!(inside[1..].iter().all(|part| part.depth >= 1));
    assert!(inside.iter().any(|part| part.text.starts_with("2 steps")));
    assert!(!inside.iter().any(|part| part.text == "Analysis"));
    let why = not_done(&mut h, &driver, a_look(Some("Build overview"), None));
    assert_eq!(
        why,
        "no popup is titled \u{201c}Build overview\u{201d}: the ones that are open are \
         \u{201c}Critical Path\u{201d}"
    );

    // Only the parts that have some text in their words, whatever its case.
    let found = looking(&mut h, &driver, None, Some("STEPS"));
    assert!(!found.is_empty());
    assert!(
        found
            .iter()
            .all(|part| part.text.to_lowercase().contains("steps") && part.depth == 0),
        "{found:#?}"
    );

    // No more parts than asked for, with how many were left out.
    let all = parts.len();
    let few = done(
        &mut h,
        &driver,
        Request::Look {
            within: None,
            find: None,
            all: false,
            max: Some(3),
        },
    )
    .look()
    .expect("a look answers with the window");
    assert_eq!((few.windows[0].parts.len(), few.left_out), (3, all - 3));

    // And with what only holds parts together.
    let everything = done(
        &mut h,
        &driver,
        Request::Look {
            within: None,
            find: None,
            all: true,
            max: Some(10_000),
        },
    )
    .look()
    .expect("a look answers with the window");
    let everything = &everything.windows[0].parts;
    assert!(everything.len() > all);
    assert!(everything.iter().any(|part| part.role == "group"));
}

/// The number `look` gives a part names it in later requests, for as long as it is the same
/// part.
#[test]
fn a_reference_presses_the_same_part_later_and_fails_once_the_part_is_another() {
    let (mut h, driver) = driven(ready());
    let parts = look(&mut h, &driver);
    let critical_path = part(&parts, "button", "Critical path").reference;
    done(&mut h, &driver, press_on(numbered(critical_path)));
    assert!(h.state().panels.cp);
    // a worker thread works out what each step would save, however long that takes it
    settle(&mut h);

    let parts = look(&mut h, &driver);
    assert_eq!(
        part(&parts, "button", "Critical path").reference,
        critical_path,
        "a part keeps its number from one look to the next"
    );
    let simulate = part(&parts, "button", "Simulate: admission waits removed").reference;
    h.state_mut().panels.cp = false;
    h.run();
    done(&mut h, &driver, press_on(numbered(critical_path)));
    assert!(
        h.state().panels.cp,
        "the number presses the same button later"
    );

    // The part is gone with its popup.
    h.state_mut().panels.cp = false;
    h.run();
    let why = not_done(&mut h, &driver, press_on(numbered(simulate)));
    assert_eq!(
        why,
        format!(
            "@{simulate} was button \u{201c}Simulate: admission waits removed\u{201d}, and is \
             no longer there: look again"
        )
    );

    // Another part is where the part was.
    h.state_mut().find_open = true;
    h.run();
    let parts = look(&mut h, &driver);
    let says = "type to match action names; N / Shift+N cycle matches";
    let hint = part(&parts, "label", says).reference;
    h.state_mut().filter = "no action is called this".to_owned();
    h.state_mut().apply_filter();
    h.run();
    let why = not_done(&mut h, &driver, hover(numbered(hint)));
    assert_eq!(
        why,
        format!(
            "@{hint} was label \u{201c}{says}\u{201d}, and is now label \u{201c}no \
             matches\u{201d}: look again"
        )
    );

    let why = not_done(&mut h, &driver, hover(numbered(100_000)));
    assert_eq!(
        why,
        "@100000 is not a reference that look has given: look first"
    );
}

/// Words that two parts say name neither of them: the window presses nothing on a guess.
#[test]
fn words_that_fit_two_parts_name_neither_until_they_are_told_apart() {
    let (mut h, driver) = driven(ready());
    h.state_mut().panels.cp = true;
    // a worker thread works out what each step would save, however long that takes it
    settle(&mut h);
    // the button on the bar and the title of the popup it opens say the same
    let why = not_done(&mut h, &driver, press("critical path"));
    assert!(
        why.starts_with("2 parts say \u{201c}critical path\u{201d}: @"),
        "{why}"
    );
    assert!(
        why.contains(" button \u{201c}Critical path\u{201d}, @")
            && why.contains(" window \u{201c}Critical Path\u{201d}. Name one by its reference"),
        "{why}"
    );
    // the numbers it lists are the parts' own
    let parts = look(&mut h, &driver);
    let button = part(&parts, "button", "Critical path").reference;
    assert!(why.contains(&format!("@{button} button")), "{why}");

    // Its kind tells the button from the popup, whatever the case of the kind.
    let by_kind = of_kind("Button", "critical path");
    let reply = done(&mut h, &driver, press_on(by_kind));
    assert_eq!(
        reply.says(),
        Some("pressed button \u{201c}Critical path\u{201d}")
    );
    // And so does its place among the parts that fit, counted from 0.
    for (nth, named) in [
        (0, "button \u{201c}Critical path\u{201d}"),
        (1, "window \u{201c}Critical Path\u{201d}"),
    ] {
        let one = drive::Target {
            nth: Some(nth),
            ..words("critical path")
        };
        let reply = done(&mut h, &driver, hover(one));
        assert_eq!(
            reply.says(),
            Some(format!("pointed the mouse at {named}").as_str())
        );
    }

    h.state_mut().panels.command = false;
    let first = drive::Target {
        nth: Some(0),
        ..words("build timeline")
    };
    done(&mut h, &driver, press_on(first));
    assert!(
        h.state().panels.command,
        "its place among them tells it apart"
    );
    let beyond = drive::Target {
        nth: Some(7),
        ..words("critical path")
    };
    let why = not_done(&mut h, &driver, press_on(beyond));
    assert_eq!(
        why,
        "2 parts say \u{201c}critical path\u{201d}, numbered from 0: there is no number 7"
    );

    // Words that are a part of what one part says name it, when no part says just that.
    h.state_mut().panels.overview = false;
    done(&mut h, &driver, press("Analysis"));
    let reply = done(&mut h, &driver, press("build over"));
    assert_eq!(
        reply.says(),
        Some("pressed button \u{201c}Build Overview\u{201d}")
    );
    assert!(h.state().panels.overview);

    let why = not_done(&mut h, &driver, press("a part that is not there"));
    assert_eq!(
        why,
        "no part says \u{201c}a part that is not there\u{201d}: look for what the window has"
    );
    let knob = of_kind("knob", "Open");
    let why = not_done(&mut h, &driver, press_on(knob));
    assert!(
        why.starts_with("knob is not a kind of part: the kinds are button, label, link, "),
        "{why}"
    );
}

/// A program's press does what a person's does: on a button, with the pointer, and at a place
/// on the timeline.
#[test]
fn a_press_does_what_a_persons_press_does() {
    let (mut h, driver) = driven(ready());
    assert!(!h.state().panels.cp);
    let reply = done(&mut h, &driver, press("Critical path"));
    assert_eq!(
        reply.says(),
        Some("pressed button \u{201c}Critical path\u{201d}")
    );
    assert!(reply.went_through(), "{reply:?}");
    assert!(
        h.state().panels.cp,
        "the press opens the Critical Path window"
    );
    h.state_mut().panels.cp = false;
    // a worker thread works out what each step would save, however long that takes it
    settle(&mut h);

    // With the pointer, at the middle of the part.
    done(
        &mut h,
        &driver,
        press_as(words("Build timeline"), drive::Press::Pointer),
    );
    assert!(h.state().panels.command);
    h.state_mut().panels.command = false;
    h.run();

    // A menu opens, and what it holds can then be pressed.
    done(&mut h, &driver, press("Analysis"));
    let why = not_done(&mut h, &driver, press("Retried actions (0)"));
    assert_eq!(
        why,
        "button \u{201c}Retried actions (0)\u{201d} is disabled: it takes no press now"
    );
    done(&mut h, &driver, press("What took longest"));
    assert!(h.state().panels.longest);
    h.state_mut().panels.longest = false;
    h.run();

    // A place on the timeline: the bar of an action.
    let link = action_named(h.state(), "cxx_link");
    let at = middle_of_bar(h.state(), link);
    let reply = done(&mut h, &driver, press_on(place(at[0], at[1])));
    assert_eq!(
        reply.says(),
        Some(format!("pressed the place {},{}", at[0], at[1]).as_str())
    );
    assert_eq!(h.state().selected, Some(link));
    h.state_mut().detail = None;
    h.run();

    // The second button opens the timeline's menu there.
    assert!(h.state().ctx_menu.is_none());
    done(
        &mut h,
        &driver,
        press_as(place(at[0], at[1]), drive::Press::Right),
    );
    assert!(
        matches!(h.state().ctx_menu, Some((action, _)) if action == link),
        "a press of the second button opens the menu of the action there"
    );

    let why = not_done(&mut h, &driver, press_on(place(5000.0, 40.0)));
    assert_eq!(
        why,
        "the place 5000,40 is not inside the window: there is nothing to press at 5000,40"
    );
}

/// Text goes into the box that is named, or into the one that has the keyboard, as typing does.
#[test]
fn typing_into_the_find_box_filters_the_actions() {
    let (mut h, driver) = driven(ready());
    let why = not_done(&mut h, &driver, typing("link", None, false, false));
    assert_eq!(
        why,
        "no text box has the keyboard: name the one to type into with --into"
    );

    done(&mut h, &driver, key("cmd+f"));
    assert!(h.state().find_open, "the key opens the Find box");
    let reply = done(&mut h, &driver, typing("LINK", None, false, false));
    assert_eq!(
        reply.says(),
        Some(
            "typed \u{201c}LINK\u{201d} into text box \u{201c}substring, or a digest \
             prefix\u{201d}"
        )
    );
    assert_eq!(h.state().filter, "LINK");
    let link = action_named(h.state(), "cxx_link");
    assert_eq!(h.state().match_list, [link], "the text filters the actions");

    // What is typed takes the place of what the box holds.
    let find_box = words("substring, or a digest prefix");
    done(
        &mut h,
        &driver,
        typing("rustc", Some(find_box.clone()), false, false),
    );
    assert_eq!(h.state().filter, "rustc");
    // Or it is added to it.
    done(
        &mut h,
        &driver,
        typing(" emit", Some(find_box.clone()), true, false),
    );
    assert_eq!(h.state().filter, "rustc emit");
    let parts = look(&mut h, &driver);
    let held = parts
        .iter()
        .find(|part| part.role == "text box")
        .expect("the Find box is a part");
    assert_eq!(held.holds.as_deref(), Some("rustc emit"));
    assert_eq!(held.hint.as_deref(), Some("substring, or a digest prefix"));
    assert!(held.is.contains(&"has the keyboard".to_owned()), "{held:?}");

    // Enter after the text does what Enter does in the box: it goes to the first match.
    done(
        &mut h,
        &driver,
        typing("genrule", Some(find_box), false, true),
    );
    let genrule = action_named(h.state(), "genrule");
    assert_eq!(h.state().selected, Some(genrule));
    assert!(!h.state().find_open);

    let button = of_kind("button", "Critical path");
    let why = not_done(&mut h, &driver, typing("x", Some(button), false, false));
    assert_eq!(
        why,
        "button \u{201c}Critical path\u{201d} is not a text box: text is typed into one"
    );
}

/// A key does what the key does at the window, with the keys that are held while it is
/// pressed.
#[test]
fn a_key_closes_the_popups() {
    let mut app = ready();
    app.panels.cp = true;
    app.panels.command = true;
    let (mut h, driver) = driven(app);
    // Escape alone closes none of them.
    done(&mut h, &driver, key("escape"));
    assert!(h.state().panels.cp && h.state().panels.command);
    let reply = done(&mut h, &driver, key("Shift+Escape"));
    assert_eq!(reply.says(), Some("pressed Shift+Escape"));
    assert!(!h.state().panels.cp && !h.state().panels.command);
    assert!(
        !h.ctx.input(|input| input.modifiers.shift),
        "the key that was held is let go once the request is done"
    );

    // Several keys, one after another.
    done(&mut h, &driver, press("Critical path"));
    done(&mut h, &driver, key("shift+esc ?"));
    assert!(!h.state().panels.cp, "the first key closes the popups");
    assert!(
        h.state().panels.help,
        "and the second opens the page of keys"
    );

    assert_eq!(
        not_done(&mut h, &driver, key("hyper+f")),
        "hyper is not a key to hold: those are cmd, ctrl, shift and alt"
    );
    let why = not_done(&mut h, &driver, key("cmd+anykey"));
    assert!(why.starts_with("anykey is not a key: "), "{why}");
}

/// The timeline is drawn, so it has no parts to press: an action is selected by its name, and
/// a stretch of time is shown by its two ends.
#[test]
fn select_and_show_move_the_timeline() {
    let (mut h, driver) = driven(ready());
    let link = action_named(h.state(), "cxx_link");
    let name = h.state().tr.names[h.state().tr.acts[link].name as usize].clone();
    let reply = done(&mut h, &driver, select("CXX_LINK"));
    assert_eq!(
        reply.says(),
        Some(format!("selected {name}, which starts at 0.000 s and takes 0.001 s").as_str())
    );
    assert_eq!(h.state().selected, Some(link));
    assert!(
        h.state().detail.is_some(),
        "its details open, as on a click"
    );
    let state = done(&mut h, &driver, Request::State);
    assert_eq!(
        state.result["selected"]["action"].as_str(),
        Some(name.as_str())
    );
    assert_eq!(state.result["selected"]["seconds"].as_f64(), Some(0.0008));
    assert_eq!(state.result["showing"].as_str(), Some("command"));
    assert_eq!(state.result["command"]["id"].as_str(), Some("aaaa-bbbb"));
    assert_eq!(state.result["command"]["actions"].as_u64(), Some(3));
    assert_eq!(state.result["at_rest"].as_bool(), Some(true));
    assert_eq!(
        state.result["windows"][0].as_str(),
        Some(name.as_str()),
        "the popups that are open are told by their titles: {state:?}"
    );

    // The whole name is taken before a part of one.
    let genrule = action_named(h.state(), "genrule");
    let whole = h.state().tr.names[h.state().tr.acts[genrule].name as usize].clone();
    done(&mut h, &driver, select(&whole));
    assert_eq!(h.state().selected, Some(genrule));

    let why = not_done(&mut h, &driver, select("("));
    assert!(
        why.starts_with("3 actions have \u{201c}(\u{201d} in their names, among them ")
            && why.ends_with(": give more of the name"),
        "{why}"
    );
    assert_eq!(
        h.state().selected,
        Some(genrule),
        "nothing else is selected"
    );
    assert_eq!(
        not_done(&mut h, &driver, select("clang")),
        "no action has \u{201c}clang\u{201d} in its name"
    );

    done(&mut h, &driver, show(0.0002, 0.0005));
    let app = h.state();
    assert!((app.t_left - 200.0).abs() < 1e-6, "{}", app.t_left);
    assert!(
        (app.upp - 300.0 / f64::from(app.canvas_w)).abs() < 1e-9,
        "{} over {}",
        app.upp,
        app.canvas_w
    );
    let state = done(&mut h, &driver, Request::State);
    let in_view = &state.result["in_view"];
    assert!((in_view["from_s"].as_f64().unwrap() - 0.0002).abs() < 1e-9);
    assert!((in_view["to_s"].as_f64().unwrap() - 0.0005).abs() < 1e-9);

    let why = not_done(&mut h, &driver, show(5.0, 1.0));
    assert_eq!(
        why,
        "show wants two times in seconds from the start, the earlier one first: not 5 and 1"
    );
}

/// The words the window drew over everything else in its last frame, each with where it is.
fn drawn_over(h: &egui_kittest::Harness<'_, gui::Ready>) -> Vec<(String, egui::Rect)> {
    fn texts(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| texts(shape, out)),
            egui::Shape::Text(text) => out.push((
                text.galley.text().to_owned(),
                egui::Rect::from_min_size(text.pos, text.galley.size()),
            )),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in &h.output().shapes {
        texts(&clipped.shape, &mut out);
    }
    out
}

/// The frames a program's notes put around things in the window's last frame: the rectangles
/// that are drawn two points thick and not filled.
fn frames(h: &egui_kittest::Harness<'_, gui::Ready>) -> Vec<egui::Rect> {
    h.output()
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Rect(rect)
                if rect.stroke.width == 2.0 && rect.fill == egui::Color32::TRANSPARENT =>
            {
                Some(rect.rect)
            }
            _ => None,
        })
        .collect()
}

/// A program shows the person at the window what to look at: a frame around it, and a note
/// beside it.
#[test]
fn point_draws_a_note_and_unpoint_removes_it() {
    let (mut h, driver) = driven(ready());
    let note = "Start here: the longest chain of actions.";
    let noted = |h: &egui_kittest::Harness<'_, gui::Ready>, note: &str| {
        drawn_over(h)
            .into_iter()
            .find(|(text, _)| text == note)
            .map(|(_, at)| at)
    };
    assert!(noted(&h, note).is_none());
    let reply = done(&mut h, &driver, point(words("Critical path"), note));
    assert_eq!(
        reply.says(),
        Some("left a note at button \u{201c}Critical path\u{201d}")
    );
    h.run();
    let parts = look(&mut h, &driver);
    let [left, top, width, height] = part(&parts, "button", "Critical path").rect;
    let button = egui::Rect::from_min_size(egui::pos2(left, top), egui::vec2(width, height));
    let card = noted(&h, note).expect("the note is drawn");
    assert!(
        card.top() > button.bottom()
            && card.top() < button.bottom() + 40.0
            && (card.left() - button.left()).abs() < 20.0,
        "the note is under what it is about: {card:?} and {button:?}"
    );
    assert!(
        frames(&h)
            .iter()
            .any(|frame| frame.contains_rect(button) && frame.width() < button.width() + 12.0),
        "a frame is drawn around the button: {:?} around {button:?}",
        frames(&h)
    );
    // It is drawn in every frame, for as long as the part is there.
    h.run();
    assert!(noted(&h, note).is_some());
    let state = done(&mut h, &driver, Request::State);
    assert_eq!(
        state.result["notes"][0]["at"].as_str(),
        Some("button \u{201c}Critical path\u{201d}")
    );
    assert_eq!(state.result["notes"][0]["note"].as_str(), Some(note));

    // A second note at the same part takes the place of the first.
    done(&mut h, &driver, point(words("Critical path"), "Then this."));
    h.run();
    assert!(noted(&h, note).is_none() && noted(&h, "Then this.").is_some());

    // The selected action on the timeline, and a place.
    let why = not_done(&mut h, &driver, point(selection(), "This one."));
    assert!(why.starts_with("no action is selected"), "{why}");
    done(&mut h, &driver, select("cxx_link"));
    h.state_mut().detail = None;
    done(&mut h, &driver, point(selection(), "This one."));
    done(&mut h, &driver, point(place(700.0, 600.0), "And here."));
    h.run();
    let link = action_named(h.state(), "cxx_link");
    let [x, y] = middle_of_bar(h.state(), link);
    assert!(
        frames(&h)
            .iter()
            .any(|frame| frame.contains(egui::pos2(x, y)) && frame.height() < 40.0),
        "a frame is drawn around the selected action's bar at {x},{y}: {:?}",
        frames(&h)
    );
    assert!(noted(&h, "This one.").is_some() && noted(&h, "And here.").is_some());

    // A note goes when what it is at goes.
    h.state_mut().clear_selection();
    h.run();
    assert!(noted(&h, "This one.").is_none());
    assert!(noted(&h, "And here.").is_some() && noted(&h, "Then this.").is_some());

    let reply = done(&mut h, &driver, Request::Unpoint);
    assert_eq!(reply.says(), Some("took 2 notes away"));
    h.run();
    assert!(noted(&h, "And here.").is_none() && noted(&h, "Then this.").is_none());
    let state = done(&mut h, &driver, Request::State);
    assert!(state.result["notes"].as_array().unwrap().is_empty());
}

/// A program waits for the window instead of guessing how long something takes.
#[test]
fn wait_answers_when_the_text_shows_and_fails_when_the_time_is_up() {
    let (mut h, driver) = driven(ready());
    let wait =
        |text: Option<&str>, gone: Option<&str>, seconds: f64| wait_for(text, gone, Some(seconds));
    // What is on screen already is not waited for.
    let reply = done(&mut h, &driver, wait(Some("build TIMELINE"), None, 30.0));
    assert_eq!(
        reply.says(),
        Some("\u{201c}build TIMELINE\u{201d} is on screen")
    );
    let reply = done(&mut h, &driver, wait(None, None, 30.0));
    assert_eq!(reply.says(), Some("the window is at rest"));

    // What comes later is.
    let answer = driver.submit(wait(Some("dependency-model duration"), None, 30.0));
    h.run_steps(3);
    assert!(answer.try_recv().is_err(), "the text is not on screen yet");
    h.state_mut().panels.cp = true;
    h.run_steps(3);
    let reply = answer.try_recv().expect("the text is on screen now");
    assert!(reply.ok, "{reply:?}");

    // And what goes.
    let answer = driver.submit(wait(None, Some("dependency-model duration"), 30.0));
    h.run_steps(3);
    assert!(answer.try_recv().is_err(), "the text is still on screen");
    h.state_mut().panels.cp = false;
    h.run_steps(3);
    let reply = answer.try_recv().expect("the text is gone now");
    assert_eq!(
        reply.says(),
        Some("\u{201c}dependency-model duration\u{201d} is gone")
    );

    let why = not_done(&mut h, &driver, wait(Some("no such words"), None, 0.05));
    assert_eq!(
        why,
        "the time is up: \u{201c}no such words\u{201d} is not on screen"
    );
    let why = not_done(&mut h, &driver, wait(None, Some("Build timeline"), 0.05));
    assert_eq!(
        why,
        "the time is up: \u{201c}Build timeline\u{201d} is still on screen"
    );
}

/// A press that the window could not get to in time is not made when it gets to it: nothing
/// happens to a window long after a program asked for it.
#[test]
fn a_request_that_expired_is_not_carried_out() {
    let (mut h, driver) = driven(ready());
    // no time at all is up by the frame that would have taken it up
    let late = driver.submit_within(press("Critical path"), Duration::ZERO);
    h.run_steps(6);
    assert!(!h.state().panels.cp, "the press was not made");
    assert!(
        late.try_recv().is_err(),
        "nobody waits for an answer to it any more"
    );
    // The window goes on to what is asked next.
    done(&mut h, &driver, press("Critical path"));
    assert!(h.state().panels.cp);

    // A request that is under way as its time runs out is given up, and says so.
    let slow = driver.submit_within(
        wait_for(Some("words that never show"), None, Some(100.0)),
        Duration::from_millis(500),
    );
    h.step();
    assert!(slow.try_recv().is_err(), "it is under way");
    let deadline = Instant::now() + Duration::from_secs(60);
    let reply = loop {
        h.step();
        if let Ok(reply) = slow.try_recv() {
            break reply;
        }
        assert!(Instant::now() < deadline, "the window did not answer");
    };
    assert_eq!(
        reply.error.as_deref(),
        Some("it took too long: the window may have stopped drawing")
    );
}

/// `--double` presses twice within one frame, and the window takes that for a double click.
/// On the bar of what the critical path is made of, a double click brings all of the bar
/// back into view, and one click does not.
#[test]
fn two_presses_in_one_frame_are_a_double_click() {
    let mut app = ready_over("chain");
    app.panels.cp = true;
    let (mut h, driver) = driven(app);
    let bar = "Counter composition of the critical path";
    let pressed = |how: drive::Press| press_as(words(bar), how);
    // a part of the bar is in view, as after the wheel was turned over it
    let a_part = Some(1_000.0);
    h.state_mut().cp_shares_view.vw = a_part;
    h.run();

    let reply = done(&mut h, &driver, pressed(drive::Press::Part));
    assert_eq!(
        reply.says(),
        Some(format!("pressed part \u{201c}{bar}\u{201d} with the pointer").as_str())
    );
    assert_eq!(
        h.state().cp_shares_view.vw,
        a_part,
        "one click fits nothing"
    );

    let reply = done(&mut h, &driver, pressed(drive::Press::Double));
    assert_eq!(
        reply.says(),
        Some(format!("pressed part \u{201c}{bar}\u{201d} twice with the pointer").as_str())
    );
    assert_eq!(
        h.state().cp_shares_view.vw,
        None,
        "a double click brings the whole bar back into view"
    );
}

/// One request is carried out at a time, in the order they were asked in.
#[test]
fn requests_are_carried_out_one_at_a_time_in_order() {
    let (mut h, driver) = driven(ready());
    let pressed = driver.submit(press("Critical path"));
    let asked = driver.submit(Request::State);
    let mut answers = Vec::new();
    for _ in 0..40 {
        h.step();
        if let Ok(reply) = pressed.try_recv() {
            answers.push(("press", reply));
        }
        if let Ok(reply) = asked.try_recv() {
            answers.push(("state", reply));
        }
    }
    let order: Vec<&str> = answers.iter().map(|(asked, _)| *asked).collect();
    assert_eq!(order, ["press", "state"]);
    assert_eq!(
        answers[1].1.result["windows"][0].as_str(),
        Some("Critical Path"),
        "what was asked second is answered once the first is done"
    );
}

/// A window says which window it is: `retrace ctl windows` lists what this answers with.
#[test]
fn a_window_says_which_it_is() {
    let (mut h, driver) = driven(ready());
    let hello = done(&mut h, &driver, Request::Hello).result;
    assert_eq!(hello["program"].as_str(), Some("retrace"));
    assert_eq!(hello["protocol"].as_u64(), Some(u64::from(drive::PROTOCOL)));
    assert_eq!(hello["pid"].as_u64(), Some(u64::from(std::process::id())));
    // what the title bar says of the command on screen, as the window was told it
    let title = h.state().title();
    assert!(
        title.starts_with("retrace \u{2014} aaaa-bbbb \u{2014} "),
        "{title}"
    );
    assert_eq!(hello["title"].as_str(), Some(title.as_str()));
    assert_eq!(hello["showing"].as_str(), Some("command"));

    // The window is told another title, as it is when another command is opened in it.
    let another = "retrace \u{2014} another command";
    h.ctx
        .send_viewport_cmd(egui::ViewportCommand::Title(another.to_owned()));
    h.run();
    let hello = done(&mut h, &driver, Request::Hello).result;
    assert_eq!(hello["title"].as_str(), Some(another));
    let seen = done(
        &mut h,
        &driver,
        Request::Look {
            within: None,
            find: None,
            all: false,
            max: Some(1),
        },
    )
    .look()
    .expect("a look answers with the window");
    assert_eq!(seen.windows[0].title, another);

    // The build is read in the background from the first time a program asks which window
    // this is, and is in the answer once it is known.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let hello = done(&mut h, &driver, Request::Hello).result;
        if hello["version"].is_string() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the build was never known: {hello:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A program is told of what is inside the window, so every popup of a window that can be
/// driven is drawn inside it, whatever the settings say.
#[test]
fn popups_are_inside_the_window_while_it_can_be_driven() {
    let mut app = ready();
    app.native_popups = true;
    app.panels.cp = true;
    let (mut h, driver) = driven(app);
    let parts = look(&mut h, &driver);
    let [left, top, ..] = part(&parts, "window", "Critical Path").rect;
    assert!(
        parts.iter().any(|part| part.text.starts_with("2 steps")),
        "the popup's parts are parts of the window"
    );
    // It first appears clear of the menu bar, for whoever is being shown around.
    let [.., bar_top, _, bar_height] = part(&parts, "button", "Critical path").rect;
    assert!(
        top > bar_top + bar_height && (left - 80.0).abs() < 4.0 && (top - 80.0).abs() < 4.0,
        "the popup is at {left},{top}"
    );
    // The View menu says so, and cannot be told otherwise.
    done(&mut h, &driver, press("View"));
    let parts = look(&mut h, &driver);
    let inside = part(&parts, "checkbox", "Popups inside main window");
    assert_eq!(inside.is, ["disabled", "checked"]);
    assert!(h.state().native_popups, "the setting itself is left alone");
    // What the last frame made a window of its own for: nothing.
    let own_windows = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        h.ctx
            .data(|data| data.get_temp::<Vec<egui::ViewportId>>(egui::Id::new("open_popups_prev")))
            .unwrap_or_default()
            .len()
    };
    assert_eq!(own_windows(&h), 0);

    // Once "Stop it" was pressed, the popup is a window of its own again, as the setting
    // has it, and the View menu can be told otherwise.
    use egui::accesskit::Role;
    click_button(&mut h, "Stop it");
    assert_eq!(own_windows(&h), 1);
    if h.query_by_role_and_label(Role::CheckBox, "Popups inside main window")
        .is_none()
    {
        click_button(&mut h, "View");
    }
    let inside = h.get_by_role_and_label(Role::CheckBox, "Popups inside main window");
    assert!(!inside.accesskit_node().is_disabled());
    assert_eq!(
        inside.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::False)
    );
}

// ---- what a program may not cause ----

/// Everything retrace does that acts outside its window.
const OUTSIDE: [Outside; 9] = [
    Outside::AskRecord,
    Outside::FetchLog,
    Outside::LookUp,
    Outside::StartRun,
    Outside::Remove,
    Outside::ChooseFile,
    Outside::Copy,
    Outside::OpenLink,
    Outside::ChangeSettings,
];

/// What the window says when it does not do `outside`.
fn refusal(outside: Outside) -> String {
    Refused(outside).to_string()
}

/// What the window's last frame handed the system to copy or to open.
fn handed_over<'a>(h: &'a egui_kittest::Harness<'_, gui::Ready>) -> &'a [egui::OutputCommand] {
    &h.output().platform_output.commands
}

/// Asks the window for `request` as [`ask`] does, and checks in every frame on the way that
/// the window hands the system nothing to copy or to open.
fn ask_handing_nothing_over(
    h: &mut egui_kittest::Harness<'_, gui::Ready>,
    driver: &Driver,
    request: Request,
) -> drive::Reply {
    let answer = driver.submit(request);
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        h.step();
        assert_eq!(handed_over(h), [], "a program caused this");
        if let Ok(reply) = answer.try_recv() {
            return reply;
        }
    }
    panic!("the window did not answer");
}

/// Nothing that acts outside the window happens while the window is in a program's hands:
/// while it carries out a request that acts on it, and for a moment after. A request that only
/// looks puts it in nobody's hands.
#[test]
fn what_acts_outside_the_window_is_refused_while_the_window_is_in_a_programs_hands() {
    let (mut h, driver) = driven(ready());
    let may = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        OUTSIDE.map(|outside| gui::driver::may(&h.ctx, outside))
    };
    let allowed = OUTSIDE.map(|_| Ok(()));
    let refused = OUTSIDE.map(|outside| Err(Refused(outside)));
    assert_eq!(may(&h), allowed, "no program has acted on the window");
    assert!(!gui::driver::in_hands(&h.ctx));

    // A program that looks, waits or leaves a note has not acted on the window.
    for request in [
        Request::Hello,
        Request::State,
        a_look(None, None),
        wait_for(None, None, None),
        point(place(700.0, 500.0), "a note"),
        Request::Unpoint,
    ] {
        done(&mut h, &driver, request.clone());
        assert_eq!(may(&h), allowed, "{request:?}");
    }

    // One that presses has, and the window stays in its hands for a moment after.
    done(&mut h, &driver, press("Critical path"));
    assert!(gui::driver::in_hands(&h.ctx));
    assert_eq!(may(&h), refused);
    // That moment over, the window is the person's again.
    let driver = driver.hands_off(Duration::ZERO);
    assert!(!gui::driver::in_hands(&h.ctx));
    assert_eq!(may(&h), allowed);

    // While a request that acts is carried out the window is in the program's hands, however
    // short the moment after. What was refused on the way is in the answer, each kind once.
    let answer = driver.submit(press("Build timeline"));
    h.step();
    assert!(answer.try_recv().is_err(), "the press is under way");
    assert_eq!(may(&h), refused);
    assert_eq!(may(&h), refused);
    let reply = loop {
        h.step();
        if let Ok(reply) = answer.try_recv() {
            break reply;
        }
    };
    assert!(reply.ok && !reply.went_through());
    assert_eq!(reply.refused, OUTSIDE.map(refusal));
    assert_eq!(may(&h), allowed);
    let reply = done(&mut h, &driver, press("Build timeline"));
    assert!(
        reply.went_through(),
        "what was refused before is not in a later answer: {reply:?}"
    );

    // Every kind of request that acts on the window puts it in a program's hands, whether or
    // not the window could do what was asked.
    for request in [
        press("Critical path"),
        hover(place(700.0, 500.0)),
        typing("text", None, false, false),
        key("f9"),
        open("what names nothing"),
        select("cxx_link"),
        show(0.0002, 0.0005),
    ] {
        // a window that nothing has acted on, which stays in a program's hands for an hour
        // once something has
        let (mut h, driver) = driven(ready());
        let driver = driver.hands_off(Duration::from_secs(3600));
        assert_eq!(may(&h), allowed, "before {request:?}");
        ask(&mut h, &driver, request.clone());
        assert_eq!(may(&h), refused, "after {request:?}");
    }
}

/// Resting the pointer on a part brings up what the window has to say about it. The answer
/// comes once that is on screen, so that a look right after it lists it.
#[test]
fn hover_rests_the_pointer_until_the_window_says_more_about_the_part() {
    let (mut h, driver) = driven(ready());
    let says = "Startup, analysis, actions and installation on one recorded clock";
    assert!(h.query_by_label(says).is_none());
    let reply = done(&mut h, &driver, hover(words("Build timeline")));
    assert_eq!(
        reply.says(),
        Some("pointed the mouse at button \u{201c}Build timeline\u{201d}")
    );
    // on screen as the answer comes, with no frame drawn since
    h.get_by_label(says);
    let found = looking(&mut h, &driver, None, Some("recorded clock"));
    assert_eq!(found.len(), 1, "{found:?}");

    // The pointer stays for as long as the program only looks. It goes when the program next
    // acts, and what the window said about the part goes with it: nothing is left on screen
    // for as long as the person leaves the mouse alone.
    let a_key = || key("f9");
    let pointer =
        |h: &egui_kittest::Harness<'_, gui::Ready>| h.ctx.input(|input| input.pointer.latest_pos());
    done(&mut h, &driver, Request::State);
    h.run();
    h.get_by_label(says);
    assert!(pointer(&h).is_some());
    done(&mut h, &driver, a_key());
    h.run();
    assert!(
        h.query_by_label(says).is_none(),
        "what the window said about the part is gone"
    );
    assert_eq!(pointer(&h), None);

    // A pointer that the person has moved since is the person's: it stays where it is.
    done(&mut h, &driver, hover(words("Build timeline")));
    let theirs = egui::pos2(700.0, 500.0);
    h.hover_at(theirs);
    h.run();
    done(&mut h, &driver, a_key());
    h.run();
    assert_eq!(pointer(&h), Some(theirs));

    // A request that is answered within the frame it is asked in takes the pointer away
    // too: the window asks for the frame that does it, with nothing else to draw it for.
    // The strip has nothing to say later either: the window is not in the program's hands
    // for a moment after.
    let driver = driver.hands_off(Duration::ZERO);
    done(&mut h, &driver, hover(words("Build timeline")));
    settle(&mut h);
    h.get_by_label(says);
    assert!(!h.ctx.has_requested_repaint(), "the window is at rest");
    done(&mut h, &driver, show(1.0, 2.0));
    assert!(
        h.ctx.has_requested_repaint(),
        "the window draws again, to take the pointer away"
    );
    settle(&mut h);
    assert!(h.query_by_label(says).is_none());
    assert_eq!(pointer(&h), None);
}

/// What the made-up way to run a command says of a run that it started.
fn a_made_up_run() -> retrace::rerun::Started {
    retrace::rerun::Started {
        says: "A machine is running it.".to_owned(),
        link: Some("https://example.com/runs/1".to_owned()),
    }
}

/// The build of the tests of running a command again, with the window that runs it open and a
/// made-up way to run it. That way counts nothing: tests can run in one process, and the
/// count that [`made_up_runner`] keeps is then that of every test that starts a run with it.
fn ready_to_run_again() -> gui::Ready {
    ready_to_run_again_by(retrace::rerun::Runner {
        start: |_, _, _| Ok(a_made_up_run()),
        ..made_up_runner()
    })
}

/// The build of [`ready_to_run_again`], with `runner` as its way to run the command.
fn ready_to_run_again_by(runner: retrace::rerun::Runner) -> gui::Ready {
    let mut app = ready_without_a_graph(&["buck2", "build", "root//x:y"]);
    app.rerun = gui::rerun_ui::State::running_with(runner);
    app.panels.rerun = true;
    app
}

/// Starting a run is a person's to ask for: a program's press of the button starts nothing.
#[test]
fn a_program_starts_no_run() {
    // the runs that this test's own way to run the command was asked to start
    static STARTED: AtomicU64 = AtomicU64::new(0);
    let counted = retrace::rerun::Runner {
        start: |_, _, _| {
            STARTED.fetch_add(1, Ordering::SeqCst);
            Ok(a_made_up_run())
        },
        ..made_up_runner()
    };
    let (mut h, driver) = driven(ready_to_run_again_by(counted));
    let driver = driver.hands_off(Duration::ZERO);
    let start = "Run it on a machine of its own";

    let reply = done(&mut h, &driver, press(start));
    settle(&mut h);
    assert_eq!(reply.refused, [refusal(Outside::StartRun)]);
    assert_eq!(STARTED.load(Ordering::SeqCst), 0, "nothing was started");
    h.get_by_label(&refusal(Outside::StartRun));
    assert!(h.query_by_label("A machine is running it.").is_none());
    assert!(
        h.query_by_label_contains("It may have started all the same")
            .is_none(),
        "it did not start, and the window does not say that it may have"
    );

    // The person at the window presses the same button.
    click_button_and_settle(&mut h, start);
    assert_eq!(STARTED.load(Ordering::SeqCst), 1);
    h.get_by_label("A machine is running it.");
}

/// Whatever leads to it, a window in a program's hands hands the system nothing to copy and
/// no link to open. A person's own press does both.
#[test]
fn a_copy_and_a_link_are_taken_out_of_what_the_window_hands_the_system() {
    let (mut h, driver) = driven(ready_to_run_again());
    let driver = driver.hands_off(Duration::ZERO);
    // a run that a person started has a link to follow
    click_button_and_settle(&mut h, "Run it on a machine of its own");
    let link = "https://example.com/runs/1";

    let reply = ask_handing_nothing_over(&mut h, &driver, press(gui::rerun_ui::COPY));
    assert!(reply.ok, "{reply:?}");
    assert_eq!(reply.refused, [refusal(Outside::Copy)]);
    assert_eq!(
        h.state().toast.as_ref().map(|(said, _)| said.clone()),
        Some(refusal(Outside::Copy)),
        "the window says so where it says what it has just done"
    );
    let a_link = of_kind("link", link);
    let reply = ask_handing_nothing_over(&mut h, &driver, press_on(a_link));
    assert!(reply.ok, "{reply:?}");
    assert_eq!(reply.refused, [refusal(Outside::OpenLink)]);

    // The person at the window presses the same two.
    h.get_by_role_and_label(egui::accesskit::Role::Button, gui::rerun_ui::COPY)
        .click();
    h.step();
    assert!(
        matches!(handed_over(&h), [egui::OutputCommand::CopyText(script)] if script.contains("buck2")),
        "{:?}",
        handed_over(&h)
    );
    h.get_by_label(link).click();
    h.step();
    assert!(
        matches!(handed_over(&h), [egui::OutputCommand::OpenUrl(opened)] if opened.url == link),
        "{:?}",
        handed_over(&h)
    );
}

/// While the window is in a program's hands, the person at it is refused too: the window
/// cannot tell their press from what a program's press led to. The strip says what was
/// refused, and to do it again in a moment. A moment later it is done.
#[test]
fn the_person_is_refused_in_a_programs_hands_and_is_told_to_do_it_again() {
    let (mut h, driver) = driven(ready_to_run_again());
    done(&mut h, &driver, key("f9"));
    assert!(gui::driver::in_hands(&h.ctx));

    h.get_by_role_and_label(egui::accesskit::Role::Button, gui::rerun_ui::COPY)
        .click();
    h.step();
    assert_eq!(handed_over(&h), [], "nothing is copied");
    // the strip says so from the next frame on
    h.step();
    h.get_by_label(&format!(
        "{} If that was you, do it again in a moment.",
        refusal(Outside::Copy)
    ));

    let driver = driver.hands_off(Duration::ZERO);
    assert!(!gui::driver::in_hands(&h.ctx));
    h.get_by_role_and_label(egui::accesskit::Role::Button, gui::rerun_ui::COPY)
        .click();
    h.step();
    assert!(
        matches!(handed_over(&h), [egui::OutputCommand::CopyText(script)] if script.contains("buck2")),
        "{:?}",
        handed_over(&h)
    );
    drop(driver);
}

/// Removing from the local cache is a person's to ask for: a program's presses in the Local
/// cache popup remove nothing.
#[test]
fn a_program_removes_nothing_from_the_local_cache() {
    let cache = DemoCache::new();
    let mut app = ready();
    app.open.cache_dir = Some(cache.dir.clone());
    app.open.cache = Some(gui::cache_ui::CacheView::open_at(
        cache.dir.clone(),
        Some(demo_now()),
    ));
    let (mut h, driver) = driven(app);
    let driver = driver.hands_off(Duration::ZERO);
    settle(&mut h);
    h.get_by_label("12.2 MiB in 3 commands");
    let all_there = |cache: &DemoCache| {
        cache.has(CACHED_BUILD) && cache.has(CACHED_TEST) && cache.has(CACHED_OLD)
    };

    let reply = done(&mut h, &driver, press(&format!("Remove {CACHED_OLD}")));
    settle(&mut h);
    assert_eq!(reply.refused, [refusal(Outside::Remove)]);
    assert!(all_there(&cache), "nothing was removed");
    h.get_by_label(&refusal(Outside::Remove));

    // Asking whether to remove everything removes nothing yet. Saying yes would.
    let reply = done(&mut h, &driver, press("Remove all\u{2026}"));
    assert!(reply.went_through(), "{reply:?}");
    let reply = done(&mut h, &driver, press("Remove them"));
    settle(&mut h);
    assert_eq!(reply.refused, [refusal(Outside::Remove)]);
    assert!(all_there(&cache), "nothing was removed");
    h.get_by_label("12.2 MiB in 3 commands");

    // A program may have the cache listed again: that removes nothing.
    let reply = done(&mut h, &driver, press("Refresh"));
    settle(&mut h);
    assert!(reply.went_through(), "{reply:?}");

    // The person at the window presses Remove.
    click_and_settle(&mut h, &format!("Remove {CACHED_OLD}"));
    assert!(!cache.has(CACHED_OLD));
    assert!(cache.has(CACHED_BUILD) && cache.has(CACHED_TEST));
}

/// A build that came from `checkout`: the list of commands over it is of that checkout.
fn ready_from(checkout: &DemoCheckout) -> gui::Ready {
    let mut app = ready();
    Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .path = checkout
        .root
        .join("demo-trace.json")
        .to_string_lossy()
        .into_owned();
    app
}

/// A file dialog is the system's, not the window's: a program's press of the button for one
/// in the list of commands shows none.
#[test]
fn a_program_is_shown_no_file_dialog_from_the_list_of_commands() {
    let checkout = DemoCheckout::new();
    let mut app = ready_from(&checkout);
    app.open.chooser = Some(gui::open::Chooser::at_utc(demo_now()));
    let (mut h, driver) = driven(app);
    settle(&mut h);
    let in_the_list = drive::Target {
        within: Some("Buck2 invocations".to_owned()),
        ..words(FILE_DIALOG)
    };
    let reply = done(&mut h, &driver, press_on(in_the_list));
    settle(&mut h);
    assert_eq!(reply.refused, [refusal(Outside::ChooseFile)]);
    h.get_by_label(&refusal(Outside::ChooseFile));
    assert!(
        !h.get_by_role_and_label(egui::accesskit::Role::Button, FILE_DIALOG)
            .accesskit_node()
            .is_disabled(),
        "no dialog is up: the button is not waiting for one"
    );
}

/// Saving the Preferences writes the settings file and changes what retrace does from then
/// on, the limit of its cache among it: a program's press of Save does neither.
#[test]
fn a_program_saves_no_preferences() {
    let as_it_was = "[appearance]\nrow_height = 20.0\n";
    let settings = SettingsFile::new(Some(as_it_was));
    let (mut h, driver) = driven(ready());
    let driver = driver.hands_off(Duration::ZERO);
    settings.used_in(&h.ctx);
    let put_in_use = settings_put_in_use().len();
    done(&mut h, &driver, press("View"));
    done(&mut h, &driver, press(gui::prefs_ui::ITEM));
    // A program may change what the window shows: that changes nothing yet.
    let reply = done(&mut h, &driver, press(IN_FLIGHT_STRIP));
    assert!(reply.went_through(), "{reply:?}");

    let reply = done(&mut h, &driver, press("Save"));
    h.run();
    assert_eq!(reply.refused, [refusal(Outside::ChangeSettings)]);
    assert_eq!(
        std::fs::read_to_string(&settings.file).unwrap(),
        as_it_was,
        "the settings file is as it was"
    );
    assert_eq!(
        settings_put_in_use().len(),
        put_in_use,
        "no settings were put in use"
    );
    h.get_by_label(&refusal(Outside::ChangeSettings));
    assert!(h.query_by_label("Saved, and in use from now on.").is_none());

    // The person at the window presses Save.
    click_button(&mut h, "Save");
    let saved = std::fs::read_to_string(&settings.file).unwrap();
    assert!(saved.contains("concurrency_strip = false"), "{saved}");
    assert_eq!(settings_put_in_use().len(), put_in_use + 1);
    h.get_by_label("Saved, and in use from now on.");
}

/// The page that starts a report of a problem says that it copied only when it did: a
/// program's press of its button copies nothing, and the page says why.
#[test]
fn a_program_copies_nothing_from_the_page_that_starts_a_report() {
    let (mut h, driver) = driven(ready_over("chain"));
    // the lines are copied once the page knows which build this is
    gui::help_menu::build_told_by(&h.ctx, build_known);
    let driver = driver.hands_off(Duration::ZERO);
    done(&mut h, &driver, press(gui::help_menu::REPORT));
    let reply = ask_handing_nothing_over(&mut h, &driver, press("Copy these lines"));
    h.run();
    assert!(reply.ok, "{reply:?}");
    assert_eq!(reply.refused, [refusal(Outside::Copy)]);
    h.get_by_label(&refusal(Outside::Copy));
    assert!(
        h.query_by_label("Copied.").is_none(),
        "the page does not say that it copied"
    );

    // The person at the window presses the same button.
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Copy these lines")
        .click();
    let copied = copied_in(&mut h, 5).expect("the lines are copied");
    assert!(copied.ends_with("\nCommand ID: aaaa-bbbb\n"), "{copied}");
    h.run();
    h.get_by_label("Copied.");
    assert!(h.query_by_label(&refusal(Outside::Copy)).is_none());
}

/// Saving what an action ran shows a file dialog and writes a file, and copying it writes the
/// clipboard: neither is done for a program.
#[test]
fn a_program_saves_and_copies_nothing_of_what_an_action_ran() {
    let fixture = ExecutionFixture::create();
    let (mut h, driver) = driven(fixture.ready());
    let reply = done(&mut h, &driver, press("Save\u{2026}"));
    assert_eq!(reply.refused, [refusal(Outside::ChooseFile)]);
    h.get_by_label(&refusal(Outside::ChooseFile));
    assert!(h.query_by_label("Save in progress\u{2026}").is_none());

    let reply = ask_handing_nothing_over(&mut h, &driver, press("Copy command"));
    assert_eq!(reply.refused, [refusal(Outside::Copy)]);
    assert_eq!(
        h.state().toast.as_ref().map(|(said, _)| said.clone()),
        Some(refusal(Outside::Copy)),
        "the window does not say that it copied"
    );
}

/// Asking the record of commands reaches another machine, so it is a person's to cause: a
/// list of commands that a program had read is of this machine's logs, and a program's Enter
/// in its box searches nothing.
#[test]
fn a_program_has_the_record_of_commands_asked_nothing() {
    let checkout = DemoCheckout::new();
    let (mut h, driver) = driven(ready_from(&checkout));
    // one of the machines that the made-up record says its commands ran on
    let elsewhere = "laptop: /data/checkout";
    let only_here = format!(
        "{} This list has this machine's invocations only: Refresh it yourself for the rest.",
        refusal(Outside::AskRecord)
    );

    // The list is read for the first time a moment after a program's press of a key.
    done(&mut h, &driver, key("f9"));
    h.state_mut().open.chooser =
        Some(gui::open::Chooser::at_utc(demo_now()).asking(made_up_record));
    settle(&mut h);
    h.get_by_label(DEMO_BUILD);
    assert!(
        h.query_by_label_contains(elsewhere).is_none(),
        "the record was not asked"
    );
    h.get_by_label("invocations run in this checkout");
    h.get_by_label(&only_here);

    // The person at the window has it read again.
    let driver = driver.hands_off(Duration::ZERO);
    click_button_and_settle(&mut h, "Refresh");
    h.get_by_label_contains(elsewhere);
    assert!(h.query_by_label(&only_here).is_none());

    // A program's Enter in the box searches nobody's commands.
    let the_box = words("search invocations, or paste a Command ID, a link or a path");
    let reply = done(
        &mut h,
        &driver,
        typing("elsewhere", Some(the_box), false, true),
    );
    settle(&mut h);
    assert_eq!(reply.refused, [refusal(Outside::AskRecord)]);
    h.get_by_label(&refusal(Outside::AskRecord));
    assert!(
        h.query_by_label_contains("of everyone's invocations of the last")
            .is_none(),
        "nothing was searched"
    );
    h.get_by_label(
        "your invocations that have this text \u{00b7} Enter searches everyone's invocations",
    );

    // The person's own Enter does.
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    h.get_by_label("1 of everyone's invocations of the last 7 days");
    assert!(h.query_by_label(&refusal(Outside::AskRecord)).is_none());
}

/// The words that the strip of a window that can be driven has for no program yet.
const CAN_BE_DRIVEN: &str = "A program that you run on this machine can drive this window.";

/// What the strip says once "Stop it" was pressed.
const NO_LONGER_DRIVEN: &str = "Programs can no longer drive this window.";

/// Where the strip's "Stop it" button is.
fn stop_it(h: &egui_kittest::Harness<'_, gui::Ready>) -> egui::Rect {
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Stop it")
        .rect()
}

/// The strip is the window's own, and so is its "Stop it". Whatever a program sends, however
/// long and with whatever line breaks in it, the button is where it was, in the window, and
/// is pressed. The strip says what a program last did only of a request that the window took
/// up, and says what the program sent short, on one line and as the program's.
#[test]
fn stop_it_stays_where_it_is_and_the_strip_says_nothing_as_a_program_wrote_it() {
    let (mut h, driver) = driven(ready());
    let driver = driver.hands_off(Duration::ZERO);
    let stop = stop_it(&h);
    let bar = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        h.get_by_role_and_label(egui::accesskit::Role::Button, "Open")
            .rect()
    };
    let under_the_strip = bar(&h);
    h.get_by_label(CAN_BE_DRIVEN);

    // Keys that are no keys, with the strip's own words among them: the window does not
    // take the request up, and the strip says nothing of it.
    let no_keys = format!("{}\n{NO_LONGER_DRIVEN}\n", "x".repeat(50_000));
    let why = not_done(&mut h, &driver, key(&no_keys));
    assert!(why.contains("is not a key"));
    h.run();
    h.get_by_label(CAN_BE_DRIVEN);
    assert!(h.query_by_label_contains(NO_LONGER_DRIVEN).is_none());
    assert_eq!(stop_it(&h), stop);

    // A number of three hundred digits is said in a few.
    done(&mut h, &driver, show(0.0, 1e300));
    h.run();
    h.get_by_label("A program drove this window. Last: it showed 0 s to 1000000000 s.");
    assert_eq!(stop_it(&h), stop);

    // A request that the window does take up: a great many keys, a line to each. It is
    // under way for as long as it takes to press them all.
    let under_way = driver.submit(key(&"f13\n".repeat(16_000)));
    for _ in 0..4 {
        h.step();
    }
    h.get_by_label(&format!(
        "A program is driving this window. Last: it pressed \u{201c}{}\u{2026}\u{201d}.",
        "f13 ".repeat(10)
    ));
    assert_eq!(stop_it(&h), stop, "the button is where it was");
    assert!(
        h.ctx.viewport_rect().contains_rect(stop),
        "and that is in the window: {stop:?}"
    );
    assert_eq!(
        bar(&h),
        under_the_strip,
        "the strip is as tall as it was, on one line"
    );

    // The person presses it.
    h.hover_at(stop.center());
    h.step();
    h.drag_at(stop.center());
    h.step();
    h.drop_at(stop.center());
    h.run();
    h.get_by_label(NO_LONGER_DRIVEN);
    assert!(!gui::driver::can_be_driven(&h.ctx));
    let reply = under_way
        .try_recv()
        .expect("what was under way is answered");
    assert!(!reply.ok, "{reply:?}");
}

/// A program's pointer does not spoil the person's own press. With a button of the mouse
/// down on "Stop it", a pointer that a program moved away would make the press no click,
/// and a program that kept asking would keep the person from stopping it. Nothing of a
/// program's goes in while the person's button is down.
#[test]
fn a_program_does_not_spoil_the_persons_press_on_stop_it() {
    // Sixty frames a second: the button is down for a few of them, which is a click. Down
    // for a second, it would be none.
    let (mut h, driver) = driven_on(ready(), 1.0 / 60.0, 1.0);
    let stop = stop_it(&h).center();
    h.hover_at(stop);
    h.run();
    h.drag_at(stop);
    h.step();

    // The button is down. A program points the mouse at the middle of the window.
    let hover = driver.submit(hover(place(700.0, 600.0)));
    for _ in 0..4 {
        h.step();
    }
    assert!(hover.try_recv().is_err(), "the program's request waits");

    h.drop_at(stop);
    h.run();
    h.get_by_label(NO_LONGER_DRIVEN);
    assert!(!gui::driver::can_be_driven(&h.ctx));
    let reply = hover.try_recv().expect("answered as it was stopped");
    assert_eq!(
        reply.error.as_deref(),
        Some("\u{201c}Stop it\u{201d} was pressed at the window: no program can drive it any more")
    );
}

/// The parts that `look` says have the keyboard, by their kinds.
fn have_the_keyboard(
    h: &mut egui_kittest::Harness<'_, gui::Ready>,
    driver: &Driver,
) -> Vec<String> {
    look(h, driver)
        .into_iter()
        .filter(|part| part.is.contains(&"has the keyboard".to_owned()))
        .map(|part| part.role)
        .collect()
}

/// What a program gave the keyboard to does not keep it once the window is out of the
/// program's hands: the person's next Space or Enter would press it as the person's own.
/// A text box keeps it, for what is typed next.
#[test]
fn a_button_that_a_program_gave_the_keyboard_to_does_not_keep_it() {
    let (mut h, driver) = driven(ready());
    // In the program's hands for as long as this test takes, however slow the machine.
    let driver = driver.hands_off(Duration::from_secs(3600));
    done(&mut h, &driver, key("tab"));
    h.run();
    let held = have_the_keyboard(&mut h, &driver);
    assert_eq!(held.len(), 1, "Tab gave the keyboard to a part: {held:?}");
    assert_ne!(held, ["text box"]);

    // The window is the person's again.
    let driver = driver.hands_off(Duration::ZERO);
    h.run();
    let held = have_the_keyboard(&mut h, &driver);
    assert!(held.is_empty(), "no part has the keyboard: {held:?}");

    // A text box keeps it: the program's next request types into it.
    done(&mut h, &driver, key("cmd+f"));
    h.run();
    h.run();
    assert_eq!(have_the_keyboard(&mut h, &driver), ["text box"]);
    let reply = done(&mut h, &driver, typing("link", None, false, false));
    assert!(
        reply
            .says()
            .is_some_and(|said| said.starts_with("typed \u{201c}link\u{201d} into text box")),
        "{reply:?}"
    );
}

/// The ground that `words` are drawn on in the window's last frame: what the smallest
/// filled rectangle around them is filled with.
fn ground_under(h: &egui_kittest::Harness<'_, gui::Ready>, words: egui::Rect) -> egui::Color32 {
    h.output()
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Rect(rect)
                if rect.fill != egui::Color32::TRANSPARENT && rect.rect.contains_rect(words) =>
            {
                Some((rect.rect.area(), rect.fill))
            }
            _ => None,
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, fill)| fill)
        .expect("the words are on a ground")
}

/// A note is a program's, and looks it. It begins with words of the window's own that say
/// so, and it is not in the color of the strip, which is the window's own to speak in. A
/// place outside the window is no place for a note: its card would be drawn in the window
/// with nothing to show what it is about.
#[test]
fn a_note_says_that_a_program_wrote_it_and_does_not_look_like_the_strip() {
    let (mut h, driver) = driven(ready());
    for (x, y) in [(-50.0, -50.0), (5000.0, 40.0), (700.0, 900.5)] {
        let why = not_done(&mut h, &driver, point(place(x, y), NO_LONGER_DRIVEN));
        assert_eq!(
            why,
            format!(
                "the place {x},{y} is not inside the window: a note is left at something \
                 that is in it"
            )
        );
    }
    h.run();
    h.get_by_label(CAN_BE_DRIVEN);
    let state = done(&mut h, &driver, Request::State);
    assert!(state.result["notes"].as_array().unwrap().is_empty());

    done(
        &mut h,
        &driver,
        point(place(700.0, 600.0), NO_LONGER_DRIVEN),
    );
    h.run();
    let drawn = drawn_over(&h);
    let at = |text: &str| {
        drawn
            .iter()
            .find(|(drawn, _)| drawn == text)
            .map(|(_, at)| *at)
            .unwrap_or_else(|| panic!("{text} is not drawn"))
    };
    let from = at("Note from the program:");
    let words = at(NO_LONGER_DRIVEN);
    assert!(
        from.bottom() <= words.top() + 2.0 && (from.left() - words.left()).abs() < 0.5,
        "the window's words are first, over the program's: {from:?} and {words:?}"
    );
    let note = ground_under(&h, from.union(words));
    let strip_says = h
        .get_by_label_contains("A program drove this window. Last: it left a note at ")
        .rect();
    let strip = ground_under(&h, strip_says);
    assert_ne!(note, strip, "a note is not in the strip's color");
    // nor is the ring that it puts around the place
    let ring = h
        .output()
        .shapes
        .iter()
        .find_map(|clipped| match &clipped.shape {
            egui::Shape::Circle(circle) if circle.stroke.width == 2.0 => Some(circle.stroke.color),
            _ => None,
        })
        .expect("a ring is drawn around the place");
    assert_ne!(ring, strip);
}

/// A note at the selected action is at that action. Once another action is selected, the
/// note goes: it does not move to the bar that is selected next, to say of it what was said
/// of the first.
#[test]
fn a_note_at_the_selection_stays_with_the_action_it_was_left_at() {
    let (mut h, driver) = driven(ready());
    let note = "The slowest step.";
    let noted = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        drawn_over(h).into_iter().any(|(text, _)| text == note)
    };
    done(&mut h, &driver, select("cxx_link"));
    h.state_mut().detail = None;
    done(&mut h, &driver, point(selection(), note));
    h.run();
    assert!(noted(&h));
    // It stays for as long as that action is the selection.
    h.run();
    assert!(noted(&h));

    // The person selects another action.
    let other = action_named(h.state(), "genrule");
    h.state_mut().select(other);
    h.state_mut().detail = None;
    h.run();
    assert_eq!(h.state().selected, Some(other));
    assert!(!noted(&h), "the note is not at the action selected next");
    let state = done(&mut h, &driver, Request::State);
    assert!(
        state.result["notes"].as_array().unwrap().is_empty(),
        "the note is gone: {state:?}"
    );

    // It does not come back with the action that it was left at.
    done(&mut h, &driver, select("cxx_link"));
    h.state_mut().detail = None;
    h.run();
    assert!(!noted(&h));
}

/// Notes at two parts that are called the same are two notes: neither takes the place of
/// the other. A second note at the same part does take the place of the first.
#[test]
fn notes_at_two_parts_that_are_called_the_same_do_not_replace_each_other() {
    let (mut h, driver) = driven(ready());
    let parts = look(&mut h, &driver);
    let unnamed: Vec<u32> = parts
        .iter()
        .filter(|part| part.role == "part" && part.text.is_empty())
        .map(|part| part.reference)
        .collect();
    assert!(
        unnamed.len() >= 2,
        "the window has parts that are called the same: {parts:#?}"
    );
    for (reference, note) in [(unnamed[0], "the first"), (unnamed[1], "the second")] {
        let reply = done(&mut h, &driver, point(numbered(reference), note));
        assert_eq!(reply.says(), Some("left a note at part"));
    }
    h.run();
    let notes = |h: &mut egui_kittest::Harness<'_, gui::Ready>| -> Vec<String> {
        let state = done(h, &driver, Request::State);
        state.result["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|note| note["note"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(notes(&mut h), ["the first", "the second"]);

    done(
        &mut h,
        &driver,
        point(numbered(unnamed[0]), "the first, again"),
    );
    h.run();
    assert_eq!(notes(&mut h), ["the second", "the first, again"]);
}

// ---- the strip, the socket, and opening ----

/// Once "Stop it" was pressed the strip says so for a while and then goes, and the window
/// is the person's alone again. The strip stays for as long as a program's notes are in the
/// window: its button is what takes them all away.
#[test]
fn the_strip_goes_once_stop_it_was_pressed_and_the_notes_are_gone() {
    use egui::accesskit::Role;
    const NO_LONGER: &str = "Programs can no longer drive this window.";
    let (mut h, driver) = driven(ready());
    // no waiting here: the strip has said it for long enough as soon as it has said it
    let driver = driver.strip_stays(Duration::ZERO);
    let top_of_the_bar = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        h.get_by_role_and_label(Role::Button, "Open").rect().top()
    };
    let under_the_strip = top_of_the_bar(&h);
    assert!(gui::driver::can_be_driven(&h.ctx));
    done(&mut h, &driver, point(words("Help"), "a note"));
    h.run();
    click_button(&mut h, "Stop it");
    assert!(!gui::driver::can_be_driven(&h.ctx));

    // The note is still in the window, and so is the strip, with the button that removes it.
    h.get_by_label(NO_LONGER);
    assert_eq!(top_of_the_bar(&h), under_the_strip);
    click_button(&mut h, REMOVE_NOTES);
    assert!(h.query_by_label(NO_LONGER).is_none(), "the strip has gone");
    assert!(h.query_by_label(REMOVE_NOTES).is_none());
    assert!(
        top_of_the_bar(&h) < under_the_strip,
        "the window has the strip's place back"
    );

    // While the strip still says it, the window asks to be drawn again by the time the strip
    // is to go: nothing else draws a window that nobody touches.
    let (mut h, driver) = driven(ready());
    let stays = Duration::from_secs(60);
    let _driver = driver.strip_stays(stays);
    click_button(&mut h, "Stop it");
    h.get_by_label(NO_LONGER);
    let again = h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay;
    assert!(
        again <= stays,
        "the window is drawn again in {again:?}, and the strip goes in {stays:?}"
    );
}

/// The strip above everything says that a program can drive the window, what a program last
/// did and what the window would not do for it. "Stop it" ends the driving for good.
#[test]
fn the_strip_says_what_a_program_last_did_and_stop_it_ends_it() {
    let (mut h, driver) = driven(ready_to_run_again());
    h.get_by_label("A program that you run on this machine can drive this window.");
    let strip = h
        .get_by_role_and_label(egui::accesskit::Role::Button, "Stop it")
        .rect();
    let bar = h
        .get_by_role_and_label(egui::accesskit::Role::Button, "Open")
        .rect();
    assert!(
        strip.bottom() <= bar.top(),
        "the strip is above everything else in the window: {strip:?} and {bar:?}"
    );

    done(&mut h, &driver, press("Build timeline"));
    h.run();
    h.get_by_label(
        "A program is driving this window. Last: it pressed \u{201c}Build timeline\u{201d}.",
    );
    // Once the window is out of the program's hands, the strip speaks of it in the past.
    let driver = driver.hands_off(Duration::ZERO);
    h.run();
    h.get_by_label("A program drove this window. Last: it pressed \u{201c}Build timeline\u{201d}.");
    h.state_mut().panels.command = false;

    // What the window would not do is said for a while, in place of what was last done.
    done(&mut h, &driver, press("Run it on a machine of its own"));
    h.run();
    h.get_by_label(&format!(
        "{} If that was you, do it again in a moment.",
        refusal(Outside::StartRun)
    ));

    // A note can be removed at the window.
    done(&mut h, &driver, point(words("Help"), "a note"));
    h.run();
    // The button says whose notes, and the pointer resting on it says what a note is.
    h.get_by_role_and_label(egui::accesskit::Role::Button, REMOVE_NOTES)
        .hover();
    h.run();
    h.get_by_label_contains("every note that the program left in this window");
    click_button(&mut h, REMOVE_NOTES);
    let state = done(&mut h, &driver, Request::State);
    assert!(state.result["notes"].as_array().unwrap().is_empty());
    assert!(h.query_by_label(REMOVE_NOTES).is_none());

    // One request is under way and one waits behind it as the person presses Stop it.
    let under_way = driver.submit(wait_for(Some("words that never show"), None, Some(100.0)));
    h.step();
    let waiting = driver.submit(press("Build timeline"));
    click_button(&mut h, "Stop it");
    let stopped = Some(
        "\u{201c}Stop it\u{201d} was pressed at the window: no program can drive it any more"
            .to_owned(),
    );
    assert_eq!(under_way.try_recv().unwrap().error, stopped);
    assert_eq!(waiting.try_recv().unwrap().error, stopped);
    assert!(!h.state().panels.command, "what waited was not carried out");
    h.get_by_label("Programs can no longer drive this window.");
    assert!(h.query_by_label("Stop it").is_none());

    // From then on a request is answered at once, and nothing is done.
    let late = driver.submit(press("Build timeline"));
    assert_eq!(late.try_recv().unwrap().error, stopped);
    h.run();
    assert!(!h.state().panels.command);
    // The window is nobody's but the person's.
    assert!(!gui::driver::in_hands(&h.ctx));
}

/// What the strip's button that takes a program's notes away says.
const REMOVE_NOTES: &str = "Remove the program's notes";

/// Puts the window in a program's hands, as it is when a program that has acted on it
/// goes on to look at it. Its strip then says the same while a picture is drawn as it does
/// once the picture is handed over: that a program is driving the window.
fn in_a_programs_hands(h: &mut egui_kittest::Harness<'_, gui::Ready>, driver: &Driver) {
    done(h, driver, key("f9"));
    assert!(gui::driver::in_hands(&h.ctx));
}

/// A program is handed a picture of the window: what the person at it sees, the strip and
/// the program's notes included, at the size of the window in points.
///
/// A note fades in, as a popup does. The picture is asked for as soon as the note is left,
/// in a window that draws sixty frames a second, and shows the note as it is once it is all
/// there.
#[test]
fn a_program_is_handed_a_picture_of_the_window() {
    if !pictures_are_compared() {
        return;
    }
    let (mut h, driver) = driven_drawing(ready_over("tour"), 1.0 / 60.0, 1.0);
    // As a real window has it. The windows of these tests otherwise draw at once what fades
    // in: the harness gives them no time for it.
    h.ctx.all_styles_mut(|style| style.animation_time = 0.2);
    in_a_programs_hands(&mut h, &driver);
    done(
        &mut h,
        &driver,
        point(
            words("Critical path"),
            "The whole chain of steps is in here.",
        ),
    );
    let reply = done(&mut h, &driver, Request::Shot);
    let shot = drive::Shot::of(&reply).expect("the answer has the picture");
    assert_eq!((shot.width, shot.height), (1450, 900));
    assert!(shot.png.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(
        shot.png.len() < 1450 * 900 * 3 / 8,
        "packed to under an eighth of its colors: {} bytes",
        shot.png.len()
    );

    // It is the picture that the window draws.
    settle(&mut h);
    let drawn = h.render().expect("the scene is drawn");
    let rgb = drawn
        .pixels()
        .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
        .collect();
    let drawn =
        retrace::picture::Picture::new(drawn.width() as usize, drawn.height() as usize, rgb)
            .expect("the window has a size");
    assert!(
        shot.png == drawn.png(),
        "the picture is not the window as it is drawn"
    );
    // The strip says what the program last did, as for anything else it asks.
    h.get_by_label("A program is driving this window. Last: it took a picture of the window.");
    assert!(reply.refused.is_empty());
}

/// A screen that draws two pixels to a point draws the window at twice its size. The picture
/// that a program is handed is at the window's size in points, so that a place in it is the
/// same place in the window: what `look` says is at 100,40 is at 100,40 in the picture.
#[test]
fn the_picture_of_a_window_is_at_its_size_in_points_whatever_the_screen() {
    if !pictures_are_compared() {
        return;
    }
    let (mut h, driver) = driven_drawing(ready_over("tour"), 0.25, 2.0);
    in_a_programs_hands(&mut h, &driver);
    let reply = done(&mut h, &driver, Request::Shot);
    let shot = drive::Shot::of(&reply).expect("the answer has the picture");
    assert_eq!((shot.width, shot.height), (1450, 900));

    settle(&mut h);
    let drawn = h.render().expect("the scene is drawn");
    assert_eq!((drawn.width(), drawn.height()), (2900, 1800));
    let rgb = drawn
        .pixels()
        .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
        .collect();
    let drawn = retrace::picture::Picture::new(2900, 1800, rgb).expect("the window has a size");
    let at_its_size = drawn.scaled_to(1450, 900);
    assert!(
        shot.png == at_its_size.png(),
        "the picture is not the window as it is drawn, at half the size"
    );

    // One place that `look` gives, in points: the strip's button. In the picture its edges
    // are where `look` says they are. Outside them is the strip, in the color that the
    // strip is drawn in, and inside them is the button, which is another color.
    let parts = looking(&mut h, &driver, None, Some("Stop it"));
    let [left, top, width, height] = part(&parts, "button", "Stop it").rect;
    let down = (top + height / 2.0).round() as usize;
    let color_at = |across: f32| {
        at_its_size
            .color_at(across.round() as usize, down)
            .expect("the place is in the picture")
    };
    let strip = retrace::config::ui_color(retrace::config::UI_CAUTION);
    let strip = [strip.r(), strip.g(), strip.b()];
    assert_eq!(color_at(left - 3.0), strip, "left of the button");
    assert_eq!(color_at(left + width + 3.0), strip, "right of the button");
    let button = color_at(left + 2.0);
    assert_ne!(button, strip, "inside the button's left edge");
    assert_eq!(
        color_at(left + width - 2.0),
        button,
        "inside the button's right edge"
    );
}

/// What draws the window's pictures draws its ground where the window draws nothing, says
/// why there is no picture where there can be none, and lets go of the textures that it is
/// told a pass has done with.
#[test]
fn what_draws_a_picture_says_why_there_is_none() {
    if !pictures_are_compared() {
        return;
    }
    let renderer = egui_kittest::wgpu::create_render_state(
        egui_kittest::wgpu::default_wgpu_setup(),
        eframe::egui_wgpu::RendererOptions::PREDICTABLE,
    );
    let draws = gui::offscreen::WithRenderer {
        renderer: renderer.clone(),
        made_with: eframe::egui_wgpu::RendererOptions::PREDICTABLE,
        ground: [1.0, 0.0, 0.0, 1.0],
    };
    let ctx = egui::Context::default();
    // a pass of a window of this size, which draws nothing
    let pass = |size: egui::Vec2| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            ..Default::default()
        };
        ctx.run_ui(input, |_| {})
    };
    let has = |texture: egui::TextureId| renderer.renderer.read().texture(&texture).is_some();

    let mut output = pass(egui::vec2(40.0, 30.0));
    let picture = draws.picture(&ctx, &output).expect("drawn");
    let red = retrace::picture::Picture::new(40, 30, [255, 0, 0].repeat(40 * 30))
        .expect("a picture of a size");
    assert!(picture.png() == red.png(), "the ground, all over");

    // Part of a texture that the renderer was never handed whole: no picture, and the
    // window goes on.
    let never_whole = egui::TextureId::User(77);
    let dot = || egui::ColorImage::filled([1, 1], egui::Color32::RED);
    let part = egui::epaint::ImageDelta::partial([0, 0], dot(), Default::default());
    output
        .textures_delta
        .set
        .insert(never_whole, std::iter::once(part).collect());
    let why = draws.picture(&ctx, &output).expect_err("no picture");
    assert!(why.contains("does not have all"), "{why}");
    assert!(!has(never_whole));

    // Handed whole, it is the renderer's, until the renderer is told that a pass has done
    // with it.
    let whole = egui::epaint::ImageDelta::full(dot(), Default::default());
    output
        .textures_delta
        .set
        .insert(never_whole, std::iter::once(whole).collect());
    draws.picture(&ctx, &output).expect("drawn");
    assert!(has(never_whole));
    draws.free(&[never_whole]);
    assert!(!has(never_whole));
    output.textures_delta.clear();

    // A window of no size has no picture.
    let mut nothing = pass(egui::Vec2::ZERO);
    let why = draws.picture(&ctx, &nothing).expect_err("no picture");
    assert!(why.contains("no size"), "{why}");
    nothing.textures_delta.clear();
}

/// The window of a harness, for a pass that the driver runs. The harness draws its windows
/// inside a frame of its own, 8 points in from the edge, and a part is told from the others
/// by where in the window's making it was made. A pass of the driver's is given the same
/// frame here, so that it draws what the harness draws. A real window has no such frame:
/// what runs it hands it the root of the pass, as the driver does.
struct InHarness<'a>(&'a mut gui::Ready);

impl Driven for InHarness<'_> {
    fn state(&self) -> serde_json::Value {
        Driven::state(&*self.0)
    }

    fn at_rest(&self) -> bool {
        Driven::at_rest(&*self.0)
    }

    fn open(&mut self, what: &str) -> Result<String, String> {
        Driven::open(&mut *self.0, what)
    }

    fn open_failure(&self) -> Option<String> {
        Driven::open_failure(&*self.0)
    }

    fn select(&mut self, action: &str) -> Result<String, String> {
        Driven::select(&mut *self.0, action)
    }

    fn show(&mut self, from: f64, to: f64) -> Result<String, String> {
        Driven::show(&mut *self.0, from, to)
    }

    fn selection(&self) -> Option<egui::Rect> {
        Driven::selection(&*self.0)
    }

    fn say(&mut self, said: String) {
        Driven::say(&mut *self.0, said);
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        ui.scope_builder(egui::UiBuilder::new(), |ui| {
            egui::Frame::central_panel(ui.style())
                .outer_margin(8.0)
                .inner_margin(0.0)
                .show(ui, |ui| Driven::draw(&mut *self.0, ui));
        });
    }
}

/// A window that is covered by another window is not drawn, and is asked for no frame. A
/// program is handed a picture of it all the same: the window draws itself for it, with
/// what the program did while it was out of view. The picture is what the window shows
/// once it is in view again.
#[test]
fn a_window_that_is_not_in_view_draws_a_picture_of_itself() {
    if !pictures_are_compared() {
        return;
    }
    let (mut h, driver) = driven_drawing(ready_over("tour"), 0.25, 1.0);
    cover(&mut h, true);
    assert!(gui::driver::unseen(&h.ctx));
    // Letters that the window has not written before: its fonts grow in a pass that the
    // harness, which paints the window, never sees.
    let note = "\u{a7}\u{b6} \u{c5}\u{d8}\u{e6}: the whole chain of steps is in here.";
    let left = ask_unseen(&mut h, &driver, point(words("Critical path"), note));
    assert!(left.ok, "{left:?}");
    // An action is selected, and its popup comes up while the window is out of view. A
    // popup takes a few passes to find its size: it has had them by the pass that the
    // picture is of.
    let selected = ask_unseen(&mut h, &driver, select("symlink tree"));
    assert!(selected.ok, "{selected:?}");

    let answer = driver.submit(Request::Shot);
    let ctx = h.ctx.clone();
    let deadline = Instant::now() + Duration::from_secs(60);
    let reply = loop {
        driver.serve_unseen(&ctx, &mut InHarness(h.state_mut()));
        if let Ok(reply) = answer.try_recv() {
            break reply;
        }
        assert!(Instant::now() < deadline, "the window did not answer");
        std::thread::sleep(Duration::from_millis(5));
    };
    let shot = drive::Shot::of(&reply).unwrap_or_else(|| panic!("no picture: {reply:?}"));
    assert_eq!((shot.width, shot.height), (1450, 900));

    // In view again, the window shows what the picture has: the note and the popup are in
    // both.
    cover(&mut h, false);
    settle(&mut h);
    h.get_by_label(&format!("Note: {note}"));
    assert!(
        h.query_all_by_label("root//cli:buck2 (symlink tree)")
            .next()
            .is_some(),
        "the popup of the action that was selected"
    );
    let drawn = h.render().expect("the scene is drawn");
    let rgb = drawn
        .pixels()
        .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
        .collect();
    let drawn = retrace::picture::Picture::new(1450, 900, rgb).expect("the window has a size");
    assert!(
        shot.png == drawn.png(),
        "the picture is not the window as it is drawn once it is in view"
    );
    // And it is not the window as it was before the program did any of that.
    let before = {
        let (mut h, driver) = driven_drawing(ready_over("tour"), 0.25, 1.0);
        let reply = done(&mut h, &driver, Request::Shot);
        drive::Shot::of(&reply).expect("the answer has the picture")
    };
    assert!(
        shot.png != before.png,
        "the note and the popup are in the picture"
    );
}

/// A graphics card that is asked for what it does not do ends the program. What draws the
/// window's pictures does not ask it: of a window that is larger than the card draws, and
/// with a renderer that is not made as a picture is drawn, there is no picture, and why is
/// said. The window goes on.
#[test]
fn what_draws_a_picture_asks_the_card_for_nothing_that_the_card_refuses() {
    use eframe::egui_wgpu;

    if !pictures_are_compared() {
        return;
    }
    let made_with = egui_wgpu::RendererOptions::PREDICTABLE;
    let renderer = egui_kittest::wgpu::create_render_state(
        egui_kittest::wgpu::default_wgpu_setup(),
        made_with,
    );
    let ctx = egui::Context::default();
    // a pass of a window of this size, which has a few words in it
    let pass = |size: egui::Vec2| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            ..Default::default()
        };
        ctx.run_ui(input, |ui| {
            ui.label("a window of a few words");
        })
    };
    let draws = gui::offscreen::WithRenderer {
        renderer: renderer.clone(),
        made_with,
        ground: [1.0, 0.0, 0.0, 1.0],
    };
    let mut small = pass(egui::vec2(40.0, 30.0));
    let picture = draws.picture(&ctx, &small).expect("drawn");
    assert_eq!((picture.width(), picture.height()), (40, 30));

    // The renderer of a window that is drawn with four samples to a pixel.
    let four = egui_wgpu::RendererOptions {
        msaa_samples: 4,
        ..made_with
    };
    let for_four = egui_wgpu::Renderer::new(&renderer.device, renderer.target_format, four);
    let mut other = renderer.clone();
    other.renderer = std::sync::Arc::new(egui::mutex::RwLock::new(for_four));
    let with_four = gui::offscreen::WithRenderer {
        renderer: other,
        made_with: four,
        ground: [1.0, 0.0, 0.0, 1.0],
    };
    let why = with_four.picture(&ctx, &small).expect_err("no picture");
    assert!(why.contains("4 samples to a pixel"), "{why}");
    small.textures_delta.clear();

    // One pixel wider than the card draws.
    let longest = renderer.device.limits().max_texture_dimension_2d;
    let mut wide = pass(egui::vec2(longest as f32 + 1.0, 30.0));
    let why = draws.picture(&ctx, &wide).expect_err("no picture");
    assert!(
        why.starts_with(&format!("the window is {} by 30 pixels", longest + 1)),
        "{why}"
    );
    wide.textures_delta.clear();

    // The card draws what it is asked for after that.
    let mut small = pass(egui::vec2(40.0, 30.0));
    let picture = draws.picture(&ctx, &small).expect("drawn");
    assert_eq!((picture.width(), picture.height()), (40, 30));
    small.textures_delta.clear();
}

/// Has the window system say whether the window of `h` is covered by another window.
fn cover(h: &mut egui_kittest::Harness<'_, gui::Ready>, covered: bool) {
    let window = h
        .input_mut()
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default();
    window.minimized = Some(false);
    window.occluded = Some(covered);
    h.step();
}

/// Asks the window for `request` while it is not drawn. As eframe has it then: no frame is
/// drawn, and the window is told to answer.
fn ask_unseen(
    h: &mut egui_kittest::Harness<'_, gui::Ready>,
    driver: &Driver,
    request: Request,
) -> drive::Reply {
    let answer = driver.submit(request);
    let ctx = h.ctx.clone();
    driver.serve_unseen(&ctx, h.state_mut());
    answer
        .try_recv()
        .expect("a window that is not drawn answers at once")
}

/// A window that is covered by another window, or minimized, is not drawn: no frame takes a
/// press in. A program is not left to wait for one. What takes no frame is answered as ever,
/// and the rest is answered at once with why it is not done.
#[test]
fn a_window_that_is_not_drawn_answers_what_takes_no_frame_and_says_why_not_the_rest() {
    let (mut h, driver) = driven(ready_over("tour"));
    let unseen = Some(gui::driver::UNSEEN.to_owned());
    cover(&mut h, true);
    assert!(gui::driver::unseen(&h.ctx));

    // What the window has open, and what it last drew.
    let state = ask_unseen(&mut h, &driver, Request::State);
    assert!(state.ok, "{state:?}");
    assert_eq!(state.result["hidden"], true);
    let look = a_look(None, None);
    let seen = ask_unseen(&mut h, &driver, look).look().expect("a look");
    assert!(seen.unseen);
    assert!(
        seen.windows[0]
            .parts
            .iter()
            .any(|part| part.text == "Critical path"),
        "what it last drew: {seen:?}"
    );
    let hello = ask_unseen(&mut h, &driver, Request::Hello);
    assert!(hello.ok, "{hello:?}");

    // An action is selected, a stretch of the command is shown and a note is left. Each is
    // there once the window is drawn again.
    let reply = ask_unseen(&mut h, &driver, select("symlink tree"));
    assert!(reply.ok, "{reply:?}");
    assert!(h.state().selected.is_some());
    let reply = ask_unseen(&mut h, &driver, show(5.0, 5.85));
    assert!(reply.ok, "{reply:?}");
    let note = "The whole chain of steps is in here.";
    let reply = ask_unseen(&mut h, &driver, point(words("Critical path"), note));
    assert!(reply.ok, "{reply:?}");
    let at_rest = wait_for(None, None, None);
    let reply = ask_unseen(&mut h, &driver, at_rest);
    assert_eq!(reply.says(), Some("the window is at rest"));

    // The action that was selected has a popup that says "Critical path" too.
    let the_button = || press_on(of_kind("button", "Critical path"));

    // What takes a frame is not done, and says why at once.
    let takes_a_frame = [
        the_button(),
        hover(words("Build timeline")),
        typing("link", None, false, false),
        key("cmd+f"),
        open(&retrace::testdata("chain-trace.json")),
        wait_for(Some("steps"), None, None),
    ];
    for request in takes_a_frame {
        let reply = ask_unseen(&mut h, &driver, request.clone());
        assert_eq!(reply.error, unseen, "{request:?}");
    }
    // A picture takes no frame of the window system's: the window draws itself. This one
    // was given nothing to draw with, and says that.
    let reply = ask_unseen(&mut h, &driver, Request::Shot);
    let why = reply.error.expect("no picture");
    assert!(why.contains("cannot draw a picture of itself"), "{why}");

    // A press that was under way as the window was covered is not made.
    cover(&mut h, false);
    let pressed = driver.submit(the_button());
    h.step();
    assert!(pressed.try_recv().is_err(), "the press is under way");
    let ctx = h.ctx.clone();
    driver.serve_unseen(&ctx, h.state_mut());
    assert_eq!(pressed.try_recv().unwrap().error, unseen);
    h.run();
    assert!(!h.state().panels.cp, "the press was not made");

    // In view again, the window is as the program left it, and takes a press.
    assert!(!gui::driver::unseen(&h.ctx));
    let state = done(&mut h, &driver, Request::State).result;
    assert_eq!(state["hidden"], false);
    assert_eq!(state["notes"][0]["note"], note);
    assert_eq!(
        state["selected"]["action"],
        "root//cli:buck2 (symlink tree)"
    );
    assert_eq!(state["in_view"]["from_s"], 5.0);
    done(&mut h, &driver, the_button());
    assert!(h.state().panels.cp);
}

/// "Stop it" cuts short whatever a program has under way. A request that had made all of its
/// presses by then was done, and is answered so. That is also the answer to a program that
/// presses "Stop it" itself, which takes the window out of every program's hands.
#[test]
fn stop_it_answers_what_was_done_as_done_and_what_was_not_as_not_done() {
    let stopped = Some(
        "\u{201c}Stop it\u{201d} was pressed at the window: no program can drive it any more"
            .to_owned(),
    );
    // The pointer goes to the button, presses and lets go within one frame, so that it is
    // known what a program's request had got to by then.
    let stop = |h: &mut egui_kittest::Harness<'_, gui::Ready>| {
        let at = h
            .get_by_role_and_label(egui::accesskit::Role::Button, "Stop it")
            .rect()
            .center();
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        h.input_mut()
            .events
            .extend([egui::Event::PointerMoved(at), button(true), button(false)]);
        h.step();
    };

    // A program presses the button itself, with another request waiting behind that one.
    let (mut h, driver) = driven(ready());
    let pressed = driver.submit(press("Stop it"));
    let behind = driver.submit(press("Build timeline"));
    let deadline = Instant::now() + Duration::from_secs(60);
    let reply = loop {
        h.step();
        if let Ok(reply) = pressed.try_recv() {
            break reply;
        }
        assert!(Instant::now() < deadline, "the window did not answer");
    };
    assert!(reply.ok, "{reply:?}");
    assert_eq!(reply.says(), Some("pressed button \u{201c}Stop it\u{201d}"));
    assert_eq!(behind.try_recv().unwrap().error, stopped);
    h.run();
    assert!(!h.state().panels.command, "what waited was not carried out");
    h.get_by_label("Programs can no longer drive this window.");
    let late = driver.submit(Request::State);
    assert_eq!(late.try_recv().unwrap().error, stopped);

    // A person presses it while a program's press has been made and the window is coming to
    // rest: the press was done.
    let (mut h, driver) = driven(ready());
    let pressed = driver.submit(press("Critical path"));
    while !h.state().panels.cp {
        h.step();
        assert!(Instant::now() < deadline, "the press was never made");
    }
    assert!(pressed.try_recv().is_err(), "the window is coming to rest");
    stop(&mut h);
    let reply = pressed
        .try_recv()
        .expect("it is answered as the window stops");
    assert!(reply.ok, "{reply:?}");
    assert_eq!(
        reply.says(),
        Some("pressed button \u{201c}Critical path\u{201d}")
    );

    // A person presses it before a program's press has been made: that press is not made.
    let (mut h, driver) = driven(ready());
    let pressed = driver.submit(press("Critical path"));
    h.step();
    assert!(pressed.try_recv().is_err(), "the press is under way");
    stop(&mut h);
    assert_eq!(pressed.try_recv().unwrap().error, stopped);
    h.run();
    assert!(!h.state().panels.cp, "the press was not made");

    // Or in the very frame in which the window starts on the program's request.
    let (mut h, driver) = driven(ready());
    let pressed = driver.submit(press("Critical path"));
    stop(&mut h);
    assert_eq!(pressed.try_recv().unwrap().error, stopped);
    h.run();
    assert!(!h.state().panels.cp, "the press was not made");

    // What the window would not do for a press that was made is in the answer all the same.
    let (mut h, driver) = driven(ready_to_run_again());
    let pressed = driver.submit(press(gui::rerun_ui::COPY));
    while h.state().toast.is_none() {
        h.step();
        assert!(
            Instant::now() < deadline,
            "the window never said what it refused"
        );
    }
    assert!(pressed.try_recv().is_err(), "the window is coming to rest");
    stop(&mut h);
    let reply = pressed
        .try_recv()
        .expect("it is answered as the window stops");
    assert!(reply.ok, "{reply:?}");
    assert_eq!(reply.refused, [refusal(Outside::Copy)]);
}

/// A directory of this user's alone for a window's socket, removed when it is dropped. It is
/// made straight in the temporary directory: the path of a socket has to fit in about a
/// hundred bytes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn socket_directory() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt as _;
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

/// Asks the window through its socket, as `retrace ctl` does, while the window draws. `None`
/// when nothing answers there.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ask_through(
    h: &mut egui_kittest::Harness<'_, gui::Ready>,
    socket: &std::path::Path,
    request: Request,
) -> Option<drive::Reply> {
    let socket = socket.to_owned();
    let program = std::thread::spawn(move || {
        drive::socket::ask(&socket, &request, Duration::from_secs(20)).ok()
    });
    while !program.is_finished() {
        h.step();
        std::thread::sleep(Duration::from_millis(2));
    }
    program.join().expect("the program's thread ends")
}

/// A program reaches the window through a socket file that only its user can open, for as long
/// as the window listens: until a person stops it, or the window closes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_program_reaches_the_window_through_its_socket_until_a_person_stops_it() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = socket_directory();
    let (mut h, driver) = driven(ready());
    let socket = driver.listen(&h.ctx, Some(dir.path())).unwrap();
    assert_eq!(
        socket,
        dir.path().join(format!("{}.sock", std::process::id()))
    );
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600,
        "only its user can open the socket"
    );

    let reply = ask_through(&mut h, &socket, press("Critical path")).unwrap();
    assert_eq!(
        reply.says(),
        Some("pressed button \u{201c}Critical path\u{201d}")
    );
    assert!(h.state().panels.cp);
    let seen = ask_through(
        &mut h,
        &socket,
        a_look(Some("Critical Path"), Some("steps")),
    )
    .unwrap()
    .look()
    .expect("a look answers with the window");
    assert!(seen.windows[0].parts[0].text.starts_with("2 steps"));

    h.get_by_role_and_label(egui::accesskit::Role::Button, "Stop it")
        .click();
    // with the Critical Path popup open, a worker thread may still be at what each step
    // would save
    settle(&mut h);
    assert!(!socket.exists(), "the socket file is gone");
    assert!(ask_through(&mut h, &socket, Request::Hello).is_none());

    // A window that listens where others can get in listens to nobody.
    let (h, driver) = driven(ready());
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let why = driver
        .listen(&h.ctx, Some(dir.path()))
        .expect_err("a directory that others can open is not listened in");
    assert!(why.to_string().contains("is open to other users"), "{why}");
    let mut h = h;
    h.run();
    h.get_by_label_contains("This window was started for a program to drive, and no program can: ");
    assert!(
        h.query_by_label("Stop it").is_none(),
        "there is nothing to stop"
    );
}

/// A program that is stopped while the window is at what it asked for has hung up. The
/// window gives that request up, and answers the next program: it does not keep everyone
/// waiting for as long as the request would have taken.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_program_that_hung_up_does_not_keep_the_window_from_the_next() {
    use std::io::Write as _;

    let dir = socket_directory();
    let (mut h, driver) = driven(ready());
    let socket = driver.listen(&h.ctx, Some(dir.path())).unwrap();

    // It asks the window to wait a hundred seconds for words that never show.
    let wait = wait_for(Some("words that never show"), None, Some(100.0));
    let mut line = serde_json::to_vec(&wait).unwrap();
    line.push(b'\n');
    let mut left = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    left.write_all(&line).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while h.query_by_label_contains("Last: it waited.").is_none() {
        h.step();
        assert!(
            Instant::now() < deadline,
            "the window never took the wait up"
        );
    }
    drop(left);

    // The next program waits twenty seconds for its answer.
    let reply =
        ask_through(&mut h, &socket, Request::State).expect("the window answers the next program");
    assert!(reply.ok, "{reply:?}");
    driver.close();
}

/// A window that closes takes its socket file with it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_window_that_closes_takes_its_socket_away() {
    let dir = socket_directory();
    let (mut h, driver) = driven(ready());
    let socket = driver.listen(&h.ctx, Some(dir.path())).unwrap();
    assert!(ask_through(&mut h, &socket, Request::Hello).unwrap().ok);
    driver.close();
    assert!(!socket.exists());
    let late = driver.submit(Request::Hello);
    assert_eq!(
        late.try_recv().unwrap().error.as_deref(),
        Some("the window was closed")
    );
}

/// `open` asks the window for a file as the Open menu does: by the path of a trace or of a log.
#[test]
fn open_asks_the_window_for_the_file_that_is_named() {
    let (mut h, driver) = driven(ready());
    let trace = testdata("chain-trace.json");
    let reply = done(&mut h, &driver, open(&trace));
    assert_eq!(reply.result["showing"].as_str(), Some("command"));
    match h.state_mut().open.req.take() {
        Some(gui::open::Request::Trace(path)) => assert_eq!(path, PathBuf::from(&trace)),
        _ => panic!("the window was not asked for the trace"),
    }
    let why = not_done(&mut h, &driver, open("what names nothing"));
    assert!(
        why.starts_with("what names nothing names nothing to open: "),
        "{why}"
    );
    assert!(h.state().open.req.is_none());
}

// ---- a number for a number box or a slider ----

/// The slider of the critical path's steps, by its words and its kind: the label beside it
/// says the same.
fn step_slider() -> drive::Target {
    of_kind("slider", "Step")
}

/// What the slider of the critical path's steps holds, and the number box beside it with
/// what that holds, as `look` has them.
fn step_numbers(
    h: &mut egui_kittest::Harness<'_, gui::Ready>,
    driver: &Driver,
) -> (Option<String>, u32, Option<String>) {
    let parts = looking(h, driver, Some("Critical Path"), None);
    let slider = part(&parts, "slider", "Step").holds.clone();
    let boxed = parts
        .iter()
        .find(|part| part.role == "number box")
        .expect("the slider has a number box beside it");
    (slider, boxed.reference, boxed.holds.clone())
}

/// `set` gives a slider and a number box their number, and the window goes by it as it goes
/// by a number that a person gave.
#[test]
fn set_gives_a_slider_and_a_number_box_their_number() {
    let (mut h, driver) = driven(ready_over("tour"));
    done(&mut h, &driver, press("Critical path"));
    let said = |reply: &drive::Reply| reply.result["said"].as_str().map(str::to_owned);
    let (slider, boxed, holds) = step_numbers(&mut h, &driver);
    assert_eq!(h.state().cp_step, 0);
    // a slider is drawn with no words for its number, and `look` has the number all the same
    assert_eq!(
        (slider.as_deref(), holds.as_deref()),
        (Some("1"), Some("1"))
    );

    let reply = done(&mut h, &driver, set(step_slider(), 3.0));
    assert_eq!(
        said(&reply).as_deref(),
        Some("set slider \u{201c}Step\u{201d} to 3")
    );
    assert_eq!(h.state().cp_step, 2, "the window shows the third step");
    // the strip tells the person at the window
    h.run();
    h.get_by_label("A program is driving this window. Last: it set \u{201c}Step\u{201d} to 3.");
    let (slider, _, holds) = step_numbers(&mut h, &driver);
    assert_eq!(
        (slider.as_deref(), holds.as_deref()),
        (Some("3"), Some("3"))
    );

    // the number box, which has no words on it, by its reference
    let reply = done(&mut h, &driver, set(numbered(boxed), 5.0));
    assert_eq!(said(&reply).as_deref(), Some("set number box to 5"));
    assert_eq!(h.state().cp_step, 4);
    let (slider, _, holds) = step_numbers(&mut h, &driver);
    assert_eq!(
        (slider.as_deref(), holds.as_deref()),
        (Some("5"), Some("5"))
    );

    // a slider of whole numbers does not hold 2.5, and the answer says what it holds
    let reply = done(&mut h, &driver, set(step_slider(), 2.5));
    assert_eq!(
        said(&reply).as_deref(),
        Some("set slider \u{201c}Step\u{201d} to 2.5: it holds 3")
    );
    assert_eq!(h.state().cp_step, 2);
}

/// A number that a part does not take is not set, and no part of another kind is given one.
#[test]
fn set_gives_no_number_that_the_part_does_not_take() {
    let (mut h, driver) = driven(ready_over("tour"));
    done(&mut h, &driver, press("Critical path"));
    let steps = h.state().cp_list.len();
    assert!(steps > 2, "the tour's path has steps to walk: {steps}");
    for outside in [0.0, (steps + 1) as f64, 1e300] {
        let why = not_done(&mut h, &driver, set(step_slider(), outside));
        assert!(
            why.starts_with(&format!("slider \u{201c}Step\u{201d} takes 1 to {steps}: "))
                && why.ends_with(" is outside that"),
            "{why}"
        );
        assert_eq!(h.state().cp_step, 0, "{outside} was not set");
    }
    // the last step is one that it takes
    done(&mut h, &driver, set(step_slider(), steps as f64));
    assert_eq!(h.state().cp_step, steps - 1);

    // what is no number box and no slider
    for (target, called) in [
        (words("Fit"), "button \u{201c}Fit\u{201d}"),
        (of_kind("label", "Step"), "label \u{201c}Step\u{201d}"),
    ] {
        let why = not_done(&mut h, &driver, set(target, 2.0));
        assert_eq!(
            why,
            format!("{called} is not a number box or a slider: a number is set in one")
        );
    }
    assert_eq!(h.state().cp_step, steps - 1);

    // text is not typed into a part that takes a number, and the answer says what is
    let why = not_done(
        &mut h,
        &driver,
        typing("2", Some(step_slider()), false, true),
    );
    assert_eq!(
        why,
        "slider \u{201c}Step\u{201d} is not a text box: `retrace ctl set` sets its number"
    );
    let why = not_done(
        &mut h,
        &driver,
        typing("2", Some(words("Fit")), false, true),
    );
    assert_eq!(
        why,
        "button \u{201c}Fit\u{201d} is not a text box: text is typed into one"
    );
    assert_eq!(h.state().cp_step, steps - 1);
}

/// The number of removals of the cascade is in a number box, which takes it from `set`.
#[test]
fn set_gives_the_cascade_its_number_of_removals() {
    let mut app = ready_over("chain");
    app.panels.cascade = true;
    let (mut h, driver) = driven(app);
    let parts = looking(&mut h, &driver, Some(gui::cascade::TITLE), None);
    let boxed = parts
        .iter()
        .find(|part| part.role == "number box")
        .expect("the cascade has a number box")
        .reference;
    let most = retrace::sim::MAX_CASCADE_STEPS;
    let wanted = most - 1;
    assert_ne!(h.state().cascade.limit, wanted);
    let reply = done(&mut h, &driver, set(numbered(boxed), wanted as f64));
    assert_eq!(
        reply.result["said"].as_str(),
        Some(format!("set number box to {wanted}").as_str())
    );
    assert_eq!(h.state().cascade.limit, wanted);
    let parts = looking(&mut h, &driver, Some(gui::cascade::TITLE), None);
    let holds = parts
        .iter()
        .find(|part| part.role == "number box")
        .and_then(|part| part.holds.clone());
    assert_eq!(holds, Some(wanted.to_string()));

    let why = not_done(&mut h, &driver, set(numbered(boxed), (most + 1) as f64));
    assert_eq!(
        why,
        format!("number box takes 1 to {most}: {} is outside that", most + 1)
    );
    assert_eq!(h.state().cascade.limit, wanted);
}

// ---- the manual, and what the person sees ----

/// The manual is what a program goes by. Every command that it shows being run is run here,
/// in its order, in a window on the build that it was written with, and prints what the manual
/// says it prints.
#[test]
fn the_manual_shows_what_its_commands_print() {
    // A picture takes a renderer. A run that compares no pictures may have none.
    let draws = pictures_are_compared();
    let (mut h, driver) = if draws {
        driven_drawing(ready_over("tour"), 0.25, 1.0)
    } else {
        driven(ready_over("tour"))
    };
    let mut ran = 0;
    for example in drive::examples(drive::MANUAL) {
        let line = example.words.join(" ");
        let (request, file, json) = match drive::ctl_from_args(&example.words) {
            Ok(drive::Ctl::Ask { request, json, .. }) => (request, None, json),
            Ok(drive::Ctl::Shot { file, .. }) if draws => (Request::Shot, Some(file), false),
            Ok(drive::Ctl::Shot { .. }) => continue,
            // no window is asked for these
            Ok(drive::Ctl::Manual | drive::Ctl::Windows) => continue,
            Err(why) => panic!("the manual shows `retrace ctl {line}`, which is not read: {why}"),
        };
        let reply = if let Request::Open { what } = &request {
            // The window of this test is the window of one build, and what it is asked to
            // open is opened by the program around it. The test is that program here: it
            // takes what the window was asked for, which is the log that the manual names,
            // and puts the build of that log in the window. The answer comes once that
            // build is on screen and at rest.
            let answer = driver.submit(request.clone());
            h.step();
            match h.state_mut().open.req.take() {
                Some(gui::open::Request::Ingest(retrace::ingest::Source::Path(log), _)) => {
                    assert_eq!(log, PathBuf::from(what));
                }
                _ => panic!("the window was not asked to open {what}"),
            }
            assert!(answer.try_recv().is_err(), "the build is not on screen yet");
            *h.state_mut() = ready_over("tour");
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                h.step();
                if let Ok(reply) = answer.try_recv() {
                    break reply;
                }
                assert!(Instant::now() < deadline, "the window did not answer");
            }
        } else {
            ask(&mut h, &driver, request.clone())
        };
        settle(&mut h);
        let printed = match &file {
            // what is printed once the picture is in the file
            Some(file) => {
                let shot = drive::Shot::of(&reply).expect("the window answers with a picture");
                format!("{}\n", shot.said(file))
            }
            // the answer as it came, on one line
            None if json => format!("{}\n", serde_json::to_string(&reply).unwrap()),
            None => drive::rendered(&request, &reply),
        };
        let left_out = |shown: &&str| shown.trim() == "...";
        let mut lines = printed.lines();
        for shown in example.prints.iter().filter(|shown| !left_out(shown)) {
            assert!(
                lines.any(|line| line == *shown),
                "The manual, docs/driving.md, shows `retrace ctl {line}` printing the line\n\
                 {shown}\nand what it prints is\n{printed}"
            );
        }
        if !example.prints.iter().any(left_out) {
            assert_eq!(
                example.prints.len(),
                printed.lines().count(),
                "The manual, docs/driving.md, shows less than `retrace ctl {line}` prints, \
                 which is\n{printed}"
            );
        }
        ran += 1;
    }
    assert!(ran >= 35, "the manual shows its commands being run: {ran}");
}

/// What the person at the window sees while a program shows them around: the strip that says
/// so, and the program's notes, each with a frame around what it is about.
#[test]
fn a_driven_window_says_so_and_shows_a_programs_notes() {
    let (mut h, driver) = driven(ready_over("tour"));
    done(&mut h, &driver, select("buck2_build_api"));
    done(&mut h, &driver, key("shift+escape"));
    done(
        &mut h,
        &driver,
        point(selection(), "The slowest step: 1.5 s of the 5.8 s."),
    );
    done(
        &mut h,
        &driver,
        point(
            words("Critical path"),
            "The whole chain of steps is in here.",
        ),
    );
    h.run();
    h.get_by_label(
        "A program is driving this window. Last: it left a note at \u{201c}Critical path\u{201d}.",
    );
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Stop it");
    h.get_by_role_and_label(egui::accesskit::Role::Button, REMOVE_NOTES);
    snapshot(&mut h, "driven_window");
}

/// A window can be driven only if that was asked for as it was started. Any other window has
/// no driver: it has no strip, nothing listens for it, and it refuses nothing.
#[test]
fn a_window_that_was_not_started_to_be_driven_has_no_driver() {
    let mut h = harness(ready());
    h.run();
    assert!(gui::driver::of(&h.ctx).is_none());
    assert!(!gui::driver::in_hands(&h.ctx));
    assert!(h.query_by_label("Stop it").is_none());
    assert!(
        h.query_by_label_contains("can drive this window").is_none(),
        "nothing says that the window can be driven, because it cannot"
    );
    assert_eq!(
        OUTSIDE.map(|outside| gui::driver::may(&h.ctx, outside)),
        OUTSIDE.map(|_| Ok(()))
    );
    assert!(
        !drive::control_asked(),
        "nothing asks for control unless the command line has --control"
    );
}

/// The manual that `retrace ctl help` prints is a page of the Help menu.
#[test]
fn the_manual_is_a_page_of_the_help_menu() {
    let mut h = harness(ready());
    choose_help(&mut h, "Driving the window from a program");
    assert_eq!(
        gui::help_menu::showing(&h.ctx),
        Some("Driving the window from a program")
    );
    h.get_by_label("What a program can do, and what it cannot");
    h.get_by_label_contains("pressed button \u{201c}Critical path\u{201d}\n$ retrace ctl wait");
}

/// The strip is over everything else in the window. A popup that a person has moved to the
/// top of the window does not cover it, and its button is pressed all the same.
#[test]
fn the_strip_is_over_a_popup_that_was_moved_onto_it() {
    let mut app = ready();
    app.panels.cp = true;
    let (mut h, driver) = driven(app);
    let stop = h
        .get_by_role_and_label(egui::accesskit::Role::Button, "Stop it")
        .rect();
    // A person takes the popup by its title bar and moves it up, over the strip.
    let parts = look(&mut h, &driver);
    let [left, top, width, _] = part(&parts, "window", "Critical Path").rect;
    let grip = egui::pos2(left + width / 2.0, top + 12.0);
    let moved_to = egui::pos2(grip.x - left + 20.0, stop.center().y);
    h.hover_at(grip);
    h.run();
    h.drag_at(grip);
    h.run();
    h.hover_at(moved_to);
    h.run();
    h.drop_at(moved_to);
    h.run();
    let parts = look(&mut h, &driver);
    let [left, top, width, height] = part(&parts, "window", "Critical Path").rect;
    let popup = egui::Rect::from_min_size(egui::pos2(left, top), egui::vec2(width, height));
    assert!(
        popup.contains(stop.center()),
        "the popup is where the strip's button is: {popup:?} and {stop:?}"
    );

    click_button(&mut h, "Stop it");
    h.get_by_label("Programs can no longer drive this window.");
    let late = driver.submit(Request::Hello);
    assert_eq!(
        late.try_recv().unwrap().error.as_deref(),
        Some("\u{201c}Stop it\u{201d} was pressed at the window: no program can drive it any more")
    );
}

/// The rings that a program's notes put around places in the window's last frame, each with
/// the part of the window that it may be drawn in.
fn rings(h: &egui_kittest::Harness<'_, gui::Ready>) -> Vec<(egui::Rect, egui::Pos2)> {
    h.output()
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Circle(circle)
                if circle.stroke.width == 2.0 && circle.fill == egui::Color32::TRANSPARENT =>
            {
                Some((clipped.clip_rect, circle.center))
            }
            _ => None,
        })
        .collect()
}

/// Nothing of a note is drawn over the strip that says a program is driving the window: not
/// its words, and not the frame it puts around a place that is in the strip.
#[test]
fn no_note_is_drawn_over_the_strip() {
    let (mut h, driver) = driven(ready());
    let stop = h
        .get_by_role_and_label(egui::accesskit::Role::Button, "Stop it")
        .rect();
    let note = "Nobody is driving this window.";
    done(
        &mut h,
        &driver,
        point(place(stop.center().x, stop.center().y), note),
    );
    h.run();
    let rings = rings(&h);
    assert_eq!(rings.len(), 1, "{rings:?}");
    let (drawn_in, around) = rings[0];
    assert!(stop.contains(around), "the ring is around the place");
    assert!(
        drawn_in.top() > stop.bottom(),
        "and none of it is drawn where the strip is: {drawn_in:?} and {stop:?}"
    );
    let words = drawn_over(&h)
        .into_iter()
        .find(|(text, _)| text == note)
        .map(|(_, at)| at)
        .expect("the note is drawn");
    assert!(
        words.top() > stop.bottom(),
        "the note is under the strip: {words:?} and {stop:?}"
    );
    // the strip says what it says
    h.get_by_label_contains("A program drove this window. Last: it left a note at ");
}

/// A note lies over a part of the window. A press on it takes the note away and reaches
/// nothing under it: nobody presses something that a program's note hides.
#[test]
fn a_press_on_a_note_takes_the_note_away_and_reaches_nothing_under_it() {
    let (mut h, driver) = driven(ready());
    let link = action_named(h.state(), "cxx_link");
    let [x, y] = middle_of_bar(h.state(), link);
    let bar = egui::pos2(x, y);
    // a note at a place up and to the left of the bar's middle: its card lies over the middle
    let note = "Look at this step first.";
    done(&mut h, &driver, point(place(x - 18.0, y - 30.0), note));
    h.run();
    let card = h
        .get_by_role_and_label(egui::accesskit::Role::Button, &format!("Note: {note}"))
        .rect();
    assert!(
        card.contains(bar),
        "the note lies over the bar: {card:?} and {bar:?}"
    );
    let press_at = |h: &mut egui_kittest::Harness<'_, gui::Ready>, at: egui::Pos2| {
        h.hover_at(at);
        h.run();
        h.drag_at(at);
        h.run();
        h.drop_at(at);
        h.run();
    };

    press_at(&mut h, bar);
    assert_eq!(
        h.state().selected,
        None,
        "the press did not reach the bar under the note"
    );
    let state = done(&mut h, &driver, Request::State);
    assert!(
        state.result["notes"].as_array().unwrap().is_empty(),
        "the press took the note away"
    );
    assert!(h.query_by_label(&format!("Note: {note}")).is_none());

    // With the note gone, the same press is the bar's.
    press_at(&mut h, bar);
    assert_eq!(h.state().selected, Some(link));

    // Words that a part says in full name the part, and not a note that repeats them.
    h.state_mut().detail = None;
    h.run();
    done(&mut h, &driver, point(words("Help"), "Critical path"));
    let reply = done(&mut h, &driver, press("Critical path"));
    assert_eq!(
        reply.says(),
        Some("pressed button \u{201c}Critical path\u{201d}")
    );
    assert!(h.state().panels.cp);
}

/// A window keeps few notes, and short ones: a program cannot paper the window over.
#[test]
fn a_window_keeps_eight_notes_of_three_hundred_characters() {
    let (mut h, driver) = driven(ready());
    let at = |n: usize| place(100.0 + 40.0 * n as f32, 500.0);
    for n in 0..8 {
        let reply = done(&mut h, &driver, point(at(n), &format!("note {n}")));
        assert!(
            reply
                .says()
                .unwrap()
                .starts_with("left a note at the place ")
        );
    }
    let reply = done(&mut h, &driver, point(at(8), &"x".repeat(400)));
    assert!(
        reply
            .says()
            .unwrap()
            .ends_with(", and took the oldest note away to make room"),
        "{reply:?}"
    );
    let state = done(&mut h, &driver, Request::State);
    let notes = state.result["notes"].as_array().unwrap();
    assert_eq!(notes.len(), 8);
    assert_eq!(notes[0]["note"].as_str(), Some("note 1"));
    assert_eq!(
        notes[7]["note"].as_str(),
        Some(format!("{}\u{2026}", "x".repeat(300)).as_str())
    );
}

// ---- the tests of a `buck2 test` command ----

/// A window over the `buck2 test` command whose log `test_command_log` writes for `case`,
/// converted as an open of that log converts it, with what keeps the conversion on disk.
fn ready_over_a_test_command(
    case: retrace::ingest::testlog::TestCommand,
) -> (gui::Ready, tempfile::TempDir) {
    let scratch = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::test_command_log(scratch.path(), case);
    ready_over_the_log(log, scratch)
}

/// A window over the command whose log is `log`, a file in `scratch`.
fn ready_over_the_log(
    log: std::path::PathBuf,
    scratch: tempfile::TempDir,
) -> (gui::Ready, tempfile::TempDir) {
    let source = retrace::ingest::Source::Path(log);
    let request = retrace::loading::Request {
        input: retrace::loading::Input::Log {
            source: &source,
            from: scratch.path(),
            cache: scratch.path(),
            phases: false,
            cache_limit: None,
            fetch: retrace::ingest::Fetch::LocalOnly,
        },
        graph: retrace::loading::GraphFrom::Nowhere,
        extras: false,
        run: None,
        repair_cycles: false,
        limits: &parse::LoadOpts::default(),
        cancel: None,
        found: None,
    };
    let loaded = retrace::loading::load(&request, &mut |_| {}).expect("the test command loads");
    let mut tr = loaded.trace;
    tr.parse_ms = 7;
    tr.index_ms = 3;
    let mut app = gui::Ready::new(tr, loaded.run.clone());
    app.an = Some(Box::new(
        gui::compute_analysis(&app.tr, None, None, loaded.run.as_deref()).expect("analysis"),
    ));
    app.native_popups = false;
    (app, scratch)
}

/// The test of the command on screen whose name is `name`.
fn test_named(app: &gui::Ready, name: &str) -> usize {
    app.tr
        .acts
        .iter()
        .position(|act| app.tr.names[act.name as usize] == name)
        .unwrap_or_else(|| panic!("the command has no test named {name}"))
}

/// The tests of a `buck2 test` command are on the timeline after its build, in the lanes
/// that the build leaves free, and they are no part of what the window says of the actions.
#[test]
fn a_test_command_shows_its_tests_in_the_lanes_that_its_build_leaves_free() {
    let built = retrace::ingest::testlog::TestCommand {
        actions: true,
        torn: false,
    };
    let (app, _scratch) = ready_over_a_test_command(built);
    let bands: Vec<_> = app
        .tr
        .bands
        .iter()
        .map(|band| (band.gutter.as_str(), band.base, band.nrows))
        .collect();
    // The two actions overlap, and three test processes ran at once, after the build: two
    // of them in the lanes of the actions and one in a lane of its own. There is no band of
    // tests.
    assert_eq!(bands, [("buck2", 0, 3)]);
    let lane_of = |name: &str| app.tr.acts[test_named(&app, name)].lane;
    assert_eq!(
        (lane_of("t1 (cxx_compile)"), lane_of("t2 (cxx_link)")),
        (0, 1)
    );
    assert_eq!(
        [
            "alpha_test (test listing)",
            "alpha_test (test: Alpha.fails)",
            "alpha_test (test: 3 cases)",
            "beta_test (test: Beta.only)",
            "alpha_test (test: Alpha.fails) ~2",
        ]
        .map(lane_of),
        [0, 0, 1, 2, 0]
    );
    // the time axis is the command, of 100 s: its first action started 1 s in, and its
    // last test ended 80 s in
    assert_eq!(app.tr.span, 100_000_000);
    // the bar's figures are the actions': two of them, one served by the cache
    assert!(
        app.summary.starts_with("2 actions | span 4.00s | "),
        "{}",
        app.summary
    );
    assert!(app.summary.contains(" | 1 cache hits, "), "{}", app.summary);
    assert!(
        app.failed_list.is_empty(),
        "a test that failed is not a failed action"
    );

    // all of the command, in a window that is not much taller than its five lanes
    let mut h = harness_sized(app, egui::vec2(1200.0, 300.0));
    let width = h.state().canvas_w;
    h.state_mut().fit(width);
    h.run();
    // the classes of what is on the timeline, the tests' among them
    for class in ["object", "cache", "test"] {
        h.get_by_label(class);
    }
    snapshot(&mut h, "test_command_timeline");
}

/// The detail of a test process that waited for a slot on the build machine names the wait
/// among its stages, so that nothing of its time is left over, and its chronology has the
/// wait in its place, in the words of the stage.
#[test]
fn the_detail_of_a_test_that_waited_for_a_local_slot_names_the_wait() {
    let built = retrace::ingest::testlog::TestCommand {
        actions: true,
        torn: false,
    };
    let (mut app, _scratch) = ready_over_a_test_command(built);
    // the bundle: in the queue from 31 s to 40 s, then its run of 20 s, in a row of 30 s
    let bundle = test_named(&app, "alpha_test (test: 3 cases)");
    app.select(bundle);
    let d = app.detail.as_ref().expect("the detail of what is selected");
    let observed: Vec<(&str, i64, i64)> = d
        .activity
        .spans
        .iter()
        .map(|span| (span.label.as_str(), span.start_us, span.end_us))
        .collect();
    assert_eq!(
        observed,
        [
            ("waiting for a local slot", 0, 9_000_000),
            ("local execution", 9_000_000, 29_000_000),
        ]
    );
    let mut h = harness(app);
    settle(&mut h);
    click_disclosure(&mut h, "Stages");
    h.get_by_label_contains("waiting for a local slot 9.00s");
    assert!(h.query_by_label_contains("counter remainder").is_none());
    click_disclosure(&mut h, "Stages");
    click_disclosure(&mut h, "Chronological activity");
    h.get_by_label("Recorded client-clock activity");
    // each observation is named on the chart and in the list under it
    for observed in ["waiting for a local slot", "local execution"] {
        let named = h.query_all_by_label(observed).count();
        assert!(named >= 1, "{observed}");
    }
    // no state of it was cancelled or discarded, and nothing is said of a discarded run
    h.get_by_label_contains("hatching means canceled, not idle");
    h.get_by_label("Recorded client-clock activity")
        .scroll_to_me();
    h.run();
    snapshot(&mut h, "local_slot_wait_detail");
}

/// The buttons of the menu `menu` of the window, each with whether it is offered.
fn menu_items(
    h: &mut egui_kittest::Harness<'_, gui::Ready>,
    driver: &Driver,
    menu: &str,
) -> Vec<(String, bool)> {
    let before: Vec<String> = look(h, driver).into_iter().map(|part| part.text).collect();
    done(h, driver, press(menu));
    let items = look(h, driver)
        .into_iter()
        .filter(|part| part.role == "button" && !before.contains(&part.text))
        .map(|part| {
            let offered = !part.is.iter().any(|is| is == "disabled");
            (part.text, offered)
        })
        .collect();
    done(h, driver, key("escape"));
    items
}

/// A window over the test command of `test_command_log`, less what `without` says.
fn ready_over_a_test_command_without(
    without: retrace::ingest::testlog::Without,
) -> (gui::Ready, tempfile::TempDir) {
    use retrace::ingest::testlog;
    let scratch = tempfile::tempdir().unwrap();
    let tests_only = testlog::TestCommand::default();
    let log = testlog::test_command_log_without(scratch.path(), tests_only, without);
    ready_over_the_log(log, scratch)
}

/// A command that ran tests and no action has no critical path through actions. Where
/// buck2 reported a path, the window that shows it says that no action ran, and not that the
/// graph could not be used. Where it reported none, the toolbar's button says what the
/// menu's item says.
#[test]
fn a_command_with_tests_and_no_action_is_told_that_it_ran_none_where_it_asks_for_a_path() {
    let tests_only = retrace::ingest::testlog::TestCommand::default();
    let (app, _scratch) = ready_over_a_test_command(tests_only);
    let (mut h, driver) = driven(app);
    done(&mut h, &driver, press("Critical path"));
    settle(&mut h);
    h.get_by_label_contains(
        "This command ran no action, so there is no path through its actions. buck2 computed \
         this path during the build: its steps are of the command's tests",
    );
    for of_actions in [
        "could not join",
        "Choose an action step",
        "What-if replays",
        "actions open in the timeline",
    ] {
        assert!(
            h.query_by_label_contains(of_actions).is_none(),
            "{of_actions}"
        );
    }
    // the listing and the bundle are named by their spans, and open from their steps
    h.get_by_label_contains("3 steps \u{b7} path weight");
    h.get_by_label_contains(" \u{b7} 2 steps open in the timeline");

    // with no path of buck2's: not offered, in the menu and on the toolbar, in one wording
    let without = retrace::ingest::testlog::Without {
        reported_path: true,
        ..Default::default()
    };
    let (app, _scratch) = ready_over_a_test_command_without(without);
    let (mut h, driver) = driven(app);
    let offered = |name: &str| (name.to_owned(), true);
    assert_eq!(
        menu_items(&mut h, &driver, "Analysis"),
        [
            offered("Build Overview"),
            offered("Build Timeline"),
            offered("Top memory (peak memory)"),
            offered("What took longest"),
            ("Critical Path".to_owned(), false),
            ("Simulation".to_owned(), false),
        ]
    );
    let on_the_toolbar = look(&mut h, &driver)
        .into_iter()
        .find(|part| part.role == "button" && part.text == "Critical path")
        .expect("the toolbar has the button");
    assert!(
        on_the_toolbar.is.iter().any(|is| is == "disabled"),
        "{:?}",
        on_the_toolbar.is
    );
    let not_applicable = "Not applicable: no completed actions are attributed to this command.";
    assert!(h.query_by_label(not_applicable).is_none());
    done(&mut h, &driver, hover(words("Critical path")));
    h.get_by_label(not_applicable);
}

/// The Command tab of a test whose process the log has no report of says so. It shows no
/// empty command line, and has none to copy or to save. A test with a report has all three.
/// A test that ran on another machine has a report with no command line, and is told that.
#[test]
fn the_command_tab_of_a_test_with_no_report_says_that_the_log_has_none() {
    let no_report =
        "The log has no report of this test's command, so its command line is not known.";
    let ran_elsewhere = "This test's command ran on another machine: the log has its digest, \
                         not its command line.";
    let buttons = ["Copy command", "Save\u{2026}"];
    let without = retrace::ingest::testlog::Without {
        reports: true,
        ..Default::default()
    };
    let (app, _scratch) = ready_over_a_test_command_without(without);
    let (mut h, driver) = driven(app);
    done(&mut h, &driver, select("alpha_test (test: 3 cases)"));
    settle(&mut h);
    h.get_by_label(no_report);
    // nothing of a command line: no word of an empty one, no box of one to search in
    for of_a_command in [
        "Recorded command argument list is empty.",
        "Shell-quoted arguments only",
        "Find:",
    ] {
        assert!(
            h.query_by_label_contains(of_a_command).is_none(),
            "{of_a_command}"
        );
    }
    for button in buttons {
        assert!(
            h.get_by_label(button).accesskit_node().is_disabled(),
            "{button}"
        );
    }

    // a test with a report of its command has the command, to copy and to save
    let tests_only = retrace::ingest::testlog::TestCommand::default();
    let (app, _scratch) = ready_over_a_test_command(tests_only);
    let (mut h, driver) = driven(app);
    done(&mut h, &driver, select("alpha_test (test: 3 cases)"));
    settle(&mut h);
    assert!(h.query_by_label(no_report).is_none());
    assert!(h.query_by_label(ran_elsewhere).is_none());
    h.get_by_label_contains("Shell-quoted arguments only");
    h.get_by_label("Find:");
    for button in buttons {
        assert!(
            !h.get_by_label(button).accesskit_node().is_disabled(),
            "{button}"
        );
    }

    // A test that ran on another machine has a report: it has the digest of the command,
    // which the button beside reads the command by, and no command line.
    h.state_mut().detail = None;
    h.state_mut().clear_selection();
    h.run();
    done(&mut h, &driver, select("Beta.only"));
    settle(&mut h);
    h.get_by_label(ran_elsewhere);
    h.get_by_label("Fetch command metadata (no inputs)");
    for of_another in [
        no_report,
        "Command arguments were not recorded",
        "Recorded command argument list is empty.",
        "Shell-quoted arguments only",
        "Find:",
    ] {
        assert!(
            h.query_by_label_contains(of_another).is_none(),
            "{of_another}"
        );
    }
    for button in buttons {
        assert!(
            h.get_by_label(button).accesskit_node().is_disabled(),
            "{button}"
        );
    }
}

/// A command that ran tests and no action is offered what works for it: the overview, the
/// critical path that buck2 reports, the command's own timeline, and the two tables that
/// rank the rows of a command. What is worked out from actions is not offered, as it is not
/// for any command that ran no action. A command that ran actions too is offered all of it.
#[test]
fn a_command_that_ran_tests_and_no_action_is_offered_what_works_for_it() {
    let tests_only = retrace::ingest::testlog::TestCommand::default();
    let (app, _scratch) = ready_over_a_test_command(tests_only);
    let (mut h, driver) = driven(app);
    let offered = |name: &str| (name.to_owned(), true);
    assert_eq!(
        menu_items(&mut h, &driver, "Analysis"),
        [
            offered("Build Overview"),
            offered("Critical Path"),
            offered("Build Timeline"),
            offered("Top memory (peak memory)"),
            offered("What took longest"),
            ("Simulation".to_owned(), false),
        ]
    );
    // the overview says nothing of how actions ran
    done(&mut h, &driver, press("Analysis"));
    done(&mut h, &driver, press("Build Overview"));
    settle(&mut h);
    h.get_by_label("Tests");
    h.get_by_label("Total time");
    for of_actions in ["Action wall sum", "Action model CP"] {
        assert!(h.query_by_label(of_actions).is_none(), "{of_actions}");
    }
    h.state_mut().panels.overview = false;
    h.run();
    // the two tables that rank the rows of a command have its tests, with no action there
    for (table, first) in [
        ("Top memory (peak memory)", "20 MiB"),
        ("What took longest", "1"),
    ] {
        done(&mut h, &driver, press("Analysis"));
        done(&mut h, &driver, press(table));
        settle(&mut h);
        let mut rows = table_in(&mut h, &driver, table);
        // above the table of the most memory, what the figure of a test is
        if table.starts_with("Top") {
            assert_eq!(
                rows.remove(0),
                vec![retrace::analyses::TEST_MEMORY_IS.to_owned()]
            );
        }
        assert_eq!(rows[1][0], first, "{table}: {rows:?}");
        assert!(
            rows[1]
                .iter()
                .any(|cell| cell == "alpha_test (test: 3 cases)"),
            "{table}: {rows:?}"
        );
        let kinds: Vec<&str> = rows[1..]
            .iter()
            .map(|row| row[if table.starts_with("Top") { 2 } else { 3 }].as_str())
            .collect();
        assert!(
            kinds
                .iter()
                .all(|kind| *kind == "test" || *kind == "test listing"),
            "{table}: {kinds:?}"
        );
        assert!(kinds.contains(&"test listing"), "{table}: {kinds:?}");
    }

    // the same command with two actions
    let built = retrace::ingest::testlog::TestCommand {
        actions: true,
        torn: false,
    };
    let (app, _scratch) = ready_over_a_test_command(built);
    let (mut h, driver) = driven(app);
    let items = menu_items(&mut h, &driver, "Analysis");
    let names: Vec<&str> = items.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names[..3],
        ["Build Overview", "Critical Path", "Build Timeline"]
    );
    for of_actions in [
        "Build breakdown by type",
        "Ranked findings",
        "What took longest",
        "Top memory (peak memory)",
        "Failed actions (0)",
    ] {
        assert!(names.contains(&of_actions), "{of_actions}: {names:?}");
    }
    assert!(!names.contains(&"Simulation"), "{names:?}");
    done(&mut h, &driver, press("Analysis"));
    done(&mut h, &driver, press("Build Overview"));
    settle(&mut h);
    for of_actions in ["Action wall sum", "Action model CP"] {
        h.get_by_label(of_actions);
    }

    // a command that ran no action and no test has what it had: the two that do not apply
    let mut h = command_only_harness(false);
    h.query_all_by_role_and_label(egui::accesskit::Role::Button, "Analysis")
        .into_iter()
        .min_by(|a, b| a.rect().center().y.total_cmp(&b.rect().center().y))
        .unwrap()
        .click();
    h.run();
    h.get_by_label("Command profile is shown in the main window");
    for item in ["Critical Path", "Simulation"] {
        assert!(
            h.get_by_label(item).accesskit_node().is_disabled(),
            "{item}"
        );
    }
    for item in ["Build Overview", "Build Timeline"] {
        assert!(h.query_by_label(item).is_none(), "{item}");
    }
}

/// The words of the table in the popup `within`: its rows from the top, each from the left,
/// the headings first. What the popup says above its table is rows of its own.
fn table_in(
    h: &mut egui_kittest::Harness<'_, gui::Ready>,
    driver: &Driver,
    within: &str,
) -> Vec<Vec<String>> {
    let middle = |part: &drive::Part| part.rect[1] + part.rect[3] / 2.0;
    let mut cells: Vec<drive::Part> = looking(h, driver, Some(within), None)
        .into_iter()
        .filter(|part| part.role == "label" && !part.text.is_empty())
        .collect();
    cells.sort_by(|a, b| middle(a).total_cmp(&middle(b)));
    let mut rows: Vec<Vec<drive::Part>> = Vec::new();
    for cell in cells {
        match rows.last_mut() {
            Some(row) if (middle(&row[0]) - middle(&cell)).abs() < 4.0 => row.push(cell),
            _ => rows.push(vec![cell]),
        }
    }
    rows.into_iter()
        .map(|mut row| {
            row.sort_by(|a, b| a.rect[0].total_cmp(&b.rect[0]));
            row.into_iter().map(|cell| cell.text).collect()
        })
        .collect()
}

/// The tables that rank the rows of a command have its tests beside its actions, and the
/// one of what took longest has what the command itself did too. Each row says what it is,
/// and a press on it selects its bar.
#[test]
fn the_tables_have_the_tests_of_a_command_and_what_it_did_beside_its_actions() {
    let built = retrace::ingest::testlog::TestCommand {
        actions: true,
        torn: false,
    };
    let (mut app, _scratch) = ready_over_a_test_command(built);
    app.panels.top_mem = true;
    let mut h = harness(app);
    h.run();
    // Above the table, where it is read however long the table is, what the figure of a
    // test is. It is as wide as the columns of the table at most, which is narrower than
    // the line, so that the line goes on to a second one.
    let heading = h.get_by_label("Peak memory \u{25be}").rect();
    let figure = h.get_by_label(retrace::analyses::TEST_MEMORY_IS).rect();
    assert_eq!(figure.left(), heading.left());
    assert!(
        figure.bottom() <= heading.top(),
        "{figure:?} over {heading:?}"
    );
    assert!(figure.width() <= 780.0, "{figure:?}");
    assert!(figure.height() > 25.0, "{figure:?}");
    snapshot(&mut h, "top_memory_with_tests");

    // a command that ran no test has its table, and no such line under it
    let mut plain = ready();
    plain.panels.top_mem = true;
    let mut h = harness(plain);
    h.run();
    h.get_by_label("Peak memory \u{25be}");
    assert!(
        h.query_by_label(retrace::analyses::TEST_MEMORY_IS)
            .is_none()
    );

    let (app, _scratch) = ready_over_a_test_command(built);
    let (mut h, driver) = driven(app);
    done(&mut h, &driver, press("Analysis"));
    done(&mut h, &driver, press("Top memory (peak memory)"));
    settle(&mut h);
    // By peak memory: one process took more than the compile, and the others and the
    // listing less. The process that has no report of its command has no figure.
    let top = table_in(&mut h, &driver, "Top memory (peak memory)");
    let rows = |rows: &[&[&str]]| -> Vec<Vec<String>> {
        let words = |row: &&[&str]| row.iter().map(|word| (*word).to_owned()).collect();
        rows.iter().map(words).collect()
    };
    assert_eq!(
        top,
        rows(&[
            // what the figure of a test is, where a row is a test's
            &[retrace::analyses::TEST_MEMORY_IS],
            &[
                "Peak memory \u{25be}",
                "Target",
                "Type",
                "Wall",
                "Exec",
                "Category"
            ],
            &[
                "20 MiB",
                "alpha_test (test: 3 cases)",
                "test",
                "30.00s",
                "20.00s",
                "test process"
            ],
            &[
                "16 MiB",
                "t1 (cxx_compile)",
                "object",
                "4.00s",
                "3.00s",
                "cxx_compile"
            ],
            &[
                "10 MiB",
                "alpha_test (test: Alpha.fails)",
                "test",
                "16.00s",
                "10.00s",
                "test process"
            ],
            &[
                "8 MiB",
                "alpha_test (test: Alpha.fails) ~2",
                "test",
                "10.00s",
                "8.00s",
                "test process"
            ],
            &[
                "7 MiB",
                "alpha_test (test listing)",
                "test listing",
                "10.00s",
                "7.00s",
                "test listing"
            ],
        ])
    );
    // a press on the row of a test selects its bar, as on the row of an action
    let bundle = test_named(h.state(), "alpha_test (test: 3 cases)");
    assert_eq!(h.state().selected, None);
    h.get_by_label("alpha_test (test: 3 cases)").click();
    h.run();
    assert_eq!(h.state().selected, Some(bundle));
    done(&mut h, &driver, key("shift+escape"));
    h.state_mut().panels.top_mem = false;
    h.run();

    // By how long each took: the tests and the listing are among the actions, and each
    // row says what it is.
    done(&mut h, &driver, press("Analysis"));
    done(&mut h, &driver, press("What took longest"));
    settle(&mut h);
    let longest = table_in(&mut h, &driver, "What took longest");
    let dash = "\u{2014}";
    assert_eq!(
        longest,
        rows(&[
            &[
                "#",
                "Start (into the command)",
                "Duration \u{25be}",
                "Type",
                "Inputs",
                "Outputs",
                "Name"
            ],
            &[
                "1",
                "+31 s",
                "30 s",
                "test",
                dash,
                dash,
                "alpha_test (test: 3 cases)"
            ],
            &[
                "2",
                "+30 s",
                "16 s",
                "test",
                dash,
                dash,
                "alpha_test (test: Alpha.fails)"
            ],
            &[
                "3",
                "+32 s",
                "13 s",
                "test",
                dash,
                dash,
                "beta_test (test: Beta.only)"
            ],
            // of two that took as long, the one that started first
            &[
                "4",
                "+10 s",
                "10 s",
                "test listing",
                dash,
                dash,
                "alpha_test (test listing)"
            ],
            &[
                "5",
                "+70 s",
                "10 s",
                "test",
                dash,
                dash,
                "alpha_test (test: Alpha.fails) ~2"
            ],
            &[
                "6",
                "+1.0 s",
                "4.0 s",
                // an action is of the kind that its category says: a compile makes an
                // object, and a plain `cxx_link` a shared library
                "object",
                dash,
                dash,
                "t1 (cxx_compile)"
            ],
            &[
                "7",
                "+2.0 s",
                "500 ms",
                "library",
                dash,
                "4.0 KiB",
                "t2 (cxx_link)"
            ],
        ])
    );
    // a press on a row selects its bar here too
    let listing = test_named(h.state(), "alpha_test (test listing)");
    h.get_by_label("alpha_test (test listing)").click();
    h.run();
    assert_eq!(h.state().selected, Some(listing));

    // What a command itself did is in the list of what took longest, and is called what
    // the legend calls it.
    let (app, _scratch) =
        ready_over_command_steps(retrace::ingest::testlog::CommandSteps::Installed);
    let (mut h, driver) = driven(app);
    done(&mut h, &driver, press("Analysis"));
    done(&mut h, &driver, press("What took longest"));
    settle(&mut h);
    let longest = table_in(&mut h, &driver, "What took longest");
    assert_eq!(
        longest,
        rows(&[
            &[
                "#",
                "Start (into the command)",
                "Duration \u{25be}",
                "Type",
                "Inputs",
                "Outputs",
                "Name"
            ],
            &[
                "1",
                "+24 s",
                "16 s",
                "command",
                dash,
                dash,
                "install: send app.apk"
            ],
            &[
                "2",
                "+200 ms",
                "10 s",
                "command",
                dash,
                dash,
                "waited for another command (exclusive)"
            ],
            &[
                "3",
                "+17 s",
                "5.0 s",
                "library",
                dash,
                dash,
                "t2 (cxx_link)"
            ],
            &[
                "4",
                "+13 s",
                "4.0 s",
                "object",
                dash,
                dash,
                "t1 (cxx_compile)"
            ],
            &[
                "5",
                "+10 s",
                "2.0 s",
                "command",
                dash,
                dash,
                "file watcher sync"
            ],
            &[
                "6",
                "+23 s",
                "1.0 s",
                "command",
                dash,
                dash,
                "install: connect to the installer"
            ],
            &[
                "7",
                "+22 s",
                "500 ms",
                "command",
                dash,
                dash,
                "create output links"
            ],
        ])
    );
    let wait = (0..h.state().tr.acts.len())
        .find(|&act| h.state().tr.names[h.state().tr.acts[act].name as usize].starts_with("waited"))
        .expect("the row of the wait");
    h.get_by_label("waited for another command (exclusive)")
        .click();
    h.run();
    assert_eq!(h.state().selected, Some(wait));
}

/// A test is not in the graph of the actions. The menu of the second button on the bar of a
/// test process, or of a test listing, offers nothing of that graph and says why, as the
/// menu on the bar of a part of the command's own work does.
#[test]
fn the_menu_on_the_bar_of_a_test_offers_nothing_of_the_graph_and_says_why() {
    let built = retrace::ingest::testlog::TestCommand {
        actions: true,
        torn: false,
    };
    let (app, _scratch) = ready_over_a_test_command(built);
    let (mut h, driver) = driven(app);
    for name in ["alpha_test (test: 3 cases)", "alpha_test (test listing)"] {
        let test = test_named(h.state(), name);
        done(&mut h, &driver, select(name));
        h.state_mut().detail = None;
        h.run();
        let at = middle_of_bar(h.state(), test);
        done(
            &mut h,
            &driver,
            press_as(place(at[0], at[1]), drive::Press::Right),
        );
        assert!(
            matches!(h.state().ctx_menu, Some((row, _)) if row == test),
            "{name}"
        );
        for of_actions in [
            "Highlight ancestors",
            "Highlight descendants",
            "List ancestors\u{2026}",
            "List descendants\u{2026}",
        ] {
            assert!(
                h.query_by_label(of_actions).is_none(),
                "{name}: {of_actions}"
            );
        }
        h.get_by_label("a test, not an action: it has no ancestors and no descendants");
        h.get_by_label("Clear highlight");
        assert!(
            h.query_by_label_contains("needs the dependency graph")
                .is_none(),
            "{name}: no graph has a test"
        );
        done(&mut h, &driver, key("escape"));
    }
}

/// A press on the heading of the Type column of the list of what took longest puts the rows
/// of one kind together.
#[test]
fn the_list_of_what_took_longest_is_sorted_by_its_type_column() {
    let (app, _scratch) =
        ready_over_command_steps(retrace::ingest::testlog::CommandSteps::Installed);
    let (mut h, driver) = driven(app);
    done(&mut h, &driver, press("Analysis"));
    done(&mut h, &driver, press("What took longest"));
    settle(&mut h);
    let kinds = |h: &mut egui_kittest::Harness<'_, gui::Ready>| {
        let table = table_in(h, &driver, "What took longest");
        let kinds = table[1..].iter().map(|row| row[3].clone());
        (table[0][3].clone(), kinds.collect::<Vec<_>>())
    };
    // by how long each took, the kinds are as they come
    let by_length = [
        "command", "command", "library", "object", "command", "command", "command",
    ];
    assert_eq!(
        kinds(&mut h),
        ("Type".to_owned(), by_length.map(str::to_owned).to_vec())
    );
    click(&mut h, "Type");
    settle(&mut h);
    let (heading, sorted) = kinds(&mut h);
    assert_eq!(heading, "Type \u{25be}");
    let grouped = [
        "object", "library", "command", "command", "command", "command", "command",
    ];
    assert_eq!(sorted, grouped);
    click(&mut h, &heading);
    settle(&mut h);
    let (heading, sorted) = kinds(&mut h);
    assert_eq!(heading, "Type \u{25b4}");
    let grouped = [
        "command", "command", "command", "command", "command", "library", "object",
    ];
    assert_eq!(sorted, grouped);
}

/// What the detail of a test says of its command is true of a test: its row has no other
/// source to name, a trace does not keep what it printed, and the test session has that.
#[test]
fn the_detail_of_a_test_says_where_what_it_printed_is() {
    let tests_only = retrace::ingest::testlog::TestCommand::default();
    let (app, _scratch) = ready_over_a_test_command(tests_only);
    let (mut h, driver) = driven(app);
    done(&mut h, &driver, select("Alpha.fails) ~2"));
    settle(&mut h);
    h.get_by_label("Test target");
    assert!(h.query_by_label("Source: legacy trace record").is_none());
    for tab in ["stdout", "stderr"] {
        click(&mut h, tab);
        settle(&mut h);
        h.get_by_label("retrace does not keep what a test printed. The test session has it:");
        h.get_by_label("https://example.com/tests/7");
        assert!(h.query_by_label("Source: legacy trace record").is_none());
        assert!(
            h.query_by_label_contains("No output is attributed to this selection")
                .is_none()
        );
        assert!(h.query_by_label("Inspect current cached result").is_none());
    }

    // a program is told that tests are among what it can select
    assert_eq!(
        not_done(&mut h, &driver, select("clang")),
        "no action or test has \u{201c}clang\u{201d} in its name"
    );
    let why = not_done(&mut h, &driver, select("alpha_test"));
    assert!(
        why.starts_with("4 actions and tests have \u{201c}alpha_test\u{201d} in their names"),
        "{why}"
    );
    let reply = done(&mut h, &driver, select("alpha_test (test: Alpha.fails)"));
    assert!(reply.went_through(), "{reply:?}");

    // a log that names no test session: the detail says only that the output is not kept
    let (mut app, _scratch) = ready_over_a_test_command(tests_only);
    let tr = Arc::get_mut(&mut app.tr).expect("the trace is uniquely owned");
    let tests = tr.runs[0]
        .tests
        .as_mut()
        .and_then(|tests| tests.as_object_mut());
    tests.expect("the command ran tests").remove("session");
    let (mut h, driver) = driven(app);
    done(&mut h, &driver, select("test listing"));
    settle(&mut h);
    click(&mut h, "stdout");
    settle(&mut h);
    h.get_by_label("retrace does not keep what a test printed.");

    // a command with no timeline has neither an action nor a test to select or to show
    let (mut h, driver) = driven(command_only_ready(false));
    assert_eq!(
        not_done(&mut h, &driver, select("clang")),
        "this command ran no actions and no tests: there is none to select"
    );
    assert_eq!(
        not_done(&mut h, &driver, show(0.0, 1.0)),
        "this command ran no actions and no tests: it has no timeline"
    );
}

/// A window over the command whose log `testlog::command_steps_log` writes for `case`.
fn ready_over_command_steps(
    case: retrace::ingest::testlog::CommandSteps,
) -> (gui::Ready, tempfile::TempDir) {
    let scratch = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::command_steps_log(scratch.path(), case);
    ready_over_the_log(log, scratch)
}

/// What a command itself did is on the timeline, in the lanes that its actions leave
/// free: a sync of the file watcher, then the two actions, then the steps of an install.
#[test]
fn a_command_shows_its_own_steps_in_the_lanes_that_its_build_leaves_free() {
    let (app, _scratch) =
        ready_over_command_steps(retrace::ingest::testlog::CommandSteps::Installed);
    let bands: Vec<_> = app
        .tr
        .bands
        .iter()
        .map(|band| (band.gutter.as_str(), band.base, band.nrows))
        .collect();
    // No two steps of this command overlap, and neither do its two actions, which come
    // between the sync and the install: all of it is in one lane, and there is no band of
    // steps.
    assert_eq!(bands, [("buck2", 0, 1)]);
    // the time axis is the command, of 45 s: its first step started 0.2 s in, and its last
    // ended 40 s in
    assert_eq!(app.tr.span, 45_000_000);
    // the bar's figures are the actions'
    assert!(
        app.summary.starts_with("2 actions | span 9.00s | "),
        "{}",
        app.summary
    );

    // all of the command, in a window that is not much taller than its one lane
    let mut h = harness_sized(app, egui::vec2(1200.0, 300.0));
    let width = h.state().canvas_w;
    h.state_mut().fit(width);
    h.run();
    snapshot(&mut h, "command_steps_timeline");
}

/// A BXL command that built what its script asked for opens on its timeline with all of
/// the command in view, however short its sync of the file watcher was. The bars of what
/// buck2 itself did are in the first lane, in the colour of their class, which the legend
/// names. The bar of the building is over the actions that it is the building of: they
/// fill the lanes after it, two at a time.
#[test]
fn a_bxl_command_that_built_shows_what_buck2_did_over_its_actions() {
    let (app, _scratch) =
        ready_over_command_steps(retrace::ingest::testlog::CommandSteps::Scripted);
    assert!(app.command_view.has_timeline());
    // the time axis is the command, of 30 s, and the first view is of all of it
    assert_eq!(app.tr.span, 30_000_000);
    assert_eq!(app.t_left, 0.0);
    let shown = app.upp * f64::from(app.canvas_w);
    assert!((shown - 30_000_000.0).abs() < 1.0, "{shown}");
    let row = |name: &str| app.tr.acts[test_named(&app, name)];
    let own_work = [
        "wait for the last command's work to stop",
        "file watcher sync",
        "apply file changes to buck2's build graph",
        "BXL: run the script",
        "BXL: build and fetch what the script asked for",
    ];
    for name in own_work {
        let bar = row(name);
        assert_eq!(
            (bar.lane, bar.color),
            (0, retrace::types::CLASS_COMMAND),
            "{name}"
        );
    }
    // the sync of a tenth of a second is a bar of its own, a second and a half in
    let sync = row("file watcher sync");
    assert_eq!((sync.ts, sync.dur), (1_500_000, 100_000));
    let actions = ["t1 (cxx_compile)", "t2 (cxx_compile)", "t3 (cxx_link)"];
    let lanes = actions.map(|name| app.tr.acts[action_named(&app, name)].lane);
    assert_eq!(lanes, [1, 2, 1]);
    assert!(app.summary.starts_with("3 actions | "), "{}", app.summary);

    let mut h = harness_sized(app, egui::vec2(1200.0, 300.0));
    let width = h.state().canvas_w;
    h.state_mut().fit(width);
    h.run();
    // the legend has a chip for the class of the command's own work, beside the actions'
    // The legend has a chip for the class of the command's own work, beside the actions':
    // a compile makes an object, and a plain `cxx_link` a shared library.
    for class in ["command", "object", "library"] {
        h.get_by_label(class);
    }
    snapshot(&mut h, "bxl_command_timeline");
}

/// A step of the command itself is found by name, selected by name, pointed at and pressed
/// as an action is. Its detail says what the log says of it, and has none of what only a
/// command that buck2 ran has.
#[test]
fn a_step_of_a_command_is_pointed_at_selected_and_opened_as_an_action_is() {
    use retrace::types::F_NOT_RECIPE;
    use retrace::types::F_STEP;

    let (mut app, _scratch) =
        ready_over_command_steps(retrace::ingest::testlog::CommandSteps::Installed);
    // the find box finds steps by their names
    app.filter = "INSTALL:".to_owned();
    app.apply_filter();
    let found: Vec<&str> = app
        .match_list
        .iter()
        .map(|&act| app.tr.names[app.tr.acts[act].name as usize].as_str())
        .collect();
    assert_eq!(
        found,
        ["install: connect to the installer", "install: send app.apk"]
    );
    app.filter.clear();
    app.apply_filter();

    let (mut h, driver) = driven(app);
    // The bars of what the command itself did are of a class of their own, which the
    // legend names: they do not look like the bars of actions.
    let sent = test_named(h.state(), "install: send app.apk");
    assert_eq!(h.state().tr.acts[sent].flags, F_NOT_RECIPE | F_STEP);
    assert_eq!(h.state().tr.acts[sent].color, retrace::types::CLASS_COMMAND);
    let link = action_named(h.state(), "cxx_link");
    assert_ne!(h.state().tr.acts[link].color, retrace::types::CLASS_COMMAND);
    h.get_by_label("command");
    // the pointer over the bar of the file that was sent says which it is, when it started
    // and how long it took, as it does over the bar of an action
    let at = middle_of_bar(h.state(), sent);
    done(&mut h, &driver, hover(place(at[0], at[1])));
    h.get_by_label("install: send app.apk");
    h.get_by_label("started 24 s into the command, took 16 s");

    // a press on the step's bar selects it and opens its detail
    done(&mut h, &driver, press_on(place(at[0], at[1])));
    assert_eq!(h.state().selected, Some(sent));
    settle(&mut h);
    for (key, value) in [
        ("Category", "the command's own work, not an action"),
        ("Wall time", "16.00s"),
        ("Sent", "app.apk"),
        ("File", "out/cell/demo/app.apk"),
    ] {
        h.get_by_label(key);
        h.get_by_label(value);
    }
    // it is no target, and what buck2 calls its span is in its record alone
    assert!(h.query_by_label("Target").is_none());
    assert!(h.query_by_label_contains("InstallEventInfo").is_none());
    h.get_by_label("Copy record JSON");
    // a step is no command that ran: no stages, no chronology, no output, no graph
    for of_a_command in [
        "Stage totals",
        "Chronological activity",
        "Stages",
        "Execution",
        "Copy analysis prompt\u{2026}",
        "Ancestors \u{25b8}",
        "Descendants \u{25b8}",
    ] {
        assert!(h.query_by_label(of_a_command).is_none(), "{of_a_command}");
    }
    // the detail of an action has all of them
    done(&mut h, &driver, select("t2 (cxx_link)"));
    settle(&mut h);
    for of_a_command in [
        "Stage totals",
        "Chronological activity",
        "Ancestors \u{25b8}",
    ] {
        h.get_by_label(of_a_command);
    }

    // a program selects a step by its name, and is told that steps are among what it can
    // select
    let connected = test_named(h.state(), "install: connect to the installer");
    let reply = done(&mut h, &driver, select("connect to the installer"));
    assert!(reply.went_through(), "{reply:?}");
    assert_eq!(h.state().selected, Some(connected));
    assert_eq!(
        not_done(&mut h, &driver, select("clang")),
        "no action or part of the command's own work has \u{201c}clang\u{201d} in its name"
    );
    let why = not_done(&mut h, &driver, select("install"));
    assert!(
        why.starts_with(
            "2 actions and parts of the command's own work have \u{201c}install\u{201d} in \
             their names"
        ),
        "{why}"
    );

    // The menu of the second button on the bar of what the command itself did offers
    // nothing of the graph of the actions, and says why. On the bar of an action it does.
    done(&mut h, &driver, select("install: send app.apk"));
    h.state_mut().detail = None;
    h.run();
    let at = middle_of_bar(h.state(), sent);
    done(
        &mut h,
        &driver,
        press_as(place(at[0], at[1]), drive::Press::Right),
    );
    assert!(matches!(h.state().ctx_menu, Some((row, _)) if row == sent));
    for of_actions in [
        "Highlight ancestors",
        "Highlight descendants",
        "List ancestors\u{2026}",
        "List descendants\u{2026}",
    ] {
        assert!(h.query_by_label(of_actions).is_none(), "{of_actions}");
    }
    h.get_by_label("the command's own work, not an action: it has no ancestors and no descendants");
    h.get_by_label("Clear highlight");
    done(&mut h, &driver, key("escape"));
    done(&mut h, &driver, select("t2 (cxx_link)"));
    h.state_mut().detail = None;
    h.run();
    let at = middle_of_bar(h.state(), link);
    done(
        &mut h,
        &driver,
        press_as(place(at[0], at[1]), drive::Press::Right),
    );
    assert!(matches!(h.state().ctx_menu, Some((row, _)) if row == link));
    h.get_by_label("Highlight ancestors");
    h.get_by_label("List descendants\u{2026}");
    assert!(
        h.query_by_label_contains("it has no ancestors").is_none(),
        "an action is in the graph"
    );
    done(&mut h, &driver, key("escape"));

    // A query that waited for another command and ran no action and no test has no
    // timeline, whatever steps of its own it has: the window shows its command profile, as
    // it does for any command that ran neither.
    let (app, _scratch) = ready_over_command_steps(retrace::ingest::testlog::CommandSteps::Waited);
    assert_eq!(
        (app.command_view.actions, app.command_view.tests),
        (None, None)
    );
    let (first, last) = app.command_view.steps.expect("the command has steps");
    // from the start of the wait to the end of the build of the query's universe
    assert_eq!(last - first, 239_400_000 - 87_168);
    assert!(!app.command_view.has_timeline());
    let (mut h, driver) = driven(app);
    // a program is told what it is told of any command with no timeline
    assert_eq!(
        not_done(&mut h, &driver, select("waited")),
        "this command ran no actions and no tests: there is none to select"
    );
    assert_eq!(
        not_done(&mut h, &driver, show(0.0, 1.0)),
        "this command ran no actions and no tests: it has no timeline"
    );
    // the menu says where the profile is, and offers no window that needs a timeline
    h.query_all_by_role_and_label(egui::accesskit::Role::Button, "Analysis")
        .into_iter()
        .min_by(|a, b| a.rect().center().y.total_cmp(&b.rect().center().y))
        .expect("the menu bar has the menu")
        .click();
    h.run();
    h.get_by_label("Command profile is shown in the main window");
    for item in ["Build Overview", "Build Timeline"] {
        assert!(h.query_by_label(item).is_none(), "{item}");
    }
}

/// The profile of a command calls a span by one name: in the row of the chart, at the
/// pointer over the span, in the list of what is recorded and in the heading of what is
/// selected. The span in which every command checks that no command that must run alone is
/// running is a wait for another command only where the log names one. A name that is
/// longer than its place does not move its row's bars from under the ruler. And a span
/// that starts before the log does has one sign.
#[test]
fn the_chart_of_a_command_names_a_span_as_its_list_does() {
    let checked = "check that no command that must run alone is running";
    let (mut app, _scratch) =
        ready_over_command_steps(retrace::ingest::testlog::CommandSteps::Waited);
    // the sync of the file watcher starts 5 s before the log does, and lasts 7 s
    let tr = Arc::get_mut(&mut app.tr).expect("the trace is uniquely owned");
    let profile = tr.runs[0].command_profile.as_mut();
    let spans = &mut profile.expect("the profile of the command").lifecycle;
    let sync = spans.iter_mut().find(|span| span.kind == "FileWatcher");
    let sync = sync.expect("the sync of the file watcher");
    (sync.start_offset_us, sync.duration_us) = (-5_000_000, 7_000_000);
    // and the command waited once more where it made its check, for a command that the log
    // names: a span of the same kind, with another name
    let waited = "waited for another command (exclusive)";
    let check = spans
        .iter()
        .find(|span| span.kind == "ExclusiveCommandWait");
    let check = check.expect("the check of the command").clone();
    spans.push(retrace::command_profile::ObservedInterval {
        label: Some("build".to_owned()),
        start_offset_us: check.start_offset_us + 1_000_000,
        ..check
    });
    let (mut h, driver) = driven(app);
    h.run();

    // the rows of the chart: a row has the spans of one name
    let said = |h: &mut egui_kittest::Harness<'_, gui::Ready>, role: &str| {
        let parts = look(h, &driver).into_iter();
        let of_role = parts.filter(|part| part.role == role);
        of_role.map(|part| part.text).collect::<Vec<_>>()
    };
    let rows = said(&mut h, "button");
    for row in [
        checked,
        waited,
        "waited for another command",
        "file watcher sync",
    ] {
        assert_eq!(
            rows.iter().filter(|said| *said == row).count(),
            1,
            "{row}: {rows:?}"
        );
    }
    // Every row's bars start where the ruler does, however long the row's name is, and
    // the longest name is whole: the names are as wide as the widest of them.
    let named = |row: &str| {
        h.get_by_role_and_label(egui::accesskit::Role::Button, row)
            .rect()
    };
    let ends = ["Recorded window", "file watcher sync", checked].map(|row| named(row).right());
    assert_eq!(ends, [ends[0]; 3]);
    assert!(named(checked).width() > 300.0, "{:?}", named(checked));
    assert_eq!(named(checked).width(), named("Recorded window").width());
    // and the ruler starts where the bars do
    snapshot(&mut h, "command_profile_names");

    // the pointer over the span of the sync, at the left end of its row
    let row = h.get_by_label("file watcher sync").rect();
    h.event(egui::Event::PointerMoved(egui::pos2(
        row.right() + 11.0,
        row.center().y,
    )));
    // a tooltip comes up a few frames after the pointer stops
    h.run_steps(10);
    h.get_by_label("file watcher sync \u{b7} -5.0 s \u{b7} 7.0 s");
    h.event(egui::Event::PointerGone);
    h.run();

    // the list of what is recorded
    click_disclosure(&mut h, "Recorded lifecycle events");
    let labels = said(&mut h, "label");
    for named in [checked, waited] {
        assert_eq!(
            labels.iter().filter(|said| *said == named).count(),
            1,
            "{named}: {labels:?}"
        );
    }
    assert!(labels.iter().any(|said| said == "-5.0 s"), "{labels:?}");
    assert!(!labels.iter().any(|said| said.contains("+-")), "{labels:?}");

    // a press on the row of the check: the heading of what is selected
    click_button(&mut h, checked);
    let labels = said(&mut h, "label");
    assert_eq!(
        labels.iter().filter(|said| *said == checked).count(),
        1,
        "{labels:?}"
    );
    h.get_by_label_contains("The log names no command that this one waited for here.");
}

/// Where buck2's memory-pressure scheduler held a command back is on the command's bar, as
/// a stretch of its own kind, and the run that it discarded is a paler tint of the bar's
/// colour, hatched.
#[test]
fn a_bar_shows_where_buck2_held_its_command_back() {
    let scratch = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::memory_pressure_log(scratch.path());
    let (app, _scratch) = ready_over_the_log(log, scratch);
    // all of the command: two actions, and five test processes after them
    let mut h = harness_sized(app, egui::vec2(1200.0, 300.0));
    let width = h.state().canvas_w;
    h.state_mut().fit(width);
    h.run();
    snapshot(&mut h, "memory_holds_timeline");
}

/// Under the second scheme the bar of a test is a dark grey, on which a hatch alone hardly
/// shows. A hold and a discarded run are stretches of their own colours there too.
#[test]
fn a_hold_and_a_discarded_run_are_read_under_the_second_scheme_too() {
    if !pictures_are_compared() {
        return;
    }
    under_the_second_scheme();
    let scratch = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::memory_pressure_log(scratch.path());
    let (app, _scratch) = ready_over_the_log(log, scratch);
    let mut h = harness_sized(app, egui::vec2(1200.0, 300.0));
    let width = h.state().canvas_w;
    h.state_mut().fit(width);
    h.run();
    snapshot(&mut h, "memory_holds_timeline_second_scheme");
}

/// The pointer over a bar says the bar's name, when the bar started in its command and how
/// long it took, and then only what this bar has, each with its length. A bar that was at
/// work from end to end says the first two and nothing more.
#[test]
fn the_pointer_over_a_bar_says_what_the_bar_has() {
    // what the note at the pointer says under the name `name` of a bar
    fn said(
        h: &mut egui_kittest::Harness<'_, gui::Ready>,
        driver: &Driver,
        name: &str,
    ) -> Vec<String> {
        let bar = test_named(h.state(), name);
        let at = middle_of_bar(h.state(), bar);
        done(h, driver, hover(place(at[0], at[1])));
        let parts = look(h, driver);
        let named = parts.iter().rposition(|part| part.text == name);
        let named = named.unwrap_or_else(|| panic!("the note names {name}"));
        let under = parts[named + 1..].iter();
        under
            .take_while(|part| part.depth == parts[named].depth && part.role == "label")
            .map(|part| part.text.clone())
            .collect()
    }

    let scratch = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::memory_pressure_log(scratch.path());
    let (app, _scratch) = ready_over_the_log(log, scratch);
    let (mut h, driver) = driven(app);
    // a process that buck2 killed after a run of 8 s, and ran again 20 s later
    assert_eq!(
        said(&mut h, &driver, "alpha_test (test: Alpha.retried)"),
        [
            "started 40 s into the command, took 50 s",
            "held 20 s by buck2 for memory",
            "a run of 8.0 s was killed and discarded",
        ]
    );
    // a process that nothing happened to: the note is of two lines
    assert_eq!(
        said(&mut h, &driver, "alpha_test (test: Alpha.alone)"),
        ["started 44 s into the command, took 8.0 s"]
    );
    // and nothing of how a bar is drawn is said to every bar
    for of_the_drawing in ["Solid", "Hatched", "Blank", "positioned", "clock"] {
        assert!(
            h.query_by_label_contains(of_the_drawing).is_none(),
            "{of_the_drawing}"
        );
    }

    // a process that waited for a slot on the build machine before it ran
    let built = retrace::ingest::testlog::TestCommand {
        actions: true,
        torn: false,
    };
    let (app, _scratch) = ready_over_a_test_command(built);
    let (mut h, driver) = driven(app);
    assert_eq!(
        said(&mut h, &driver, "alpha_test (test: 3 cases)"),
        [
            "started 31 s into the command, took 30 s",
            "waited 9.0 s for a local slot",
        ]
    );
}

/// The timeline is the command, from its start to its end: the first view shows all of it,
/// and a time is the same wherever the window gives it, on the ruler, at the pointer, in
/// a detail and to a program.
#[test]
fn the_timeline_is_the_command_and_every_time_is_on_its_clock() {
    use retrace::types::Origin;
    let built = retrace::ingest::testlog::TestCommand {
        actions: true,
        torn: false,
    };
    let (app, _scratch) = ready_over_a_test_command(built);
    // The command took 100 s. Its first action started 1 s in, and its last test ended
    // 80 s in: the second before and the 20 s after are on the axis, and blank.
    assert_eq!(app.tr.origin(), Origin::Command);
    assert_eq!(app.tr.span, 100_000_000);
    let first = app.tr.acts.iter().map(|act| act.ts).min();
    let last = app.tr.acts.iter().map(|act| act.ts + act.dur).max();
    assert_eq!((first, last), (Some(1_000_000), Some(80_000_000)));
    // the first view, in a window of the size that retrace opens with, is of all of it
    assert_eq!(app.t_left, 0.0);
    let shown = app.upp * f64::from(app.canvas_w);
    assert!((shown - 100_000_000.0).abs() < 1.0, "{shown}");

    let (mut h, driver) = driven(app);
    // a program is told how long the command took, and is shown all of it from 0 to 100
    let state = done(&mut h, &driver, Request::State);
    assert_eq!(state.result["command"]["seconds"].as_f64(), Some(100.0));
    assert_eq!(state.result["in_view"]["from_s"].as_f64(), Some(0.0));
    done(&mut h, &driver, show(0.0, 100.0));
    let state = done(&mut h, &driver, Request::State);
    let in_view = &state.result["in_view"];
    assert_eq!(
        (in_view["from_s"].as_f64(), in_view["to_s"].as_f64()),
        (Some(0.0), Some(100.0))
    );

    // A process that started 31 s into the command: its bar starts there on the ruler,
    let name = "alpha_test (test: 3 cases)";
    let bundle = test_named(h.state(), name);
    assert_eq!(h.state().tr.acts[bundle].ts, 31_000_000);
    let at = middle_of_bar(h.state(), bundle);
    let start = at[0] - (15_000_000.0 / h.state().upp) as f32;
    let on_the_ruler = f64::from(start - h.state().canvas_x0) * h.state().upp;
    // to the hundredth of a point of the window
    assert!(
        (on_the_ruler - 31_000_000.0).abs() < 0.01 * h.state().upp,
        "the bar starts {on_the_ruler} us from the left edge of the timeline"
    );
    // the pointer over it says so,
    done(&mut h, &driver, hover(place(at[0], at[1])));
    h.get_by_label("started 31 s into the command, took 30 s");
    // a program is told so,
    let reply = done(&mut h, &driver, select(name));
    assert_eq!(
        reply.says(),
        Some(format!("selected {name}, which starts at 31.000 s and takes 30.000 s").as_str())
    );
    let state = done(&mut h, &driver, Request::State);
    assert_eq!(state.result["selected"]["starts_at_s"].as_f64(), Some(31.0));
    // and so is the person who opens its detail.
    settle(&mut h);
    h.get_by_label("Started");
    h.get_by_label("31.00s into the command");
    assert!(
        h.query_by_label_contains("selected run origin").is_none(),
        "a trace of one run has no run to select"
    );
}

/// The header of a log from before buck2 wrote the start time of a command there has none.
/// The command of such a log starts with the first thing that its log has, so the timeline
/// is the command and every time is on its clock, as for a log that says the start: not
/// from the first of all times.
#[test]
fn a_log_with_no_start_time_in_its_header_has_the_timeline_of_its_command() {
    use retrace::ingest::testlog;
    use retrace::types::Origin;
    let built = testlog::TestCommand {
        actions: true,
        torn: false,
    };
    // the windows over the log that says when its command started, and over the same log
    // with that time taken out of its header
    let over = |silent: bool| {
        let scratch = tempfile::tempdir().unwrap();
        let log = testlog::test_command_log(scratch.path(), built);
        if silent {
            testlog::drop_start_time(&log);
        }
        ready_over_the_log(log, scratch)
    };
    let name = "alpha_test (test: 3 cases)";
    // what the window says of the command and of one of its tests
    let said = |silent: bool| {
        let (app, _scratch) = over(silent);
        let clock = (app.tr.origin(), app.tr.t0_abs, app.tr.span);
        let overview = &app.an.as_ref().expect("the analysis").ov_rows;
        let row = |key: &str| {
            let row = overview.iter().find(|row| row.key == key);
            row.unwrap_or_else(|| panic!("the overview has {key}"))
                .value
                .clone()
        };
        let overview = (row("Tests"), row("Total time"), row("Date"));
        let (mut h, driver) = driven(app);
        let state = done(&mut h, &driver, Request::State);
        let seconds = state.result["command"]["seconds"].as_f64();
        // the note at the pointer over the bar of the test, and then its detail
        let bar = test_named(h.state(), name);
        let at = middle_of_bar(h.state(), bar);
        done(&mut h, &driver, hover(place(at[0], at[1])));
        h.get_by_label("started 31 s into the command, took 30 s");
        let selected = done(&mut h, &driver, select(name));
        let selected = selected.says().map(str::to_owned);
        settle(&mut h);
        h.get_by_label("Started");
        h.get_by_label("31.00s into the command");
        (clock, overview, seconds, selected)
    };
    let (clock, overview, seconds, selected) = said(false);
    let (silent_clock, silent_overview, silent_seconds, silent_selected) = said(true);
    // The command of the log that says its start takes 100 s from that start. The first
    // event of the log is 100 us later: the other command starts there.
    let (_, started, took) = clock;
    assert_eq!(clock, (Origin::Command, started, 100_000_000));
    assert_eq!(
        silent_clock,
        (Origin::Command, started + 100, 100_000_000 - 100)
    );
    assert_eq!(took, 100_000_000);
    assert_eq!(
        (seconds, silent_seconds),
        (Some(100.0), Some(99.9999)),
        "what a program is told the command took"
    );
    // The tests ran when they ran, in the words of the overview, and a program is told the
    // same of the bar that it selects: to the millisecond, 100 us are nothing.
    assert!(
        overview
            .0
            .contains("ran from 35.0s into the command to 79.0s into it"),
        "{overview:?}"
    );
    assert_eq!(silent_overview.0, overview.0);
    assert_eq!(
        selected.as_deref(),
        Some(format!("selected {name}, which starts at 31.000 s and takes 30.000 s").as_str())
    );
    assert_eq!(silent_selected, selected);
    // the command took what it took, and it started in this century
    assert!(overview.1.starts_with("100.00s"), "{overview:?}");
    assert!(
        silent_overview.1.starts_with("100.00s"),
        "{silent_overview:?}"
    );
    assert_eq!(silent_overview.2, overview.2);
    assert!(!overview.2.contains("1970"), "{overview:?}");
}

/// A window over the trace whose rows are `rows`, with the run `run` selected, and what
/// keeps the file of the rows.
fn ready_over_rows(
    rows: &[serde_json::Value],
    run: Option<&str>,
) -> (gui::Ready, tempfile::TempDir) {
    let scratch = tempfile::tempdir().unwrap();
    let file = scratch.path().join("rows-trace.json");
    let lines: Vec<String> = rows.iter().map(|row| row.to_string()).collect();
    std::fs::write(&file, format!("[\n{}\n]\n", lines.join(",\n"))).unwrap();
    let mut tr = parse::parse(file.to_str().unwrap()).unwrap();
    tr.parse_ms = 7;
    tr.index_ms = 3;
    let run = run.map(str::to_owned);
    let mut app = gui::Ready::new(tr, run.clone());
    app.an = Some(Box::new(
        gui::compute_analysis(&app.tr, None, None, run.as_deref()).expect("analysis"),
    ));
    app.native_popups = false;
    (app, scratch)
}

/// What the start of a bar is told from is said wherever the window says the start: at the
/// pointer, in the detail, and in the prompt that is copied from the detail. A trace of
/// several runs tells it from the selected run, and one that does not say when its command
/// started tells it from the first bar.
#[test]
fn the_window_says_what_it_tells_the_start_of_a_bar_from() {
    use serde_json::json;
    const S: i64 = 1_000_000;
    let start = |run: &str, s: i64| json!({"ph":"M","cat":"run","name":"run_start","ts":s * S,"args":{"run":run,"v":1}});
    let end = |run: &str, s: i64| json!({"ph":"M","cat":"run","name":"run_end","ts":s * S,"args":{"run":run,"v":1,"exit":0}});
    let bar = |run: &str, name: &str, us: i64, lasts: i64| json!({"ph":"X","cat":"recipe","name":name,"ts":us,"dur":lasts,"args":{"run":run}});
    // Two runs. The second starts at 110 s, and its action 6.8 s after that.
    let several = [
        start("a", 100),
        bar("a", "first of a", 101 * S, S),
        end("a", 104),
        start("b", 110),
        bar("b", "first of b", 116_800_000, 2 * S),
        end("b", 120),
    ];
    // One run with an end and no start: an action, and one 6.8 s after it.
    let no_start = [
        bar("a", "first of a", 100 * S, 5 * S),
        bar("a", "second of a", 106_800_000, 2 * S),
        end("a", 110),
    ];
    for (rows, run, name, at_the_pointer, in_the_detail) in [
        (
            &several[..],
            Some("b"),
            "first of b",
            "started 6.8 s into the selected run, took 2.0 s",
            "+6.80s from selected run origin",
        ),
        (
            &no_start[..],
            None,
            "second of a",
            "started 6.8 s after the first bar, took 2.0 s",
            "6.80s after the first bar",
        ),
    ] {
        let (app, _scratch) = ready_over_rows(rows, run);
        let (mut h, driver) = driven(app);
        let bar = action_named(h.state(), name);
        let at = middle_of_bar(h.state(), bar);
        done(&mut h, &driver, hover(place(at[0], at[1])));
        h.get_by_label(at_the_pointer);
        done(&mut h, &driver, select(name));
        settle(&mut h);
        h.get_by_label("Started");
        h.get_by_label(in_the_detail);
        // The person at a window that no program drives copies the prompt of the detail:
        // a window in the hands of a program copies nothing.
        let (mut app, _scratch) = ready_over_rows(rows, run);
        app.select(action_named(&app, name));
        let mut h = harness(app);
        h.run();
        h.get_by_label("Copy analysis prompt\u{2026}").click();
        h.run();
        h.get_by_label("Copy prompt").click();
        let prompt = copied_in(&mut h, 5).expect("the prompt is copied");
        let started = format!("  started:     {in_the_detail}\n");
        assert!(prompt.contains(&started), "{name}: {prompt}");
    }
}

/// On the screen, a bar zoomed out says what it says zoomed in: each column of its pixels is
/// in the colours of its stretches by what each has of the column. A process that waited
/// for a slot and was at work by turns, many times within a pixel, four tenths and six
/// tenths of its time, is drawn in the colour that is four tenths the colour of a bar that
/// only waited and six tenths that of one that was only at work. One stretch painted over
/// another, or the ground of the bar left to show, would be another colour. It is so
/// whatever the screen draws to a point: a pixel each, as many as a window zoomed to 110%
/// draws, or one and a half, where a column of points is not a column of pixels. And it is
/// so in the colours of either scheme.
#[test]
fn the_pixels_of_a_bar_are_in_the_colours_of_its_stretches_by_their_shares() {
    use serde_json::json;
    const S: i64 = 1_000_000;
    if !pictures_are_compared() {
        return;
    }
    let bar = |name: &str, s: i64, spans: Vec<serde_json::Value>| {
        json!({
            "ph": "X", "cat": "test", "name": name, "ts": (1_000 + s) * S, "dur": 2 * S,
            "args": {"run": "a", "src": "test_run", "test": {"what": "run"},
                "activity": {"version": 1, "spans": spans}},
        })
    };
    // 200 turns of 10 ms: 4 ms in the queue for a slot, and then 6 ms at work
    let turns = (0..200).flat_map(|turn: i64| {
        [
            json!(["Local.Queued", turn * 10_000, 4_000, false]),
            json!(["Local.Execute", turn * 10_000 + 4_000, 6_000, false]),
        ]
    });
    let rows = [
        json!({"ph":"M","cat":"run","name":"run_start","ts":1_000 * S,"args":{"run":"a","v":1}}),
        bar("by turns (test)", 10, turns.collect()),
        bar(
            "at work (test)",
            20,
            vec![json!(["Local.Execute", 0, 2 * S, false])],
        ),
        bar(
            "waited (test)",
            30,
            vec![json!(["Local.Queued", 0, 2 * S, false])],
        ),
        json!({"ph":"M","cat":"run","name":"run_end","ts":1_060 * S,"args":{"run":"a","v":1,"exit":0}}),
    ];
    for (pixels, second_scheme) in [
        (1.0, false),
        (1.1, false),
        (1.5, false),
        (1.0, true),
        (1.5, true),
    ] {
        if second_scheme {
            under_the_second_scheme();
        } else {
            under_the_first_scheme();
        }
        let (app, _scratch) = ready_over_rows(&rows, None);
        let mut h = harness_over_bars_of_many_stretches(app, pixels);
        // a minute over some 1,100 points: five turns to the point, and a bar of 38 points
        let to_the_point = h.state().upp;
        assert!(
            40_000.0 < to_the_point && to_the_point < 60_000.0,
            "{to_the_point}"
        );
        let picture = h.render().expect("the window is drawn");
        // the colour of each column of pixels of the bar `name`, but for its two at each end
        let columns = |name: &str| -> Vec<[f64; 3]> {
            let app = h.state();
            let bar = test_named(app, name);
            let row = &app.tr.acts[bar];
            let x = |us: i64| {
                let points = f64::from(app.canvas_x0) + (us as f64 - app.t_left) / app.upp;
                points * f64::from(pixels)
            };
            let (from, to) = (
                x(row.ts).ceil() as u32 + 2,
                x(row.ts + row.dur).floor() as u32 - 2,
            );
            let y = (middle_of_bar(app, bar)[1] * pixels) as u32;
            let colour = |x: u32| {
                let pixel = picture.get_pixel(x, y).0;
                [
                    f64::from(pixel[0]),
                    f64::from(pixel[1]),
                    f64::from(pixel[2]),
                ]
            };
            (from..to).map(colour).collect()
        };
        let mean = |columns: &[[f64; 3]]| -> [f64; 3] {
            let sum = |channel: usize| columns.iter().map(|colour| colour[channel]).sum::<f64>();
            [0, 1, 2].map(|channel| sum(channel) / columns.len() as f64)
        };
        let (by_turns, at_work, waited) = (
            columns("by turns (test)"),
            columns("at work (test)"),
            columns("waited (test)"),
        );
        assert!(
            by_turns.len() > 30,
            "{} columns at {pixels}",
            by_turns.len()
        );
        // the two that are of one kind are one colour from end to end, and not the same one
        let (work, wait) = (at_work[0], waited[0]);
        assert!(at_work.iter().all(|colour| *colour == work), "{at_work:?}");
        assert!(waited.iter().all(|colour| *colour == wait), "{waited:?}");
        let apart: f64 = (0..3)
            .map(|channel| (work[channel] - wait[channel]).abs())
            .sum();
        assert!(apart > 60.0, "{work:?} and {wait:?}");
        // All the columns of the bar by turns together are four tenths one and six tenths
        // the other, to two levels of 256, and each column is near that: none is a stripe
        // of another colour, as one that the paint of the column beside it fell on would be.
        let seen = mean(&by_turns);
        for channel in 0..3 {
            let by_shares = 0.4 * wait[channel] + 0.6 * work[channel];
            assert!(
                (seen[channel] - by_shares).abs() < 2.0,
                "at {pixels}: {seen:?} is seen, between {wait:?} and {work:?}"
            );
            let near = |colour: &[f64; 3]| (colour[channel] - by_shares).abs() < 12.0;
            assert!(by_turns.iter().all(near), "at {pixels}: {by_turns:?}");
        }
    }
}

/// What is painted of a bar is on the same rows of pixels from one end of the bar to the
/// other, whether a column of it is painted by shares or is part of a long stretch. The
/// library that draws the window ends a narrow rect on other rows than a wide one where
/// the two are not on whole pixels, which they are not in a lane of any height, on a
/// dense screen or after scrolling: a bar would have a tooth of a pixel at each place
/// where two of its stretches meet.
#[test]
fn a_bar_is_painted_on_the_same_rows_of_pixels_from_end_to_end() {
    use serde_json::json;
    const S: i64 = 1_000_000;
    if !pictures_are_compared() {
        return;
    }
    let bar = |name: String, ms: i64, spans: Vec<serde_json::Value>| {
        json!({
            "ph": "X", "cat": "test", "name": name, "ts": 1_000 * S + ms * 1_000, "dur": 2 * S,
            "args": {"run": "a", "src": "test_run", "test": {"what": "run"},
                "activity": {"version": 1, "spans": spans}},
        })
    };
    // Three lanes, and in each a process that waited and was at work by turns, 200 times,
    // and after it one that was only at work: the bars of a lane are there with those of
    // the other lanes, so each lane is one further down.
    let mut rows = vec![
        json!({"ph":"M","cat":"run","name":"run_start","ts":1_000 * S,"args":{"run":"a","v":1}}),
    ];
    for lane in 0..3 {
        let turns = (0..200).flat_map(|turn: i64| {
            [
                json!(["Local.Queued", turn * 10_000, 4_000, false]),
                json!(["Local.Execute", turn * 10_000 + 4_000, 6_000, false]),
            ]
        });
        rows.push(bar(
            format!("by turns {lane} (test)"),
            10_000 + lane * 500,
            turns.collect(),
        ));
        rows.push(bar(
            format!("at work {lane} (test)"),
            20_000 + lane * 500,
            vec![json!(["Local.Execute", 0, 2 * S, false])],
        ));
    }
    rows.push(
        json!({"ph":"M","cat":"run","name":"run_end","ts":1_060 * S,"args":{"run":"a","v":1,"exit":0}}),
    );
    // which of the two ends of what is painted would be on another row somewhere
    let (mut top, mut bottom) = (false, false);
    for (pixels, lane_height, second_scheme) in [
        (1.0, 11.0, false),
        (1.0, 11.3, false),
        (1.0, 12.45, false),
        (1.5, 11.0, false),
        (1.1, 12.45, false),
        (1.0, 11.3, true),
        (1.5, 11.0, true),
    ] {
        if second_scheme {
            under_the_second_scheme();
        } else {
            under_the_first_scheme();
        }
        let (mut app, _scratch) = ready_over_rows(&rows, None);
        app.row_h = lane_height;
        let mut h = harness_over_bars_of_many_stretches(app, pixels);
        let picture = h.render().expect("the window is drawn");
        let app = h.state();
        assert_eq!(app.row_h, lane_height);
        let ground = retrace::config::ui_color(retrace::config::UI_STAGE_TAIL);
        // The first and the last row of pixels that each column of the bar `name` is
        // painted on, but for its three columns at each end: the rows that are not the
        // pale ground of the bar.
        let painted_rows = |name: &str| -> Vec<(u32, u32)> {
            let bar = test_named(app, name);
            let on_the_timeline = bar_on_the_timeline(app, bar);
            let (from, to) = (
                (on_the_timeline.left() * pixels).ceil() as u32 + 3,
                (on_the_timeline.right() * pixels).floor() as u32 - 3,
            );
            let (above, below) = (
                (on_the_timeline.top() * pixels).round() as u32,
                (on_the_timeline.bottom() * pixels).round() as u32,
            );
            let of_column = |x: u32| {
                let painted = |y: &u32| {
                    let [r, g, b, _] = picture.get_pixel(x, *y).0;
                    egui::Color32::from_rgb(r, g, b) != ground
                };
                // within the bar, a row from its top and one and a half points from its
                // bottom: the ground of the bar is around what is painted
                let rows: Vec<u32> = (above + 1..below - 2).filter(painted).collect();
                (rows[0], rows[rows.len() - 1])
            };
            (from..to).map(of_column).collect()
        };
        for lane in 0..3 {
            let by_turns = painted_rows(&format!("by turns {lane} (test)"));
            let at_work = painted_rows(&format!("at work {lane} (test)"));
            assert!(by_turns.len() > 25 && at_work.len() > 25);
            let rows = at_work[0];
            assert!(
                at_work
                    .iter()
                    .chain(&by_turns)
                    .all(|column| *column == rows),
                "at {pixels} pixels to the point in lanes of {lane_height}, lane {lane}: \
                 {by_turns:?} by turns, {at_work:?} at work"
            );
            // Where the bar is, in pixels: a rect and a line that are given the same
            // place end on other rows where that place is so far within a pixel.
            let y =
                bar_on_the_timeline(app, test_named(app, &format!("at work {lane} (test)"))).top();
            top |= (0.5..0.75).contains(&((y + 1.0) * pixels).fract());
            bottom |= (0.25..0.5).contains(&((y + lane_height - 2.5) * pixels).fract());
        }
    }
    assert!(
        top && bottom,
        "the cases have a bar of each kind: {top}, {bottom}"
    );
}

/// The name of a bar lies over the bar. Where the stretches of the bar are many to a
/// pixel, a column of pixels under the name ends up as a mix of their colours, and the name
/// is there in the ink that is read more easily on that mix. Under the second scheme a
/// compiler's action is a blue that wants the light ink: it has it where the action was
/// at work for nine tenths of each column, and the usual ink where it waited for four
/// tenths or for half, which makes the mix a pale blue. A name is in one ink from end to
/// end where its bar is the same from end to end, as far as the last column of the bar:
/// past it a name that runs on is over the ground of the plot, in the usual ink.
#[test]
fn a_bars_name_is_in_the_ink_that_is_read_more_easily_on_what_each_column_ends_up_as() {
    use serde_json::json;
    const S: i64 = 1_000_000;
    const LONG: &str = "nine tenths at work, under a name that runs on past the end of its bar";
    under_the_second_scheme();
    // 300 turns of 10 ms: at work for `work` of each, and for the rest of it in the queue
    // for a slot, or frozen
    let bar = |name: &str, s: i64, src: &str, work: i64, frozen: bool| {
        let turns = 0..300_i64;
        let mut spans: Vec<serde_json::Value> = Vec::new();
        let mut holds: Vec<serde_json::Value> = Vec::new();
        for turn in turns {
            if frozen {
                spans.push(json!(["Local.Execute", turn * 10_000, 10_000, false]));
                holds.push(json!(["frozen", turn * 10_000 + work, 10_000 - work]));
            } else {
                spans.push(json!(["Local.Execute", turn * 10_000, work, false]));
                let wait = json!(["Local.Queued", turn * 10_000 + work, 10_000 - work, false]);
                spans.push(wait);
            }
        }
        json!({
            "ph": "X", "cat": "recipe", "name": name, "ts": s * S, "dur": 3 * S,
            "args": {"src": src, "activity": {"version": 1, "spans": spans},
                "guard": {"version": 1, "holds": holds}},
        })
    };
    let (white, black) = (egui::Color32::WHITE, egui::Color32::BLACK);
    let bars = [
        // the action of a compiler: its bar is in the blue
        (LONG, "cxx_compile", 9_000, false, white),
        ("nine tenths at work", "cxx_compile", 9_000, false, white),
        ("six tenths at work", "cxx_compile", 6_000, false, black),
        ("half at work", "cxx_compile", 5_000, false, black),
        // a rule that generates a file, frozen for more than half of each turn: the hold
        // is a dark brown, and the mix with the bar's own colour is not
        ("frozen for 55 hundredths", "genrule_x", 4_500, true, black),
    ];
    let rows: Vec<serde_json::Value> = bars
        .iter()
        .enumerate()
        .map(|(nth, (name, src, work, frozen, _))| bar(name, 5 * nth as i64, src, *work, *frozen))
        .collect();
    let (app, _scratch) = ready_over_rows(&rows, None);
    let h = harness_over_bars_of_many_stretches(app, 1.0);
    // 23 seconds over some 1,100 pixels: two turns to the pixel, and bars of 150 pixels
    let to_the_pixel = h.state().upp;
    assert!(
        15_000.0 < to_the_pixel && to_the_pixel < 25_000.0,
        "{to_the_pixel}"
    );
    let mut painted = Vec::new();
    // every box that is filled, in the order in which they are painted, with its colour
    fn filled(shape: &egui::Shape, boxes: &mut Vec<(egui::Rect, egui::Color32)>) {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| filled(shape, boxes)),
            egui::Shape::Rect(rect) => boxes.push((rect.rect, rect.fill)),
            _ => {}
        }
    }
    let mut boxes = Vec::new();
    for clipped in &h.output().shapes {
        painted_by(&clipped.shape, clipped.clip_rect, &mut painted);
        filled(&clipped.shape, &mut boxes);
    }
    // what a place ends up as: each box that is there over those before it, as opaque as it is
    let ends_up_as = |at: egui::Pos2| {
        let mut colour = [0.0_f32; 3];
        for (_, fill) in boxes.iter().filter(|(rect, _)| rect.contains(at)) {
            let [r, g, b, a] = fill.to_srgba_unmultiplied();
            let opacity = f32::from(a) / 255.0;
            for (so_far, over) in colour.iter_mut().zip([r, g, b]) {
                *so_far = *so_far * (1.0 - opacity) + f32::from(over) * opacity;
            }
        }
        let [r, g, b] = colour.map(|level| level.round() as u8);
        egui::Color32::from_rgb(r, g, b)
    };
    for (name, _, _, _, ink) in bars {
        let runs: Vec<(egui::Rangef, egui::Color32)> = painted
            .iter()
            .filter_map(|piece| match piece {
                Painted::Words(rect, text) if text.galley.job.text == name => {
                    Some((rect.x_range(), text.fallback_color))
                }
                _ => None,
            })
            .collect();
        let mut runs = runs;
        runs.sort_by(|a, b| a.0.min.total_cmp(&b.0.min));
        let inks: Vec<egui::Color32> = runs.iter().map(|run| run.1).collect();
        if name == LONG {
            // over its bar as far as the last column of the bar, and then past it, up to
            // the bar that follows on the row
            let bar = bar_on_the_timeline(h.state(), test_named(h.state(), name));
            assert_eq!(inks[..2], [ink, black], "{name}: {runs:?}");
            assert_eq!(runs[0].0.max, bar.right().round(), "{runs:?} on {bar:?}");
        } else {
            assert_eq!(inks, [ink], "{name}: {runs:?}");
        }
        // Under every column of pixels of the name that is over its bar, the ink is the
        // one of the two that is further from what the column ends up as.
        let y = middle_of_bar(h.state(), test_named(h.state(), name))[1];
        let (from, to) = (runs[0].0.min.ceil() as i32, runs[0].0.max.floor() as i32);
        assert!(
            to - from > 40,
            "{name}: the name is {} pixels wide",
            to - from
        );
        for column in from..to {
            let under = ends_up_as(egui::pos2(column as f32 + 0.5, y));
            let other = if ink == white { black } else { white };
            let (with_it, with_the_other) = (
                retrace::config::contrast(ink, under),
                retrace::config::contrast(other, under),
            );
            assert!(
                with_it > with_the_other,
                "{name}, column {column}: {ink:?} is {with_it:.1} to 1 on {under:?}, and \
                 {other:?} would be {with_the_other:.1}"
            );
        }
    }
}

/// A process that buck2 killed and ran again many times within a pixel is hatched as a run
/// that was discarded is, from end to end: its runs have most of each column of pixels.
/// The lines of the hatching go on from one column to the next, a whole number of steps
/// apart, as over one stretch, and each is drawn once, in the stroke for the tint of a
/// discarded run. It is so where the log accounts for every microsecond, and where it
/// says nothing of a hundred of them in each turn, as real logs do between a hold and the
/// run after it.
#[test]
fn the_hatching_of_a_bar_goes_on_from_one_column_of_pixels_to_the_next() {
    use serde_json::json;
    const S: i64 = 1_000_000;
    for gap in [0, 100] {
        // killed 400 times, after a run of 6 ms each time, and held after each for the
        // rest of the turn of 10 ms but for `gap` microseconds
        let each = |of: &dyn Fn(i64) -> serde_json::Value| (0..400).map(of).collect::<Vec<_>>();
        let rows = [
            json!({"ph":"M","cat":"run","name":"run_start","ts":1_000 * S,"args":{"run":"a","v":1}}),
            json!({
                "ph": "X", "cat": "test", "name": "killed by turns (test)", "ts": 1_010 * S, "dur": 4 * S,
                "args": {"run": "a", "src": "test_run", "test": {"what": "run"},
                    "activity": {"version": 1, "spans":
                        each(&|n| json!(["Local.Execute", n * 10_000, 6_000, false]))},
                    "guard": {"version": 1,
                        "holds": each(&|n| json!(["killed", n * 10_000 + 6_000, 4_000 - gap])),
                        "discarded": each(&|n| json!([n * 10_000, 6_000]))}},
            }),
            json!({"ph":"M","cat":"run","name":"run_end","ts":1_060 * S,"args":{"run":"a","v":1,"exit":0}}),
        ];
        let (app, _scratch) = ready_over_rows(&rows, None);
        let h = harness_over_bars_of_many_stretches(app, 1.0);
        // a minute over some 1,100 pixels: five turns to the pixel, and a bar of 76 pixels
        let killed = test_named(h.state(), "killed by turns (test)");
        let bar = bar_on_the_timeline(h.state(), killed);
        assert!(70.0 < bar.width() && bar.width() < 90.0, "{bar:?}");
        let of_tests = retrace::config::class_color(usize::from(h.state().tr.acts[killed].color));
        let tint = gui::colors::not_at_work(
            of_tests,
            retrace::config::ui_color(retrace::config::UI_STAGE_TAIL),
        );

        let lines = hatching_within(&h, bar);
        // a line crosses each column of the bar that it has all of, and no column has many
        let columns = bar.width() as usize - 2;
        assert!(
            columns <= lines.len() && lines.len() <= 3 * columns,
            "{} lines over {columns} columns, with {gap} us that the log says nothing of",
            lines.len()
        );
        // where a line is along the slant, in pixels
        let along = |line: &HatchLine| line.from.x + line.from.y;
        let step = 4.0;
        for (nth, line) in lines.iter().enumerate() {
            // What is hatched is a run that was discarded. With no time that the log says
            // nothing of, the runs are opaque under the lines.
            assert_eq!(line.color, gui::colors::hatch_on(tint));
            if gap == 0 {
                assert_eq!(line.under, tint);
            }
            let steps = (along(line) - along(&lines[0])) / step;
            assert!(
                (steps - steps.round()).abs() < 0.01,
                "a line of the hatching is {} pixels along the slant from the first",
                along(line) - along(&lines[0])
            );
            let twice = lines[..nth].iter().any(|before| before.from == line.from);
            assert!(!twice, "a line is drawn twice from {:?}", line.from);
        }
    }
}

/// The hatching of a state that was cancelled shows wherever the state is. Where the work
/// that the state lies in is three pixels or less on the screen, the columns of that work
/// are painted by shares, after the state: the hatching is over them all the same, at a
/// pixel to the point and on a denser screen. Without it an action whose attempt on
/// another machine was cancelled would look like one that only worked.
#[test]
fn the_hatching_of_a_cancelled_state_shows_over_work_that_is_painted_by_shares() {
    use serde_json::json;
    const S: i64 = 1_000_000;
    // An action of 8 s. From 3.5 s on its attempt on another machine waits in a queue
    // there, and is cancelled. What the action did here stops 20 microseconds before that
    // and goes on 20 microseconds after it, as the states of a real log follow each other.
    let action = |name: &str, s: i64, cancelled_after: i64| {
        let goes_on = 3_500_000 + cancelled_after + 20;
        json!({
            "ph": "X", "cat": "recipe", "name": name, "ts": s * S, "dur": 8 * S,
            "args": {"src": "cxx_compile", "activity": {"version": 1, "spans": [
                ["Local.MaterializeInputs", 0, 3_500_000 - 20, false],
                ["Re.Queue", 3_500_000, cancelled_after, true],
                ["Local.Execute", goes_on, 8 * S - goes_on, false],
            ]}},
        })
    };
    // a minute over some 1,100 points: the three states are 1.1, 2.1 and 2.8 points long
    let rows = [
        action("cancelled after 60 ms", 0, 60_000),
        action("cancelled after 110 ms", 10, 110_000),
        action("cancelled after 150 ms", 20, 150_000),
        action("the last of a minute", 52, 150_000),
    ];
    for pixels in [1.0, 1.5] {
        let (app, _scratch) = ready_over_rows(&rows, None);
        let h = harness_over_bars_of_many_stretches(app, pixels);
        let to_the_point = h.state().upp;
        assert!(
            50_000.0 < to_the_point && to_the_point < 56_000.0,
            "{to_the_point}"
        );
        for name in [
            "cancelled after 60 ms",
            "cancelled after 110 ms",
            "cancelled after 150 ms",
        ] {
            let action = test_named(h.state(), name);
            let of_class =
                retrace::config::class_color(usize::from(h.state().tr.acts[action].color));
            let bar = bar_on_the_timeline(h.state(), action);
            assert_eq!(
                hatched_and_told(&h, bar),
                [of_class],
                "{name}, at {pixels} pixels to the point"
            );
        }
    }
}

/// The stretches of the bars in view are read some bars to a frame, and every frame reads
/// those of one bar at least, whatever time it has for reading and however long the bars
/// that are read take to paint. With no time at all for reading, a dozen bars are read in a
/// dozen frames, one to a frame, each drawn with its stretches from the frame that reads
/// it; then the window is at rest. Without that, a view whose bars take longer to paint
/// than a frame has for reading would stay half drawn, and the window would never rest.
#[test]
fn every_frame_reads_the_stretches_of_a_bar_in_view_until_the_window_is_at_rest() {
    use retrace::activity::Stretch;
    use serde_json::json;
    const S: i64 = 1_000_000;
    // An action of 200 ms whose attempt on another machine was cancelled: with its
    // stretches drawn, its bar has hatching.
    let action = |name: String, us: i64| {
        json!({
            "ph": "X", "cat": "recipe", "name": name, "ts": us, "dur": 200_000,
            "args": {"src": "cxx_compile", "activity": {"version": 1, "spans": [
                ["Local.MaterializeInputs", 0, 50_000, false],
                ["Re.Queue", 50_000, 100_000, true],
                ["Local.Execute", 150_000, 50_000, false],
            ]}},
        })
    };
    // a command of a minute: from 30 s on a dozen such actions follow each other on a row
    let mut rows = vec![action("the first".to_owned(), 0)];
    rows.extend((0..12).map(|n| action(format!("action {n}"), 30 * S + n * 250_000)));
    rows.push(action("the last".to_owned(), 60 * S - 200_000));
    let (app, _scratch) = ready_over_rows(&rows, None);
    let mut h = harness_over_bars_of_many_stretches(app, 1.0);
    let dozen: Vec<usize> = (0..12)
        .map(|n| test_named(h.state(), &format!("action {n}")))
        .collect();
    // how many of the dozen are read, and how many are drawn with their stretches
    let read_and_drawn = |h: &egui_kittest::Harness<'_, gui::Ready>| {
        let app = h.state();
        let read = dozen.iter().filter(|&&bar| app.activity_state[bar] != 0);
        let drawn = dozen
            .iter()
            .filter(|&&bar| !hatched_and_told(h, bar_on_the_timeline(app, bar)).is_empty());
        (read.count(), drawn.count())
    };
    // With the minute in view a bar is four points wide, too narrow for its stretches:
    // none is read.
    assert_eq!(read_and_drawn(&h), (0, 0));
    assert!(!h.ctx.has_requested_repaint(), "the window is at rest");

    // The three seconds of the dozen in view, in a window with no time for reading.
    let app = h.state_mut();
    app.activity_read_limit = Duration::ZERO;
    app.t_left = app.tr.acts[dozen[0]].ts as f64 - 100_000.0;
    app.upp = 3_200_000.0 / f64::from(app.canvas_w);
    for frame in 1..=dozen.len() {
        h.step();
        assert_eq!(read_and_drawn(&h), (frame, frame), "after {frame} frames");
        assert_eq!(
            h.ctx.has_requested_repaint(),
            frame < dozen.len(),
            "after {frame} frames"
        );
    }
    // each has what its record says: at work throughout, with the state that was cancelled
    for &bar in &dozen {
        assert_eq!(
            h.state().activity_cache[&bar],
            [
                (0, 200_000, Stretch::Worked),
                (50_000, 150_000, Stretch::Lost)
            ]
        );
    }
}

/// The list of what took longest tells the start of a row from where the detail of the row
/// tells it from, and the heading of the column says what that is: a time with a sign is
/// never without what it counts from. A bar that starts before its command has a minus,
/// and not a plus and a minus.
#[test]
fn the_list_of_what_took_longest_says_what_its_starts_count_from() {
    use serde_json::json;
    const S: i64 = 1_000_000;
    let start = |run: &str, s: i64| json!({"ph":"M","cat":"run","name":"run_start","ts":s * S,"args":{"run":run,"v":1}});
    let end = |run: &str, s: i64| json!({"ph":"M","cat":"run","name":"run_end","ts":s * S,"args":{"run":run,"v":1,"exit":0}});
    let bar = |run: &str, name: &str, us: i64, lasts: i64| json!({"ph":"X","cat":"recipe","name":name,"ts":us,"dur":lasts,"args":{"run":run}});
    // the starts of the rows of the list, under the heading of their column
    let starts = |rows: &[serde_json::Value], run: Option<&str>| {
        let (app, _scratch) = ready_over_rows(rows, run);
        let (mut h, driver) = driven(app);
        done(&mut h, &driver, press("Analysis"));
        done(&mut h, &driver, press("What took longest"));
        settle(&mut h);
        let list = table_in(&mut h, &driver, "What took longest");
        list.iter().map(|row| row[1].clone()).collect::<Vec<_>>()
    };
    // One run: an action that starts 5 s before its command does, for 7 s, and one that
    // starts 6.8 s into it.
    let early = [
        start("a", 100),
        bar("a", "early", 95 * S, 7 * S),
        bar("a", "late", 106_800_000, 2 * S),
        end("a", 120),
    ];
    assert_eq!(
        starts(&early, None),
        ["Start (into the command)", "-5.0 s", "+6.8 s"]
    );
    // two runs, of which the second is selected
    let several = [
        start("a", 100),
        bar("a", "first of a", 101 * S, S),
        end("a", 104),
        start("b", 110),
        bar("b", "first of b", 116_800_000, 2 * S),
        end("b", 120),
    ];
    assert_eq!(
        starts(&several, Some("b")),
        ["Start (into the selected run)", "+6.8 s"]
    );
    // The list of the ancestors of a bar is such a table, and is told from the selected
    // run as well: not from the first run of the trace, nor from where the timeline starts.
    let (mut app, _scratch) = ready_over_rows(&several, Some("b"));
    app.anc_list = vec![test_named(&app, "first of b")];
    app.anc_title = "Ancestors of first of b".to_owned();
    app.anc_window = true;
    let (mut h, driver) = driven(app);
    settle(&mut h);
    let list = table_in(&mut h, &driver, "Ancestors of first of b");
    let of_the_table = list.iter().filter(|row| row.len() > 2);
    assert_eq!(
        of_the_table.map(|row| row[1].as_str()).collect::<Vec<_>>(),
        ["Start (into the selected run)", "+6.8 s"]
    );
    // and a run that does not say when it started
    let no_start = [
        bar("a", "first of a", 100 * S, 5 * S),
        bar("a", "second of a", 106_800_000, 2 * S),
        end("a", 110),
    ];
    assert_eq!(
        starts(&no_start, None),
        ["Start (after the first bar)", "+0µs", "+6.8 s"]
    );

    // the note at the pointer over a start says it in the words of the detail
    let (app, _scratch) = ready_over_rows(&early, None);
    let (mut h, driver) = driven(app);
    done(&mut h, &driver, press("Analysis"));
    done(&mut h, &driver, press("What took longest"));
    settle(&mut h);
    done(&mut h, &driver, hover(words("-5.0 s")));
    h.get_by_label("Recorded start: 5.00s before the command; not a simulated start");
}

/// The line above the lanes says the most actions that were there at one time in the whole
/// command, which the first line of `--summary` says too, and no more than that for the
/// part in view: three actions that follow each other were never two at one time, though
/// the short stretch of the timeline in which one ends and the next starts has two.
#[test]
fn the_line_above_the_lanes_says_the_most_actions_at_one_time_in_the_whole_command() {
    use serde_json::json;
    const S: i64 = 1_000_000;
    let bar = |name: &str, s: i64| json!({"ph":"X","cat":"recipe","name":name,"ts":s * S,"dur":S});
    let rows = [bar("one", 100), bar("two", 101), bar("three", 102)];
    let (app, _scratch) = ready_over_rows(&rows, None);
    assert_eq!(app.tr.at_once.all, 1);
    let h = harness(app);
    assert_eq!(h.state().conc.iter().max(), Some(&2));
    let mut painted = Vec::new();
    for clipped in &h.output().shapes {
        painted_by(&clipped.shape, clipped.clip_rect, &mut painted);
    }
    let lines = painted.iter().filter_map(|piece| match piece {
        Painted::Words(_, text) if text.galley.job.text.starts_with("in flight") => {
            Some(text.galley.job.text.as_str())
        }
        _ => None,
    });
    let said = "in flight \u{2014} up to 1 here; 1 at most at one time in the whole command";
    let lines: Vec<&str> = lines.collect();
    assert!(lines.len() == 1 && lines[0].starts_with(said), "{lines:?}");
}

/// The windows of the stall audit are told from where the detail of a bar tells its start
/// from, and the heading of their column says what that is: here the start of the
/// command, which is 5 s after the timeline starts, with a bar that started before it.
#[test]
fn the_windows_of_the_stall_audit_say_what_their_times_count_from() {
    use serde_json::json;
    const S: i64 = 1_000_000;
    let bar = |name: String, us: i64, lasts: i64| json!({"ph":"X","cat":"recipe","name":name,"ts":us,"dur":lasts,"args":{"run":"a"}});
    // The command starts at 100 s. Of its actions, 25 take 31 s each, from 10 s into it,
    // and none of them says what it did in that time: the audit has them as one group.
    let mut rows = vec![
        json!({"ph":"M","cat":"run","name":"run_start","ts":100 * S,"args":{"run":"a","v":1}}),
        bar("early".to_owned(), 95 * S, 2 * S),
    ];
    rows.extend((0..25).map(|n| bar(format!("stalled {n}"), 110 * S, 31 * S)));
    rows.push(
        json!({"ph":"M","cat":"run","name":"run_end","ts":150 * S,"args":{"run":"a","v":1,"exit":0}}),
    );
    let (mut app, _scratch) = ready_over_rows(&rows, None);
    let groups = &app.an.as_ref().expect("the analysis").stall.cohorts;
    // on the timeline, which starts with the early bar, the group is from 15 s to 46 s
    assert_eq!(
        groups
            .iter()
            .map(|group| (group.n, group.t0, group.t1))
            .collect::<Vec<_>>(),
        [(25, 15 * S, 46 * S)]
    );
    app.panels.stall = true;
    let mut h = harness(app);
    h.run();
    h.get_by_label("Window (into the command)");
    h.get_by_label("+10 s .. +41 s  (31 s)");
}

/// The detail of a process that buck2's memory-pressure scheduler killed and ran again
/// says each decision, in a row that is in view as the detail opens. Its stages name the
/// hold and the run that was discarded, and its chronology has the hold in its place, on a
/// row of its own, and the discarded run hatched.
#[test]
fn the_detail_of_a_command_that_buck2_held_back_says_what_was_decided_and_when() {
    let scratch = tempfile::tempdir().unwrap();
    let log = retrace::ingest::testlog::memory_pressure_log(scratch.path());
    let (mut app, _scratch) = ready_over_the_log(log, scratch);
    let retried = test_named(&app, "alpha_test (test: Alpha.retried)");
    app.select(retried);
    let d = app.detail.as_ref().expect("the detail of what is selected");
    let held: Vec<(&str, i64, i64)> = d
        .activity_rows
        .iter()
        .filter(|row| row.lane == retrace::activity::Lane::Held)
        .flat_map(|row| &row.spans)
        .map(|&span| &d.activity.spans[span])
        .map(|span| (span.name.as_str(), span.start_us, span.end_us))
        .collect();
    assert_eq!(held, [("Guard.Killed", 9_800_000, 30_000_000)]);
    // the run that was discarded is marked as such, and the run that counted is not
    let runs: Vec<(&str, bool)> = d
        .activity
        .spans
        .iter()
        .filter(|span| span.lane == retrace::activity::Lane::Local)
        .map(|span| (span.label.as_str(), span.discarded))
        .collect();
    assert_eq!(runs, [("discarded run", true), ("local execution", false)]);
    let mut h = harness(app);
    settle(&mut h);
    // the timeline is drawn a little larger than the whole command, so that the bar of the
    // process is beside its detail, and not under it
    h.state_mut().upp *= 0.9;
    h.run();
    // each moment is on the command's clock, as the row `Started` above it is
    h.get_by_label_contains("40.00s into the command");
    let decided = [
        "killed 49.8s into the command, 7.8s into its run; the run ended 0.2s later. At the \
         kill: this process had 3.0 GiB, buck2 and everything it ran had 48.0 GiB, memory \
         pressure 72%; 5 commands were running and 2 held",
        "started again 20.2s later (70.0s into the command)",
    ];
    h.get_by_label("Memory hold");
    for said in decided {
        h.get_by_label_contains(said);
    }
    // The row is in the window, not below what the window shows: a label that is out of
    // view is found by its words all the same.
    h.get_by_label("Memory hold").scroll_to_me();
    h.run();
    let window = h
        .ctx
        .memory(|memory| memory.area_rect(egui::Id::new(("popup", "detail"))))
        .expect("the detail's window");
    for said in ["Memory hold", decided[0], decided[1]] {
        let at = h.get_by_label_contains(said).rect();
        assert!(
            window.contains_rect(at),
            "{said}: {at:?} is not in {window:?}"
        );
    }
    snapshot(&mut h, "memory_holds_detail");

    click_disclosure(&mut h, "Stages");
    h.get_by_label_contains("held back by buck2 (memory pressure) 20.00s");
    h.get_by_label_contains("a run that buck2 killed and discarded 8.00s");
    click_disclosure(&mut h, "Stages");
    click_disclosure(&mut h, "Chronological activity");
    h.get_by_label("Recorded client-clock activity");
    // each observation is named on the chart and in the list under it, with its whole name
    for observed in ["held for memory (killed)", "discarded run"] {
        let named = h.query_all_by_label(observed).count();
        assert!(named >= 1, "{observed}");
    }
    h.get_by_label("Discarded");
    h.get_by_label_contains("hatching means canceled or discarded, not idle");
    // the one place of the detail whose times count from the start of the bar says so
    h.get_by_label_contains("Times count from the start of this bar.");
    h.get_by_label("Recorded client-clock activity")
        .scroll_to_me();
    h.run();
    snapshot(&mut h, "memory_holds_chronology");
}

/// The address of the test session is a link, where the overview has it and where the
/// detail of a test says that the session has what the test printed. A person's press hands
/// the address to the system to open. A window in a program's hands opens no link, and says
/// so. A session that the log names by anything but an address is plain text.
#[test]
fn the_address_of_the_test_session_is_a_link_to_press() {
    let link = "https://example.com/tests/7";
    let not_kept = "retrace does not keep what a test printed. The test session has it:";
    let built = retrace::ingest::testlog::TestCommand {
        actions: true,
        torn: false,
    };
    // whether the window hands the system the address to open as a person presses the link
    let pressed = |h: &mut egui_kittest::Harness<'_, gui::Ready>| {
        h.get_by_label(link).click();
        h.step();
        matches!(handed_over(h), [egui::OutputCommand::OpenUrl(opened)] if opened.url == link)
    };
    // The kind of each part of the window whose words have `words` in them, as a program
    // that looks at the window is told.
    let kinds = |h: &mut egui_kittest::Harness<'_, gui::Ready>, driver: &Driver, words: &str| {
        let parts = look(h, driver).into_iter();
        let said = parts.filter(|part| part.text.contains(words));
        said.map(|part| part.role).collect::<Vec<_>>()
    };

    // the overview: the value of the row is the link
    let (mut app, _scratch) = ready_over_a_test_command(built);
    app.panels.overview = true;
    let (mut h, driver) = driven(app);
    let driver = driver.hands_off(Duration::ZERO);
    h.run();
    h.get_by_label("Test session");
    assert_eq!(kinds(&mut h, &driver, link), ["link"]);
    assert!(pressed(&mut h), "{:?}", handed_over(&h));
    // a program's press opens nothing, and the program is told so
    let reply = ask_handing_nothing_over(&mut h, &driver, press_on(of_kind("link", link)));
    assert!(reply.ok, "{reply:?}");
    assert_eq!(reply.refused, [refusal(Outside::OpenLink)]);

    // the detail of a test, where it says that the session has what the test printed
    h.state_mut().panels.overview = false;
    done(&mut h, &driver, select("Alpha.fails) ~2"));
    settle(&mut h);
    for tab in ["stdout", "stderr"] {
        click(&mut h, tab);
        settle(&mut h);
        h.get_by_label(not_kept);
        assert_eq!(kinds(&mut h, &driver, link), ["link"], "{tab}");
        assert!(pressed(&mut h), "{tab}: {:?}", handed_over(&h));
    }
    let reply = ask_handing_nothing_over(&mut h, &driver, press_on(of_kind("link", link)));
    assert!(reply.ok, "{reply:?}");
    assert_eq!(reply.refused, [refusal(Outside::OpenLink)]);

    // a session that the log names by words, though they hold an address
    let words = "session 7, at https://example.com/tests/7";
    let (mut app, _scratch) = ready_over_a_test_command(built);
    name_the_session(&mut app, words);
    app.panels.overview = true;
    let (mut h, driver) = driven(app);
    h.run();
    h.get_by_label("Test session");
    assert_eq!(kinds(&mut h, &driver, words), ["label"]);
    h.get_by_label(words).click();
    h.step();
    assert_eq!(handed_over(&h), [], "a press on words opens nothing");
    h.state_mut().panels.overview = false;
    done(&mut h, &driver, select("Alpha.fails) ~2"));
    settle(&mut h);
    click(&mut h, "stdout");
    settle(&mut h);
    let said = format!("{not_kept} {words}");
    assert_eq!(kinds(&mut h, &driver, "has it: session 7"), ["label"]);
    h.get_by_label(&said).click();
    h.step();
    assert_eq!(handed_over(&h), [], "a press on words opens nothing");
}

/// Makes the log of `app` name its test session `session`: in the footer of the run, which
/// the detail of a test reads, and in the row of the overview.
fn name_the_session(app: &mut gui::Ready, session: &str) {
    let tr = Arc::get_mut(&mut app.tr).expect("the trace is uniquely owned");
    let tests = tr.runs[0]
        .tests
        .as_mut()
        .and_then(|tests| tests.as_object_mut());
    let tests = tests.expect("the command ran tests");
    tests.insert("session".to_owned(), serde_json::json!(session));
    let rows = &mut app
        .an
        .as_mut()
        .expect("the analysis of the command")
        .ov_rows;
    let row = rows.iter_mut().find(|row| row.key == "Test session");
    row.expect("the overview names the test session").value = session.to_owned();
}

/// A log is input that anyone can write, and the system opens a text that is no address as
/// a file of that name. So a session that is not the address of a page to the letter is
/// plain text, in the overview and in the detail of a test, and a press on it hands the
/// system nothing. And no other row of the overview is a link, whatever its value.
#[test]
fn only_the_true_address_of_the_test_session_is_a_link() {
    let built = retrace::ingest::testlog::TestCommand {
        actions: true,
        torn: false,
    };
    // the parts of the window whose words have `words` in them: what each is, for a program
    let kinds = |h: &mut egui_kittest::Harness<'_, gui::Ready>, driver: &Driver, words: &str| {
        let parts = look(h, driver).into_iter();
        let said = parts.filter(|part| part.text.contains(words));
        said.map(|part| part.role).collect::<Vec<_>>()
    };
    // Each with a few of its letters that nothing else in the window has: the system
    // would open the first seven as files, and the others are not the address that a
    // browser would open.
    let sessions = [
        (
            "http://[/../../../../../../../../../../../../etc/hostname",
            "etc/hostname",
        ),
        (
            "https://x:y/../../../../../../../../../../../../etc/passwd",
            "etc/passwd",
        ),
        (
            "https://example.com:99999/../../../../../../../../tmp/evil.html",
            "evil.html",
        ),
        ("https://?x", "https://?x"),
        (
            "https://:80/../../../../../../../../tmp/evil.html",
            "evil.html",
        ),
        (
            "https://user@/../../../../../../../../tmp/evil.html",
            "evil.html",
        ),
        (
            "https://exa<mple/../../../../../../../../tmp/evil.html",
            "evil.html",
        ),
        (
            "https://example.com/run\0\u{1b}[31mRED\u{7}/\u{202e}gnp.exe",
            "gnp.exe",
        ),
        ("https://example.com/a\u{200b}b", "example.com/a"),
        ("http:///tmp/x", "http:///tmp/x"),
        (
            "https://www.example.com@evil.example/runs/1",
            "evil.example",
        ),
    ];
    for (session, some) in sessions {
        let (mut app, _scratch) = ready_over_a_test_command(built);
        name_the_session(&mut app, session);
        app.panels.overview = true;
        let (mut h, driver) = driven(app);
        h.run();
        h.get_by_label("Test session");
        assert_eq!(kinds(&mut h, &driver, some), ["label"], "{session:?}");
        h.get_by_label_contains(some).click();
        h.step();
        assert_eq!(handed_over(&h), [], "{session:?}");

        h.state_mut().panels.overview = false;
        done(&mut h, &driver, select("Alpha.fails) ~2"));
        settle(&mut h);
        for tab in ["stdout", "stderr"] {
            click(&mut h, tab);
            settle(&mut h);
            assert_eq!(
                kinds(&mut h, &driver, some),
                ["label"],
                "{tab}: {session:?}"
            );
            h.get_by_label_contains(some).click();
            h.step();
            assert_eq!(handed_over(&h), [], "{tab}: {session:?}");
        }
    }

    // A character of a session that a person would not see is written as its number, in
    // the overview and in the detail of a test: a person sees what the log has.
    let unseen = [
        (
            "https://example.com/run\0\u{1b}[31mRED\u{7}/\u{202e}gnp.exe",
            "https://example.com/run\\u{0}\\u{1b}[31mRED\\u{7}/\\u{202e}gnp.exe",
        ),
        (
            "https://example.com/a\u{200b}b",
            "https://example.com/a\\u{200b}b",
        ),
    ];
    for (session, written) in unseen {
        let (mut app, _scratch) = ready_over_a_test_command(built);
        name_the_session(&mut app, session);
        app.panels.overview = true;
        let (mut h, driver) = driven(app);
        h.run();
        h.get_by_label(written);
        h.state_mut().panels.overview = false;
        done(&mut h, &driver, select("Alpha.fails) ~2"));
        settle(&mut h);
        click(&mut h, "stdout");
        settle(&mut h);
        h.get_by_label_contains(written);
    }

    // every other row of the overview with the address of a page as its value
    let (mut app, _scratch) = ready_over_a_test_command(built);
    let rows = &mut app
        .an
        .as_mut()
        .expect("the analysis of the command")
        .ov_rows;
    let others = rows.iter_mut().filter(|row| row.key != "Test session");
    let mut changed = 0;
    for (at, row) in others.enumerate() {
        row.value = format!("https://example.com/rows/{at}");
        changed += 1;
    }
    assert!(changed >= 5, "{changed} rows");
    app.panels.overview = true;
    let (mut h, driver) = driven(app);
    h.run();
    let parts = look(&mut h, &driver);
    let links = parts.iter().filter(|part| part.role == "link");
    let links: Vec<&str> = links.map(|part| part.text.as_str()).collect();
    assert_eq!(links, ["https://example.com/tests/7"]);
    let plain = parts
        .iter()
        .filter(|part| part.text.contains("example.com/rows/"));
    assert_eq!(plain.filter(|part| part.role == "label").count(), changed);
    h.get_by_label("https://example.com/rows/0").click();
    h.step();
    assert_eq!(handed_over(&h), [], "a press on another row opens nothing");
}

/// The address of a test session that is longer than the overview is wide goes on to the
/// next line, as any long value of the overview does: all of it can be read and pressed.
#[test]
fn a_long_address_of_the_test_session_wraps_in_the_overview() {
    let built = retrace::ingest::testlog::TestCommand {
        actions: true,
        torn: false,
    };
    let long = format!("https://example.com/tests/{}", "7".repeat(700));
    let (mut app, _scratch) = ready_over_a_test_command(built);
    name_the_session(&mut app, &long);
    app.panels.overview = true;
    let (mut h, _driver) = driven(app);
    h.run();
    let key = h.get_by_label("Test session").rect();
    let link = h.get_by_label(&long).rect();
    let window = h.ctx.content_rect();
    assert!(link.right() <= window.right(), "{link:?} in {window:?}");
    assert!(
        link.height() > 3.0 * key.height(),
        "{link:?} beside {key:?}"
    );
}

/// A command that built nothing and ran tests has a timeline, with its tests on it. A test
/// is found by name, selected by name, pointed at and pressed as an action is, and its
/// detail says what only a test has.
#[test]
fn a_test_command_that_built_nothing_has_a_timeline_of_its_tests() {
    use retrace::types::F_NOT_RECIPE;
    use retrace::types::F_TEST;

    let tests_only = retrace::ingest::testlog::TestCommand::default();
    let (mut app, _scratch) = ready_over_a_test_command(tests_only);
    assert_eq!(app.command_view.actions, None);
    // from the start of the listing, 10 s in, to the end of the last process, 80 s in
    let (first, last) = app.command_view.tests.expect("the command ran tests");
    assert_eq!(last - first, 70_000_000);
    assert!(app.command_view.has_timeline());
    // the time axis is the command, of 100 s
    assert_eq!(app.tr.span, 100_000_000);
    assert!(app.summary.starts_with("0 actions | "), "{}", app.summary);

    // the find box finds tests by their names
    app.filter = "ALPHA_TEST (test: alpha".to_owned();
    app.apply_filter();
    let found: Vec<&str> = app
        .match_list
        .iter()
        .map(|&act| app.tr.names[app.tr.acts[act].name as usize].as_str())
        .collect();
    assert_eq!(
        found,
        [
            "alpha_test (test: Alpha.fails)",
            "alpha_test (test: Alpha.fails) ~2"
        ]
    );
    app.filter.clear();
    app.apply_filter();

    let (mut h, driver) = driven(app);
    // the timeline is drawn, not the command's profile in its place
    assert!(
        h.query_by_label("Command profile is shown in the main window")
            .is_none()
    );

    // the pointer over the bar of the bundle says which test it is
    let bundle = test_named(h.state(), "alpha_test (test: 3 cases)");
    assert_eq!(h.state().tr.acts[bundle].flags, F_NOT_RECIPE | F_TEST);
    let at = middle_of_bar(h.state(), bundle);
    done(&mut h, &driver, hover(place(at[0], at[1])));
    h.get_by_label_contains("alpha_test (test: 3 cases)");
    // and a press on it selects it and opens its detail
    done(&mut h, &driver, press_on(place(at[0], at[1])));
    assert_eq!(h.state().selected, Some(bundle));
    settle(&mut h);
    for row in ["Test target", "Test cases", "Test time", "CPU instructions"] {
        h.get_by_label(row);
    }
    h.get_by_label("cell//demo:alpha_test");
    h.get_by_label_contains("3 test cases: 1 passed, 1 skipped, 1 with no result");

    // a program selects a test by its name
    let listing = test_named(h.state(), "alpha_test (test listing)");
    let reply = done(&mut h, &driver, select("test listing"));
    assert!(reply.went_through(), "{reply:?}");
    assert_eq!(h.state().selected, Some(listing));
    settle(&mut h);
    h.get_by_label("Test target");
    assert!(
        h.query_by_label("Test cases").is_none(),
        "a listing ran no test case"
    );
    h.state_mut().detail = None;
    h.state_mut().clear_selection();
    h.run();

    // A step of the critical path that Buck reported opens the test whose span it names.
    // The step of `beta_test` names no span: it opens nothing, though a process of that
    // target is on the timeline.
    done(&mut h, &driver, press("Critical path"));
    assert!(h.state().panels.reported_cp);
    click(&mut h, "test listing");
    settle(&mut h);
    assert_eq!(h.state().selected, Some(listing));
    click(&mut h, "cell//demo:beta_test");
    settle(&mut h);
    assert_eq!(h.state().selected, Some(listing));
}

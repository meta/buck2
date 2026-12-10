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
use retrace::execution;
use retrace::gui;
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
    let mut tr = parse::parse(&testdata(&format!("{stem}-trace.json"))).unwrap();
    // the health panel prints these, and on a fixture this small they are
    // whatever the machine did in the sub-millisecond range
    tr.parse_ms = 7;
    tr.index_ms = 3;
    let g = retrace::graph::load_graph(&testdata(&format!("{stem}-graph.jsonl"))).unwrap();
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
    let mut h = egui_kittest::Harness::builder()
        .with_size(size)
        .with_options(snapshot_options())
        .build_ui_state(|ui, app| gui::update_ready(app, ui), app);
    // kittest builds its own context, so it does not pass through the
    // window's setup and would render arrows as the replacement square
    gui::set_up(&h.ctx);
    // a few frames: windows lay out on the second pass
    h.run();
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

fn click_disclosure(h: &mut egui_kittest::Harness<'_, gui::Ready>, label: &str) {
    h.get_by_role_and_label(egui::accesskit::Role::Button, label)
        .click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Dismiss")
        .click();
    h.run();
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
    h.get_by_label("Copy command ID").click();
    h.run();
    h.get_by_label("Help").click();
    h.run();
    h.get_by_label("Parts of the window, and keys ?").click();
    h.run();
    assert!(h.state().panels.help);
}

#[test]
fn command_only_failure_shows_recorded_diagnostic() {
    let mut h = command_only_harness(true);
    h.get_by_label("Recorded command diagnostic");
    h.get_by_label("Query args supplied without any `%s` placeholder in the query");
    h.get_by_label("Copy diagnostic").click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Analysis")
        .click();
    h.run();
    assert_eq!(h.state().1.selection, command_ui::Selection::Phase(1));
    assert!(h.query_by_label("Longest recorded examples").is_some());
    h.event(egui::Event::PointerGone);
    h.run();
    snapshot(&mut h, "command_analysis_phase");
    h.get_by_role_and_label(egui::accesskit::Role::Button, "File watcher")
        .click();
    h.run();
    assert_eq!(h.state().1.selection, command_ui::Selection::Lifecycle(0));
    h.get_by_label("synchronize source changes");
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Installer file-ready RPCs")
        .click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Next step")
        .click();
    h.run();
    assert_eq!(h.state().1.selection, command_ui::Selection::Entry(0));
    h.get_by_label("buckd_command_init");
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Next step")
        .click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "File watcher")
        .click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Browse reported path")
        .click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Analysis")
        .click();
    h.run();
    let y = ["Build Overview", "Critical Path", "Build Timeline"]
        .map(|label| h.get_by_label(label).rect().center().y);
    assert!(y[0] < y[1] && y[1] < y[2]);
    assert!(h.query_by_label("Greedy CP cascade").is_none());
    h.get_by_label("Build Timeline").click();
    h.run();
    assert!(h.state().panels.command);
    h.get_by_label("Where the command spent time");
}

/// The critical path opens from the menu bar itself, without a trip through the Analysis menu.
#[test]
fn critical_path_opens_from_the_menu_bar() {
    let mut h = harness(ready());
    assert!(!h.state().panels.cp);
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Critical path")
        .click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Critical path")
        .click();
    h.run();
    assert!(h.state().panels.reported_cp && !h.state().panels.cp);
}

/// With no dependency graph and no path reported by buck2, the button has nothing to open.
#[test]
fn critical_path_button_does_nothing_without_a_graph_or_a_reported_path() {
    let mut app = ready();
    app.gstate = gui::GState::Absent;
    let mut h = harness(app);
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Critical path")
        .click();
    h.run();
    assert!(!h.state().panels.cp && !h.state().panels.reported_cp);
}

/// The commit the captures of the tests below were made at.
const MADE_UP_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

/// The smoke fixture's trace without its dependency graph. Its header says `line` was typed by
/// a made-up person at the root of a checkout, with uncommitted changes.
fn ready_without_a_graph(line: &[&str]) -> gui::Ready {
    let mut app = ready();
    let run = &mut Arc::get_mut(&mut app.tr)
        .expect("fixture trace is uniquely owned")
        .runs[0];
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, gui::rerun_ui::OFFER)
        .click();
    h.run();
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
    h.get_by_label("Build everything again").click();
    h.run();
    h.get_by_label(&commands_that_run_it_again(
        "buck2 --client-metadata id=retrace --isolation-dir retrace-aaaabbbb build @mode/opt \
         fbcode//x:y --log-action-graph",
    ));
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

    h.get_by_role_and_label(
        egui::accesskit::Role::Button,
        "Run it on a machine of its own",
    )
    .click();
    settle(&mut h);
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
    h.get_by_label("Build everything again").click();
    settle(&mut h);
    assert!(h.query_by_label("A machine is running it.").is_none());
    h.get_by_role_and_label(
        egui::accesskit::Role::Button,
        "Run it on a machine of its own",
    );
    assert_eq!(MADE_UP_RUNS_STARTED.load(Ordering::SeqCst), 1);

    // Back on the first request, what was started for it is still said: it is not started twice.
    h.get_by_label("Build everything again").click();
    settle(&mut h);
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
    h.get_by_role_and_label(
        egui::accesskit::Role::Button,
        "Run it on a machine of its own",
    )
    .click();
    settle(&mut h);
    h.get_by_label("It did not start: no answer in 60 seconds");
    h.get_by_role_and_label(
        egui::accesskit::Role::Button,
        "Run it on a machine of its own",
    )
    .click();
    settle(&mut h);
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, gui::rerun_ui::OFFER)
        .click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Help")
        .click();
    h.run();
    h.get_by_label(item).click();
    h.run();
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

    h.get_by_role_and_label(egui::accesskit::Role::Button, "Help")
        .click();
    h.run();
    let y = [
        "Getting started",
        "Parts of the window, and keys ?",
        "Stage glossary",
        "Overview",
        "Input",
        "Timeline navigation",
        "Settings",
        "The stage taxonomy",
        "The honesty contract",
        "Report a problem\u{2026}",
        "About retrace",
    ]
    .map(|item| h.get_by_label(item).rect().center().y);
    assert!(y.windows(2).all(|pair| pair[0] < pair[1]), "{y:?}");
    assert_eq!(gui::help_menu::showing(&h.ctx), None);

    h.get_by_label("Getting started").click();
    h.run();
    assert_eq!(gui::help_menu::showing(&h.ctx), Some("Getting started"));
    h.get_by_label("Open a command");
    h.get_by_label("retrace --last");
}

/// What explains an open command's window is under Help, and no longer under View.
#[test]
fn the_keys_and_the_stage_glossary_open_from_the_help_menu() {
    let mut view = harness(ready());
    view.get_by_role_and_label(egui::accesskit::Role::Button, "View")
        .click();
    view.run();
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
    h.get_by_label("Settings").click();
    h.run();
    assert_eq!(gui::help_menu::showing(&h.ctx), Some("Settings"));
    h.get_by_label("$RETRACE_CONFIG");

    h.get_by_role(egui::accesskit::Role::ComboBox).click();
    h.run();
    h.get_by_label("Integration boundaries").click();
    h.run();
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
    use egui::accesskit::Role;
    let version = gui::help_menu::VERSION;
    let mut h = harness(ready_over("chain"));
    // the lines can be copied once the build is known
    gui::help_menu::build_told_by(&h.ctx, build_known);
    h.run();
    assert_eq!(gui::help_menu::showing(&h.ctx), None);
    h.get_by_role_and_label(Role::Button, gui::help_menu::REPORT)
        .click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, gui::help_menu::VERSION)
        .click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, gui::help_menu::VERSION)
        .click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, gui::help_menu::REPORT)
        .click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, gui::help_menu::REPORT)
        .click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, gui::help_menu::REPORT)
        .click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, gui::help_menu::REPORT)
        .click();
    h.run();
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

    h.get_by_role_and_label(Role::Button, gui::help_menu::REPORT)
        .click();
    settle(&mut h);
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, gui::help_menu::REPORT)
        .click();
    h.run();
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

    h.get_by_label("reference").click();
    h.run();
    assert_eq!(h.state().followed, None, "it leads to no page");
    h.get_by_label("link").click();
    h.run();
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
    // outlines, minimap, scrollbars
    let mut h = harness(ready());
    h.run();
    assert!(h.state().painted > 0);
    assert!(h.state().minimap.is_some());
    assert!(!h.state().conc.is_empty());
    assert!(h.state().canvas_w > 0.0 && h.state().canvas_h > 0.0);
    snapshot(&mut h, "timeline_canvas");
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
    h.get_by_label("Reset view").click();
    h.run();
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
            .find(|r| r.ty == "binary")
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
    use egui::accesskit::Role;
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
    h.get_by_role_and_label(Role::Button, "Critical path")
        .click();
    h.run();
    h.get_by_label("buckd_command_init").hover();
    h.run_steps(4);
    every_word_reads(
        &mut h,
        "the reported path, with the pointer over a step that is no action",
    );
    h.get_by_label("buckd_command_init").click();
    h.run();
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
        h.get_by_label("Stage totals — show stages").click();
        h.run();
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
        h.query_by_label_contains("Time since this action started")
            .is_none(),
        "duration-only totals must not fabricate a chronological axis",
    );
    snapshot(&mut h, "detail_legacy_timing_unavailable");
}

const EXECUTION_RUN: &str = "06331c48-75f3-446b-8874-dc0769ab836b";
const EXECUTION_CAPTURE: &str = "retrace-v1-1111111111111111111111111111111111111111";
const EXECUTION_COMMAND: &str =
    "fixture-cc --input 'path with spaces.cc' '--define=quoted'\"'\"'value'";
const EXECUTION_STDOUT: &str = "captured stdout\nfixture stdout only\n";
const EXECUTION_STDERR_HEAD: &str = "captured stderr (ANSI stays text): \u{1b}[31merror\u{1b}[0m\n";

/// A tiny real store/trace pair, built through the public writer rather than
/// injecting private GUI state. Only these two owned files are cleaned up.
struct ExecutionFixture {
    directory: PathBuf,
    trace: PathBuf,
    store: PathBuf,
    stderr_bytes: u64,
}

impl ExecutionFixture {
    fn create() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "retrace-execution-snapshot-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        #[cfg_attr(
            not(unix),
            expect(unused_mut, reason = "only Unix sets the directory mode")
        )]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(&directory).unwrap();
        let mut fixture = Self {
            trace: directory.join("execution-trace.json"),
            store: execution::store_path(&directory, EXECUTION_RUN).unwrap(),
            directory,
            stderr_bytes: 0,
        };
        let mut writer = execution::DetailWriter::create(&fixture.store).unwrap();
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
        execution::stamp(&fixture.store, EXECUTION_RUN, EXECUTION_CAPTURE, &info).unwrap();
        let trace = format!(
            r#"[
{{"ph":"M","cat":"run","name":"run_start","ts":1000000,"pid":1,"args":{{"v":1,"run":"{EXECUTION_RUN}","capture":"{EXECUTION_CAPTURE}","execution_store":{{"sha1":"{sha1}","bytes":{bytes}}},"tool":"buck2","cwd":"/fixture","argv":["buck2","build","fbcode//fixture:one"]}}}},
{{"ph":"X","cat":"recipe","name":"command-one (genrule)","ts":1100000,"dur":1000000,"pid":1,"tid":0,"args":{{"v":1,"run":"{EXECUTION_RUN}","span_id":42,"target":"fbcode//fixture:one","src":"genrule","kind":"local","exit":0,"sig":0,"dir":"/fixture","stages":{{"execute_us":900000}},"execution":{{"schema":1,"reference":{{"offset":{first_offset},"len":{first_len}}}}}}}}},
{{"ph":"X","cat":"recipe","name":"command-two (genrule)","ts":2200000,"dur":500000,"pid":1,"tid":0,"args":{{"v":1,"run":"{EXECUTION_RUN}","span_id":43,"target":"fbcode//fixture:two","src":"genrule","kind":"local","exit":0,"sig":0,"dir":"/fixture","stages":{{"execute_us":450000}},"execution":{{"schema":1,"reference":{{"offset":{second_offset},"len":{second_len}}}}}}}}},
{{"ph":"M","cat":"run","name":"run_end","ts":3000000,"pid":1,"args":{{"v":1,"run":"{EXECUTION_RUN}","exit":0}}}}
]
"#,
            sha1 = info.sha1,
            bytes = info.bytes,
            first_offset = first.offset,
            first_len = first.len,
            second_offset = second.offset,
            second_len = second.len,
        );
        std::fs::write(&fixture.trace, trace).unwrap();
        fixture
    }

    fn ready(&self) -> gui::Ready {
        let mut tr = parse::parse(self.trace.to_str().unwrap()).unwrap();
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

impl Drop for ExecutionFixture {
    fn drop(&mut self) {
        std::fs::remove_file(&self.trace).ok();
        std::fs::remove_file(&self.store).ok();
        std::fs::remove_dir(&self.directory).ok();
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

/// Turns the wheel by `delta` points where the pointer is, and lets the turn come to rest.
fn turn_the_wheel(h: &mut egui_kittest::Harness<'_, gui::Ready>, delta: f32) {
    h.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, delta),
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
    let whole = h.state().tr.acts[h.state().selected.expect("an action is selected")].dur as f64;
    let in_view = stage_view(&h)
        .vw
        .expect("the wheel over the bar should zoom it");
    assert!(
        in_view < whole / 10.0,
        "the view should hold a small part of the action's {whole} us, not {in_view}"
    );
    // The piece that was under the pointer is still under it, though a sliver is drawn wider
    // than its share while all of the bar is in view.
    point_at(&mut h, 2.0);
    h.get_by_label_contains("Cache lookup: ");
    // The inputs upload was the next sliver. Now its darker first half is the wait for a slot.
    point_at(&mut h, 20.0);
    h.get_by_label_contains("waiting for an upload slot");
    point_at(&mut h, 60.0);
    h.get_by_label_contains("Inputs upload: ");
    assert!(
        h.query_by_label_contains("waiting for an upload slot")
            .is_none()
    );
    // What a screen reader is told of the bar is of the whole bar, zoomed or not.
    assert_eq!(h.get_by_label(STAGE_TOTALS_BAR).value(), told);
    h.event(egui::Event::PointerGone);
    h.run();
    snapshot(&mut h, "detail_stage_bar_zoomed");
}

/// The wheel over the bar zooms the bar, and does not also scroll the window around it.
#[test]
fn the_wheel_over_an_actions_stage_bar_does_not_scroll_its_window() {
    let mut h = harness(select_fixture_action(
        "activity",
        "input_setup (cxx_compile)",
    ));
    // With its stages shown the window holds more than it has room for, and scrolls.
    h.get_by_label(STAGE_TOTALS_BAR).click();
    h.run();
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
    let mut labels = retrace::detail::STAGE_CHIP
        .iter()
        .enumerate()
        .map(|(si, chip)| {
            if si == retrace::detail::STAGE_FETCH_IDX {
                fetch_names[0].clone()
            } else {
                format!("\u{25a0} {chip}")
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
        h.get_by_role_and_label(egui::accesskit::Role::Button, "Next step")
            .click();
        h.run();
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
        h.get_by_role_and_label(egui::accesskit::Role::Button, label)
            .click();
        h.run();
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
    h.get_by_label("Cascade…").click();
    h.run();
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
    h.get_by_label("Marginal saving").click();
    h.run();
    assert_eq!(h.state().cascade.steps, original);
    assert_eq!(h.state().cascade.prefix, 3);
    let y: Vec<_> = by_saving
        .iter()
        .map(|step| h.get_by_label(&step.index.to_string()).rect().center().y)
        .collect();
    assert!(y.windows(2).all(|pair| pair[0] < pair[1]));
    h.get_by_label("2").click();
    h.run();
    assert_eq!(h.state().cascade.prefix, 2);
    h.get_by_label("Apply first 2 removal(s) in experiment order");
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
        let name = h.get_by_label(retrace::detail::STAGE_LABEL[stage]).rect();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Longest actions")
        .click();
    h.run();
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
        "your commands of the last 7 days, on every machine \u{00b7} type to narrow the list, \
         Enter to search everyone's commands",
    );
    assert!(
        h.query_by_label("Search everyone's commands").is_none()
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
    h.get_by_label("your commands that have this text \u{00b7} Enter searches everyone's commands");
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    h.get_by_label("1 of everyone's commands of the last 7 days");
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
        "nothing found in everyone's commands of the last 7 days: a person is found by login \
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
    h.get_by_label("your commands that have this text \u{00b7} Enter opens it");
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
    h.get_by_label("your commands that have this text \u{00b7} Enter searches everyone's commands");
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    assert!(
        h.state().req.is_none(),
        "Enter searched everyone's commands, and opened nothing"
    );
    h.get_by_label("1 of everyone's commands of the last 7 days");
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
            "1 of everyone's commands of the last 7 days; \"pat example\" was read as Pat \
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Help")
        .click();
    h.run();
    h.get_by_label("Getting started");
    assert!(h.query_by_label("Stage glossary").is_none());
    assert!(
        h.query_by_label("Parts of the window, and keys ?")
            .is_none()
    );
    h.get_by_label("About retrace").click();
    h.run();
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
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "retrace-demo-checkout-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        let logs = root.join("buck-out/v2/log");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(root.join(".buckconfig"), b"").unwrap();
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
        }
    }

    /// Writes an empty log for `command`, as a command run after the listing was read would.
    fn run_later(&self, command: &str, uuid: &str) {
        let name = format!("20261120-110000_{command}_{uuid}_events.pb.zst");
        std::fs::write(self.logs.join(name), b"").unwrap();
    }
}

impl Drop for DemoCheckout {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.root).ok();
    }
}

/// What opens the file dialog is called, on the start page and in the popup over a command.
const FILE_DIALOG: &str = "Log or trace file\u{2026}";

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
    let latest = h.get_by_role_and_label(Role::Button, "Latest command");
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
    h.get_by_role_and_label(Role::Button, "Command by its ID")
        .click();
    settle(&mut h);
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
    h.get_by_role_and_label(Role::Button, "New to retrace?")
        .click();
    settle(&mut h);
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

/// An event log picked in the dialog that the Open menu puts up is opened as a log.
#[test]
fn a_log_picked_from_the_open_menus_dialog_opens_as_a_log() {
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
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "retrace-empty-checkout-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    ));
    std::fs::create_dir_all(root.join("buck-out/v2/log")).unwrap();
    std::fs::write(root.join(".buckconfig"), b"").unwrap();
    let mut h = empty_window_harness(root.clone(), None);
    settle(&mut h);
    let latest = h.get_by_role_and_label(egui::accesskit::Role::Button, "Latest command");
    assert!(latest.accesskit_node().is_disabled());
    assert_eq!(latest.value().as_deref(), Some("none listed yet"));
    drop(h);

    // Outside a checkout no command will be listed, however long the window is open.
    std::fs::remove_file(root.join(".buckconfig")).unwrap();
    let mut h = empty_window_harness(root.clone(), None);
    settle(&mut h);
    let latest = h.get_by_role_and_label(egui::accesskit::Role::Button, "Latest command");
    assert!(latest.accesskit_node().is_disabled());
    assert_eq!(
        latest.value().as_deref(),
        Some("no Buck checkout here to list the commands of")
    );
    drop(h);
    std::fs::remove_dir_all(&root).ok();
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

/// Picked from the Open menu's dialog, such a file gets the same sentence, in the window that
/// says why an Open did not happen.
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
        h.get_by_role_and_label(Role::Button, "Latest command")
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
        h.query_by_label_contains("your commands of the last 7 days")
            .is_some()
    });
    assert_eq!(tile_says(&h), local);

    // The press comes in the next frame, where the newest command is the record's. It is
    // one event, so that it takes one frame: a pointer's press is three.
    h.get_by_role_and_label(Role::Button, "Latest command")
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
    "Latest command",
    "Command by its ID",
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

    let whole = "Getting started: how to open a command and read the window";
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
    h.get_by_label("commands run in this checkout");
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Refresh")
        .click();
    settle(&mut h);
    // an empty file has no header to read, so it keeps the name its file gives it
    h.get_by_label_contains("audit, ");

    checkout.run_later("query", "2c3d4e5f-6071-4829-93a4-b5c6d7e8f901");
    settle(&mut h);
    assert!(h.query_by_label_contains("query, ").is_none());
    h.get_by_label(DEMO_BUILD).click();
    settle(&mut h);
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Open")
        .click();
    settle(&mut h);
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
    h.get_by_label("no listed command matches");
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Open")
        .click();
    settle(&mut h);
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
        "The newest command, 9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94, ran no actions",
    );
    h.get_by_label(DEMO_TEST);
    snapshot(&mut h, "empty_window_nothing_to_show");
}

/// Outside a checkout there are no commands to list. The window says what to do instead, and the
/// box still opens a Command ID.
#[test]
fn outside_a_checkout_the_empty_window_says_what_to_do_instead() {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nowhere = std::env::temp_dir().join(format!(
        "retrace-no-checkout-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    ));
    std::fs::create_dir_all(&nowhere).unwrap();
    let mut h = empty_window_harness(nowhere.clone(), None);
    settle(&mut h);
    h.get_by_label_contains("no Buck checkout here");
    assert!(
        h.query_by_label("commands run in this checkout").is_none(),
        "there is no checkout, and no commands to say anything of"
    );

    let id = "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83";
    let input = h.get_by_role(egui::accesskit::Role::TextInput);
    input.focus();
    input.type_text(id);
    settle(&mut h);
    h.key_press(egui::Key::Enter);
    settle(&mut h);
    std::fs::remove_dir_all(&nowhere).unwrap();
    assert!(matches!(
        h.state_mut().req.take(),
        Some(gui::open::Request::Ingest(retrace::ingest::Source::TraceId(typed), _)) if typed == id
    ));
}

/// A harness over a build that came from `checkout`, with the command list open over it, as
/// Open → Commands… leaves it.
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Open")
        .click();
    h.run();
    h.get_by_label("Commands\u{2026}").click();
    settle(&mut h);
    assert!(
        h.state().open.chooser.is_some(),
        "the Commands item of the Open menu should open the list"
    );
    // the popup the menu opened goes by this machine's clock, and a picture needs a fixed one
    h.state_mut().open.chooser = Some(gui::open::Chooser::at_utc(demo_now()));
    settle(&mut h);
    h
}

/// Open → Commands… lists the checkout's commands in a popup over the build on screen. Choosing
/// one asks for it and closes the popup.
#[test]
fn the_open_menu_lists_this_checkouts_commands_over_the_build_on_screen() {
    let checkout = DemoCheckout::new();
    let mut h = commands_popup_harness(&checkout);
    h.get_by_label(DEMO_TEST);
    snapshot(&mut h, "commands_window");
    snapshot_in_light(&mut h, "commands_window_light");

    h.get_by_label(DEMO_BUILD).click();
    settle(&mut h);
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
    // a dialog opened from the Open menu, still up: its sender is alive and has sent nothing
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
    h.get_by_role_and_label(Role::Button, "Filter Command")
        .click();
    settle(&mut h);
    h.get_by_label("build (1)");
    h.get_by_label("test (1)").click();
    settle(&mut h);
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

    h.get_by_label("build (1)").click();
    settle(&mut h);
    assert!(h.query_by_label(DEMO_BUILD).is_none());
    h.get_by_label("the filters on the headings leave out all 2 commands");
    h.get_by_role_and_label(Role::Button, "Timestamp");
    h.get_by_role_and_label(Role::Button, "Filter Command: 2 left out");

    h.get_by_role_and_label(Role::Button, "Show all").click();
    settle(&mut h);
    h.get_by_label(DEMO_BUILD);
    h.get_by_label(DEMO_TEST);
    h.get_by_role_and_label(Role::Button, "Filter Command");

    h.get_by_label("build (1)").click();
    h.get_by_label("test (1)").click();
    settle(&mut h);
    h.get_by_role_and_label(Role::Button, "Clear filters")
        .click();
    settle(&mut h);
    h.get_by_label(DEMO_BUILD);
    h.get_by_label(DEMO_TEST);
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
    app.gstate = gui::GState::Absent;
    let mut h = harness(app);
    h.get_by_role_and_label(Role::Button, "Critical path")
        .click();
    h.run();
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
    h.get_by_role_and_label(Role::Button, "Weight").click();
    h.run();
    let [light, middling, heavy] = tops(&h);
    assert!(
        heavy < middling && middling < light,
        "a click on Weight puts the heaviest step first"
    );
    h.get_by_role_and_label(Role::Button, "Weight").click();
    h.run();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Size")
        .click();
    settle(&mut h);
    assert!(
        build_is_first(&h),
        "the command with the largest log should be first"
    );
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Size")
        .click();
    settle(&mut h);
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
        by_menu.get_by_label("View").click();
        by_menu.run();
        by_menu.get_by_label(&view_item(act)).click();
        by_menu.run();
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
        by_menu.get_by_label("View").click();
        by_menu.run();
        by_menu.get_by_label(&view_item(act)).click();
        by_menu.run();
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
    h.get_by_label("View").click();
    h.run();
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
    h.get_by_label("View").click();
    h.run();
    for act in ViewAct::ALL {
        assert!(offered(&h, act), "{act:?}");
    }

    // No critical path: nothing to outline.
    let mut app = with_all();
    app.cp_set = None;
    let mut h = harness(app);
    h.run();
    h.get_by_label("View").click();
    h.run();
    for act in ViewAct::ALL {
        assert_eq!(offered(&h, act), act != outline, "{act:?}");
    }

    // No match of a Find: none to step to.
    let mut app = with_all();
    app.match_list.clear();
    let mut h = harness(app);
    h.run();
    h.get_by_label("View").click();
    h.run();
    for act in ViewAct::ALL {
        assert_eq!(offered(&h, act), !steps.contains(&act), "{act:?}");
    }

    // No action was selected before: none to go back to.
    let mut app = with_all();
    app.hist.clear();
    let mut h = harness(app);
    h.run();
    h.get_by_label("View").click();
    h.run();
    for act in ViewAct::ALL {
        assert_eq!(offered(&h, act), act != back, "{act:?}");
    }

    // A command with no actions has no timeline, but its popups can still be closed.
    let mut h = command_only_harness(false);
    h.run();
    h.get_by_label("View").click();
    h.run();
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
    h.get_by_label("View").click();
    h.run();
    assert_eq!(ticked(&h), Some(egui::accesskit::Toggled::False));
    h.get_by_label(&item).click();
    h.run();
    assert!(h.state().cp_on, "the item turns the outline on");
    h.get_by_label("View").click();
    h.run();
    assert_eq!(ticked(&h), Some(egui::accesskit::Toggled::True));
    h.get_by_label(&item).click();
    h.run();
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
    h.get_by_label("View").click();
    h.run();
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
    h.get_by_label("View").click();
    h.run();
    // Opened under the menu: a popup drawn inside the window lies over the menu bar.
    h.state_mut().panels.cp = true;
    h.run();
    h.get_by_label(&view_item(gui::keys::ViewAct::CloseEveryPopup))
        .click();
    h.run();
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
    h.get_by_label(&format!("About {about}")).click();
    settle(h);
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

    h.get_by_label("something else").click();
    h.run();
    assert!(
        h.query_by_label(SAYS).is_none(),
        "a press elsewhere takes it away"
    );
    press_the_i(&mut h, "the path cost", SAYS);
    h.get_by_label("About the path cost").click();
    h.run();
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
    h.get_by_label("About the stage totals").click();
    h.run();
    // nearly all of this action's bar is its counter remainder
    h.get_by_label("Stage totals \u{2014} show stages").click();
    h.run();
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
        "A search finds the commands anyone ran in the last week",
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
    dir: PathBuf,
    file: PathBuf,
}

impl SettingsFile {
    /// A settings file that holds `text`, or none yet.
    fn new(text: Option<&str>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "retrace-settings-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.toml");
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

impl Drop for SettingsFile {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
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
    h.get_by_label("View").click();
    h.run();
    h.get_by_label(gui::prefs_ui::ITEM).click();
    h.run();
    h
}

fn is_ticked(h: &egui_kittest::Harness<'_, gui::Ready>, label: &str) -> bool {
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
    h.get_by_label(FOR_COLOR_VISION).click();
    h.run();
    assert!(is_offered(&h, "Save"));
    assert!(
        settings_put_in_use().is_empty(),
        "nothing is in use before a save"
    );
    h.get_by_label("Save").click();
    h.run();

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
    h.get_by_label("Save").click();
    h.run();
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
    h.get_by_label("Built-in").click();
    h.run();
    h.get_by_label("Save").click();
    h.run();
    h.get_by_label(FOR_COLOR_VISION).click();
    h.run();
    h.get_by_label("Save").click();
    h.run();
    assert_eq!(
        settings.text(),
        "[colors]\nscheme = \"color-vision-deficiency\" # mine\n[appearance]\n\
         row_height = 20.0\n"
    );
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
    h.get_by_label("Save").click();
    h.run();
    assert_eq!(settings.text(), "[cache]\nmax_gb = 5.0\n");
    assert_eq!(settings_put_in_use()[0].cache.max_gb, Some(5.0));
    assert_eq!(h.state().row_h, 30.0);
    assert!(!h.state().native_popups);
    h.get_by_label("Save writes to the settings file.");

    // popups, which the file says the other way round
    h.get_by_label(POPUPS_INSIDE).click();
    h.run();
    h.get_by_label("Save").click();
    h.run();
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
    h.get_by_label("Save").click();
    h.run();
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
    h.get_by_label("Save").click();
    h.run();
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
    h.get_by_label(LANE_GUTTER).click();
    h.run();
    // the window lies over the menu bar here, so the menu is opened as a screen reader
    // opens it
    h.get_by_label("View").click_accesskit();
    h.run();
    h.get_by_label(gui::prefs_ui::ITEM).click();
    h.run();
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
    assert_eq!(settings.text(), text);
    assert!(settings_put_in_use().is_empty());
}

/// A limit typed as "-0" is 0, which is no limit: it is written as 0 and shown as 0.
#[test]
fn a_limit_of_minus_zero_is_saved_as_zero() {
    let settings = SettingsFile::new(Some("[cache]\nmax_gb = 5\n"));
    let mut h = preferences_over(ready_over("chain"), &settings);
    type_in_place(&mut h, "Limit", "-0");
    h.get_by_label("Save").click();
    h.run();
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
    h.get_by_label("Undo changes").click();
    h.run();
    assert!(is_ticked(&h, LANE_GUTTER));
    assert_eq!(h.get_by_label("Row height").value().as_deref(), Some("11"));
    assert!(!is_offered(&h, "Save"));
    assert!(!settings.file.exists());

    h.get_by_label(LANE_GUTTER).click();
    h.run();
    h.get_by_label("Save").click();
    h.run();
    h.get_by_label("Saved, and in use from now on.");
    h.get_by_label(LANE_GUTTER).click();
    h.run();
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
    h.remove_cursor();
    h.run();
    snapshot(&mut h, "preferences_file_with_an_error");
}

/// A settings file that cannot be read at all is said to be that, and not to have an error.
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

/// A settings file that is read-only is left as it is, and the window says why.
#[test]
fn a_read_only_settings_file_is_left_alone_and_the_window_says_why() {
    let text = "[cache]\nmax_gb = 5\n";
    let settings = SettingsFile::new(Some(text));
    let mut read_only = std::fs::metadata(&settings.file).unwrap().permissions();
    read_only.set_readonly(true);
    std::fs::set_permissions(&settings.file, read_only).unwrap();
    let mut h = preferences_over(ready_over("chain"), &settings);
    type_in_place(&mut h, "Limit", "6");
    h.get_by_label("Save").click();
    h.run();
    h.get_by_label(&format!(
        "The settings file could not be written: {}: it is read-only.",
        settings.file.display()
    ));
    assert_eq!(settings.text(), text);
    assert!(settings_put_in_use().is_empty());
    assert!(
        is_offered(&h, "Save"),
        "what was asked is still there to save"
    );
}

/// A file that the change cannot safely be made to is left as it is, and the window says what
/// to set by hand.
#[test]
fn a_save_that_cannot_be_made_says_what_to_set_by_hand() {
    let text = "appearance = { row_height = 12.0 }\n";
    let settings = SettingsFile::new(Some(text));
    let mut h = preferences_over(ready_over("chain"), &settings);
    assert_eq!(h.get_by_label("Row height").value().as_deref(), Some("12"));
    type_in_place(&mut h, "Row height", "20");
    h.get_by_label("Save").click();
    h.run();
    h.get_by_label(
        "The settings file is written in a way that cannot be changed safely from here, so it \
         is left as it is. To make the change, edit it by hand:\nIt already sets row_height of \
         appearance, where this window cannot reach it. Change it there to 20.0.",
    );
    // all of it is in view, though it is longer than the window was made for
    let said = h.get_by_label_contains("To make the change").rect();
    let window = h
        .get_by_role_and_label(egui::accesskit::Role::Window, gui::prefs_ui::TITLE)
        .rect();
    assert!(
        window.contains_rect(said),
        "{said:?} is not all in {window:?}"
    );
    assert_eq!(settings.text(), text);
    assert!(settings_put_in_use().is_empty());
    assert_eq!(
        h.state().row_h,
        11.0,
        "the window keeps the row height it has"
    );
    assert!(
        is_offered(&h, "Save"),
        "what was asked is still there to save"
    );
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
    h.get_by_label("View").click();
    settle(&mut h);
    h.get_by_label(gui::prefs_ui::ITEM).click();
    settle(&mut h);
    assert!(gui::prefs_ui::is_open(&h.ctx));
    h.get_by_label(FOR_COLOR_VISION).click();
    settle(&mut h);
    h.get_by_label("Save").click();
    settle(&mut h);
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
}

const CACHED_BUILD: &str = "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83";
const CACHED_TEST: &str = "9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94";
const CACHED_OLD: &str = "3d4e5f60-7182-493a-a4b5-c6d7e8f9012a";

impl DemoCache {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "retrace-demo-cache-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = Self { dir };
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

    /// A command of `bytes` bytes in all, last written `age` seconds before [`demo_now`].
    fn command(&self, id: &str, args: Option<&[&str]>, bytes: usize, age: u64) {
        let header = match args {
            Some(args) => {
                // none of the arguments needs escaping
                let argv: Vec<String> = args.iter().map(|arg| format!("\"{arg}\"")).collect();
                format!(
                    "[\n{{\"args\":{{\"argv\":[{}],\"run\":\"{id}\"}},\"name\":\"run_start\"}},\n",
                    argv.join(",")
                )
            }
            None => "not a trace\n".to_owned(),
        };
        let trace = format!("{header}{}", " ".repeat(bytes / 2 - header.len()));
        for (name, contents) in [
            ("-trace.json", trace.into_bytes()),
            ("-graph.json", vec![b' '; bytes / 2 - 64]),
            ("-ingest-cache.json", vec![b' '; 64]),
            ("-ingest.lock", Vec::new()),
        ] {
            let path = self.dir.join(format!("{id}{name}"));
            std::fs::write(&path, contents).unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(demo_now() - Duration::from_secs(age))
                .unwrap();
        }
    }

    fn has(&self, id: &str) -> bool {
        self.dir.join(format!("{id}-trace.json")).exists()
    }
}

impl Drop for DemoCache {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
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
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Open")
        .click();
    h.run();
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

    h.get_by_label(&format!("Remove {CACHED_OLD}")).click();
    settle(&mut h);
    assert!(!cache.has(CACHED_OLD), "the command's files should be gone");
    assert!(cache.has(CACHED_BUILD) && cache.has(CACHED_TEST));
    h.get_by_label("3.2 MiB in 2 commands");
    h.get_by_label_contains("9.0 MiB");

    // Another retrace can take a command out of the cache while the popup still lists it.
    for file in [
        "-trace.json",
        "-graph.json",
        "-ingest-cache.json",
        "-ingest.lock",
    ] {
        std::fs::remove_file(cache.dir.join(format!("{CACHED_TEST}{file}"))).unwrap();
    }
    h.get_by_label(&format!("Remove {CACHED_TEST}")).click();
    settle(&mut h);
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
    h.get_by_label(&format!("Open {CACHED_TEST}")).click();
    h.run();
    let trace = cache.dir.join(format!("{CACHED_TEST}-trace.json"));
    assert!(
        matches!(&h.state().open.req, Some(gui::open::Request::Trace(path)) if *path == trace),
        "Open should ask for the trace the cache holds, with nothing converted or fetched"
    );
    assert!(
        h.state().open.cache.is_some(),
        "the popup should stay open: the next command is looked at from it"
    );

    // A command the cache has no trace of is opened by its Command ID.
    h.state_mut().open.req = None;
    std::fs::remove_file(cache.dir.join(format!("{CACHED_OLD}-trace.json"))).unwrap();
    h.get_by_label(&format!("Open {CACHED_OLD}")).click();
    h.run();
    assert!(
        matches!(
            &h.state().open.req,
            Some(gui::open::Request::Ingest(retrace::ingest::Source::TraceId(id), _))
                if id == CACHED_OLD
        ),
        "with no trace in the cache the command is opened by its Command ID"
    );
}

/// The command the window shows is one of the cache's when it was opened by its Command ID. It
/// is not opened over itself.
#[test]
fn the_local_cache_popup_does_not_open_the_command_on_screen_over_itself() {
    let cache = DemoCache::new();
    let mut app = ready();
    let on_screen = cache.dir.join(format!("{CACHED_BUILD}-trace.json"));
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

    h.get_by_label("Remove all\u{2026}").click();
    h.run();
    assert!(
        cache.has(CACHED_TEST) && cache.has(CACHED_OLD),
        "Remove all should ask before it removes anything"
    );
    h.get_by_label_contains("Remove all 2 commands that are not in use");
    h.get_by_label("Remove them").click();
    settle(&mut h);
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

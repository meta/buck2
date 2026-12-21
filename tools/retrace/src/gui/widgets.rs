/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Popup machinery and the shared table widgets.

use std::cmp::Ordering;
use std::collections::HashMap;

use egui_extras::Column;
use egui_extras::TableBuilder;

use super::colors;
use super::looks;
use crate::analyses::Columns;
use crate::analyses::fmt_bytes_f;
use crate::config;
use crate::detail::DataMoved;
use crate::humanize;
use crate::types::F_FAILED;
use crate::types::Trace;

/// A failed action, everywhere one is named or drawn.
pub fn fail_color() -> egui::Color32 {
    config::ui_color(config::UI_FAILURE)
}

/// How tall a tile is: its name, and two lines under it.
const TILE_HEIGHT: f32 = 68.0;

/// What a tile is painted in: its fill, the ink of its name, and the ink of the lines under
/// it. The fill is the same at rest, under the pointer and pressed, so that both inks stay
/// readable on it; the outline is what changes.
fn tile_colors(visuals: &egui::Visuals) -> (egui::Color32, egui::Color32, egui::Color32) {
    (
        visuals.extreme_bg_color,
        visuals.strong_text_color(),
        visuals.text_color(),
    )
}

/// A large button for one of the things a page offers to begin with: its `name`, and under it
/// up to two lines that say what it does or what it would open: what is cut off there is said
/// in full to whoever rests the pointer on it. It is `width` wide. A screen
/// reader, and a test, know it by its name, and have what it says as its value.
pub fn tile(
    ui: &mut egui::Ui,
    name: &str,
    says: &str,
    enabled: bool,
    width: f32,
) -> egui::Response {
    // Allocated in `ui` itself, and not in a scope of its own: in a row that wraps, a scope
    // would wrap inside itself, and push the row past the edge of the window.
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, TILE_HEIGHT), sense);
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, name);
        info.current_text_value = Some(says.to_owned());
        info
    });
    let mut cut = false;
    if ui.is_rect_visible(rect) {
        let visuals = ui.visuals();
        let (fill, name_ink, says_ink) = tile_colors(visuals);
        let look = ui.style().interact(&response);
        // a button at rest has no outline, and a tile is told from the page by one
        let outline = if enabled && look.bg_stroke.width > 0.0 {
            look.bg_stroke
        } else {
            visuals.widgets.noninteractive.bg_stroke
        };
        let mut painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        if !enabled {
            painter.multiply_opacity(visuals.disabled_alpha());
        }
        painter.rect(
            rect,
            look.corner_radius,
            fill,
            outline,
            egui::StrokeKind::Inside,
        );
        let inside = rect.shrink2(egui::vec2(12.0, 9.0));
        painter.text(
            inside.left_top(),
            egui::Align2::LEFT_TOP,
            name,
            egui::FontId::proportional(14.0),
            name_ink,
        );
        let mut job = egui::text::LayoutJob::simple(
            says.to_owned(),
            egui::FontId::proportional(11.5),
            says_ink,
            inside.width(),
        );
        // what does not fit in two lines ends in an ellipsis
        job.wrap.max_rows = 2;
        let galley = painter.layout_job(job);
        cut = galley.elided;
        painter.galley(inside.left_top() + egui::vec2(0.0, 20.0), galley, says_ink);
    }
    // the words that were cut off are there for whoever rests the pointer on the tile
    let response = if cut {
        response.on_hover_text(says)
    } else {
        response
    };
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

/// A chip: a few words on a ground of their own, `fill`, in black or white, whichever is
/// read more easily on it.
pub fn chip(text: impl Into<String>, fill: egui::Color32) -> egui::RichText {
    egui::RichText::new(text)
        .background_color(fill)
        .color(config::black_or_white_on(fill))
        .size(10.0)
}

/// How wide the box of an [`info`] is before its words wrap, in points. In a window with less
/// room than this, the box is as wide as the window.
const INFO_WIDTH: f32 = 420.0;

/// An "i" in a circle, to set after a label: a press shows `says`, what the label means, in a
/// box that stays up until a press elsewhere. A screen reader, and a test, know it as "About"
/// and then `about`. It is for what a reader needs once. Words that show only while the
/// pointer rests on a label are found by chance, and get in the way of whoever knows them.
///
/// `about` is also what tells it from the other parts of `ui`: no two in one `ui` are about the
/// same thing.
pub fn info(ui: &mut egui::Ui, about: &str, says: &str) -> egui::Response {
    let side = ui.text_style_height(&egui::TextStyle::Body);
    let size = egui::Vec2::splat(side);
    let (_, space) = ui.allocate_space(size);
    let rect = ui.layout().align_size_within_rect(size, space);
    // Known by what it is about, and not by how many parts `ui` draws before it: its box
    // stays open while those come and go.
    let id = ui.id().with(("info", about));
    let response = ui.interact(space, id, egui::Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, format!("About {about}"))
    });
    if ui.is_rect_visible(rect) {
        // fainter than the label it follows, until the pointer is on it
        let ink = if response.hovered() || response.has_focus() {
            ui.visuals().strong_text_color()
        } else {
            ui.visuals().weak_text_color()
        };
        let painter = ui.painter();
        painter.circle_stroke(rect.center(), side / 2.0 - 1.5, egui::Stroke::new(1.0, ink));
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "i",
            egui::FontId::proportional(side * 0.62),
            ink,
        );
    }
    // A press in another window of the program's is not seen here. This window loses the
    // focus by it.
    let lost_focus = |event: &egui::Event| matches!(event, egui::Event::WindowFocused(false));
    if ui.input(|i| i.events.iter().any(lost_focus)) {
        egui::Popup::close_id(ui.ctx(), egui::Popup::default_response_id(&response));
    }
    egui::Popup::menu(&response)
        // a menu's own layout stretches the words of a wrapped line to both edges
        .layout(egui::Layout::top_down(egui::Align::Min))
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            // the box is the words and a margin around them
            let margin = egui::Frame::popup(ui.style()).total_margin().sum().x;
            let room = ui.ctx().content_rect().width() - margin;
            ui.set_max_width(INFO_WIDTH.min(room));
            ui.label(says);
        });
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// How far apart the lines of hatching are, in points.
const HATCH_STEP: f32 = 4.0;

/// Diagonal hatching over a rect that is filled with `fill`, in a stroke that is easy to
/// tell on that color, and nowhere outside the rect. Callers supply an explicit legend:
/// the counter view marks missing measurements; the observed-activity view
/// marks a canceled state with recorded boundaries (not unmeasured time).
pub fn hatch(p: &egui::Painter, r: egui::Rect, fill: egui::Color32) {
    let stroke = egui::Stroke::new(1.0, colors::hatch_on(fill));
    // A line has a width and soft edges, and its ends are on the edges of `r`: what of it
    // would fall outside `r` is not drawn.
    let p = p.with_clip_rect(r);
    // A slanted line that runs between the middles of the pixels is drawn at half its
    // strength over twice its width. The first line is moved by less than a pixel to where
    // it runs through them: there its x and its y add up to a whole number of pixels. The
    // lines are 4 points apart, to the nearest whole number of pixels, so that each of them
    // runs so and the gaps between them are equal at any zoom.
    let pixels = p.pixels_per_point();
    let step = (HATCH_STEP * pixels).round().max(1.0) / pixels;
    let first = r.left() - r.height();
    let first = first - ((first + r.bottom()) * pixels).rem_euclid(1.0) / pixels;
    let lines = ((r.right() - first) / step).ceil().max(0.0) as usize;
    for line in 0..lines {
        let x = first + line as f32 * step;
        let a = egui::pos2(x.max(r.left()), r.bottom() - (r.left() - x).max(0.0));
        let b = egui::pos2(
            (x + r.height()).min(r.right()),
            r.top() + (x + r.height() - r.right()).max(0.0),
        );
        if a.x < b.x {
            p.line_segment([a, b], stroke);
        }
    }
}

/// One analysis/detail popup. Native mode (the default) renders it as a
/// real OS window — draggable anywhere, own title bar — via an immediate
/// viewport; View ▸ "Popups inside main window" keeps the embedded
/// egui::Window behavior (which is also what the snapshot tests render).
/// `open` goes false when the user closes it either way.
pub fn popup(
    ctx: &egui::Context,
    native: bool,
    key: &str,
    title: &str,
    open: &mut bool,
    size: [f32; 2],
    add: impl FnOnce(&mut egui::Ui),
) {
    if !*open {
        return;
    }
    // A native popup opens on the desktop Space, which a full-screen main
    // window cannot see (macOS Spaces isolate full-screen apps) — fall
    // back to embedded popups there so they are never silently invisible.
    let (root_rect, root_fullscreen) = ctx.input(|i| {
        let v = i.viewport();
        (v.inner_rect, v.fullscreen.unwrap_or(false))
    });
    // A window that a program can drive draws its popups inside itself too: the program is
    // told of what is inside the window, and of nothing else. Once no program can, they are
    // windows of their own again.
    let driven = super::driver::can_be_driven(ctx);
    let native = native && !root_fullscreen && !driven;
    let gen_id = egui::Id::new(("popup_gen", key));
    let generation: u64 = ctx.data(|d| d.get_temp(gen_id).unwrap_or(0));
    let placed_id = egui::Id::new(("popup_placed", key, generation));
    if native {
        let mut add = Some(add);
        let vid = egui::ViewportId::from_hash_of(("popup", key, generation));
        let mut builder = egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size(size)
            .with_window_level(egui::WindowLevel::AlwaysOnTop);
        // Place the window once. `ViewportBuilder::patch` re-sends the
        // position whenever it differs from the last one, and the cascade
        // origin follows the main window — so a builder position supplied
        // every frame drags every popup back into a pile the moment the
        // main window moves or its top-left edge is dragged.
        if !ctx.data(|d| d.get_temp::<bool>(placed_id).unwrap_or(false)) {
            builder = builder.with_position(cascade_pos(ctx, key, root_rect));
            ctx.data_mut(|d| d.insert_temp(placed_id, true));
        }
        // palette behavior: popups float above the main window while the
        // app is active; the shell demotes them when the app deactivates.
        ctx.data_mut(|dd| {
            dd.get_temp_mut_or_default::<Vec<egui::ViewportId>>(egui::Id::new("open_popups"))
                .push(vid);
        });
        ctx.show_viewport_immediate(vid, builder, |ui, _class| {
            if ui.ctx().input(|i| i.viewport().focused.unwrap_or(false)) {
                ui.ctx().data_mut(|dd| {
                    dd.insert_temp(egui::Id::new("popup_focused"), true);
                });
            }
            egui::CentralPanel::default().show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if let Some(add) = add.take() {
                            add(ui);
                        }
                    });
            });
            let ctx = ui.ctx();
            if ctx.input(|i| i.viewport().close_requested()) {
                *open = false;
                // The user destroyed this OS window (red X): the next
                // open gets a FRESH viewport id so a new window is
                // genuinely created (resurrecting a destroyed viewport
                // under the same id is unreliable).
                ctx.data_mut(|d| d.insert_temp(gen_id, generation + 1));
            }
            if !ctx.egui_wants_keyboard_input()
                && ctx.input(|i| super::keys::ViewAct::CloseEveryPopup.is_pressed(i))
            {
                ask_close_all(ctx);
            }
        });
    } else {
        // No native viewport exists for this key now, so the next native
        // open is creating a window rather than updating one and has to
        // place it again. Both the fullscreen fallback above and the View
        // menu land here without touching the generation.
        ctx.data_mut(|d| d.remove::<bool>(placed_id));
        let window = egui::Window::new(title)
            .id(egui::Id::new(("popup", key)))
            .open(open)
            .default_width(size[0])
            .vscroll(true);
        // The popups a program opens are for someone to look at: each first appears clear of
        // the menu bar and of the one before it, as the native ones do.
        let window = if driven {
            let whole = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::ZERO);
            window.default_pos(cascade_pos(ctx, key, Some(whole)))
        } else {
            window
        };
        // Keep the detail lanes, overview footer, CP controls, a help
        // page's first screen, the button that starts a run, the one
        // that saves the preferences and the cascade's rows visible on
        // first open in embedded/fullscreen mode as in native mode.
        let window = if matches!(
            key,
            "detail"
                | "Build overview"
                | "Critical path (dependency graph)"
                | "Help"
                | super::rerun_ui::TITLE
                | super::prefs_ui::TITLE
                | super::cascade::TITLE
        ) {
            window.default_height(size[1])
        } else {
            window
        };
        window.show(ctx, |ui| add(ui));
    }
}

/// Where a native popup parks a ⇧Esc: that window owns OS keyboard focus
/// while it is in front, so the root viewport never sees the press.
fn close_all_req_id() -> egui::Id {
    egui::Id::new("close_all_popups")
}

/// Asks for every popup to be closed: the window does it the next time it is drawn.
pub fn ask_close_all(ctx: &egui::Context) {
    ctx.data_mut(|d| d.insert_temp(close_all_req_id(), true));
}

/// Takes the pending "close every popup" request, if one was raised.
pub fn take_close_all(ctx: &egui::Context) -> bool {
    ctx.data_mut(|d| d.remove_temp::<bool>(close_all_req_id()))
        .unwrap_or(false)
}

/// Where popup `key`'s window first appears: a cascade near the main
/// window's origin, in the order the popups were first opened. Slots wrap
/// well before the offset could push a window off a laptop screen.
fn cascade_pos(ctx: &egui::Context, key: &str, root_rect: Option<egui::Rect>) -> egui::Pos2 {
    const SLOTS: u32 = 10;
    const STEP: f32 = 26.0;
    let slot_id = egui::Id::new(("popup_slot", key));
    let slot = ctx.data_mut(|d| match d.get_temp::<u32>(slot_id) {
        Some(s) => s,
        None => {
            let next_id = egui::Id::new("popup_slot_next");
            let s: u32 = d.get_temp(next_id).unwrap_or(0);
            d.insert_temp(next_id, (s + 1) % SLOTS);
            d.insert_temp(slot_id, s);
            s
        }
    }) as f32;
    root_rect
        .map(|r| r.left_top() + egui::vec2(80.0 + slot * STEP, 80.0 + slot * STEP))
        .unwrap_or(egui::pos2(120.0, 120.0))
}

/// Raise (or queue focus for) the native window of popup `key`: opening
/// something already open must bring the buried window back above the
/// main one.
pub fn popup_raise(ctx: &egui::Context, key: &str) {
    let gen_id = egui::Id::new(("popup_gen", key));
    let generation: u64 = ctx.data(|d| d.get_temp(gen_id).unwrap_or(0));
    ctx.send_viewport_cmd_to(
        egui::ViewportId::from_hash_of(("popup", key, generation)),
        egui::ViewportCommand::Focus,
    );
}

/// Where a right-click context menu is pinned, and the pass it was
/// opened on.
///
/// The pass number is what keeps the menu on screen. egui gives an
/// `Area` id it has not seen before one sizing pass, drawn invisible
/// with `interactable` false; `Areas::layer_id_at` skips a layer that is
/// not interactable, so on that pass the click that opened the menu
/// reads as a click on whatever is behind it and
/// `Response::clicked_elsewhere` is true no matter where the pointer is.
/// Dismissing on that answer closes the menu on the frame it opened.
///
/// The stamp is taken in the constructor because there is no other way
/// to make one of these: a caller cannot open a menu and forget it.
#[derive(Clone, Copy, Debug)]
pub struct MenuAt {
    pub at: egui::Pos2,
    pass: u64,
}

impl MenuAt {
    pub fn open(ctx: &egui::Context, at: egui::Pos2) -> Self {
        Self {
            at,
            pass: ctx.cumulative_pass_nr(),
        }
    }
}

/// A context menu pinned where the pointer opened it, above everything
/// else. Returns what `add` returned, and whether the user clicked
/// outside the menu — which callers combine with their own reasons to
/// close before clearing the menu's state.
pub fn ctx_menu<R>(
    ctx: &egui::Context,
    id: &str,
    menu: MenuAt,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> (R, bool) {
    let area = egui::Area::new(egui::Id::new(id))
        .fixed_pos(menu.at)
        .order(egui::Order::Foreground)
        .show(ctx, add);
    let dismissed = ctx.cumulative_pass_nr() > menu.pass && area.response.clicked_elsewhere();
    (area.inner, dismissed)
}

/// A generic sortable table: display strings plus the raw values to
/// sort on, so "10 minutes" orders after "625 s" the way a reader
/// expects.
pub struct Tbl {
    pub cols: Columns,
    pub rows: Vec<TRow>,
}

pub struct TRow {
    pub cells: Vec<String>,
    pub keys: Vec<f64>,
    pub act: Option<usize>,
    pub hover: Option<String>,
}

/// Indices of `rows` in display order by one column, given each row's
/// displayed text and numeric key in it. A column that has no numeric key
/// is `NaN` in every row and sorts by its displayed text; a key that is
/// `NaN` in only some rows has no place in that column's numeric order,
/// so it sorts to the end. Keeping those two cases apart is what makes
/// the comparison transitive: mixing them would let `a < b`, `b < c` and
/// `c < a` all hold at once, which `sort_by` treats as a caller bug.
pub(super) fn order_by<T>(
    rows: &[T],
    desc: bool,
    text: impl Fn(&T) -> &str,
    key: impl Fn(&T) -> f64,
) -> Vec<usize> {
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by(|&a, &b| {
        let (ra, rb) = (&rows[a], &rows[b]);
        let (ka, kb) = (key(ra), key(rb));
        let o = match (ka.is_nan(), kb.is_nan()) {
            (false, false) => ka.total_cmp(&kb),
            (true, true) => text(ra).cmp(text(rb)),
            // Not reversed: unrankable rows stay at the end in both directions.
            (true, false) => return Ordering::Greater,
            (false, true) => return Ordering::Less,
        };
        if desc { o.reverse() } else { o }
    });
    order
}

/// Row indices in display order.
fn row_order(rows: &[TRow], (col, desc): (u8, bool)) -> Vec<usize> {
    order_by(
        rows,
        desc,
        |r| r.cells.get(col as usize).map_or("", String::as_str),
        |r| r.keys.get(col as usize).copied().unwrap_or(f64::NAN),
    )
}

pub fn draw_tbl(
    ui: &mut egui::Ui,
    id: &str,
    t: &Tbl,
    sort: (u8, bool),
    nav: &mut Option<usize>,
) -> Option<(u8, bool)> {
    let (col, desc) = sort;
    let order = row_order(&t.rows, sort);
    let mut new_sort = None;
    egui::Grid::new(id)
        .num_columns(t.cols.len())
        .striped(true)
        .show(ui, |ui| {
            for (i, (name, w, _)) in t.cols.iter().enumerate() {
                let arrow = if i as u8 == col {
                    if desc { " \u{25be}" } else { " \u{25b4}" }
                } else {
                    ""
                };
                let mut label = name.to_string();
                if let Some(c) = label.get_mut(0..1) {
                    c.make_ascii_uppercase();
                }
                ui.scope(|ui| {
                    ui.set_min_width(*w as f32 * 0.85);
                    if ui
                        .add(
                            egui::Label::new(
                                egui::RichText::new(format!("{label}{arrow}")).strong(),
                            )
                            .sense(egui::Sense::click()),
                        )
                        .on_hover_text("click to sort")
                        .clicked()
                    {
                        new_sort = Some(if i as u8 == col {
                            (col, !desc)
                        } else {
                            (i as u8, true)
                        });
                    }
                });
            }
            ui.end_row();
            for pos in order {
                let r = &t.rows[pos];
                let mut clicked = false;
                for (i, cell) in r.cells.iter().enumerate() {
                    let align = t.cols.get(i).map(|c| c.2).unwrap_or('w');
                    let text = egui::RichText::new(cell).monospace().size(11.0);
                    let resp = if align == 'w' {
                        ui.add(egui::Label::new(text).wrap().sense(egui::Sense::click()))
                    } else {
                        ui.add(egui::Label::new(text).extend().sense(egui::Sense::click()))
                    };
                    let resp = match (&r.hover, i) {
                        (Some(h), 0) => resp.on_hover_text(h),
                        _ => resp,
                    };
                    clicked |= resp.clicked();
                }
                if clicked {
                    if let Some(a) = r.act {
                        *nav = Some(a);
                    }
                }
                ui.end_row();
            }
        });
    new_sort
}

/// One sortable action list, shared by every panel that shows a list of
/// actions (critical path, longest, failed). Cells render
/// human-readably; sorting always uses the underlying raw value.
/// Optional [`act_table`] extras: per-panel columns and interactions.
#[derive(Default)]
pub struct ActTableOpts<'a> {
    /// Absolute origin for recorded Start values; defaults to the trace origin.
    pub origin_us: Option<i64>,
    /// adds a sortable "Execution" column (execute-stage time)
    pub exec_us: Option<&'a HashMap<usize, i64>>,
    /// adds a sortable "Savings" column (\u{2026} while computing)
    pub savings_us: Option<&'a HashMap<usize, i64>>,
    /// adds sortable "Inputs" and "Outputs" columns: the data each action moved
    pub data: Option<&'a HashMap<usize, DataMoved>>,
    /// replaces the Duration column's value and sort key, so a simulated
    /// path's rows cannot disagree with the totals drawn around them
    pub dur_us: Option<&'a HashMap<usize, i64>>,
    /// receives `(act, pos)` when a row is right-clicked
    pub sec: Option<&'a mut Option<(usize, egui::Pos2)>>,
    /// highlights this action regardless of the current display order
    pub selected: Option<usize>,
    /// one-shot request to reveal this action inside the enclosing scroller
    pub reveal: Option<usize>,
    /// Total table height, including fixed headings. The body owns its only
    /// scroller and renders visible rows; callers must not wrap this in one.
    pub max_height: Option<f32>,
}

struct ActionCell {
    label: egui::Label,
    hover: Option<String>,
}

impl ActionCell {
    fn show(self, ui: &mut egui::Ui, selected: Option<bool>) -> egui::Response {
        let label = selected.map(|_| self.label.text().to_owned());
        let mut response = ui.add(self.label.sense(egui::Sense::click()));
        if let (Some(label), Some(selected)) = (label, selected) {
            response.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::WidgetType::SelectableLabel,
                    response.enabled(),
                    selected,
                    label.clone(),
                )
            });
        }
        if let Some(hover) = self.hover {
            response = response.on_hover_text(hover);
        }
        response
    }
}

fn selected_action_row(items: &[usize], order: &[usize], selected: Option<usize>) -> Option<usize> {
    order
        .iter()
        .position(|&pos| Some(items[pos]) == selected)
        .map(|row| row + 1) // the column headings occupy row zero
}

fn recorded_action_start(ts: i64, trace_origin: i64, command_origin: i64) -> i64 {
    (i128::from(ts) + i128::from(trace_origin) - i128::from(command_origin))
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

pub fn act_table(
    ui: &mut egui::Ui,
    tr: &Trace,
    items: &[usize],
    id: &str,
    sort: (u8, bool),
    nav: &mut Option<usize>,
    opts: ActTableOpts<'_>,
) -> Option<(u8, bool)> {
    let ActTableOpts {
        origin_us,
        exec_us,
        savings_us,
        data,
        dur_us,
        mut sec,
        selected,
        reveal,
        max_height,
    } = opts;
    let dur_of = |i: usize| {
        dur_us
            .and_then(|m| m.get(&i).copied())
            .unwrap_or(tr.acts[i].dur)
    };
    let (col, desc) = sort;
    let mut headers: Vec<&str> = vec![
        "#",
        if dur_us.is_some() {
            "Recorded start"
        } else {
            "Start"
        },
        "Duration",
    ];
    let exec_col = exec_us.map(|_| {
        headers.push("Execution");
        headers.len() as u8 - 1
    });
    let savings_col = savings_us.map(|_| {
        headers.push("Savings");
        headers.len() as u8 - 1
    });
    let data_cols = data.map(|_| {
        headers.push("Inputs");
        headers.push("Outputs");
        (headers.len() as u8 - 2, headers.len() as u8 - 1)
    });
    headers.push("Action");
    let action_col = headers.len() as u8 - 1;
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by(|&a, &b| {
        let (ia, ib) = (items[a], items[b]);
        let by_map = |m: &HashMap<usize, i64>| {
            let e = |i: usize| m.get(&i).copied().unwrap_or(-1);
            e(ia).cmp(&e(ib))
        };
        let o = if col == 1 {
            tr.acts[ia].ts.cmp(&tr.acts[ib].ts)
        } else if col == 2 {
            dur_of(ia).cmp(&dur_of(ib))
        } else if exec_col == Some(col)
            && let Some(m) = exec_us
        {
            by_map(m)
        } else if savings_col == Some(col)
            && let Some(m) = savings_us
        {
            by_map(m)
        } else if let Some((inputs, outputs)) = data_cols
            && (col == inputs || col == outputs)
            && let Some(m) = data
        {
            let size = |i: usize| {
                let d = m.get(&i).copied().unwrap_or_default();
                if col == inputs { d.inputs } else { d.outputs }.unwrap_or(-1.0)
            };
            size(ia).total_cmp(&size(ib))
        } else if col == action_col {
            tr.names[tr.acts[ia].name as usize].cmp(&tr.names[tr.acts[ib].name as usize])
        } else {
            a.cmp(&b) // "#" = the order the analysis produced
        };
        if desc { o.reverse() } else { o }
    });

    let mut new_sort = None;
    let mut draw_header = |ui: &mut egui::Ui, i: usize| {
        let arrow = if i as u8 == col {
            if desc { " \u{25be}" } else { " \u{25b4}" }
        } else {
            ""
        };
        if ui
            .add(
                egui::Label::new(egui::RichText::new(format!("{}{arrow}", headers[i])).strong())
                    .sense(egui::Sense::click()),
            )
            .on_hover_text("click to sort")
            .clicked()
        {
            new_sort = Some(if i as u8 == col {
                (col, !desc)
            } else {
                (i as u8, i as u8 != action_col)
            });
        }
    };
    // a failed action's name is in the failure color, as an ink on what its row is filled with
    let failure = [
        looks::Row::Plain,
        looks::Row::UnderPointer,
        looks::Row::Selected,
    ]
    .map(|row| (row, row.failure(ui)));
    // Both table layouts use exactly the same cell values, accessibility,
    // hover explanations and action identity. Only their geometry differs.
    let cells = |pos: usize, clipped: bool, row: looks::Row| {
        let idx = items[pos];
        let a = tr.acts[idx];
        let label =
            |text: String| egui::Label::new(egui::RichText::new(text).monospace().size(11.0));
        let start = recorded_action_start(a.ts, tr.t0_abs, origin_us.unwrap_or(tr.t0_abs));
        let dur = dur_of(idx);
        let mut cells = vec![
            ActionCell {
                label: label(format!("{}", pos + 1)),
                hover: None,
            },
            ActionCell {
                label: label(format!("+{}", humanize::dur(start as f64))),
                hover: Some(format!(
                    "Recorded +{:.3}s from the selected command's origin; not a simulated start",
                    start as f64 / 1e6
                )),
            },
            ActionCell {
                label: label(humanize::dur(dur as f64)),
                hover: Some(if dur == a.dur {
                    format!("{:.3}s exactly", a.dur as f64 / 1e6)
                } else {
                    format!(
                        "simulated {:.3}s \u{2014} measured {:.3}s",
                        dur as f64 / 1e6,
                        a.dur as f64 / 1e6
                    )
                }),
            },
        ];
        if let Some(m) = exec_us {
            cells.push(ActionCell {
                label: label(match m.get(&idx) {
                    Some(&us) => humanize::dur(us as f64),
                    None => "\u{2014}".to_owned(),
                }),
                hover: Some("Recorded execution-stage counter; the difference from Duration is not necessarily a measured wait.".into()),
            });
        }
        if let Some(m) = savings_us {
            cells.push(ActionCell {
                label: label(match m.get(&idx) {
                    Some(&us) => humanize::dur(us as f64),
                    None => "\u{2026}".to_owned(),
                }),
                hover: Some(
                    "dependency-model reduction if this step ALONE were free (cp-replay); \
                     \u{2026} = still computing. These are independent \
                     leave-one-out replays against the same baseline \u{2014} they \
                     do not add."
                        .into(),
                ),
            });
        }
        if let Some(m) = data {
            let d = m.get(&idx).copied().unwrap_or_default();
            let size = |b: Option<f64>| b.map_or_else(|| "\u{2014}".to_owned(), fmt_bytes_f);
            cells.push(ActionCell {
                label: label(size(d.inputs)),
                hover: Some(d.inputs_note()),
            });
            cells.push(ActionCell {
                label: label(size(d.outputs)),
                hover: Some(d.outputs_note()),
            });
        }
        let name = &tr.names[a.name as usize];
        let mut text = egui::RichText::new(name).monospace().size(11.0);
        if a.flags & F_FAILED != 0
            && let Some((_, failure)) = failure.iter().find(|(filled, _)| *filled == row)
        {
            text = text.color(*failure);
        }
        cells.push(ActionCell {
            label: if clipped {
                egui::Label::new(text).truncate()
            } else {
                egui::Label::new(text).wrap()
            },
            hover: clipped.then(|| name.to_owned()),
        });
        cells
    };
    let mut accept_click = |idx, response: egui::Response| {
        if response.secondary_clicked() {
            if let Some(out) = sec.as_mut()
                && let Some(pos) = response.interact_pointer_pos()
            {
                **out = Some((idx, pos));
            }
        } else if response.clicked() {
            *nav = Some(idx);
        }
    };

    if let Some(max_height) = max_height {
        let header_height = ui.text_style_height(&egui::TextStyle::Body);
        let row_height = ui.fonts_mut(|fonts| fonts.row_height(&egui::FontId::monospace(11.0)));
        let body_height = (max_height - header_height - ui.spacing().item_spacing.y).max(0.0);
        let under_pointer = looks::RowUnderPointer::of(ui, egui::Id::new((id, "bounded")));
        let mut table = TableBuilder::new(ui)
            .id_salt((id, "bounded"))
            .striped(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .sense(egui::Sense::click())
            .min_scrolled_height(0.0)
            .max_scroll_height(body_height)
            .auto_shrink([false, true]);
        for _ in 0..headers.len() - 1 {
            table = table.column(Column::auto().at_least(58.0));
        }
        table = table.column(Column::remainder().clip(true));
        if let Some(row) = order.iter().position(|&pos| reveal == Some(items[pos])) {
            table = table.scroll_to_row(row, Some(egui::Align::Center));
        }
        table
            .header(header_height, |mut row| {
                for i in 0..headers.len() {
                    row.col(|ui| draw_header(ui, i));
                }
            })
            .body(|body| {
                body.rows(row_height, order.len(), |mut row| {
                    let pos = order[row.index()];
                    let idx = items[pos];
                    let is_selected = selected == Some(idx);
                    row.set_selected(is_selected);
                    let filled = looks::Row::of(is_selected, under_pointer.is(row.index()));
                    for cell in cells(pos, true, filled) {
                        row.col(|ui| {
                            if is_selected {
                                ui.visuals_mut().override_text_color =
                                    Some(ui.visuals().selection.stroke.color);
                            }
                            let response = cell.show(ui, selected.map(|_| is_selected));
                            accept_click(idx, response);
                        });
                    }
                    under_pointer.drew(row.index(), &row.response());
                    accept_click(idx, row.response());
                });
            });
        return new_sort;
    }

    let selected_row = selected_action_row(items, &order, selected);
    let virtualized = order.len() > 1000;
    let row_height = ui.spacing().interact_size.y;
    let mut draw = |ui: &mut egui::Ui, range: std::ops::Range<usize>| {
        egui::Grid::new(id)
            .num_columns(headers.len())
            .with_row_color(move |row, style| {
                if Some(row + range.start) == selected_row {
                    Some(style.visuals.selection.bg_fill)
                } else if row % 2 == 1 {
                    Some(style.visuals.faint_bg_color)
                } else {
                    None
                }
            })
            .min_col_width(58.0)
            .min_row_height(if virtualized { row_height } else { 0.0 })
            .show(ui, |ui| {
                if range.start == 0 {
                    for i in 0..headers.len() {
                        draw_header(ui, i);
                    }
                    ui.end_row();
                }
                for row in range.start.max(1)..range.end {
                    let pos = order[row - 1];
                    let idx = items[pos];
                    let is_selected = selected == Some(idx);
                    let previous_color = ui.visuals().override_text_color;
                    if is_selected {
                        ui.visuals_mut().override_text_color =
                            Some(ui.visuals().selection.stroke.color);
                    }
                    let mut response: Option<egui::Response> = None;
                    // a grid fills no row for the pointer
                    let filled = looks::Row::of(is_selected, false);
                    for cell in cells(pos, virtualized, filled) {
                        let cell = cell.show(ui, selected.map(|_| is_selected));
                        response = Some(match response {
                            Some(previous) => previous.union(cell),
                            None => cell,
                        });
                    }
                    if let Some(response) = response {
                        if reveal == Some(idx) {
                            ui.scroll_to_rect(response.rect, Some(egui::Align::Center));
                        }
                        accept_click(idx, response);
                    }
                    if is_selected {
                        ui.visuals_mut().override_text_color = previous_color;
                    }
                    ui.end_row();
                }
            });
    };
    if virtualized {
        let mut scroll = egui::ScrollArea::vertical().id_salt((id, "virtual_rows"));
        if let Some(row) = selected_action_row(items, &order, reveal) {
            scroll = scroll
                .vertical_scroll_offset(row as f32 * (row_height + ui.spacing().item_spacing.y));
        }
        scroll.show_rows(ui, row_height, order.len() + 1, |ui, range| draw(ui, range));
    } else {
        draw(ui, 0..order.len() + 1);
    }
    new_sort
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window of its own is made by [`popup`], which gives every one of them the same
    /// title bar, the same place among the others and the same way to close.
    #[test]
    fn a_window_of_its_own_is_made_by_popup() {
        /// How a window is made, or a box that lies over the window as one does.
        const MAKES_A_WINDOW: [&str; 5] = [
            "Window::new(",
            "show_viewport_immediate(",
            "show_viewport_deferred(",
            "Area::new(",
            "Modal::new(",
        ];
        /// Every place in the window's code that makes one: the file, how, how many times,
        /// and what it is. In this file that is `popup` and the one menu; anywhere else it
        /// is something that is no window to keep.
        const KNOWN: &[(&str, &str, usize, &str)] = &[
            (
                "gui.rs",
                "Area::new(",
                2,
                "The box that Find types into, which lies over the timeline while it is used, \
                 and the message that goes away by itself. Neither has a title bar or a place \
                 among the windows.",
            ),
            (
                "gui/driver.rs",
                "Area::new(",
                2,
                "The strip that says a program can drive the window, and a note that a program \
                 leaves. Both lie over whatever the window shows, popups included, and neither \
                 is a window: the strip stays where it is, and a press takes a note away.",
            ),
            (
                "gui/open.rs",
                "Window::new(",
                1,
                "The notice that a failed Open leaves over the command on screen. It is no \
                 window to keep: it has one thing to say, and a button that takes it away.",
            ),
            (
                "gui/widgets.rs",
                "Window::new(",
                1,
                "`popup`, for a window that is drawn inside the main window.",
            ),
            (
                "gui/widgets.rs",
                "show_viewport_immediate(",
                1,
                "`popup`, for a window of its own.",
            ),
            (
                "gui/widgets.rs",
                "Area::new(",
                1,
                "`ctx_menu`, the menu that a right click opens where the pointer is.",
            ),
        ];
        // no file is left out: this one is counted too
        let mut found: Vec<(&str, &str, usize)> = MAKES_A_WINDOW
            .iter()
            .flat_map(|made| {
                crate::gui::scanned::written_outside("", made)
                    .into_iter()
                    .map(|(file, times)| (file, *made, times))
            })
            .collect();
        found.sort();
        let mut known: Vec<(&str, &str, usize)> = KNOWN
            .iter()
            .map(|(file, made, times, _)| (*file, *made, *times))
            .collect();
        known.sort();
        assert_eq!(
            found, known,
            "The window's code makes a window of its own here, or a box over the window, or \
             no longer does. A window is made with `widgets::popup`, so that every window has \
             the same title bar, opens clear of the others and closes with them. What is not \
             such a window is listed in `KNOWN`, with what it is."
        );
        assert!(
            KNOWN.iter().all(|(_, _, _, what)| !what.is_empty()),
            "each known place says what it is"
        );
    }

    #[test]
    fn a_tiles_text_is_readable_on_it_in_both_themes() {
        for visuals in [egui::Visuals::dark(), egui::Visuals::light()] {
            let (fill, name, says) = tile_colors(&visuals);
            assert!(
                config::contrast(name, fill) >= 7.0,
                "the name on a tile, dark mode {}",
                visuals.dark_mode
            );
            assert!(
                config::contrast(says, fill) >= 4.5,
                "the lines under the name, dark mode {}: {}",
                visuals.dark_mode,
                config::contrast(says, fill)
            );
        }
    }

    /// Draws three tiles, each 200 wide, in a row that wraps, in a window 500 wide. Returns
    /// where each tile is and whether it takes a press.
    fn three_tiles(enabled: bool) -> Vec<(egui::Rect, bool)> {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(500.0, 400.0));
        let input = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let mut tiles = Vec::new();
        let mut out = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for name in ["one", "two", "three"] {
                        let tile = tile(ui, name, "what it does", enabled, 200.0);
                        tiles.push((tile.rect, tile.sense.senses_click()));
                    }
                });
            });
        });
        out.textures_delta.clear();
        tiles
    }

    #[test]
    fn tiles_in_a_row_that_wraps_stay_inside_the_window() {
        let tiles = three_tiles(true);
        let [(one, _), (two, _), (three, _)] = tiles[..] else {
            panic!("three tiles: {tiles:?}");
        };
        assert_eq!(one.top(), two.top(), "two fit side by side");
        assert!(three.top() >= one.bottom(), "the third starts a new row");
        assert_eq!(three.left(), one.left(), "at the left edge");
        assert!(
            tiles.iter().all(|(tile, _)| tile.right() <= 500.0),
            "{tiles:?}"
        );
    }

    #[test]
    fn a_tile_that_is_off_takes_no_press() {
        assert!(three_tiles(true).iter().all(|(_, pressed)| *pressed));
        assert!(three_tiles(false).iter().all(|(_, pressed)| !*pressed));
    }

    #[test]
    fn action_start_uses_the_command_origin_not_first_action() {
        assert_eq!(recorded_action_start(100, 1_000_100, 1_000_000), 200);
        assert_eq!(recorded_action_start(100, 1_000_100, 1_000_100), 100);
        assert_eq!(
            recorded_action_start(i64::MAX, i64::MAX, i64::MAX),
            i64::MAX
        );
    }

    #[test]
    fn action_selection_tracks_identity_in_sorted_display_order() {
        let items = [40, 20, 60];
        assert_eq!(selected_action_row(&items, &[0, 1, 2], Some(40)), Some(1));
        assert_eq!(selected_action_row(&items, &[2, 1, 0], Some(40)), Some(3));
        assert_eq!(selected_action_row(&items, &[2, 0, 1], Some(20)), Some(3));
        assert_eq!(selected_action_row(&items, &[0, 1, 2], Some(99)), None);
        assert_eq!(selected_action_row(&items, &[0, 1, 2], None), None);
    }

    fn row(cell: &str, key: f64) -> TRow {
        TRow {
            cells: vec![cell.to_owned()],
            keys: vec![key],
            act: None,
            hover: None,
        }
    }

    #[test]
    fn a_column_with_no_numeric_key_sorts_by_text() {
        let rows = vec![
            row("charlie", f64::NAN),
            row("alpha", f64::NAN),
            row("bravo", f64::NAN),
        ];
        assert_eq!(row_order(&rows, (0, false)), vec![1, 2, 0]);
        assert_eq!(row_order(&rows, (0, true)), vec![0, 2, 1]);
    }

    /// A ratio key computes to `NaN` on the one row with a zero
    /// denominator while its neighbours stay numeric. Comparing that row
    /// by text and the rest by value is not a total order, so the sort is
    /// entitled to panic or to return anything at all; the numeric rows
    /// have to keep their order and the unrankable one has to go to the
    /// end.
    #[test]
    fn one_nan_key_among_numbers_sorts_to_the_end() {
        let rows = vec![row("a", 3.0), row("b", f64::NAN), row("c", 1.0)];
        assert_eq!(row_order(&rows, (0, false)), vec![2, 0, 1]);
        assert_eq!(
            row_order(&rows, (0, true)),
            vec![0, 2, 1],
            "descending still puts the unknown last"
        );
    }

    #[test]
    fn a_row_too_short_for_the_column_is_unrankable() {
        let rows = vec![
            row("a", 2.0),
            TRow {
                cells: Vec::new(),
                keys: Vec::new(),
                act: None,
                hover: None,
            },
            row("c", 1.0),
        ];
        assert_eq!(row_order(&rows, (0, false)), vec![2, 0, 1]);
        assert_eq!(row_order(&rows, (0, true)), vec![0, 2, 1]);
    }
}

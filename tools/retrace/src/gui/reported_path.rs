/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The critical path buck2 computed during a build, for captures recorded without
//! `--log-action-graph`. There is no dependency graph to replay, but the path buck2 reported is
//! in the log, and its action steps open the same details as the timeline.

use egui_extras::Column;
use egui_extras::TableBuilder;

use super::Ready;
use super::looks;
use super::widgets;
use crate::command_profile::BuckCriticalPath;
use crate::command_profile::CriticalPathEntry;
use crate::humanize;

pub const TITLE: &str = "Critical path (reported by buck2)";

/// How wide the bar that shows a step's weight is at its widest.
const BAR: f32 = 80.0;

/// The columns of the table of steps, in the order they are drawn.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Col {
    /// The step's place on the path.
    #[default]
    Step,
    Start,
    Weight,
    CouldSave,
    Kind,
    What,
}

impl Col {
    const ALL: [Col; 6] = [
        Col::Step,
        Col::Start,
        Col::Weight,
        Col::CouldSave,
        Col::Kind,
        Col::What,
    ];

    fn title(self) -> &'static str {
        match self {
            Col::Step => "Step",
            Col::Start => "Start",
            Col::Weight => "Weight",
            Col::CouldSave => "Could save",
            Col::Kind => "Kind",
            Col::What => "What",
        }
    }

    /// What the column holds, for the hover of its heading.
    fn holds(self) -> &'static str {
        match self {
            Col::Step => "the step's place on the path",
            Col::Start => "the time the step started, on the command's clock",
            Col::Weight => "what buck2 counted the step for on the path",
            Col::CouldSave => "the most buck2 says could be saved on the step",
            Col::Kind => "what kind of step it is",
            Col::What => "the action, target or phase the step is",
        }
    }

    /// Numbers are set against the right edge of their column, so that they line up.
    fn right_aligned(self) -> bool {
        matches!(self, Col::Step | Col::Start | Col::Weight | Col::CouldSave)
    }

    /// The order a first click on the column's heading asks for: the latest or the largest
    /// first for a time, and from its start for anything else.
    fn descending_first(self) -> bool {
        matches!(self, Col::Start | Col::Weight | Col::CouldSave)
    }
}

#[derive(Default)]
pub struct State {
    /// Index into `rows` of the selected step.
    step: Option<usize>,
    show_all: bool,
    /// Built on first show: the entries, each with the action it names in this trace.
    rows: Option<Vec<Row>>,
    /// The column the table is in the order of, and whether that order is turned round. The
    /// path's own order to begin with.
    sort: (Col, bool),
    /// Brings the selected step into view on the next frame: a button chose it, and it may be
    /// anywhere in the table.
    reveal: bool,
}

struct Row {
    entry: CriticalPathEntry,
    act: Option<usize>,
}

fn reported(app: &Ready) -> Option<&BuckCriticalPath> {
    super::command_ui::profile_run(&app.tr.runs, app.run_id.as_deref())?
        .command_profile
        .as_ref()?
        .critical_path
        .as_ref()
}

/// Whether the capture holds a path buck2 reported.
pub fn available(app: &Ready) -> bool {
    reported(app).is_some_and(|path| !path.entries.is_empty())
}

/// The trace action an entry names: its recorded position, confirmed against the span id in the
/// action's own record so a stale or foreign link opens nothing rather than the wrong action.
fn linked_act(app: &Ready, by_seq: &[usize], entry: &CriticalPathEntry) -> Option<usize> {
    entry.acts.iter().find_map(|&seq| {
        let idx = *by_seq.get(seq as usize)?;
        let act = app.tr.acts.get(idx)?;
        let record = super::load_full(&app.tr, act.off, act.len)?;
        let span = record["args"]["span_id"].as_u64()?;
        entry.span_ids.contains(&span).then_some(idx)
    })
}

fn build_rows(app: &Ready) -> Vec<Row> {
    let Some(path) = reported(app) else {
        return Vec::new();
    };
    let mut by_seq = vec![usize::MAX; app.tr.acts.len()];
    for (idx, act) in app.tr.acts.iter().enumerate() {
        if let Some(slot) = by_seq.get_mut(act.seq as usize) {
            *slot = idx;
        }
    }
    path.entries
        .iter()
        .map(|entry| Row {
            entry: entry.clone(),
            act: linked_act(app, &by_seq, entry),
        })
        .collect()
}

/// Waiting gaps and reused keys carry no path weight; they are hidden unless asked for.
fn weightless(entry: &CriticalPathEntry) -> bool {
    entry.kind == "Waiting" || entry.reused == Some(true)
}

fn kind_name(kind: &str) -> &str {
    match kind {
        "ActionExecution" => "action",
        "TestListing" => "test listing",
        "TestExecution" => "test run",
        "GenericEntry" => "command",
        "ComputeCriticalPath" => "path computation",
        "EnsureTransitiveSetProjection" => "set",
        "Waiting" => "waiting",
        "Analysis" => "analysis",
        "Load" => "load",
        "Materialization" => "materialization",
        other => other,
    }
}

fn dur(us: i64) -> String {
    humanize::dur(us as f64)
}

/// What the table shows of one step.
struct Shown {
    /// Index into the rows of the step.
    index: usize,
    /// The text under each column, by [`Col`].
    cells: [String; Col::ALL.len()],
    /// What a column is put in order by where its text would order wrongly. `NaN` where the
    /// text orders well enough, and where the step has no number.
    keys: [f64; Col::ALL.len()],
}

impl Shown {
    /// What the table shows of the step at `index`, which is `entry`. `name` is the name of
    /// the action it opens, when it opens one.
    fn new(index: usize, entry: &CriticalPathEntry, name: Option<&str>) -> Self {
        let key = |us: Option<i64>| us.map_or(f64::NAN, |us| us as f64);
        let could_save = entry.potential_improvement_us.filter(|us| *us > 0);
        let what = name.unwrap_or(if entry.label.is_empty() {
            "(unnamed)"
        } else {
            &entry.label
        });
        let or_unknown = |us: Option<String>| us.unwrap_or_else(|| "?".to_owned());
        Self {
            index,
            cells: [
                (index + 1).to_string(),
                or_unknown(entry.start_offset_us.map(|us| format!("+{}", dur(us)))),
                or_unknown(entry.duration_us.map(dur)),
                could_save.map(dur).unwrap_or_default(),
                kind_name(&entry.kind).to_owned(),
                what.to_owned(),
            ],
            keys: [
                index as f64,
                key(entry.start_offset_us),
                key(entry.duration_us),
                key(could_save),
                f64::NAN,
                f64::NAN,
            ],
        }
    }
}

/// Where each of `steps` goes in the table: its indices, in the order of `column`, turned round
/// when `descending`. A step with no number in a column of numbers is last either way, and
/// steps that are equal in the column stay in the path's order.
fn in_order(steps: &[Shown], (column, descending): (Col, bool)) -> Vec<usize> {
    widgets::order_by(
        steps,
        descending,
        |step| step.cells[column as usize].as_str(),
        |step| step.keys[column as usize],
    )
}

/// The order a click on `column`'s heading asks for: the other way round when the table is
/// already in that column's order, and otherwise the column's own first order.
fn clicked(sort: (Col, bool), column: Col) -> (Col, bool) {
    if sort.0 == column {
        (column, !sort.1)
    } else {
        (column, column.descending_first())
    }
}

/// Draws the heading of `column`, a button that puts the table in the column's order.
fn heading(ui: &mut egui::Ui, column: Col, sort: &mut (Col, bool)) {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let layout = |text: String| {
        let color = ui.visuals().strong_text_color();
        ui.painter().layout_no_wrap(text, font.clone(), color)
    };
    let arrow = match *sort {
        (sorted, true) if sorted == column => " \u{25be}",
        (sorted, false) if sorted == column => " \u{25b4}",
        _ => "",
    };
    let title = layout(format!("{}{arrow}", column.title()));
    // room for the mark under every heading, so that a click on one moves no column
    let room = layout(format!("{} \u{25be}", column.title())).size();
    // The heading takes the room of its title, so that the column is no wider than what is in
    // it, and is clicked anywhere across the column.
    let cell = ui.max_rect();
    ui.allocate_exact_size(room, egui::Sense::hover());
    let id = ui.id().with(("reported-path-heading", column as usize));
    let response = ui.interact(cell, id, egui::Sense::click());
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, column.title()));
    let left = if column.right_aligned() {
        cell.right() - title.size().x
    } else {
        cell.left()
    };
    let at = egui::pos2(left, cell.center().y - title.size().y / 2.0);
    ui.painter()
        .galley(at, title, ui.visuals().strong_text_color());
    let pressed = response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(format!("{}; click to sort", column.holds()))
        .clicked();
    if pressed {
        *sort = clicked(*sort, column);
    }
}

/// Draws `text` in the table cell that `ui` is, against the cell's right edge. The cell takes
/// the room of the text, so that the column is no wider than the widest number in it.
fn number(ui: &mut egui::Ui, text: &str, color: egui::Color32) {
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let number = ui.painter().layout_no_wrap(text.to_owned(), font, color);
    let cell = ui.max_rect();
    let (room, response) = ui.allocate_exact_size(number.size(), egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, text));
    let at = egui::pos2(
        cell.right() - number.size().x,
        room.center().y - number.size().y / 2.0,
    );
    ui.painter().galley(at, number, color);
}

/// Shows the panel; returns an action to navigate to when a step that names one is chosen.
pub fn show(app: &mut Ready, ctx: &egui::Context) -> Option<usize> {
    if !app.panels.reported_cp {
        return None;
    }
    if app.reported_path.rows.is_none() {
        app.reported_path.rows = Some(build_rows(app));
    }
    let backend = reported(app).and_then(|p| p.backend.clone());
    let offer_rerun = super::rerun_ui::offered(app);
    let mut rerun = false;
    let mut open = true;
    let mut nav = None;
    let state = &mut app.reported_path;
    let names: Vec<Option<String>> = state
        .rows
        .as_ref()
        .map(|rows| {
            rows.iter()
                .map(|r| {
                    r.act
                        .map(|i| app.tr.names[app.tr.acts[i].name as usize].clone())
                })
                .collect()
        })
        .unwrap_or_default();
    widgets::popup(
        ctx,
        app.native_popups,
        TITLE,
        TITLE,
        &mut open,
        [980.0, 640.0],
        |ui| {
            let Some(rows) = state.rows.as_ref() else {
                return;
            };
            ui.heading("The critical path buck2 reported");
            ui.label(
                "This build was recorded without --log-action-graph, so Retrace has no \
                 dependency graph. buck2 computed this path during the build. Choose an action \
                 step to open it in the timeline. What-if replays, the cascade and rankings need \
                 the recorded graph.",
            );
            if offer_rerun && super::rerun_ui::offer_button(ui) {
                rerun = true;
            }
            let weight: i64 = rows.iter().filter_map(|r| r.entry.duration_us).sum();
            let linked = rows.iter().filter(|r| r.act.is_some()).count();
            ui.weak(format!(
                "{} steps · path weight {} · {} actions open in the timeline{}",
                humanize::count(rows.len() as u64),
                dur(weight),
                humanize::count(linked as u64),
                backend
                    .as_deref()
                    .map(|b| format!(" · computed by buck2's {b} backend"))
                    .unwrap_or_default(),
            ));
            ui.checkbox(
                &mut state.show_all,
                "Show waiting gaps and reused steps (no path weight)",
            );
            let visible: Vec<usize> = (0..rows.len())
                .filter(|&i| state.show_all || !weightless(&rows[i].entry))
                .collect();
            let mut chosen = None;
            // the buttons go along the path, whatever order the table is in
            ui.horizontal(|ui| {
                chosen = super::step_buttons(ui, &visible, state.step);
            });
            let stepped = chosen.is_some();
            ui.separator();
            let steps: Vec<Shown> = visible
                .iter()
                .map(|&i| Shown::new(i, &rows[i].entry, names[i].as_deref()))
                .collect();
            let order = in_order(&steps, state.sort);
            let max_weight = rows
                .iter()
                .filter_map(|r| r.entry.duration_us)
                .max()
                .unwrap_or(1)
                .max(1);
            let heading_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
            let row_height = ui.spacing().interact_size.y;
            let body_height =
                (ui.available_height() - heading_height - ui.spacing().item_spacing.y).max(0.0);
            // room between the columns: a number ends where the next column's begins
            ui.spacing_mut().item_spacing.x = 16.0;
            let under_pointer = looks::RowUnderPointer::of(ui, egui::Id::new("reported path"));
            let mut table = TableBuilder::new(ui)
                .id_salt("reported_path_rows")
                .striped(true)
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .sense(egui::Sense::click())
                .min_scrolled_height(0.0)
                .max_scroll_height(body_height)
                .auto_shrink([false, true])
                .column(Column::exact(BAR));
            for column in Col::ALL {
                table = table.column(if column == Col::What {
                    Column::remainder().clip(true)
                } else {
                    Column::auto()
                });
            }
            if std::mem::take(&mut state.reveal)
                && let Some(row) = order
                    .iter()
                    .position(|&step| Some(steps[step].index) == state.step)
            {
                table = table.scroll_to_row(row, Some(egui::Align::Center));
            }
            table
                .header(heading_height, |mut headings| {
                    // the bars have no heading: they draw the weights beside them
                    headings.col(|_| {});
                    for column in Col::ALL {
                        headings.col(|ui| heading(ui, column, &mut state.sort));
                    }
                })
                .body(|body| {
                    body.rows(row_height, order.len(), |mut line| {
                        let step = &steps[order[line.index()]];
                        let row = &rows[step.index];
                        let selected = state.step == Some(step.index);
                        line.set_selected(selected);
                        let fill = looks::Row::of(selected, under_pointer.is(line.index()));
                        line.col(|ui| {
                            let (bar, _) = ui.allocate_exact_size(
                                egui::vec2(BAR, row_height * 0.6),
                                egui::Sense::hover(),
                            );
                            let weight = row.entry.duration_us.unwrap_or(0);
                            let filled = BAR * weight as f32 / max_weight as f32;
                            // a selected row is filled with the color the bars have
                            let color = if selected {
                                ui.visuals().selection.stroke.color
                            } else {
                                ui.visuals().selection.bg_fill
                            };
                            ui.painter().rect_filled(
                                egui::Rect::from_min_size(
                                    bar.min,
                                    egui::vec2(filled.max(1.0), bar.height()),
                                ),
                                2.0,
                                color,
                            );
                        });
                        for column in Col::ALL {
                            line.col(|ui| {
                                let cell = &step.cells[column as usize];
                                // what is no action cannot be opened, and is an aside
                                let color = if row.act.is_none() {
                                    fill.aside(ui)
                                } else {
                                    fill.words(ui)
                                };
                                if column.right_aligned() {
                                    number(ui, cell, color);
                                    return;
                                }
                                let text = egui::RichText::new(cell).monospace().color(color);
                                // the row takes the clicks, not its text
                                let label = egui::Label::new(text).selectable(false);
                                if column == Col::What {
                                    ui.add(label.truncate());
                                } else {
                                    ui.add(label.extend());
                                }
                            });
                        }
                        under_pointer.drew(line.index(), &line.response());
                        let says = if row.act.is_some() {
                            "Open this action in the timeline"
                        } else if row.entry.kind == "ActionExecution" {
                            "This action's record is not in the trace"
                        } else {
                            "Not an action: nothing to open"
                        };
                        if line.response().on_hover_text(says).clicked() && row.act.is_some() {
                            chosen = Some(step.index);
                        }
                    });
                });
            if let Some(i) = chosen {
                state.step = Some(i);
                state.reveal = stepped;
                nav = rows[i].act;
            }
        },
    );
    app.panels.reported_cp = open;
    if rerun {
        super::rerun_ui::open(app, ctx);
    }
    nav
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: &str, reused: Option<bool>) -> CriticalPathEntry {
        CriticalPathEntry {
            kind: kind.to_owned(),
            reused,
            ..Default::default()
        }
    }

    #[test]
    fn waiting_and_reused_steps_are_weightless() {
        assert!(weightless(&entry("Waiting", None)));
        assert!(weightless(&entry(
            "EnsureTransitiveSetProjection",
            Some(true)
        )));
        assert!(!weightless(&entry("ActionExecution", None)));
        assert!(!weightless(&entry("TestExecution", Some(false))));
    }

    /// Steps of a path, each `(start, weight, what could be saved)` in seconds, with its name.
    fn steps(of: &[(Option<i64>, Option<i64>, Option<i64>, &str, &str)]) -> Vec<Shown> {
        of.iter()
            .enumerate()
            .map(|(index, (start, weight, could_save, kind, label))| {
                let entry = CriticalPathEntry {
                    kind: (*kind).to_owned(),
                    label: (*label).to_owned(),
                    start_offset_us: start.map(|s| s * 1_000_000),
                    duration_us: weight.map(|s| s * 1_000_000),
                    potential_improvement_us: could_save.map(|s| s * 1_000_000),
                    ..Default::default()
                };
                Shown::new(index, &entry, None)
            })
            .collect()
    }

    #[test]
    fn a_step_is_shown_by_its_place_its_times_its_kind_and_its_name() {
        for (drawn, column) in Col::ALL.into_iter().enumerate() {
            assert_eq!(
                column as usize, drawn,
                "a step's cells are kept by {column:?}'s number, and drawn in the order of `ALL`"
            );
        }
        let entry = CriticalPathEntry {
            kind: "ActionExecution".to_owned(),
            label: "lib (compile)".to_owned(),
            start_offset_us: Some(2_000_000),
            duration_us: Some(90_000_000),
            potential_improvement_us: Some(30_000_000),
            ..Default::default()
        };
        assert_eq!(
            Shown::new(4, &entry, None).cells,
            [
                "5",
                "+2.0 s",
                "1.5 minutes",
                "30 s",
                "action",
                "lib (compile)"
            ]
        );
        assert_eq!(
            Shown::new(4, &entry, Some("the action's own name")).cells[Col::What as usize],
            "the action's own name",
            "a step that opens an action is called what the timeline calls the action"
        );
        let bare = CriticalPathEntry {
            kind: "Waiting".to_owned(),
            potential_improvement_us: Some(0),
            ..Default::default()
        };
        assert_eq!(
            Shown::new(0, &bare, None).cells,
            ["1", "?", "?", "", "waiting", "(unnamed)"],
            "a time that was not recorded is a question, and nothing to save is left blank"
        );
    }

    #[test]
    fn a_heading_puts_the_steps_in_its_columns_order() {
        let steps = steps(&[
            (Some(0), Some(1), None, "GenericEntry", "start"),
            (Some(5), Some(35), Some(4), "Analysis", "analysis"),
            (None, None, None, "Waiting", "gap"),
            (Some(80), Some(50), Some(50), "ActionExecution", "link"),
            (Some(90), Some(35), Some(9), "ActionExecution", "archive"),
        ]);
        let places = |sort: (Col, bool)| -> Vec<usize> {
            in_order(&steps, sort)
                .into_iter()
                .map(|step| steps[step].index + 1)
                .collect()
        };
        let path = <(Col, bool)>::default();
        assert_eq!(
            places(path),
            [1, 2, 3, 4, 5],
            "the path's own order to begin with"
        );
        assert_eq!(places(clicked(path, Col::Step)), [5, 4, 3, 2, 1]);

        let heaviest_first = clicked(path, Col::Weight);
        assert_eq!(
            places(heaviest_first),
            [4, 2, 5, 1, 3],
            "the heaviest first; steps of one weight in the path's order; no weight, last"
        );
        assert_eq!(
            places(clicked(heaviest_first, Col::Weight)),
            [1, 2, 5, 4, 3],
            "a second click turns the order round, and a step with no weight is still last"
        );
        assert_eq!(places(clicked(path, Col::CouldSave)), [4, 5, 2, 1, 3]);
        assert_eq!(places(clicked(path, Col::Start)), [5, 4, 2, 1, 3]);
        assert_eq!(
            places(clicked(path, Col::Kind)),
            [4, 5, 2, 1, 3],
            "a column of words is in the order of its words"
        );
        assert_eq!(places(clicked(path, Col::What)), [2, 5, 3, 4, 1]);
    }
}

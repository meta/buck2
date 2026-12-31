/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! A window's end of being driven by a program. [`crate::drive`] has what a program can ask,
//! and the rules a driven window keeps.
//!
//! A [`Driver`] belongs to one egui context. It learns what is in the window from the
//! description egui makes of it for a screen reader, and it carries a request out by putting
//! presses, keys and text into the window's input a frame at a time, as a mouse and a keyboard
//! would.
//!
//! What acts outside the window stays a person's. The window is in a program's hands while it
//! carries out a request that acts on it, and for a moment after. Until then [`may`] says no
//! to whoever asks, and what the window hands the system to copy or to open is taken out of
//! what it hands over.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use egui::accesskit;
use egui::accesskit::Action;
use egui::accesskit::NodeId;
use egui::accesskit::Role;

use super::App;
use super::GState;
use super::Ready;
use super::State;
use super::colors;
use super::offscreen::Draws;
use super::open;
use crate::config;
use crate::drive;
use crate::drive::Outside;
use crate::drive::Press;
use crate::drive::Refused;
use crate::drive::Reply;
use crate::drive::Request;
use crate::drive::Target;
use crate::drive::shortened;
use crate::picture::Picture;

/// What a context keeps its driver under.
const KEY: &str = "the driver of this window";

/// How long a window stays in a program's hands after the program acted on it.
const HANDS_OFF: Duration = Duration::from_secs(2);

/// How many frames go by after a press, a key or text before the answer, so that the answer
/// has what it led to.
const SETTLE: u32 = 3;

/// How long the pointer rests on a part before a `hover` is answered, by the window's own
/// clock: long enough for the text that shows when it rests there.
const HOVER_REST: f64 = 0.75;

/// What a program has just opened fades in, over the time that the window's style gives to
/// such things, and a picture of something half there is of little use to a program. A
/// picture is drawn once this many of those times have gone by on the window's own clock.
const SHOT_SETTLES: f64 = 1.5;

/// The most passes in a row that the driver runs for one picture of a window that is not in
/// view. What has just come up takes a few to find its size, each asking for the next. A
/// window in view has had them by the time its picture is due.
const UNSEEN_PASSES: u32 = 5;

/// Why no picture is drawn of a window that was given nothing to draw one with.
const NO_RENDERER: &str =
    "this window cannot draw a picture of itself: it was given nothing to draw one with";

/// Why no picture is drawn of a window that has never been drawn, where the window system
/// does not say how large the window is.
const NO_SIZE_YET: &str =
    "the window has not been drawn yet, and how large it is is not known: ask again in a moment";

/// Why a request that was under way is given up on.
const TOO_LONG: &str = "it took too long: the window may have stopped drawing";

/// Why a request is given up on that waited, until its time was up, for the person at the
/// window to let go of a button of the mouse.
const HELD: &str = "the person at the window is holding a button of the mouse down, and a \
    program's presses and keys wait for that: ask again once it is up";

/// What a program is answered when the window did not answer in the time that it is given:
/// its thread is at something that takes long, or draws no frames.
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
const NO_ANSWER: &str = "the window did not answer in time: it is busy, or it is stopped";

/// How often the thread that listens looks whether the caller it waits with has hung up.
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
const LOOKS_FOR_CALLER: Duration = Duration::from_millis(100);

/// A pass of the driver's own over a window that is not in view.
struct Pass {
    output: egui::FullOutput,
    /// Whether the pass called for another at once, as a window does while something in it
    /// moves.
    moves: bool,
}

/// What passes of the driver's own put out for whoever runs the window, who never sees
/// those passes: all but what is drawn.
#[derive(Default)]
struct PutOut {
    platform: egui::PlatformOutput,
    asked: Vec<(egui::ViewportId, egui::ViewportCommand)>,
}

impl PutOut {
    /// Takes what a pass put out for whoever runs the window.
    fn take(&mut self, output: &mut egui::FullOutput) {
        self.platform
            .append(std::mem::take(&mut output.platform_output));
        for (viewport, asked) in std::mem::take(&mut output.viewport_output) {
            self.asked
                .extend(asked.commands.into_iter().map(|asked| (viewport, asked)));
        }
    }

    /// Hands it on, as a pass of their own would have.
    fn pass_on(self, ctx: &egui::Context) {
        ctx.output_mut(|out| out.append(self.platform));
        for (viewport, asked) in self.asked {
            ctx.send_viewport_cmd_to(viewport, asked);
        }
    }
}

/// How far the picture of the window that a program waits for has come.
enum Picturing {
    /// It is drawn from the pass that the window's own clock gets to this time in. The time
    /// is set as the request is first gone on with: only then is it known whether anything
    /// in the window moves.
    Waiting(Option<f64>),
    /// It is drawn from what the pass that is under way puts out, once that has ended.
    Due,
    /// It is drawn. Or it is not, and this is why.
    Drawn(Result<Drawn, String>),
}

/// A picture of the window as a pass drew it.
struct Drawn {
    picture: Picture,
    /// How large the window was in that pass, in points. A later pass may find the window
    /// another size.
    size: egui::Vec2,
}

impl Drawn {
    /// What `draws` makes of what the pass of `ctx` that has just ended put out.
    fn by(
        draws: &dyn Draws,
        ctx: &egui::Context,
        output: &egui::FullOutput,
    ) -> Result<Self, String> {
        let size = ctx.viewport_rect().size();
        let picture = draws.picture(ctx, output)?;
        Ok(Self { picture, size })
    }
}

/// How long the strip says what was refused.
const REFUSAL_SHOWN: Duration = Duration::from_secs(6);

/// How long the strip stays once "Stop it" was pressed, to say that no program can drive the
/// window any more.
const STRIP_STAYS: Duration = Duration::from_secs(5);

/// The most parts `look` answers with when it is not told how many.
const MAX_PARTS: usize = 200;

/// The most notes a window keeps. One more takes the oldest away.
const MAX_NOTES: usize = 8;

/// The most characters of a note.
const MAX_NOTE: usize = 300;

/// How wide a note is before its words wrap, in points.
const NOTE_WIDTH: f32 = 320.0;

/// How tall the strip is with its words on one line, in points: its height before it is drawn
/// for the first time.
const STRIP_HEIGHT: f32 = 26.0;

/// Farther than anything in a window is from its corner, in points.
const FAR: f64 = 1e6;

/// The button of the strip that takes a program's notes away.
pub const REMOVE_NOTES: &str = "Remove the program's notes";

/// Why a request is not carried out while the window is not drawn.
pub const UNSEEN: &str = "the window is covered by another window or minimized. It draws \
    nothing until it is in view, and this takes it to draw: ask the person to bring it to the \
    front";

/// Why a request was not carried out, once "Stop it" was pressed. It does not say who pressed
/// it: a program can press it too, and so take the window out of every program's hands.
const STOPPED: &str =
    "\u{201c}Stop it\u{201d} was pressed at the window: no program can drive it any more";

/// What a window lets a program ask of the command it shows. [`App`] and [`Ready`] are driven.
pub trait Driven {
    /// What the window has open.
    fn state(&self) -> serde_json::Value;
    /// Nothing is under way: no command is being opened and no worker is running.
    fn at_rest(&self) -> bool;
    /// Opens the log, the trace or the Command ID that `what` names. Says what is being
    /// opened, or why nothing is.
    fn open(&mut self, what: &str) -> Result<String, String>;
    /// Why the last open failed, once the window is at rest.
    fn open_failure(&self) -> Option<String>;
    /// Selects the action that `action` names and brings it into view. Says which it is, or
    /// why none is selected.
    fn select(&mut self, action: &str) -> Result<String, String>;
    /// Shows the stretch of the command between two times, in seconds from its start. Says
    /// what is in view, or why nothing changed.
    fn show(&mut self, from: f64, to: f64) -> Result<String, String>;
    /// Where the selected action is drawn on the timeline.
    fn selection(&self) -> Option<egui::Rect>;
    /// Says `said` where the window says what it has just done.
    fn say(&mut self, said: String);
    /// Draws a frame of the window into `ui`, the root of a pass: all that a frame of its
    /// own draws there, the strip that says a program can drive it and the program's notes
    /// included.
    fn draw(&mut self, ui: &mut egui::Ui);
}

/// What a program asked, and where the answer goes.
struct Asked {
    request: Request,
    reply: mpsc::Sender<Reply>,
    /// When whoever asked stops waiting. A request that has not been carried out by then is
    /// not carried out: a press must not happen long after it was asked for.
    expires: Instant,
    /// Set once whoever asked has left before that: see [`Driver::submit_for`].
    left: Arc<AtomicBool>,
}

impl Asked {
    /// Whether nobody waits for the answer any more at `now`: the time that whoever asked
    /// gave it is up, or they have left. Such a request goes no further.
    fn given_up(&self, now: Instant) -> bool {
        now >= self.expires || self.left.load(Ordering::SeqCst)
    }
}

/// Waits for the window's `answer` with the caller who asked, for `patience` at most.
/// `None` once that caller has `left`: nobody reads the answer then.
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn heard(
    answer: &mpsc::Receiver<Reply>,
    patience: Duration,
    left: impl Fn() -> bool,
) -> Option<Reply> {
    let until = Instant::now() + patience;
    loop {
        let wait = until
            .saturating_duration_since(Instant::now())
            .min(LOOKS_FOR_CALLER);
        match answer.recv_timeout(wait) {
            Ok(reply) => return Some(reply),
            // the window gave the request up without an answer
            Err(mpsc::RecvTimeoutError::Disconnected) => return Some(Reply::failed(NO_ANSWER)),
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= until => {
                return Some(Reply::failed(NO_ANSWER));
            }
            Err(mpsc::RecvTimeoutError::Timeout) if left() => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Events for one frame's input.
#[derive(Default)]
struct Batch {
    events: Vec<egui::Event>,
    /// The modifier keys that are held while the events are read.
    modifiers: Option<egui::Modifiers>,
}

impl Batch {
    fn of(events: impl IntoIterator<Item = egui::Event>) -> Self {
        Self {
            events: events.into_iter().collect(),
            modifiers: None,
        }
    }

    /// The part `node` is asked to do `action`, as a screen reader asks it.
    fn asking(node: NodeId, action: Action) -> Self {
        Self::of([egui::Event::AccessKitActionRequest(
            accesskit::ActionRequest {
                action,
                target_tree: accesskit::TreeId::ROOT,
                target_node: node,
                data: None,
            },
        )])
    }

    /// The part `node` is asked to hold the number `value`, as a screen reader asks it.
    fn setting(node: NodeId, value: f64) -> Self {
        Self::of([egui::Event::AccessKitActionRequest(
            accesskit::ActionRequest {
                action: Action::SetValue,
                target_tree: accesskit::TreeId::ROOT,
                target_node: node,
                data: Some(accesskit::ActionData::NumericValue(value)),
            },
        )])
    }

    /// `key` pressed and let go, with `modifiers` held.
    fn key(modifiers: egui::Modifiers, key: egui::Key) -> Self {
        let event = |pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        };
        Self {
            events: vec![event(true), event(false)],
            modifiers: Some(modifiers),
        }
    }
}

/// What a request is aimed at.
enum Aim {
    Part(Found),
    Place(egui::Pos2),
    /// The bar of the selected action on the timeline.
    Selection,
}

/// One step of carrying a request out. A request that acts is a few of these, run a frame at
/// a time.
enum Step {
    /// Puts this into the next frame's input.
    Send(Batch),
    /// Lets this many frames go by.
    Rest(u32),
    /// Lets this many seconds go by, on the window's own clock.
    Linger(f64),
    /// Lets the window's own clock get to this time.
    Until(f64),
    /// Puts the pointer where this is by then, and presses there if told how.
    Pointer { aim: Aim, press: Option<Press> },
}

impl Step {
    /// Whether the step only lets time go by: it puts nothing into the window's input.
    fn only_waits(&self) -> bool {
        matches!(self, Self::Rest(_) | Self::Linger(_) | Self::Until(_))
    }
}

/// A number that the steps of a request set in a part.
struct Set {
    part: Found,
    value: f64,
}

impl Set {
    /// What to say of it once the steps are done: `said`, and what the part holds in
    /// `tree`, the window as it is then, if that is not the number it was given. A part of
    /// whole numbers does not hold 2.5.
    fn said(&self, said: &str, tree: &Tree) -> String {
        let still = tree
            .found(self.part.node)
            .is_some_and(|now| now.part.role == self.part.part.role);
        let holds = tree
            .nodes
            .get(&self.part.node)
            .filter(|_| still)
            .and_then(accesskit::Node::numeric_value);
        match holds {
            Some(holds) if same_number(holds, self.value) => said.to_owned(),
            Some(holds) => format!("{said}: it holds {}", drive::number_said(holds)),
            None => format!("{said}: it is no longer there to say what it holds"),
        }
    }
}

/// Whether two numbers are one, as near as a part that keeps its number in fewer digits
/// than it was given comes to it.
fn same_number(one: f64, other: f64) -> bool {
    (one - other).abs() <= 1e-6 * one.abs().max(other.abs()).max(1.0)
}

/// What is being done about the request under way.
enum Doing {
    /// Steps, and what to say once they are done. Steps that set a number in a part have
    /// what the part then holds added to that: see [`Set::said`].
    Script {
        steps: VecDeque<Step>,
        said: String,
        set: Option<Set>,
    },
    /// The window is opening a command: the answer waits until it is at rest.
    Opening { until: Instant },
    /// Waiting for words to be on screen, or to be gone, or for the window to be at rest.
    Waiting {
        text: Option<String>,
        gone: Option<String>,
        until: Instant,
    },
    /// A picture of the window was asked for: what draws it, and how far it has come.
    Shooting {
        draws: Arc<dyn Draws>,
        picture: Picturing,
    },
}

struct UnderWay {
    asked: Asked,
    /// How many refusals there had been when it started. The ones since are in its answer.
    refused_from: u64,
    doing: Doing,
}

/// What starting a request came to.
enum Begun {
    Done(Reply),
    Doing(Doing),
}

/// What the window last drew, as egui describes it for a screen reader.
#[derive(Default)]
struct Tree {
    root: Option<NodeId>,
    /// The part that has the keyboard.
    focus: Option<NodeId>,
    nodes: HashMap<NodeId, accesskit::Node>,
}

/// One part of the window, with the node of the tree it is.
#[derive(Clone)]
struct Found {
    node: NodeId,
    role: Role,
    part: drive::Part,
}

impl Found {
    /// Everything the part says: its words, what it holds and what it hints at.
    fn words(&self) -> impl Iterator<Item = &str> {
        [
            Some(self.part.text.as_str()),
            self.part.holds.as_deref(),
            self.part.hint.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter(|words| !words.is_empty())
    }

    /// What tells the part from another of its kind for as long as it is the same part: the
    /// words on it, or what it hints at when it has none. Not what a text box holds, which
    /// changes as it is typed into.
    fn identity(&self) -> &str {
        if self.part.text.is_empty() {
            self.part.hint.as_deref().unwrap_or_default()
        } else {
            &self.part.text
        }
    }

    /// The part in a few words, for a sentence about it.
    fn called(&self) -> String {
        called(&self.part.role, self.identity())
    }

    /// Whether the part is disabled: it is drawn, and takes no press.
    fn disabled(&self) -> bool {
        self.part.is.iter().any(|is| is == "disabled")
    }

    /// Whether text is typed into the part.
    fn is_text_box(&self) -> bool {
        matches!(self.role, Role::TextInput | Role::MultilineTextInput)
    }

    /// Whether a number is set in the part.
    fn takes_a_number(&self) -> bool {
        takes_a_number(self.role)
    }

    fn middle(&self) -> egui::Pos2 {
        let [left, top, width, height] = self.part.rect;
        egui::pos2(left + width / 2.0, top + height / 2.0)
    }
}

/// Whether a number is set in a part of the kind `role`: it is a number box or a slider.
fn takes_a_number(role: Role) -> bool {
    matches!(role, Role::SpinButton | Role::Slider)
}

/// A part in a few words: its kind and the words on it.
fn called(role: &str, words: &str) -> String {
    if words.is_empty() {
        role.to_owned()
    } else {
        format!("{role} \u{201c}{}\u{201d}", shortened(words, 60))
    }
}

/// What `look` calls each kind of part.
const ROLES: [(Role, &str); 18] = [
    (Role::Button, "button"),
    (Role::Label, "label"),
    (Role::Link, "link"),
    (Role::TextInput, "text box"),
    (Role::MultilineTextInput, "text box"),
    (Role::CheckBox, "checkbox"),
    (Role::RadioButton, "radio button"),
    (Role::RadioGroup, "radio group"),
    (Role::ComboBox, "dropdown"),
    (Role::Slider, "slider"),
    (Role::SpinButton, "number box"),
    (Role::ColorWell, "color"),
    (Role::Image, "image"),
    (Role::ProgressIndicator, "progress"),
    (Role::Window, "window"),
    (Role::Pane, "panel"),
    (Role::Splitter, "resize handle"),
    (Role::ScrollBar, "scroll bar"),
];

/// What `look` calls a part of the kind `role`. What egui gives no kind is a `part`, and what
/// only holds others together is a `group`.
fn role_name(role: Role) -> &'static str {
    ROLES.iter().find(|(known, _)| *known == role).map_or_else(
        || {
            if role == Role::GenericContainer {
                "group"
            } else {
                "part"
            }
        },
        |(_, name)| name,
    )
}

impl Tree {
    fn of(update: &accesskit::TreeUpdate) -> Self {
        Self {
            root: update.tree.as_ref().map(|tree| tree.root),
            focus: Some(update.focus),
            nodes: update.nodes.iter().cloned().collect(),
        }
    }

    /// The part that the node `id` is, `depth` parts deep.
    fn part(&self, id: NodeId, node: &accesskit::Node, depth: u16) -> Found {
        let role = node.role();
        let label = node.label().filter(|label| !label.is_empty());
        let value = node.value().filter(|value| !value.is_empty());
        // A label's words are its value. What anything else holds is beside the words on it.
        // A link whose text can be selected is told as a label, with its words on it as a
        // button's are: that is how it is known to be a link.
        let (kind, text, holds) = match (role, label, value) {
            (Role::Label, None, value) => ("label", value.unwrap_or_default(), None),
            (Role::Label, Some(label), None) => ("link", label, None),
            (_, label, value) => {
                let text = label.unwrap_or_default();
                (role_name(role), text, value.filter(|holds| *holds != text))
            }
        };
        let (text, holds) = (text.to_owned(), holds.map(str::to_owned));
        // A part that takes a number holds it. One that is drawn with no words for its
        // number, as a slider is, is told by the number itself.
        let holds = holds.or_else(|| {
            node.numeric_value()
                .filter(|_| takes_a_number(role))
                .map(drive::number_said)
        });
        let mut is = Vec::new();
        if node.is_disabled() {
            is.push("disabled".to_owned());
        }
        match (node.toggled(), role) {
            (Some(accesskit::Toggled::True), Role::CheckBox | Role::RadioButton) => {
                is.push("checked".to_owned());
            }
            (Some(accesskit::Toggled::False), Role::CheckBox | Role::RadioButton) => {
                is.push("unchecked".to_owned());
            }
            (Some(accesskit::Toggled::Mixed), _) => is.push("partly checked".to_owned()),
            (Some(accesskit::Toggled::True), _) => is.push("selected".to_owned()),
            _ => {}
        }
        if self.focus == Some(id) && self.root != Some(id) {
            is.push("has the keyboard".to_owned());
        }
        // A part can be laid out without an end, and such a number is none to send or to
        // point at: it is held to a size no window has.
        let held = |length: f64| {
            if length.is_nan() {
                0.0
            } else {
                length.clamp(-FAR, FAR) as f32
            }
        };
        let rect = node.bounds().map_or([0.0; 4], |bounds| {
            [
                held(bounds.x0),
                held(bounds.y0),
                held(bounds.x1 - bounds.x0),
                held(bounds.y1 - bounds.y0),
            ]
        });
        Found {
            node: id,
            role,
            part: drive::Part {
                reference: 0,
                depth,
                role: kind.to_owned(),
                text,
                holds,
                hint: node
                    .placeholder()
                    .filter(|hint| !hint.is_empty())
                    .map(str::to_owned),
                is,
                rect,
                pressable: node.supports_action(Action::Click) && !node.is_disabled(),
            },
        }
    }

    /// The parts of the window from the top down, each `depth` parts deep. A part is one that
    /// says something, takes a press, or is a window or a text box. With `all`, every node of
    /// the tree is one.
    fn parts(&self, all: bool) -> Vec<Found> {
        let mut found = Vec::new();
        let Some(root) = self.root.and_then(|root| self.nodes.get(&root)) else {
            return found;
        };
        let mut seen = BTreeSet::new();
        // The root is the window itself, which is no part of it.
        let mut next: Vec<(NodeId, u16)> =
            root.children().iter().rev().map(|id| (*id, 0)).collect();
        while let Some((id, depth)) = next.pop() {
            let Some(node) = self.nodes.get(&id) else {
                continue;
            };
            // A label's text is told a second time, as the runs of text it is drawn in.
            if node.role() == Role::TextRun || !seen.insert(id) {
                continue;
            }
            let part = self.part(id, node, depth);
            let shown = all
                || (!node.is_hidden()
                    && (part.words().next().is_some()
                        || part.part.pressable
                        || part.role == Role::Window
                        || part.is_text_box()));
            let below = if shown {
                depth.saturating_add(1)
            } else {
                depth
            };
            next.extend(node.children().iter().rev().map(|child| (*child, below)));
            if shown {
                found.push(part);
            }
        }
        found
    }

    /// The part that the node `id` is now, if the tree still has it.
    fn found(&self, id: NodeId) -> Option<Found> {
        self.nodes.get(&id).map(|node| self.part(id, node, 0))
    }

    /// Whether the node `id` is inside something that scrolls: one of the nodes it is inside
    /// has a scroll bar beside what leads to it.
    fn scrolls(&self, id: NodeId) -> bool {
        let parents: HashMap<NodeId, NodeId> = self
            .nodes
            .iter()
            .flat_map(|(parent, node)| node.children().iter().map(|child| (*child, *parent)))
            .collect();
        let mut at = id;
        // no deeper than a tree can be: a node that is its own ancestor ends the walk too
        for _ in 0..self.nodes.len() {
            let Some(parent) = parents.get(&at) else {
                return false;
            };
            let beside_a_scroll_bar = self.nodes.get(parent).is_some_and(|node| {
                node.children().iter().any(|child| {
                    *child != at
                        && self
                            .nodes
                            .get(child)
                            .is_some_and(|child| child.role() == Role::ScrollBar)
                })
            });
            if beside_a_scroll_bar {
                return true;
            }
            at = *parent;
        }
        false
    }

    /// Whether some part's words hold `text`, whatever its case.
    fn says(&self, text: &str) -> bool {
        let text = text.to_lowercase();
        self.parts(false).iter().any(|part| {
            part.words()
                .any(|words| words.to_lowercase().contains(&text))
        })
    }

    /// The titles of the popups that are open.
    fn windows(&self) -> Vec<String> {
        self.parts(false)
            .into_iter()
            .filter(|part| part.role == Role::Window)
            .map(|part| part.part.text)
            .collect()
    }
}

/// The parts of `parts` that are the window titled `title` and what is inside it, with their
/// depths counted from that window. A title is taken whole before it is taken as a part of
/// one, whatever its case.
fn inside(parts: Vec<Found>, title: &str) -> Result<Vec<Found>, String> {
    let wanted = title.to_lowercase();
    let titled = |whole: bool| {
        parts.iter().position(|part| {
            let title = part.part.text.to_lowercase();
            part.role == Role::Window
                && if whole {
                    title == wanted
                } else {
                    title.contains(&wanted)
                }
        })
    };
    let Some(at) = titled(true).or_else(|| titled(false)) else {
        let open: Vec<String> = parts
            .iter()
            .filter(|part| part.role == Role::Window)
            .map(|part| format!("\u{201c}{}\u{201d}", part.part.text))
            .collect();
        return Err(if open.is_empty() {
            format!("no popup is titled \u{201c}{title}\u{201d}: none is open")
        } else {
            format!(
                "no popup is titled \u{201c}{title}\u{201d}: the ones that are open are {}",
                open.join(", ")
            )
        });
    };
    let depth = parts[at].part.depth;
    let end = parts[at + 1..]
        .iter()
        .position(|part| part.part.depth <= depth)
        .map_or(parts.len(), |after| at + 1 + after);
    Ok(parts[at..end]
        .iter()
        .cloned()
        .map(|mut part| {
            part.part.depth -= depth;
            part
        })
        .collect())
}

/// The numbers `look` gives the parts, which name them in later requests.
#[derive(Default)]
struct References {
    of: HashMap<NodeId, u32>,
    /// What each number's part was when it was last looked at, by its number less one.
    was: Vec<Was>,
}

struct Was {
    node: NodeId,
    role: String,
    identity: String,
}

impl References {
    /// The number of `found`: a new one the first time, and the same one after. What the part
    /// is now is kept, to tell later whether the number still names the same thing.
    fn give(&mut self, found: &Found) -> u32 {
        let was = Was {
            node: found.node,
            role: found.part.role.clone(),
            identity: found.identity().to_owned(),
        };
        if let Some(reference) = self.of.get(&found.node) {
            self.was[*reference as usize - 1] = was;
            return *reference;
        }
        self.was.push(was);
        let reference = self.was.len() as u32;
        self.of.insert(found.node, reference);
        reference
    }

    /// The part that `reference` names, if it is still there and still what it was.
    fn resolve(&self, reference: u32, tree: &Tree) -> Result<Found, String> {
        let Some(was) = (reference as usize)
            .checked_sub(1)
            .and_then(|at| self.was.get(at))
        else {
            return Err(format!(
                "@{reference} is not a reference that look has given: look first"
            ));
        };
        let before = called(&was.role, &was.identity);
        let Some(found) = tree.found(was.node) else {
            return Err(format!(
                "@{reference} was {before}, and is no longer there: look again"
            ));
        };
        if found.part.role != was.role || found.identity() != was.identity {
            return Err(format!(
                "@{reference} was {before}, and is now {}: look again",
                found.called()
            ));
        }
        Ok(found)
    }
}

/// What a note is at.
#[derive(PartialEq)]
enum Anchor {
    /// A part, with what it was when the note was left: a note does not move to another part
    /// that takes its place.
    Part {
        node: NodeId,
        role: String,
        identity: String,
    },
    Place(egui::Pos2),
    /// The bar on the timeline of the action that was selected when the note was left, with
    /// what told that action from every other: a note does not move to the action that is
    /// selected next.
    Selection(Option<String>),
}

/// What tells the action that is selected in `window` from every other, where the window
/// says which is selected.
fn selected(window: &dyn Driven) -> Option<String> {
    let selected = &window.state()["selected"];
    (!selected.is_null()).then(|| selected.to_string())
}

/// A frame around something in the window with words beside it, left by a program for the
/// person at the window.
struct Note {
    at: Anchor,
    /// What it is at, in a few words.
    called: String,
    says: String,
}

/// The answer that hands a program the picture of the window that was `drawn`, at the size
/// in points that the window was drawn at. A screen that draws two pixels to a point makes
/// for a picture twice that size. Scaled to it, a place in the picture is the same place in
/// the window, in the points that `look` gives places in.
fn shot_of(drawn: Result<Drawn, String>) -> Reply {
    match drawn {
        Ok(Drawn { picture, size }) => {
            let (width, height) = (size.x.round() as usize, size.y.round() as usize);
            drive::Shot::reply(&picture.scaled_to(width, height))
        }
        Err(why) => Reply::failed(why),
    }
}

/// How large the window system says the window of `ctx` is, in points, where `input` has
/// it say. It is a whole number of pixels, as a pass in view is told it.
fn size_now(ctx: &egui::Context, input: &egui::RawInput) -> Option<egui::Vec2> {
    let window = input.viewports.get(&input.viewport_id)?;
    let pixels_per_point = ctx.zoom_factor() * window.native_pixels_per_point.unwrap_or(1.0);
    let pixels = (window.inner_rect?.size() * pixels_per_point).round();
    (pixels.x > 0.0 && pixels.y > 0.0).then(|| pixels / pixels_per_point)
}

/// How long what has just come up in the window of `ctx` is given to fade in before a
/// picture is drawn, on the window's own clock.
fn settles(ctx: &egui::Context) -> f64 {
    SHOT_SETTLES * f64::from(ctx.global_style().animation_time)
}

/// The socket that a window listens on. Dropping it stops the listening.
#[cfg(any(target_os = "linux", target_os = "macos"))]
type Socket = drive::socket::Listening;

/// Where no window listens, there is no socket.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
type Socket = std::convert::Infallible;

/// What the hooks, the window's thread and the thread that listens share.
struct Shared {
    /// Requests that have not been started, oldest first.
    waiting: VecDeque<Asked>,
    under_way: Option<UnderWay>,
    /// Whether the request being carried out acts on the window.
    acting: bool,
    /// When a program last acted on the window.
    acted: Option<Instant>,
    hands_off: Duration,
    /// What the next frames' input is given, a batch a frame.
    outbox: VecDeque<Batch>,
    /// Whether what a request has to send waits for the person at the window to let go of a
    /// button of the mouse.
    waits_for_the_person: bool,
    /// The modifier keys as the keyboard has them, while a batch holds others.
    held: Option<egui::Modifiers>,
    tree: Tree,
    references: References,
    /// What was refused, each with its number and when: the newest last.
    refused: VecDeque<(u64, Refused, Instant)>,
    /// How many refusals there have been.
    refusals: u64,
    /// What draws the window into a picture, where the window was given it.
    draws: Option<Arc<dyn Draws>>,
    /// What the window's own clock said at its last pass, and when that was. The clock
    /// stands still between passes.
    clock: Option<(f64, Instant)>,
    /// Whether a pass of the window is under way. No other is begun inside it.
    in_pass: bool,
    /// What was taken out of what the window handed the system, for the window to say so.
    taken_out: Option<Refused>,
    /// What a program last did, for the strip.
    last: Option<String>,
    notes: Vec<Note>,
    /// Why no program drives this window any more, once none does: "Stop it" was pressed, or
    /// the window closed.
    stopped: Option<&'static str>,
    /// When that was, and how long the strip stays after it.
    stopped_at: Option<Instant>,
    strip_stays: Duration,
    /// What the window's title bar was last told to say.
    title: Option<String>,
    /// Where a program's request last put the pointer. The pointer is taken away when a
    /// program next acts, so that what the window says about the part under it does not stay
    /// on screen for as long as the person leaves the mouse alone.
    pointer: Option<egui::Pos2>,
    /// Why no program can drive this window, when it was to be driven and cannot be.
    trouble: Option<String>,
    /// The socket, while a program can reach the window through it.
    listening: Option<Socket>,
    /// The frame that was last served. A frame can call for a second pass over the window,
    /// and a request goes one step a frame.
    frame: Option<u64>,
    /// What had the keyboard as the window came into a program's hands, while it is in them.
    /// What a program has since given the keyboard to does not keep it once the window is
    /// the person's again: see [`Shared::give_the_keyboard_back`].
    keyboard_before: Option<Option<egui::Id>>,
    /// Where the strip ends: notes are drawn below it, so that none covers it.
    strip_bottom: f32,
    /// How tall the strip was last drawn: as tall as its words are, on as many lines as they
    /// take.
    strip_height: f32,
}

impl Shared {
    fn in_hands(&self, now: Instant) -> bool {
        self.acting
            || self
                .acted
                .is_some_and(|acted| now.saturating_duration_since(acted) < self.hands_off)
    }

    /// Whether a program is at this window at `now`: the window has something of a
    /// program's to do, or is in a program's hands.
    fn at_work(&self, now: Instant) -> bool {
        self.under_way.is_some() || !self.waiting.is_empty() || self.in_hands(now)
    }

    /// How long the window stays in a program's hands from `now` on with nothing more asked
    /// of it, while that is all that keeps it there.
    fn hands_left(&self, now: Instant) -> Option<Duration> {
        if self.acting {
            return None;
        }
        let since = now.saturating_duration_since(self.acted?);
        self.hands_off
            .checked_sub(since)
            .filter(|left| !left.is_zero())
    }

    /// Once the window is out of a program's hands, what a program gave the keyboard to no
    /// longer has it. A button that kept it would be pressed by the person's next Space or
    /// Enter, as the person's own press, with nothing refused. A text box keeps it: what is
    /// typed next goes where the person sees the caret, and a program that types into "the
    /// box that has the keyboard" finds it there however long it took to ask.
    ///
    /// This is at the start of a frame, before the window is drawn: a key that came with
    /// this frame finds the keyboard given back.
    fn give_the_keyboard_back(&mut self, ctx: &egui::Context, now: Instant) {
        if self.in_hands(now) {
            return;
        }
        let Some(before) = self.keyboard_before.take() else {
            return;
        };
        let has_it = ctx.memory(|memory| memory.focused());
        if let Some(given) = has_it.filter(|_| has_it != before) {
            let typed_into = self
                .tree
                .found(given.accesskit_id())
                .is_some_and(|part| part.is_text_box());
            if !typed_into {
                ctx.memory_mut(|memory| memory.surrender_focus(given));
            }
        }
    }

    /// Answers the request under way, which goes no further. One that has made all of its
    /// presses is answered as done, which it is: only its wait for the window to come to
    /// rest is cut short. Any other is answered with `why`.
    fn cut_short(&mut self, why: &str) {
        let all_sent = self.outbox.is_empty();
        self.outbox.clear();
        if let Some(under_way) = self.under_way.take() {
            let reply = match under_way.doing {
                Doing::Script { steps, said, .. }
                    if all_sent && steps.iter().all(Step::only_waits) =>
                {
                    Reply {
                        refused: self.refused_since(under_way.refused_from),
                        ..Reply::said(said)
                    }
                }
                _ => Reply::failed(why),
            };
            // whoever asked may have stopped waiting
            drop(under_way.asked.reply.send(reply));
        }
        if std::mem::take(&mut self.acting) {
            self.acted = Some(Instant::now());
        }
    }

    fn refuse(&mut self, refused: Refused) {
        self.refusals += 1;
        self.refused
            .push_back((self.refusals, refused, Instant::now()));
        // more than a request's answer or the strip could want
        if self.refused.len() > 64 {
            self.refused.pop_front();
        }
    }

    /// What was refused since there had been `from` refusals, each kind once.
    fn refused_since(&self, from: u64) -> Vec<String> {
        let mut said = Vec::new();
        for (number, refused, _) in &self.refused {
            let says = refused.to_string();
            if *number > from && !said.contains(&says) {
                said.push(says);
            }
        }
        said
    }

    /// What `look` answers with.
    fn look(
        &mut self,
        title: String,
        size: egui::Vec2,
        within: Option<&str>,
        find: Option<&str>,
        all: bool,
        max: Option<usize>,
    ) -> Result<drive::Look, String> {
        let mut parts = self.tree.parts(all);
        if let Some(within) = within {
            parts = inside(parts, within)?;
        }
        if let Some(find) = find {
            let find = find.to_lowercase();
            parts.retain(|part| {
                part.words()
                    .any(|words| words.to_lowercase().contains(&find))
            });
            // what is found is a list: the parts between them are not in it
            for part in &mut parts {
                part.part.depth = 0;
            }
        }
        let max = max.unwrap_or(MAX_PARTS);
        let left_out = parts.len().saturating_sub(max);
        parts.truncate(max);
        let parts = parts
            .into_iter()
            .map(|mut found| {
                found.part.reference = self.references.give(&found);
                found.part
            })
            .collect();
        Ok(drive::Look {
            windows: vec![drive::Seen {
                title,
                main: true,
                size: [size.x, size.y],
                parts,
            }],
            left_out,
            unseen: false,
        })
    }

    /// The part that `target` names by its number or by its words, or the place it names.
    fn aim(&mut self, target: &Target) -> Result<Aim, String> {
        if target.selection {
            return Ok(Aim::Selection);
        }
        if let Some(reference) = target.reference {
            return self
                .references
                .resolve(reference, &self.tree)
                .map(Aim::Part);
        }
        let Some(text) = &target.text else {
            return match target.at {
                Some([x, y]) if x.is_finite() && y.is_finite() => Ok(Aim::Place(egui::pos2(x, y))),
                Some(_) => Err("a place is two numbers, in points".to_owned()),
                None => Err(
                    "name a part by its reference, by the words on it, or by where it is"
                        .to_owned(),
                ),
            };
        };
        let mut parts = self.tree.parts(false);
        if let Some(within) = &target.within {
            parts = inside(parts, within)?;
        }
        if let Some(role) = &target.role {
            let role = role.to_lowercase();
            if !ROLES.iter().any(|(_, name)| *name == role) && role != "part" {
                let mut kinds: Vec<&str> = ROLES.iter().map(|(_, name)| *name).collect();
                kinds.dedup();
                return Err(format!(
                    "{role} is not a kind of part: the kinds are {}, part",
                    kinds.join(", ")
                ));
            }
            parts.retain(|part| part.part.role == role);
        }
        let wanted = text.to_lowercase();
        let says = |part: &Found, whole: bool| {
            part.words().any(|words| {
                let words = words.to_lowercase();
                if whole {
                    words == wanted
                } else {
                    words.contains(&wanted)
                }
            })
        };
        let whole: Vec<&Found> = parts.iter().filter(|part| says(part, true)).collect();
        let fit = if whole.is_empty() {
            parts.iter().filter(|part| says(part, false)).collect()
        } else {
            whole
        };
        let quoted = format!("\u{201c}{}\u{201d}", shortened(text, 60));
        match (fit.as_slice(), target.nth) {
            ([], _) => Err(format!(
                "no part says {quoted}: look for what the window has"
            )),
            ([only], None) => Ok(Aim::Part((*only).clone())),
            (several, Some(nth)) => several.get(nth).map_or_else(
                || {
                    Err(format!(
                        "{} parts say {quoted}, numbered from 0: there is no number {nth}",
                        several.len()
                    ))
                },
                |part| Ok(Aim::Part((*part).clone())),
            ),
            (several, None) => {
                let listed: Vec<String> = several
                    .iter()
                    .take(6)
                    .map(|part| format!("@{} {}", self.references.give(part), part.called()))
                    .collect();
                Err(format!(
                    "{} parts say {quoted}: {}{}. Name one by its reference, or tell them apart \
                     with --in=TITLE, --role=KIND or --nth=N",
                    several.len(),
                    listed.join(", "),
                    if several.len() > listed.len() {
                        ", and more"
                    } else {
                        ""
                    }
                ))
            }
        }
    }
}

/// What an aim is called in a sentence about it.
fn aim_called(aim: &Aim) -> String {
    match aim {
        Aim::Part(part) => part.called(),
        Aim::Place(place) => drive::place_said([place.x, place.y]),
        Aim::Selection => "the selected action".to_owned(),
    }
}

/// A key by the name a person gives it, whatever its case: `escape`, `enter`, `left`, `f`.
fn key_named(name: &str) -> Option<egui::Key> {
    let lower = name.to_lowercase();
    let key = match lower.as_str() {
        "escape" | "esc" => egui::Key::Escape,
        "enter" | "return" => egui::Key::Enter,
        "tab" => egui::Key::Tab,
        "space" => egui::Key::Space,
        "backspace" => egui::Key::Backspace,
        "delete" | "del" => egui::Key::Delete,
        "left" => egui::Key::ArrowLeft,
        "right" => egui::Key::ArrowRight,
        "up" => egui::Key::ArrowUp,
        "down" => egui::Key::ArrowDown,
        "home" => egui::Key::Home,
        "end" => egui::Key::End,
        "pageup" => egui::Key::PageUp,
        "pagedown" => egui::Key::PageDown,
        // a letter, a digit or a mark by itself, and the names egui has for the rest
        _ => {
            return egui::Key::from_name(name)
                .or_else(|| egui::Key::from_name(&lower))
                .or_else(|| egui::Key::from_name(&lower.to_uppercase()));
        }
    };
    Some(key)
}

/// What holding the command key is to a window, as a real keyboard tells it: the Command key
/// on a Mac, and the Control key everywhere else.
const COMMAND: egui::Modifiers = if cfg!(target_os = "macos") {
    egui::Modifiers::MAC_CMD.plus(egui::Modifiers::COMMAND)
} else {
    egui::Modifiers::CTRL.plus(egui::Modifiers::COMMAND)
};

/// What holding the Control key is to a window: on a Mac, a key of its own.
const CONTROL: egui::Modifiers = if cfg!(target_os = "macos") {
    egui::Modifiers::CTRL
} else {
    COMMAND
};

/// A key with the modifier keys held while it is pressed, from `cmd+shift+f`.
fn chord(keys: &str) -> Result<(egui::Modifiers, egui::Key), String> {
    // the key can be the plus sign itself
    let (held, key) = match keys.strip_suffix('+') {
        Some(held) => (held.strip_suffix('+').unwrap_or(held), "+"),
        None => keys.rsplit_once('+').unwrap_or(("", keys)),
    };
    let mut modifiers = egui::Modifiers::NONE;
    for name in held.split('+').filter(|name| !name.is_empty()) {
        modifiers |= match name.to_lowercase().as_str() {
            "cmd" | "command" => COMMAND,
            "ctrl" | "control" => CONTROL,
            "shift" => egui::Modifiers::SHIFT,
            "alt" | "option" => egui::Modifiers::ALT,
            _ => {
                return Err(format!(
                    "{name} is not a key to hold: those are cmd, ctrl, shift and alt"
                ));
            }
        };
    }
    let key = key_named(key).ok_or_else(|| {
        format!("{key} is not a key: a key is a letter, a digit, or a name such as escape, enter, tab, space, left or f5")
    })?;
    Ok((modifiers, key))
}

/// The kinds of part that take a press as the part itself, as a screen reader presses them:
/// wherever the pointer is, and whatever lies over the part. A part of any other kind is
/// pressed with the pointer.
const PRESSED_ITSELF: [Role; 5] = [
    Role::Button,
    Role::CheckBox,
    Role::RadioButton,
    Role::Link,
    Role::ComboBox,
];

/// The steps that press `aim` as `how` says, and what the window says once it has.
///
/// A press with the pointer goes to whatever is on top where the pointer is, which may be
/// a popup or a note that lies over the part that was named. So the window says of a part
/// that it was pressed with the pointer, where it was. A place and the selected action are
/// never pressed in another way. A part that is disabled takes no press of either kind,
/// and none is made.
fn press_steps(aim: Aim, how: Press, tree: &Tree) -> Result<(VecDeque<Step>, String), String> {
    let mut steps = VecDeque::new();
    let called = aim_called(&aim);
    let said = match (&aim, how) {
        (Aim::Part(part), _) if part.disabled() => {
            return Err(format!("{called} is disabled: it takes no press now"));
        }
        (Aim::Part(part), Press::Part)
            if PRESSED_ITSELF.contains(&part.role) && part.part.pressable =>
        {
            steps.push_back(Step::Send(Batch::asking(part.node, Action::Click)));
            format!("pressed {called}")
        }
        _ => {
            let press = if how == Press::Part {
                Press::Pointer
            } else {
                how
            };
            let said = match (press, &aim) {
                (Press::Right, _) => {
                    format!("pressed {called} with the second button of the mouse")
                }
                (Press::Double, _) => format!("pressed {called} twice with the pointer"),
                (_, Aim::Part(_)) => format!("pressed {called} with the pointer"),
                (_, Aim::Place(_) | Aim::Selection) => format!("pressed {called}"),
            };
            bring_into_view(&aim, tree, &mut steps);
            steps.push_back(Step::Pointer {
                aim,
                press: Some(press),
            });
            said
        }
    };
    steps.push_back(Step::Rest(SETTLE));
    Ok((steps, said))
}

/// The steps that set the number of what `aim` names to `value`, with what to say of it and
/// what to read back once they are done.
///
/// The part is asked to hold the number as a screen reader asks it: nothing is typed, and the
/// pointer is not moved. Only a number box and a slider take a number, and one that is
/// disabled, or that takes its number from the pointer alone, takes none. A number outside
/// what the part says it takes is not sent: the part would hold its nearest end, which is
/// not what was asked for.
fn set_steps(aim: Aim, value: f64, tree: &Tree) -> Result<(VecDeque<Step>, String, Set), String> {
    let called = aim_called(&aim);
    let part = match aim {
        Aim::Part(part) if part.takes_a_number() => part,
        _ => {
            return Err(format!(
                "{called} is not a number box or a slider: a number is set in one"
            ));
        }
    };
    if part.disabled() {
        return Err(format!("{called} is disabled: it takes no number now"));
    }
    // What takes its number from the pointer alone takes none from a screen reader, and so
    // none from a program.
    let Some(node) = tree
        .nodes
        .get(&part.node)
        .filter(|node| node.supports_action(Action::SetValue))
    else {
        return Err(format!("{called} takes no number from a program"));
    };
    if !value.is_finite() {
        return Err(format!("{value} is not a number"));
    }
    // what the part takes, if the number is outside that
    let takes = match (node.min_numeric_value(), node.max_numeric_value()) {
        (Some(least), Some(most)) if value < least || value > most => Some(format!(
            "{} to {}",
            drive::number_said(least),
            drive::number_said(most)
        )),
        (Some(least), None) if value < least => {
            Some(format!("{} or more", drive::number_said(least)))
        }
        (None, Some(most)) if value > most => Some(format!("{} or less", drive::number_said(most))),
        _ => None,
    };
    if let Some(takes) = takes {
        return Err(format!(
            "{called} takes {takes}: {} is outside that",
            drive::number_said(value)
        ));
    }
    let said = format!("set {called} to {}", drive::number_said(value));
    let steps = VecDeque::from([
        Step::Send(Batch::setting(part.node, value)),
        Step::Rest(SETTLE),
    ]);
    Ok((steps, said, Set { part, value }))
}

/// Adds the steps that scroll a part into view before the pointer goes to it. A part that is
/// not inside something that scrolls is not asked to: the asking would be taken up by
/// whatever scrolls next.
fn bring_into_view(aim: &Aim, tree: &Tree, steps: &mut VecDeque<Step>) {
    if let Aim::Part(part) = aim
        && tree.scrolls(part.node)
    {
        steps.push_back(Step::Send(Batch::asking(part.node, Action::ScrollIntoView)));
        steps.push_back(Step::Rest(2));
    }
}

/// The events that put the pointer at `at` and, when `press` says how, press there. The
/// pointer is moved a frame before it presses, so that the window knows what it is over.
fn pointer_batches(at: egui::Pos2, press: Option<Press>) -> Vec<Batch> {
    let mut batches = vec![Batch::of([egui::Event::PointerMoved(at)])];
    let Some(press) = press else {
        return batches;
    };
    let button = if press == Press::Right {
        egui::PointerButton::Secondary
    } else {
        egui::PointerButton::Primary
    };
    let times = if press == Press::Double { 2 } else { 1 };
    batches.push(Batch::of((0..times).flat_map(|_| {
        [true, false].map(|pressed| egui::Event::PointerButton {
            pos: at,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        })
    })));
    batches
}

/// How long the window is given to answer `request`: a second less than whoever asked waits,
/// so that the window's answer is the one that is heard.
fn waited_for(request: &Request) -> Duration {
    request.patience().saturating_sub(Duration::from_secs(1))
}

/// The hooks that put a program's presses into the window's input, read what the window drew
/// and take out of its output what a program may not cause.
struct Hooks {
    shared: Arc<Mutex<Shared>>,
}

impl egui::plugin::Plugin for Hooks {
    fn debug_name(&self) -> &'static str {
        "retrace driver"
    }

    fn on_begin_pass(&mut self, _: &mut egui::Ui) {
        lock(&self.shared).in_pass = true;
    }

    fn input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        let mut shared = lock(&self.shared);
        // The keyboard's own modifier keys go on changing while a batch holds others.
        let real = input.events.iter().rev().find_map(|event| match event {
            egui::Event::ModifiersChanged(modifiers) => Some(*modifiers),
            _ => None,
        });
        if shared.held.is_some()
            && let Some(real) = real
        {
            shared.held = Some(real);
        }
        // A press of the person's own is theirs to finish. While a button of the mouse is
        // down, or goes down or up in this frame, nothing of a program's goes in: a pointer
        // that moved under the press would make it no click, and a program could so keep
        // the person from pressing "Stop it". What waits goes in once the button is up.
        let pressing = ctx.input(|input| input.pointer.any_down())
            || input
                .events
                .iter()
                .any(|event| matches!(event, egui::Event::PointerButton { .. }));
        shared.waits_for_the_person = pressing && !shared.outbox.is_empty();
        // What a request that nobody waits for any more still had to send is not sent: a
        // press must not happen long after it was asked for, whenever the next frame comes.
        let now = Instant::now();
        if shared
            .under_way
            .as_ref()
            .is_some_and(|under_way| under_way.asked.given_up(now))
        {
            shared.outbox.clear();
        }
        let batch = if pressing {
            Batch::default()
        } else {
            shared.outbox.pop_front().unwrap_or_default()
        };
        match batch.modifiers {
            Some(modifiers) => {
                if shared.held.is_none() {
                    shared.held = Some(real.unwrap_or_else(|| ctx.input(|input| input.modifiers)));
                }
                input.events.push(egui::Event::ModifiersChanged(modifiers));
            }
            None => {
                if let Some(held) = shared.held.take() {
                    input.events.push(egui::Event::ModifiersChanged(held));
                }
            }
        }
        input.events.extend(batch.events);
    }

    fn output_hook(&mut self, ctx: &egui::Context, output: &mut egui::FullOutput) {
        let mut shared = lock(&self.shared);
        shared.in_pass = false;
        if let Some(update) = &output.platform_output.accesskit_update {
            shared.tree = Tree::of(update);
        }
        // A picture of a window in view is drawn from what one of its own passes put out. It
        // goes to the program that asked, in the answer, and nowhere else: the window writes
        // no file.
        let due = match &shared.under_way {
            Some(UnderWay {
                doing:
                    Doing::Shooting {
                        draws,
                        picture: Picturing::Due,
                    },
                ..
            }) => Some(draws.clone()),
            _ => None,
        };
        if let Some(draws) = due {
            // The graphics card takes its time over a picture. Nothing that the driver
            // holds is held for it: a program that asks meanwhile is not kept from asking.
            drop(shared);
            let drawn = Drawn::by(&*draws, ctx, output);
            shared = lock(&self.shared);
            if let Some(UnderWay {
                doing: Doing::Shooting { picture, .. },
                ..
            }) = &mut shared.under_way
                && matches!(picture, Picturing::Due)
            {
                *picture = Picturing::Drawn(drawn);
            }
        }
        // The title bar holds what the window last told the window system to put there.
        let told = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .and_then(|window| {
                window
                    .commands
                    .iter()
                    .rev()
                    .find_map(|command| match command {
                        egui::ViewportCommand::Title(title) => Some(title.clone()),
                        _ => None,
                    })
            });
        if told.is_some() {
            shared.title = told;
        }
        if !shared.in_hands(Instant::now()) {
            return;
        }
        // Whatever asked for these, a press of a program's may have led to it.
        let mut taken_out = Vec::new();
        output.platform_output.commands.retain(|command| {
            taken_out.push(Refused(match command {
                egui::OutputCommand::CopyText(_) | egui::OutputCommand::CopyImage(_) => {
                    Outside::Copy
                }
                egui::OutputCommand::OpenUrl(_) => Outside::OpenLink,
            }));
            false
        });
        for refused in taken_out {
            shared.refuse(refused);
            shared.taken_out = Some(refused);
        }
    }
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    // Nothing here is left half done by a thread that panicked with the lock.
    shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What makes a window one that a program can drive. Its clones are the same driver.
#[derive(Clone)]
pub struct Driver {
    shared: Arc<Mutex<Shared>>,
}

impl Driver {
    /// Makes the window of `ctx` one that a program can drive: turns on the description of the
    /// window that egui makes for a screen reader, adds the hooks that read it and that put a
    /// program's presses in, and keeps the driver where [`of`] finds it.
    pub fn install(ctx: &egui::Context) -> Self {
        if let Some(driver) = of(ctx) {
            return driver;
        }
        let driver = Self {
            shared: Arc::new(Mutex::new(Shared {
                waiting: VecDeque::new(),
                under_way: None,
                acting: false,
                acted: None,
                hands_off: HANDS_OFF,
                title: None,
                pointer: None,
                outbox: VecDeque::new(),
                waits_for_the_person: false,
                held: None,
                tree: Tree::default(),
                references: References::default(),
                refused: VecDeque::new(),
                refusals: 0,
                draws: None,
                clock: None,
                in_pass: false,
                taken_out: None,
                last: None,
                notes: Vec::new(),
                stopped: None,
                stopped_at: None,
                strip_stays: STRIP_STAYS,
                trouble: None,
                listening: None,
                frame: None,
                keyboard_before: None,
                strip_bottom: 0.0,
                strip_height: STRIP_HEIGHT,
            })),
        };
        ctx.enable_accesskit();
        ctx.add_plugin(Hooks {
            shared: driver.shared.clone(),
        });
        ctx.data_mut(|data| data.insert_temp(egui::Id::new(KEY), driver.clone()));
        driver
    }

    /// Gives the driver what draws the window into a picture.
    pub fn draws_with(self, draws: impl Draws + 'static) -> Self {
        self.lock().draws = Some(Arc::new(draws));
        self
    }

    /// Says what the window's title bar holds as the window is made.
    pub fn titled(self, title: &str) -> Self {
        self.lock().title = Some(title.to_owned());
        self
    }

    /// What the window's title bar says: what the window was last told to put there. The
    /// window system is asked only where the driver was never told, and not every one says:
    /// on Linux the answer is an empty title.
    fn title(&self, ctx: &egui::Context) -> String {
        let told = self.lock().title.clone();
        told.or_else(|| {
            ctx.input(|input| input.viewport().title.clone())
                .filter(|title| !title.is_empty())
        })
        .unwrap_or_else(|| "retrace".to_owned())
    }

    /// For a test: how long the window stays in a program's hands after the program acted.
    pub fn hands_off(self, time: Duration) -> Self {
        self.lock().hands_off = time;
        self
    }

    /// For a test: how long the strip stays once no program can drive the window.
    pub fn strip_stays(self, time: Duration) -> Self {
        self.lock().strip_stays = time;
        self
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        lock(&self.shared)
    }

    /// From any thread: asks the window for `request`. The answer comes on the receiver, once
    /// the window has drawn the frames it takes. Whoever asks wakes the window.
    pub fn submit(&self, request: Request) -> mpsc::Receiver<Reply> {
        let patience = waited_for(&request);
        self.submit_within(request, patience)
    }

    /// [`Self::submit`], for one who waits `patience` for the answer. A request that the
    /// window has not carried out by then is not carried out.
    pub fn submit_within(&self, request: Request, patience: Duration) -> mpsc::Receiver<Reply> {
        self.submit_for(request, patience).0
    }

    /// [`Self::submit_within`], for one who may leave before `patience` is up. Returns where
    /// the answer comes, and the flag that whoever asked sets once they have left. A request
    /// that has not been started by then is not started, and one that is under way goes no
    /// further: what it still had to send is not sent. The window then goes on to what was
    /// asked next.
    fn submit_for(
        &self,
        request: Request,
        patience: Duration,
    ) -> (mpsc::Receiver<Reply>, Arc<AtomicBool>) {
        let (reply, answer) = mpsc::channel();
        let left = Arc::new(AtomicBool::new(false));
        let mut shared = self.lock();
        if let Some(why) = shared.stopped {
            // nobody listens to the answer if this fails
            drop(reply.send(Reply::failed(why)));
            return (answer, left);
        }
        shared.waiting.push_back(Asked {
            request,
            reply,
            expires: Instant::now() + patience,
            left: left.clone(),
        });
        (answer, left)
    }

    /// Whether the window is in a program's hands: a program is acting on it, or did a moment
    /// ago.
    fn in_hands(&self) -> bool {
        self.lock().in_hands(Instant::now())
    }

    /// Whether the window may do `outside` now. A refusal is kept, for the answer to the
    /// program and for the strip.
    fn allow(&self, outside: Outside) -> Result<(), Refused> {
        let mut shared = self.lock();
        if !shared.in_hands(Instant::now()) {
            return Ok(());
        }
        shared.refuse(Refused(outside));
        Err(Refused(outside))
    }

    /// No program drives the window from here on: the socket goes, and what is waiting or
    /// under way is answered with `why`.
    ///
    /// A request under way that has made all of its presses is answered as done, which it is:
    /// only its wait for the window to come to rest is cut short. That is the answer to a
    /// program that pressed "Stop it" itself.
    fn stop(&self, why: &'static str) {
        self.stop_and(why, drop);
    }

    /// [`Self::stop`], with `let_go` as what lets go of the socket.
    ///
    /// To let go of it is to wake the thread that listens, by connecting to it, and that
    /// waits for as long as callers are queued up at the socket. So it is done last and
    /// with nothing held: the thread that listens takes the driver's lock for each caller,
    /// and has every answer that it waits for by then.
    fn stop_and(&self, why: &'static str, let_go: impl FnOnce(Option<Socket>)) {
        let socket = {
            let mut shared = self.lock();
            shared.stopped.get_or_insert(why);
            shared.stopped_at.get_or_insert_with(Instant::now);
            shared.cut_short(why);
            for asked in std::mem::take(&mut shared.waiting) {
                drop(asked.reply.send(Reply::failed(why)));
            }
            shared.listening.take()
        };
        let_go(socket);
    }

    /// In place of [`Self::serve`] while the window is covered by another window or
    /// minimized. Such a window is not drawn, so no frame takes a press in, and none brings
    /// what the window shows up to date. A program is not left to wait for one. What takes
    /// no frame is answered as ever, a picture is drawn in a pass of the driver's own, and
    /// the rest is answered at once with why it is not done.
    pub fn serve_unseen(&self, ctx: &egui::Context, window: &mut dyn Driven) {
        self.serve_unseen_at(ctx, window, Instant::now());
    }

    /// [`Self::serve_unseen`], at `now`.
    fn serve_unseen_at(&self, ctx: &egui::Context, window: &mut dyn Driven, now: Instant) {
        // What is under way waits for frames that do not come. All but a picture: the
        // window draws that for itself.
        let picturing = {
            let mut shared = self.lock();
            if shared.in_pass {
                // The window is being drawn after all: its frame serves the program.
                return;
            }
            let picturing = matches!(
                shared.under_way,
                Some(UnderWay {
                    doing: Doing::Shooting { .. },
                    ..
                })
            );
            if !picturing {
                shared.cut_short(UNSEEN);
            }
            picturing
        };
        if picturing {
            self.shoot_unseen(ctx, window, now);
        }
        loop {
            // The window does one thing at a time.
            if self.lock().under_way.is_some() {
                return;
            }
            let Some(asked) = self.lock().waiting.pop_front() else {
                return;
            };
            // A request nobody waits for any more is not carried out.
            if asked.given_up(now) {
                continue;
            }
            let at_rest = matches!(
                asked.request,
                Request::Wait {
                    text: None,
                    gone: None,
                    ..
                }
            ) && window.at_rest();
            if at_rest || asked.request.draws() {
                let from = self.lock().refusals;
                let reply = if at_rest {
                    Reply::said("the window is at rest")
                } else {
                    Reply::failed(UNSEEN)
                };
                self.answer(asked, from, reply);
            } else {
                self.start(ctx, window, asked, now);
                self.shoot_unseen(ctx, window, now);
            }
        }
    }

    /// Goes on with a picture that is under way, of a window that is not drawn. The window
    /// system asks for no pass of such a window, so the window is drawn in a pass of the
    /// driver's own. With nothing in it moving, that is the picture. With something that
    /// has just come up, the picture is of a later pass: once what fades in is all there,
    /// and after the few passes that it takes to find its size.
    fn shoot_unseen(&self, ctx: &egui::Context, window: &mut dyn Driven, now: Instant) {
        let Some(mut under_way) = self.lock().under_way.take() else {
            return;
        };
        let Doing::Shooting { draws, picture } = &mut under_way.doing else {
            self.lock().under_way = Some(under_way);
            return;
        };
        let from = under_way.refused_from;
        if under_way.asked.given_up(now) {
            return self.answer(under_way.asked, from, Reply::failed(TOO_LONG));
        }
        let draws = draws.clone();
        let time = self.time(ctx, now);
        let wait_until = |picture: &mut Picturing, at: f64| {
            *picture = Picturing::Waiting(Some(at));
            ctx.request_repaint_after(Duration::from_secs_f64((at - time).max(0.0)));
        };
        let drawn = match std::mem::replace(picture, Picturing::Due) {
            // one that was drawn as the window went out of view
            Picturing::Drawn(drawn) => Some(drawn),
            Picturing::Waiting(Some(at)) if time < at => {
                wait_until(picture, at);
                None
            }
            waited => match self.pass_unseen(ctx, window, time) {
                Err(why) => Some(Err(why)),
                Ok(mut pass) if matches!(waited, Picturing::Waiting(None)) && pass.moves => {
                    let mut put_out = PutOut::default();
                    put_out.take(&mut pass.output);
                    put_out.pass_on(ctx);
                    self.keep_textures(ctx, &*draws, &mut pass.output);
                    wait_until(picture, time + settles(ctx));
                    None
                }
                Ok(pass) => Some(self.picture_once_still(ctx, window, &*draws, pass)),
            },
        };
        match drawn {
            Some(drawn) => self.answer(under_way.asked, from, shot_of(drawn)),
            None => self.lock().under_way = Some(under_way),
        }
    }

    /// The picture of a window that is not in view, from `pass`, or from the first pass
    /// after it that calls for no other: what has just come up takes a few to find its size.
    /// The picture goes to the program that asked, in the answer, and nowhere else: the
    /// window writes no file.
    fn picture_once_still(
        &self,
        ctx: &egui::Context,
        window: &mut dyn Driven,
        draws: &dyn Draws,
        mut pass: Pass,
    ) -> Result<Drawn, String> {
        // What the passes ask of whoever runs the window is handed on after the last of
        // them. Handed on between them, it would be the next pass's to put out again, and
        // would have that pass call for another.
        let mut put_out = PutOut::default();
        for _ in 1..UNSEEN_PASSES {
            if !pass.moves {
                break;
            }
            put_out.take(&mut pass.output);
            self.keep_textures(ctx, draws, &mut pass.output);
            let time = self.time(ctx, Instant::now());
            pass = match self.pass_unseen(ctx, window, time) {
                Ok(pass) => pass,
                Err(why) => {
                    put_out.pass_on(ctx);
                    return Err(why);
                }
            };
        }
        let drawn = Drawn::by(draws, ctx, &pass.output);
        put_out.take(&mut pass.output);
        self.keep_textures(ctx, draws, &mut pass.output);
        put_out.pass_on(ctx);
        drawn
    }

    /// Draws the window in a pass of the driver's own. It is a pass as any other, at `time`
    /// on the window's clock, with nothing pressed.
    fn pass_unseen(
        &self,
        ctx: &egui::Context,
        window: &mut dyn Driven,
        time: f64,
    ) -> Result<Pass, String> {
        // As the last pass was told, with no key and no button pressed since.
        let mut input = ctx.input(|input| input.raw.clone());
        input.time = Some(time);
        input.events.clear();
        input.hovered_files.clear();
        input.dropped_files.clear();
        // The window is as large as the window system says it is now: it may have been
        // given another size, or another screen, since its last pass. Where the window
        // system does not say, it is as large as its last pass had it.
        if let Some(size) = size_now(ctx, &input) {
            input.screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size));
        } else if input.screen_rect.is_none() && ctx.cumulative_frame_nr() == 0 {
            // it has had no pass yet
            return Err(NO_SIZE_YET.to_owned());
        }
        let output = ctx.run_ui(input, |ui| window.draw(ui));
        self.lock().clock = Some((time, Instant::now()));
        let moves = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .is_some_and(|window| window.repaint_delay.is_zero());
        Ok(Pass { output, moves })
    }

    /// What a pass of the driver's own changed of the window's textures: its fonts grow as
    /// new letters are drawn. Whoever paints the window never sees that pass, so what it
    /// changed is put back with the window, for its next pass to hand out with its own, and
    /// what it had done with is let go of here.
    fn keep_textures(&self, ctx: &egui::Context, draws: &dyn Draws, output: &mut egui::FullOutput) {
        let mut changed = std::mem::take(&mut output.textures_delta);
        let done_with: Vec<egui::TextureId> = changed.free.drain().collect();
        let textures = ctx.tex_manager();
        let mut textures = textures.write();
        for (texture, changes) in changed.set.drain() {
            // one that was made and done with in the same pass is nobody's to keep
            if done_with.contains(&texture) {
                continue;
            }
            for change in changes {
                textures.set(texture, change);
            }
        }
        drop(textures);
        draws.free(&done_with);
    }

    /// What the window's own clock says at `now`. A pass sets the clock, and it stands
    /// still until the next: the time since the last pass is added to what it said then.
    fn time(&self, ctx: &egui::Context, now: Instant) -> f64 {
        match self.lock().clock {
            Some((time, at)) => time + now.saturating_duration_since(at).as_secs_f64(),
            None => ctx.input(|input| input.time),
        }
    }

    /// Answers `asked` with `reply`, and with what was refused since there had been `from`
    /// refusals.
    fn answer(&self, asked: Asked, from: u64, mut reply: Reply) {
        let mut shared = self.lock();
        reply.refused = shared.refused_since(from);
        if std::mem::take(&mut shared.acting) {
            shared.acted = Some(Instant::now());
        }
        // whoever asked may have stopped waiting
        drop(asked.reply.send(reply));
    }

    /// Once a frame on the window's thread, before the window is drawn: goes on with the
    /// request that is under way, or starts the next. What `serve` puts into the window's
    /// input is read by the next frame, and what it reads of the window is the last frame's.
    pub fn serve(&self, ctx: &egui::Context, window: &mut dyn Driven) {
        let frame = ctx.cumulative_frame_nr();
        let now = Instant::now();
        let (taken_out, under_way, next) = {
            let mut shared = self.lock();
            if shared.frame == Some(frame) {
                return;
            }
            shared.frame = Some(frame);
            shared.give_the_keyboard_back(ctx, now);
            shared.clock = Some((ctx.input(|input| input.time), now));
            // A request nobody waits for any more is not carried out.
            shared.waiting.retain(|asked| !asked.given_up(now));
            let under_way = shared.under_way.take();
            let next = if under_way.is_none() {
                shared.waiting.pop_front()
            } else {
                None
            };
            (shared.taken_out.take(), under_way, next)
        };
        if let Some(refused) = taken_out {
            window.say(refused.to_string());
        }
        if let Some(under_way) = under_way {
            self.go_on(ctx, window, under_way, now);
        } else if let Some(asked) = next {
            self.start(ctx, window, asked, now);
        }
        let shared = self.lock();
        // What is still to go into the window's input goes in with the next frame.
        if shared.under_way.is_some() || !shared.waiting.is_empty() || !shared.outbox.is_empty() {
            ctx.request_repaint();
        }
    }

    /// Starts on `asked`: answers it, or leaves it under way.
    fn start(&self, ctx: &egui::Context, window: &mut dyn Driven, asked: Asked, now: Instant) {
        let pointer = ctx.input(|input| input.pointer.latest_pos());
        let keyboard = ctx.memory(|memory| memory.focused());
        let from = {
            let mut shared = self.lock();
            if asked.request.acts() {
                shared.keyboard_before.get_or_insert(keyboard);
                shared.acting = true;
                shared.acted = Some(now);
                // The pointer is still where a program last put it: it goes, and with it what
                // the window says about the part under it. One that a person has moved since
                // is the person's, and stays.
                if let Some(left) = shared.pointer.take()
                    && pointer == Some(left)
                {
                    shared
                        .outbox
                        .push_back(Batch::of([egui::Event::PointerGone]));
                }
            }
            shared.refusals
        };
        let begun = self.begin(ctx, window, &asked.request, now);
        // The strip says what a program last did. A request that the window does not take
        // up is nothing that a program did: its words are not the strip's to say. Nor is
        // being asked which window this is: every `retrace ctl` asks every window that, to
        // find the one that it is to ask.
        if begun.is_ok() && asked.request != Request::Hello {
            self.lock().last = Some(asked.request.says());
        }
        match begun {
            Ok(Begun::Done(reply)) => self.answer(asked, from, reply),
            Ok(Begun::Doing(doing)) => {
                self.lock().under_way = Some(UnderWay {
                    asked,
                    refused_from: from,
                    doing,
                });
            }
            Err(why) => self.answer(asked, from, Reply::failed(why)),
        }
    }

    /// What `request` comes to at once: an answer, or something to do over the next frames.
    fn begin(
        &self,
        ctx: &egui::Context,
        window: &mut dyn Driven,
        request: &Request,
        now: Instant,
    ) -> Result<Begun, String> {
        let script = |steps, said| {
            Ok(Begun::Doing(Doing::Script {
                steps,
                said,
                set: None,
            }))
        };
        match request {
            Request::Hello => {
                // The build is read in the background, from when it is first asked for.
                crate::build_id::identify_in_background();
                Ok(Begun::Done(Reply::with(serde_json::json!({
                    "program": "retrace",
                    "version": crate::build_id::known(),
                    "protocol": drive::PROTOCOL,
                    "pid": std::process::id(),
                    "title": self.title(ctx),
                    "showing": window.state()["showing"],
                }))))
            }
            Request::Look {
                within,
                find,
                all,
                max,
            } => {
                let title = self.title(ctx);
                let mut look = self.lock().look(
                    title,
                    ctx.viewport_rect().size(),
                    within.as_deref(),
                    find.as_deref(),
                    *all,
                    *max,
                )?;
                look.unseen = unseen(ctx);
                let look = serde_json::to_value(look).map_err(|error| error.to_string())?;
                Ok(Begun::Done(Reply::with(look)))
            }
            Request::State => Ok(Begun::Done(Reply::with(self.state(ctx, window)))),
            Request::Shot => {
                let draws = self.lock().draws.clone().ok_or(NO_RENDERER)?;
                Ok(Begun::Doing(Doing::Shooting {
                    draws,
                    picture: Picturing::Waiting(None),
                }))
            }
            Request::Click { target, how } => {
                let aim = self.aim(ctx, window, target, false)?;
                let (steps, said) = press_steps(aim, *how, &self.lock().tree)?;
                script(steps, said)
            }
            Request::Hover { target } => {
                let aim = self.aim(ctx, window, target, false)?;
                let said = format!("pointed the mouse at {}", aim_called(&aim));
                let mut steps = VecDeque::new();
                bring_into_view(&aim, &self.lock().tree, &mut steps);
                steps.push_back(Step::Pointer { aim, press: None });
                steps.push_back(Step::Linger(HOVER_REST));
                script(steps, said)
            }
            Request::Type {
                target,
                text,
                keep,
                enter,
            } => {
                let mut steps = VecDeque::new();
                let into = match target {
                    Some(target) => match self.aim(ctx, window, target, false)? {
                        Aim::Part(part) if part.is_text_box() => {
                            steps.push_back(Step::Send(Batch::asking(part.node, Action::Focus)));
                            steps.push_back(Step::Rest(1));
                            part
                        }
                        other => {
                            let instead = match &other {
                                Aim::Part(part) if part.takes_a_number() => {
                                    "`retrace ctl set` sets its number"
                                }
                                _ => "text is typed into one",
                            };
                            return Err(format!(
                                "{} is not a text box: {instead}",
                                aim_called(&other)
                            ));
                        }
                    },
                    None => {
                        let shared = self.lock();
                        shared
                            .tree
                            .focus
                            .and_then(|focus| shared.tree.found(focus))
                            .filter(Found::is_text_box)
                            .ok_or(
                                "no text box has the keyboard: name the one to type into with \
                                 --into",
                            )?
                    }
                };
                // Everything in the box is selected, and typing takes its place. To add to
                // what is there, the selection is first let go at its end.
                steps.push_back(Step::Send(Batch::key(COMMAND, egui::Key::A)));
                if *keep {
                    steps.push_back(Step::Send(Batch::key(
                        egui::Modifiers::NONE,
                        egui::Key::ArrowRight,
                    )));
                }
                // A box of one line takes a line break only as something pasted.
                steps.push_back(Step::Send(Batch::of([if text.contains(['\n', '\r']) {
                    egui::Event::Paste(text.clone())
                } else {
                    egui::Event::Text(text.clone())
                }])));
                if *enter {
                    steps.push_back(Step::Send(Batch::key(
                        egui::Modifiers::NONE,
                        egui::Key::Enter,
                    )));
                }
                steps.push_back(Step::Rest(SETTLE));
                let typed = format!("\u{201c}{}\u{201d}", shortened(text, 60));
                script(steps, format!("typed {typed} into {}", into.called()))
            }
            Request::Key { keys } => {
                let mut steps = VecDeque::new();
                for keys in keys.split_whitespace() {
                    let (modifiers, key) = chord(keys)?;
                    steps.push_back(Step::Send(Batch::key(modifiers, key)));
                }
                if steps.is_empty() {
                    return Err("key wants the keys to press, as in cmd+f".to_owned());
                }
                steps.push_back(Step::Rest(SETTLE));
                script(steps, format!("pressed {keys}"))
            }
            Request::Set { target, value } => {
                let aim = self.aim(ctx, window, target, false)?;
                let (steps, said, set) = set_steps(aim, *value, &self.lock().tree)?;
                Ok(Begun::Doing(Doing::Script {
                    steps,
                    said,
                    set: Some(set),
                }))
            }
            Request::Open { what } => {
                window.open(what)?;
                Ok(Begun::Doing(Doing::Opening {
                    until: now + drive::MAX_WAIT,
                }))
            }
            Request::Select { action } => window
                .select(action)
                .map(|said| Begun::Done(Reply::said(said))),
            Request::Show { from, to } => window
                .show(*from, *to)
                .map(|said| Begun::Done(Reply::said(said))),
            Request::Point { target, note } => {
                let aim = self.aim(ctx, window, target, true)?;
                let called = aim_called(&aim);
                let at = match aim {
                    Aim::Part(part) => Anchor::Part {
                        node: part.node,
                        role: part.part.role.clone(),
                        identity: part.identity().to_owned(),
                    },
                    Aim::Place(place) => Anchor::Place(place),
                    Aim::Selection => Anchor::Selection(selected(window)),
                };
                let mut shared = self.lock();
                // One note at a thing: a new one takes the place of the one that was there.
                // Two parts that are called the same are two things.
                shared.notes.retain(|note| note.at != at);
                let mut said = format!("left a note at {called}");
                if shared.notes.len() >= MAX_NOTES {
                    shared.notes.remove(0);
                    said.push_str(", and took the oldest note away to make room");
                }
                shared.notes.push(Note {
                    at,
                    called,
                    says: shortened(note, MAX_NOTE),
                });
                Ok(Begun::Done(Reply::said(said)))
            }
            Request::Unpoint => {
                let notes = std::mem::take(&mut self.lock().notes).len();
                Ok(Begun::Done(Reply::said(match notes {
                    0 => "there were no notes".to_owned(),
                    1 => "took the note away".to_owned(),
                    notes => format!("took {notes} notes away"),
                })))
            }
            Request::Wait {
                text,
                gone,
                seconds,
            } => Ok(Begun::Doing(Doing::Waiting {
                text: text.clone(),
                gone: gone.clone(),
                until: now + drive::wait_of(*seconds),
            })),
        }
    }

    /// What `target` names, for a press or `for_a_note`. The selected action has to be on
    /// the timeline to be aimed at, and a place has to be inside the window.
    fn aim(
        &self,
        ctx: &egui::Context,
        window: &dyn Driven,
        target: &Target,
        for_a_note: bool,
    ) -> Result<Aim, String> {
        let aim = self.lock().aim(target)?;
        if matches!(aim, Aim::Selection) && window.selection().is_none() {
            return Err(
                "no action is selected, or the selected action is not on the timeline now: \
                 select one first"
                    .to_owned(),
            );
        }
        if let Aim::Place(place) = aim
            && !ctx.viewport_rect().contains(place)
        {
            return Err(outside_the_window(&aim, place, for_a_note));
        }
        Ok(aim)
    }

    /// What the window has open, with what the driver knows of it.
    fn state(&self, ctx: &egui::Context, window: &dyn Driven) -> serde_json::Value {
        let mut state = window.state();
        let at_rest = window.at_rest();
        let shared = self.lock();
        if let Some(state) = state.as_object_mut() {
            state.insert("hidden".to_owned(), unseen(ctx).into());
            state.insert("windows".to_owned(), shared.tree.windows().into());
            let notes: Vec<serde_json::Value> = shared
                .notes
                .iter()
                .map(|note| serde_json::json!({ "at": note.called, "note": note.says }))
                .collect();
            state.insert("notes".to_owned(), notes.into());
            state.insert("at_rest".to_owned(), at_rest.into());
        }
        state
    }

    /// Goes on with the request under way: a step of it, or its answer.
    fn go_on(
        &self,
        ctx: &egui::Context,
        window: &mut dyn Driven,
        mut under_way: UnderWay,
        now: Instant,
    ) {
        if under_way.asked.request.acts() {
            self.lock().acted = Some(now);
        }
        let from = under_way.refused_from;
        // Whoever asked has stopped waiting: what is left of the request is not carried out,
        // and what it still had to send is not sent.
        if under_way.asked.given_up(now) {
            let waited = {
                let mut shared = self.lock();
                shared.outbox.clear();
                std::mem::take(&mut shared.waits_for_the_person)
            };
            let why = if waited { HELD } else { TOO_LONG };
            return self.answer(under_way.asked, from, Reply::failed(why));
        }
        let reply = match &mut under_way.doing {
            Doing::Script { steps, said, set } => match self.step(ctx, window, steps) {
                Ok(true) => Some(Reply::said(match set {
                    Some(set) => set.said(said, &self.lock().tree),
                    None => said.clone(),
                })),
                Ok(false) => None,
                Err(why) => Some(Reply::failed(why)),
            },
            Doing::Opening { until } => {
                if !window.at_rest() {
                    (now >= *until).then(|| {
                        Reply::failed(
                            "the command is still being opened: `retrace ctl wait` waits for it",
                        )
                    })
                } else if let Some(why) = window.open_failure() {
                    Some(Reply::failed(why))
                } else {
                    Some(Reply::with(self.state(ctx, window)))
                }
            }
            Doing::Shooting { picture, .. } => {
                let time = ctx.input(|input| input.time);
                // Due, unless it turns out otherwise: drawn from what this very pass puts
                // out, once it has ended.
                match std::mem::replace(picture, Picturing::Due) {
                    Picturing::Drawn(drawn) => Some(shot_of(drawn)),
                    Picturing::Waiting(due_at) => {
                        let due_at = due_at.unwrap_or(time + settles(ctx));
                        if time < due_at {
                            *picture = Picturing::Waiting(Some(due_at));
                        }
                        None
                    }
                    Picturing::Due => None,
                }
            }
            Doing::Waiting { text, gone, until } => {
                let shared = self.lock();
                let shows = text.as_ref().is_none_or(|text| shared.tree.says(text));
                let left = gone.as_ref().is_none_or(|gone| !shared.tree.says(gone));
                let rests = text.is_some() || gone.is_some() || window.at_rest();
                let quoted = |text: &String| format!("\u{201c}{}\u{201d}", shortened(text, 60));
                if shows && left && rests {
                    Some(Reply::said(match (&text, &gone) {
                        (Some(text), _) => format!("{} is on screen", quoted(text)),
                        (None, Some(gone)) => format!("{} is gone", quoted(gone)),
                        (None, None) => "the window is at rest".to_owned(),
                    }))
                } else if now >= *until {
                    let mut awaited = Vec::new();
                    if let Some(text) = text.as_ref().filter(|_| !shows) {
                        awaited.push(format!("{} is not on screen", quoted(text)));
                    }
                    if let Some(gone) = gone.as_ref().filter(|_| !left) {
                        awaited.push(format!("{} is still on screen", quoted(gone)));
                    }
                    if !rests {
                        awaited.push("the window is still at work".to_owned());
                    }
                    Some(Reply::failed(format!(
                        "the time is up: {}",
                        awaited.join(", and ")
                    )))
                } else {
                    None
                }
            }
        };
        match reply {
            Some(reply) => self.answer(under_way.asked, from, reply),
            None => self.lock().under_way = Some(under_way),
        }
    }

    /// Runs the steps of a script that this frame has time for. Says whether they are all
    /// done.
    fn step(
        &self,
        ctx: &egui::Context,
        window: &dyn Driven,
        steps: &mut VecDeque<Step>,
    ) -> Result<bool, String> {
        // What was put in the window's input has gone in before anything more is done: it
        // waits while the person at the window holds a button of the mouse down.
        if !self.lock().outbox.is_empty() {
            return Ok(false);
        }
        loop {
            let Some(step) = steps.pop_front() else {
                return Ok(true);
            };
            match step {
                Step::Send(batch) => {
                    self.lock().outbox.push_back(batch);
                    return Ok(false);
                }
                Step::Rest(0) => {}
                Step::Rest(frames) => {
                    steps.push_front(Step::Rest(frames - 1));
                    return Ok(false);
                }
                Step::Linger(seconds) => {
                    let until = ctx.input(|input| input.time) + seconds;
                    steps.push_front(Step::Until(until));
                }
                Step::Until(time) => {
                    if ctx.input(|input| input.time) < time {
                        steps.push_front(Step::Until(time));
                        return Ok(false);
                    }
                }
                Step::Pointer { aim, press } => {
                    let at = self.place_of(ctx, window, &aim)?;
                    self.lock().pointer = Some(at);
                    for batch in pointer_batches(at, press).into_iter().rev() {
                        steps.push_front(Step::Send(batch));
                    }
                }
            }
        }
    }

    /// Where `aim` is now: the middle of a part or of the selected action's bar, or the place
    /// itself. A part that is gone, or that is not inside the window, has no place to press.
    fn place_of(
        &self,
        ctx: &egui::Context,
        window: &dyn Driven,
        aim: &Aim,
    ) -> Result<egui::Pos2, String> {
        let at = match aim {
            Aim::Part(part) => {
                let now = self.lock().tree.found(part.node);
                let Some(now) = now.filter(|now| {
                    now.part.role == part.part.role && now.identity() == part.identity()
                }) else {
                    return Err(format!("{} is no longer there: look again", part.called()));
                };
                now.middle()
            }
            Aim::Place(place) => *place,
            Aim::Selection => window
                .selection()
                .ok_or("the selected action is no longer on the timeline")?
                .center(),
        };
        if ctx.viewport_rect().contains(at) {
            Ok(at)
        } else {
            Err(outside_the_window(aim, at, false))
        }
    }
}

/// Why what `aim` names is not pressed, or is left no note when it was aimed at
/// `for_a_note`: `at`, where it is, is not inside the window.
fn outside_the_window(aim: &Aim, at: egui::Pos2, for_a_note: bool) -> String {
    let called = aim_called(aim);
    if for_a_note {
        return format!(
            "{called} is not inside the window: a note is left at something that is in it"
        );
    }
    let place = drive::place_said([at.x, at.y]);
    format!(
        "{called} is not inside the window: there is nothing to press at {}",
        place.trim_start_matches("the place ")
    )
}

impl Driver {
    /// Starts listening for programs on this process's socket: in `dir`, or where the sockets
    /// are kept when no other directory is named. What a program asks is handed to the window,
    /// which is woken to answer it. Returns the socket. A window that cannot listen says why
    /// in its strip.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn listen(
        &self,
        ctx: &egui::Context,
        dir: Option<&std::path::Path>,
    ) -> anyhow::Result<std::path::PathBuf> {
        let driver = self.clone();
        let window = ctx.clone();
        let answer = move |request: Request, caller: &drive::socket::Caller<'_>| {
            let patience = waited_for(&request);
            let (answer, left) = driver.submit_for(request, patience);
            // a window that nobody touches draws nothing until it is asked to
            window.request_repaint();
            heard(&answer, patience, || caller.hung_up()).unwrap_or_else(|| {
                // The caller hung up: a `retrace ctl` that was stopped, say. Its request
                // goes no further, and the next caller is listened to. Nobody reads this.
                left.store(true, Ordering::SeqCst);
                window.request_repaint();
                Reply::failed("the caller hung up")
            })
        };
        let listening = match dir {
            Some(dir) => drive::socket::listen_in(dir, answer),
            None => drive::socket::listen(answer),
        };
        let mut shared = self.lock();
        match listening {
            Ok(listening) => {
                let socket = listening.path().to_owned();
                shared.listening = Some(listening);
                Ok(socket)
            }
            Err(why) => {
                shared.trouble = Some(format!("{why:#}"));
                Err(why)
            }
        }
    }

    /// Stops listening as the window closes, and takes its socket away.
    pub fn close(&self) {
        self.stop("the window was closed");
    }

    /// The strip that says a program can drive this window, with the button that stops it.
    /// It goes above everything else in the window, whatever the window shows.
    ///
    /// What it says of a program's doing is the window's own account of a request that it
    /// took up: see [`Request::says`]. A program writes nothing here.
    ///
    /// Once the button was pressed, the strip says so for a while and is then no longer
    /// drawn: the window is the person's alone again. It stays for as long as a program's
    /// notes are in the window, which its other button takes away.
    pub fn banner(&self, ui: &mut egui::Ui) {
        let now = Instant::now();
        {
            let shared = self.lock();
            if let Some(at) = shared.stopped_at
                && shared.notes.is_empty()
            {
                let said_for = now.saturating_duration_since(at);
                match shared.strip_stays.checked_sub(said_for) {
                    // nothing else draws the window again when it has been said long enough
                    Some(left) if !left.is_zero() => ui.ctx().request_repaint_after(left),
                    _ => return,
                }
            }
        }
        let (says, can_stop, notes, socket, repaint, height) = {
            let shared = self.lock();
            let refused = shared.refused.back().and_then(|(_, refused, at)| {
                let shown_for = REFUSAL_SHOWN.checked_sub(now.saturating_duration_since(*at))?;
                Some((*refused, shown_for))
            });
            // What is said changes, with nothing else to draw the window again for, once a
            // refusal has been said long enough and once the window is out of a program's
            // hands.
            let mut repaint = refused.map(|(_, shown_for)| shown_for);
            let says = if let Some(why) = &shared.trouble {
                format!("This window was started for a program to drive, and no program can: {why}")
            } else if shared.stopped.is_some() {
                "Programs can no longer drive this window.".to_owned()
            } else if let Some((refused, _)) = refused {
                format!("{refused} If that was you, do it again in a moment.")
            } else if let Some(last) = &shared.last {
                // "is driving" only while a program is at the window: a strip that went
                // on saying so would have the person wait for a program that has left.
                if shared.at_work(now) {
                    repaint = shared.hands_left(now);
                    format!("A program is driving this window. Last: it {last}.")
                } else {
                    format!("A program drove this window. Last: it {last}.")
                }
            } else {
                "A program that you run on this machine can drive this window.".to_owned()
            };
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let socket = shared
                .listening
                .as_ref()
                .map(|listening| listening.path().display().to_string());
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let socket: Option<String> = None;
            (
                says,
                shared.stopped.is_none() && shared.trouble.is_none(),
                shared.notes.len(),
                socket,
                repaint,
                shared.strip_height,
            )
        };
        if let Some(after) = repaint {
            ui.ctx().request_repaint_after(after);
        }
        let fill = config::ui_color(config::UI_CAUTION);
        let ink = config::black_or_white_on(fill);
        let mut stop = false;
        let mut clear = false;
        // The strip's place, as tall as the strip was last drawn, kept free of the rest of the
        // window.
        let place = egui::Panel::top("a program can drive this window")
            .frame(egui::Frame::NONE.fill(fill))
            .exact_size(height)
            .show(ui, |ui| ui.allocate_space(ui.available_size()))
            .response
            .rect;
        // The strip itself is drawn over everything else in the window, a popup that is in its
        // place included: whatever the window shows, the strip can be read and its button
        // pressed.
        let margin = 4.0;
        let strip = egui::Area::new(egui::Id::new("the strip of a window a program can drive"))
            .order(egui::Order::Foreground)
            .fixed_pos(place.min)
            .show(ui.ctx(), |ui| {
                egui::Frame::NONE
                    .fill(fill)
                    .inner_margin(margin)
                    .show(ui, |ui| {
                        ui.set_width(place.width() - 2.0 * margin);
                        ui.horizontal_wrapped(|ui| {
                            // The buttons are first, at the strip's corner: whatever the
                            // strip goes on to say, and however long that is, they are
                            // where they were.
                            if can_stop {
                                stop = ui
                                    .button("Stop it")
                                    .on_hover_text(
                                        "No program can drive this window from then on. To let \
                                         one again, start retrace again with --control.",
                                    )
                                    .clicked();
                            }
                            if notes > 0 {
                                clear = ui
                                    .button(REMOVE_NOTES)
                                    .on_hover_text(
                                        "Takes away every note that the program left in this \
                                         window: the labels, each with a frame around what it \
                                         is about. A click on one note takes that one away.",
                                    )
                                    .clicked();
                            }
                            let said = ui.label(egui::RichText::new(says).color(ink));
                            if let Some(socket) = socket {
                                said.on_hover_text(format!(
                                    "A program that runs as you on this machine reaches this \
                                     window through the socket {socket}. `retrace ctl help` \
                                     says what it can ask, and what it cannot."
                                ));
                            }
                        });
                    });
            })
            .response
            .rect;
        {
            let mut shared = self.lock();
            shared.strip_bottom = strip.bottom();
            if (shared.strip_height - strip.height()).abs() > 0.5 {
                shared.strip_height = strip.height();
                // its place is as tall as the strip from the next frame on
                ui.ctx().request_repaint();
            }
        }
        if stop {
            self.stop(STOPPED);
        }
        if clear {
            self.lock().notes.clear();
        }
    }

    /// The frames and notes a program left, drawn over everything else. Call it after the
    /// window is drawn. A note stays for as long as what it is at is in the window.
    pub fn notes(&self, ctx: &egui::Context, window: &dyn Driven) {
        let at_the_selection = self
            .lock()
            .notes
            .iter()
            .any(|note| matches!(note.at, Anchor::Selection(_)));
        // What is selected now, and where its bar is: asked only for a note that is there.
        let (selected, selection) = if at_the_selection {
            (selected(window), window.selection())
        } else {
            (None, None)
        };
        let mut shared = self.lock();
        if shared.notes.is_empty() {
            return;
        }
        let Shared {
            notes,
            tree,
            strip_bottom,
            ..
        } = &mut *shared;
        // Where a note is now: nowhere once its part is gone, or is another part, and
        // nowhere once the action it was left at is no longer the one that is selected.
        let place = |at: &Anchor| match at {
            Anchor::Part {
                node,
                role,
                identity,
            } => tree
                .found(*node)
                .filter(|now| now.part.role == *role && now.identity() == identity)
                .map(|now| {
                    let [left, top, width, height] = now.part.rect;
                    egui::Rect::from_min_size(egui::pos2(left, top), egui::vec2(width, height))
                }),
            Anchor::Place(place) => Some(egui::Rect::from_center_size(*place, egui::Vec2::ZERO)),
            Anchor::Selection(left_at) => selection.filter(|_| *left_at == selected),
        };
        notes.retain(|note| place(&note.at).is_some());
        let window = ctx.viewport_rect();
        // Under the strip: no note covers what says that a program is driving, and neither
        // does the frame of one.
        let below = egui::Rect::from_min_max(
            egui::pos2(window.left(), strip_bottom.max(window.top())),
            window.max,
        );
        let room = below.shrink(4.0);
        let painter = ctx
            .layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("the notes of a program"),
            ))
            .with_clip_rect(below);
        let mut pressed = None;
        for (index, note) in notes.iter().enumerate() {
            if let Some(at) = place(&note.at)
                && draw_note(ctx, &painter, index, at, &note.says, room)
            {
                pressed = Some(index);
            }
        }
        if let Some(index) = pressed {
            notes.remove(index);
        }
    }
}

/// How far the frame of a note stands off what it is around, in points. Around a place, which
/// has no size, that makes a ring.
const NOTE_GAP: f32 = 4.0;

/// What a note says of itself to whoever rests the pointer on it.
const NOTE_PRESS: &str = "A program left this note. A press takes it away.";

/// What every note begins with, in the window's own words: whatever comes after it, a
/// program wrote. A note is not the window speaking, and does not look like the strip,
/// which is.
const NOTE_FROM: &str = "Note from the program:";

/// Draws a frame around `at`, and `says` on a card beside it: under it where there is room,
/// which is where the least of what is in a row with it is covered, else over it, else to its
/// right. The card is always inside `room`.
///
/// The card takes the presses that land on it, and this says whether one did: a press takes
/// the note away. What the card lies over is not pressed through it, so nobody presses
/// something that a program's note hides. `index` tells the notes of a window apart.
fn draw_note(
    ctx: &egui::Context,
    painter: &egui::Painter,
    index: usize,
    at: egui::Rect,
    says: &str,
    room: egui::Rect,
) -> bool {
    let fill = colors::NOTE;
    let ink = config::black_or_white_on(fill);
    let stroke = egui::Stroke::new(2.0, fill);
    let framed = if at.is_positive() {
        let framed = at.expand(NOTE_GAP);
        painter.rect_stroke(framed, NOTE_GAP, stroke, egui::StrokeKind::Outside);
        framed
    } else {
        let radius = 3.0 * NOTE_GAP;
        painter.circle_stroke(at.center(), radius, stroke);
        egui::Rect::from_center_size(at.center(), egui::Vec2::splat(2.0 * radius))
    };
    let from = painter.layout_no_wrap(NOTE_FROM.to_owned(), egui::FontId::proportional(11.0), ink);
    let words = painter.layout(
        says.to_owned(),
        egui::FontId::proportional(13.0),
        ink,
        NOTE_WIDTH,
    );
    let margin = egui::vec2(8.0, 5.0);
    let under = egui::vec2(0.0, from.size().y + 1.0);
    let size =
        egui::vec2(from.size().x.max(words.size().x), under.y + words.size().y) + 2.0 * margin;
    let beside = 2.0 * NOTE_GAP;
    let corner = if framed.bottom() + beside + size.y <= room.bottom() {
        egui::pos2(framed.left(), framed.bottom() + beside)
    } else if framed.top() - beside - size.y >= room.top() {
        egui::pos2(framed.left(), framed.top() - beside - size.y)
    } else {
        egui::pos2(framed.right() + beside, framed.top())
    };
    let corner = egui::pos2(
        corner
            .x
            .clamp(room.left(), (room.right() - size.x).max(room.left())),
        corner
            .y
            .clamp(room.top(), (room.bottom() - size.y).max(room.top())),
    );
    egui::Area::new(egui::Id::new(("a note of a program", index)))
        .order(egui::Order::Foreground)
        .fixed_pos(corner)
        .show(ctx, |ui| {
            let (card, response) = ui.allocate_exact_size(size, egui::Sense::click());
            ui.painter().rect_filled(card, NOTE_GAP, fill);
            ui.painter().galley(card.min + margin, from, ink);
            ui.painter().galley(card.min + margin + under, words, ink);
            // "Note:" first: words that a part of the window says in full still name that
            // part, and not a note that repeats them.
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::Button, true, format!("Note: {says}"))
            });
            response.on_hover_text(NOTE_PRESS).clicked()
        })
        .inner
}

/// Makes the window of `ctx` one that a program can drive, and starts listening for programs.
/// `title` is what its title bar says as it opens. It says on stderr where it listens, or why
/// it cannot. The strip in the window says why too.
pub fn start(ctx: &egui::Context, title: &str) -> Driver {
    let driver = Driver::install(ctx).titled(title);
    // Read in the background: a program that asks which window this is, is told its build.
    crate::build_id::identify_in_background();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    match driver.listen(ctx, None) {
        Ok(socket) => eprintln!(
            "retrace: a program that you run on this machine can drive this window, through \
             {}. 'retrace ctl help' says how.",
            socket.display()
        ),
        Err(why) => eprintln!("retrace: no program can drive this window: {why:#}"),
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        driver.lock().trouble = Some(drive::UNAVAILABLE.to_owned());
    }
    driver
}

/// The driver of the window of `ctx`, if the window was started for a program to drive.
pub fn of(ctx: &egui::Context) -> Option<Driver> {
    ctx.data(|data| data.get_temp(egui::Id::new(KEY)))
}

/// Whether a program can drive the window of `ctx` now: the window was started for that, and
/// "Stop it" has not been pressed.
pub fn can_be_driven(ctx: &egui::Context) -> bool {
    of(ctx).is_some_and(|driver| driver.lock().stopped.is_none())
}

/// Whether the window of `ctx` is not drawn: it is covered by another window or minimized,
/// where the window system says so. Not every one does.
pub fn unseen(ctx: &egui::Context) -> bool {
    ctx.input(|input| input.viewport().visible()) == Some(false)
}

/// Whether the window of `ctx` may do `outside` now: not while it is in a program's hands.
/// Everything that acts outside the window asks this first. A refusal is kept for the answer
/// to the program, and for the strip that tells the person at the window.
pub fn may(ctx: &egui::Context, outside: Outside) -> Result<(), Refused> {
    of(ctx).map_or(Ok(()), |driver| driver.allow(outside))
}

/// Whether the window of `ctx` is in a program's hands: a program is acting on it, or did a
/// moment ago.
pub fn in_hands(ctx: &egui::Context) -> bool {
    of(ctx).is_some_and(|driver| driver.in_hands())
}

/// Why `what` is not opened: it names nothing to open.
fn names_nothing(what: &str) -> String {
    format!(
        "{what} names nothing to open: give the whole path of an event log or of a trace, or a \
         Command ID"
    )
}

impl Ready {
    /// The stretch of time in view on the timeline, in seconds from the command's start, to
    /// the microsecond.
    fn in_view(&self) -> (f64, f64) {
        let width = f64::from(self.canvas_w.max(1.0));
        let seconds = |micros: f64| micros.round() / 1e6;
        (
            seconds(self.t_left),
            seconds(self.t_left + self.upp * width),
        )
    }
}

impl Driven for Ready {
    fn draw(&mut self, ui: &mut egui::Ui) {
        let driver = of(ui.ctx());
        if let Some(driver) = &driver {
            driver.banner(ui);
        }
        super::update_ready(self, ui);
        if let Some(driver) = &driver {
            driver.notes(ui.ctx(), self);
        }
    }

    fn state(&self) -> serde_json::Value {
        let selected = self.selected.map(|selected| {
            let action = &self.tr.acts[selected];
            serde_json::json!({
                "action": self.tr.names[action.name as usize],
                "starts_at_s": action.ts as f64 / 1e6,
                "seconds": action.dur as f64 / 1e6,
            })
        });
        let (from, to) = self.in_view();
        serde_json::json!({
            "showing": "command",
            "command": {
                "id": super::command_id_of(&self.tr, self.run_id.as_deref()),
                "trace": self.tr.path,
                "actions": self.n_events,
                "seconds": self.tr.span as f64 / 1e6,
            },
            "selected": selected,
            "in_view": { "from_s": from, "to_s": to },
            "find": self.filter,
        })
    }

    fn at_rest(&self) -> bool {
        self.an_running.is_none()
            && self.cp_sim_rx.is_none()
            && self.cp_savings_rx.is_none()
            && self.digest_running.is_none()
            && !self.cascade.is_running()
            && !matches!(self.gstate, GState::Loading(_) | GState::Building(_))
    }

    fn open(&mut self, what: &str) -> Result<String, String> {
        let request = open::typed_request(what, &open::typed_root(self))
            .ok_or_else(|| names_nothing(what))?;
        let said = format!("opening {}", request.label());
        self.open.err = None;
        self.open.req = Some(request);
        Ok(said)
    }

    fn open_failure(&self) -> Option<String> {
        self.open.err.clone()
    }

    fn select(&mut self, action: &str) -> Result<String, String> {
        if !self.command_view.has_timeline() {
            return Err(
                "this command ran no actions and no tests: there is none to select".to_owned(),
            );
        }
        let (one, many) = selectable(
            self.command_view.tests.is_some(),
            self.command_view.steps.is_some(),
        );
        // the trace is shared: its names are still read once the window has moved
        let tr = self.tr.clone();
        let name = |index: usize| tr.names[tr.acts[index].name as usize].as_str();
        let listed: Vec<usize> = (0..tr.acts.len())
            .filter(|index| {
                let action = &tr.acts[*index];
                // a test, or a step of the command, is selected by its name as an action is
                !action.is_bookkeeping() && tr.action_in_run(action, self.run_id.as_deref())
            })
            .collect();
        let named: Vec<usize> = listed
            .iter()
            .copied()
            .filter(|index| name(*index) == action)
            .collect();
        let fit = if named.is_empty() {
            let wanted = action.to_lowercase();
            listed
                .into_iter()
                .filter(|index| name(*index).to_lowercase().contains(&wanted))
                .collect()
        } else {
            named
        };
        let names: BTreeSet<&str> = fit.iter().map(|index| name(*index)).collect();
        let quoted = format!("\u{201c}{}\u{201d}", shortened(action, 60));
        if names.len() > 1 {
            let some: Vec<&str> = names.iter().copied().take(5).collect();
            return Err(format!(
                "{} {many} have {quoted} in their names, among them {}: give more of the name",
                fit.len(),
                some.join(", ")
            ));
        }
        // of several with one name, the longest
        let Some(chosen) = fit.iter().copied().max_by_key(|index| tr.acts[*index].dur) else {
            return Err(format!("no {one} has {quoted} in its name"));
        };
        self.navigate(chosen, self.canvas_w, self.canvas_h);
        self.clamp_view(self.canvas_w, self.canvas_h);
        let picked = tr.acts[chosen];
        // The time is the ruler's, which `show` takes. The note at the pointer tells the
        // start of a bar from the start of its command, or of its run: where that is not
        // where the ruler starts, the answer has the words of the note too, so that one
        // bar has one start whoever asks.
        let from = tr.run_origin_us(self.run_id.as_deref());
        let started = tr.t0_abs.saturating_add(picked.ts).saturating_sub(from);
        let on_the_ruler = if started == picked.ts {
            ""
        } else {
            " on the ruler"
        };
        let mut said = format!(
            "selected {}, which starts at {:.3} s{on_the_ruler} and takes {:.3} s",
            name(chosen),
            picked.ts as f64 / 1e6,
            picked.dur as f64 / 1e6
        );
        if started != picked.ts {
            let started = crate::detail::bar_started(started, tr.origin());
            said.push_str(&format!("; it {started}"));
        }
        if fit.len() > 1 {
            said.push_str(&format!(
                ": the longest of the {} {many} of that name",
                fit.len()
            ));
        }
        Ok(said)
    }

    fn show(&mut self, from: f64, to: f64) -> Result<String, String> {
        if !self.command_view.has_timeline() {
            return Err("this command ran no actions and no tests: it has no timeline".to_owned());
        }
        if !(from.is_finite() && to.is_finite() && from >= 0.0 && from < to) {
            return Err(format!(
                "show wants two times in seconds from the start, the earlier one first: not \
                 {from} and {to}"
            ));
        }
        self.t_left = from * 1e6;
        self.upp = (to - from) * 1e6 / f64::from(self.canvas_w.max(1.0));
        self.clamp_view(self.canvas_w, self.canvas_h);
        let (from, to) = self.in_view();
        Ok(format!("the timeline shows {from:.3} s to {to:.3} s"))
    }

    fn selection(&self) -> Option<egui::Rect> {
        if !self.command_view.has_timeline() {
            return None;
        }
        let action = self.tr.acts[self.selected?];
        let plot = egui::Rect::from_min_size(
            egui::pos2(self.canvas_x0, self.canvas_y0),
            egui::vec2(self.canvas_w, self.canvas_h),
        );
        let left = self.canvas_x0 + ((action.ts as f64 - self.t_left) / self.upp) as f32;
        let width = (action.dur as f64 / self.upp) as f32;
        let top = self.canvas_y0 + action.lane as f32 * self.row_h - self.scroll;
        let bar = egui::Rect::from_min_size(
            egui::pos2(left, top),
            egui::vec2(width.max(1.0), self.row_h),
        );
        let shown = bar.intersect(plot);
        shown.is_positive().then_some(shown)
    }

    fn say(&mut self, said: String) {
        self.toast = Some((said, Instant::now()));
    }
}

/// Why a window with no command in it selects and shows nothing.
const NO_COMMAND: &str = "no command is open: open one first";

impl Driven for App {
    fn draw(&mut self, ui: &mut egui::Ui) {
        self.drawn(ui);
    }

    fn state(&self) -> serde_json::Value {
        match &self.state {
            State::Ready(ready) => ready.state(),
            State::Loading { path, .. } => {
                serde_json::json!({ "showing": "opening", "opening": path })
            }
            State::Empty(_) => serde_json::json!({ "showing": "nothing" }),
        }
    }

    fn at_rest(&self) -> bool {
        match &self.state {
            State::Ready(ready) => ready.at_rest(),
            State::Loading { .. } => false,
            State::Empty(_) => true,
        }
    }

    fn open(&mut self, what: &str) -> Result<String, String> {
        match &mut self.state {
            State::Ready(ready) => ready.open(what),
            State::Loading { path, .. } => Err(format!(
                "{path} is being opened: wait for it, then ask again"
            )),
            State::Empty(_) => {
                // with nothing on screen to say which checkout this is, it is the one retrace
                // was started in
                let root = std::env::current_dir().unwrap_or_default();
                let request =
                    open::typed_request(what, &root).ok_or_else(|| names_nothing(what))?;
                let said = format!("opening {}", request.label());
                self.state = self.begin(request, true);
                Ok(said)
            }
        }
    }

    fn open_failure(&self) -> Option<String> {
        match &self.state {
            State::Ready(ready) => ready.open_failure(),
            State::Empty(Some(open::Notice::Failed(why))) => Some(why.clone()),
            State::Empty(_) | State::Loading { .. } => None,
        }
    }

    fn select(&mut self, action: &str) -> Result<String, String> {
        match &mut self.state {
            State::Ready(ready) => Driven::select(ready.as_mut(), action),
            State::Loading { .. } | State::Empty(_) => Err(NO_COMMAND.to_owned()),
        }
    }

    fn show(&mut self, from: f64, to: f64) -> Result<String, String> {
        match &mut self.state {
            State::Ready(ready) => ready.show(from, to),
            State::Loading { .. } | State::Empty(_) => Err(NO_COMMAND.to_owned()),
        }
    }

    fn selection(&self) -> Option<egui::Rect> {
        match &self.state {
            State::Ready(ready) => ready.selection(),
            State::Loading { .. } | State::Empty(_) => None,
        }
    }

    fn say(&mut self, said: String) {
        if let State::Ready(ready) = &mut self.state {
            ready.say(said);
        }
    }
}

/// What there is to select on the timeline of a command, for the answers of `select`: one
/// of them, and many. A command may have run tests, and may have bars of its own work
/// there.
fn selectable(tests: bool, own_work: bool) -> (&'static str, &'static str) {
    match (tests, own_work) {
        (false, false) => ("action", "actions"),
        (true, false) => ("action or test", "actions and tests"),
        (false, true) => (
            "action or part of the command's own work",
            "actions and parts of the command's own work",
        ),
        (true, true) => (
            "action, test or part of the command's own work",
            "actions, tests and parts of the command's own work",
        ),
    }
}

#[cfg(test)]
impl Driver {
    /// A driver whose window is in a program's hands until [`Self::let_go`], for a test of what
    /// such a window refuses.
    pub(crate) fn holding(ctx: &egui::Context) -> Self {
        let driver = Self::install(ctx);
        driver.lock().acting = true;
        driver
    }

    /// Takes the window out of a program's hands.
    pub(crate) fn let_go(&self) {
        self.lock().acting = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_names_what_the_timeline_of_the_command_has() {
        // a checkout whose lines end in another way has the same words
        let manuals = crate::with_each_line_end(include_str!("../../docs/driving.md"));
        for (tests, steps, one, many) in [
            (false, false, "action", "actions"),
            (true, false, "action or test", "actions and tests"),
            (
                false,
                true,
                "action or part of the command's own work",
                "actions and parts of the command's own work",
            ),
            (
                true,
                true,
                "action, test or part of the command's own work",
                "actions, tests and parts of the command's own work",
            ),
        ] {
            assert_eq!(selectable(tests, steps), (one, many));
            // the manual has each, on one line or over two
            for manual in &manuals {
                let manual = manual.split_whitespace().collect::<Vec<_>>().join(" ");
                for says in [one, many] {
                    assert!(manual.contains(says), "docs/driving.md: {says}");
                }
            }
        }
    }
    use crate::gui::scanned;

    /// The window's title is what the window was told to put in its title bar. The window
    /// system is asked only where the driver was told none, and an empty answer, which is all
    /// that some give, is no title.
    #[test]
    fn the_title_is_what_the_window_was_told_and_never_empty() {
        let ctx = egui::Context::default();
        let draw = |title: Option<&str>| {
            let window = egui::ViewportInfo {
                title: title.map(str::to_owned),
                ..Default::default()
            };
            let input = egui::RawInput {
                viewports: std::iter::once((egui::ViewportId::ROOT, window)).collect(),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |_| {});
            out.textures_delta.clear();
        };
        let driver = Driver::install(&ctx);
        draw(None);
        assert_eq!(driver.title(&ctx), "retrace");
        draw(Some(""));
        assert_eq!(driver.title(&ctx), "retrace", "an empty title is none");
        draw(Some("as the window system has it"));
        assert_eq!(driver.title(&ctx), "as the window system has it");
        let driver = driver.titled("retrace \u{2014} a command");
        assert_eq!(driver.title(&ctx), "retrace \u{2014} a command");
    }

    /// A window is taken to be drawn unless the window system says that it is covered by
    /// another window or minimized. Not every window system says.
    /// Once "Stop it" was pressed, no program can drive the window. The strip says so for a
    /// while, and is then no longer drawn.
    #[test]
    fn the_strip_says_that_it_was_stopped_for_a_while_and_then_goes() {
        const NO_LONGER: &str = "Programs can no longer drive this window.";
        let ctx = egui::Context::default();
        let driver = Driver::install(&ctx);
        let says = |driver: &Driver, words: &str| {
            let size = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 200.0));
            let input = egui::RawInput {
                screen_rect: Some(size),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| driver.banner(ui));
            output.textures_delta.clear();
            driver.lock().tree.says(words)
        };
        assert!(says(&driver, "can drive this window"));
        assert!(can_be_driven(&ctx));
        // Long enough to be read, where nobody says otherwise.
        assert_eq!(driver.lock().strip_stays, STRIP_STAYS);
        assert!(STRIP_STAYS >= Duration::from_secs(3));

        // However slow the machine: the hour is not up by the next line.
        let driver = driver.strip_stays(Duration::from_secs(3600));
        driver.stop(STOPPED);
        assert!(!can_be_driven(&ctx));
        assert!(says(&driver, NO_LONGER), "it says so for a while");
        let driver = driver.strip_stays(Duration::ZERO);
        assert!(!says(&driver, NO_LONGER), "and then it goes");
        assert!(!says(&driver, "window"), "all of it");
    }

    #[test]
    fn a_window_is_not_drawn_only_where_the_window_system_says_so() {
        let ctx = egui::Context::default();
        let told = |minimized, occluded| {
            let window = egui::ViewportInfo {
                minimized,
                occluded,
                ..Default::default()
            };
            let input = egui::RawInput {
                viewports: std::iter::once((egui::ViewportId::ROOT, window)).collect(),
                ..Default::default()
            };
            drop(ctx.run_logic(&input, |_| {}));
            unseen(&ctx)
        };
        assert!(
            !told(None, None),
            "nothing is said: it is taken to be drawn"
        );
        assert!(!told(Some(false), Some(false)));
        assert!(told(Some(false), Some(true)), "covered by another window");
        assert!(told(Some(true), Some(false)), "minimized");
        assert!(told(Some(true), None));
        assert!(!told(Some(false), None));
    }

    /// What the made-up window's frame number `asks_on` asks of the window system.
    const ASKED: &str = "as the frame asked";

    /// What its frame number `titles_on` asks of it.
    const ASKED_LATER: &str = "as a later frame asked";

    /// A window of a few words, which counts the frames that it draws.
    #[derive(Default)]
    struct Words {
        drawn: u32,
        /// This frame writes letters that no frame wrote before, asks the window system for
        /// a title, and makes a texture that it is done with at once. What is asked of the
        /// window system takes another frame, as something that has just come up does.
        asks_on: u32,
        /// Up to this frame, each frame asks for another at once, as what has just come up
        /// does until it has found its size.
        moves_until: u32,
        /// This frame asks the window system for another title, and writes letters that no
        /// frame wrote before.
        titles_on: u32,
        /// How many frames were told that a key went down.
        keys: u32,
        /// How many files the last frame was told are held over the window, and how many
        /// that were dropped on it.
        files: (usize, usize),
        /// Whether the window is at work on something: it is not at rest.
        busy: bool,
    }

    impl Driven for Words {
        fn state(&self) -> serde_json::Value {
            serde_json::json!({ "showing": "nothing" })
        }

        fn at_rest(&self) -> bool {
            !self.busy
        }

        fn open(&mut self, what: &str) -> Result<String, String> {
            Err(format!("{what} is not opened here"))
        }

        fn open_failure(&self) -> Option<String> {
            None
        }

        fn select(&mut self, action: &str) -> Result<String, String> {
            Err(format!("no action is named {action}"))
        }

        fn show(&mut self, _: f64, _: f64) -> Result<String, String> {
            Err("no command is open".to_owned())
        }

        fn selection(&self) -> Option<egui::Rect> {
            None
        }

        fn say(&mut self, _: String) {}

        fn draw(&mut self, ui: &mut egui::Ui) {
            self.drawn += 1;
            if ui.input(|input| input.key_pressed(egui::Key::A)) {
                self.keys += 1;
            }
            self.files =
                ui.input(|input| (input.raw.hovered_files.len(), input.raw.dropped_files.len()));
            ui.label("a window of a few words");
            if self.drawn == self.asks_on {
                ui.label("0123456789");
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Title(ASKED.to_owned()));
                let red = egui::ColorImage::filled([1, 1], egui::Color32::RED);
                drop(
                    ui.ctx()
                        .load_texture("done with at once", red, Default::default()),
                );
            }
            if self.drawn == self.titles_on {
                ui.label("abcdefghij");
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Title(ASKED_LATER.to_owned()));
            }
            if self.drawn <= self.moves_until {
                ui.ctx().request_repaint();
            }
        }
    }

    /// A file that is dropped on the made-up window.
    #[derive(Debug)]
    struct Dropped;

    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &std::path::Path {
            std::path::Path::new("dropped")
        }

        fn bytes(&self) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
    }

    /// Draws no window: hands back one color at the size it is asked for, and keeps what
    /// it was asked.
    #[derive(Clone, Default)]
    struct Flat {
        drawn: Arc<Mutex<Vec<Drew>>>,
        freed: Arc<Mutex<Vec<egui::TextureId>>>,
        /// What a driver shares, whose lock is tried while a picture is drawn, where a test
        /// names one. It is not kept from going: the driver holds this.
        watched: Arc<std::sync::OnceLock<std::sync::Weak<Mutex<Shared>>>>,
    }

    /// What a picture was drawn from.
    #[derive(Clone, Debug)]
    struct Drew {
        /// What the window's clock said.
        at: f64,
        /// How many shapes the pass put out.
        shapes: usize,
        /// The textures that the pass handed out to be drawn with.
        textures: Vec<egui::TextureId>,
        /// How wide and how tall the picture is, in pixels.
        pixels: [usize; 2],
        /// Whether the driver that is watched held its lock meanwhile.
        held: bool,
    }

    impl Flat {
        fn drawn(&self) -> Vec<Drew> {
            self.drawn.lock().unwrap().clone()
        }
    }

    impl Draws for Flat {
        fn picture(
            &self,
            ctx: &egui::Context,
            output: &egui::FullOutput,
        ) -> Result<Picture, String> {
            let size = ctx.viewport_rect().size() * output.pixels_per_point;
            let (width, height) = (size.x.round() as usize, size.y.round() as usize);
            let watched = self.watched.get().and_then(std::sync::Weak::upgrade);
            let held = watched.is_some_and(|shared| {
                matches!(shared.try_lock(), Err(std::sync::TryLockError::WouldBlock))
            });
            self.drawn.lock().unwrap().push(Drew {
                at: ctx.input(|input| input.time),
                shapes: output.shapes.len(),
                textures: output.textures_delta.set.keys().copied().collect(),
                pixels: [width, height],
                held,
            });
            Picture::new(width, height, [10, 20, 30].repeat(width * height))
                .ok_or_else(|| "a window of no size".to_owned())
        }

        fn free(&self, textures: &[egui::TextureId]) {
            self.freed.lock().unwrap().extend(textures);
        }
    }

    /// What the window system says of a window of 400 by 200 points on a screen of two
    /// pixels to a point, in view or covered by another window.
    fn told(covered: bool) -> egui::RawInput {
        let size = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 200.0));
        let window = egui::ViewportInfo {
            native_pixels_per_point: Some(2.0),
            minimized: Some(false),
            occluded: Some(covered),
            ..Default::default()
        };
        egui::RawInput {
            screen_rect: Some(size),
            viewports: std::iter::once((egui::ViewportId::ROOT, window)).collect(),
            ..Default::default()
        }
    }

    /// One frame of the window in view, at `time` on its clock. Returns the textures that
    /// the frame handed over to be painted with.
    fn frame(
        ctx: &egui::Context,
        driver: &Driver,
        window: &mut Words,
        time: f64,
    ) -> Vec<egui::TextureId> {
        let input = egui::RawInput {
            time: Some(time),
            ..told(false)
        };
        frame_of(ctx, driver, window, input)
    }

    /// One frame of the window in view, which is told `input`. Returns the textures that
    /// the frame handed over to be painted with.
    fn frame_of(
        ctx: &egui::Context,
        driver: &Driver,
        window: &mut Words,
        input: egui::RawInput,
    ) -> Vec<egui::TextureId> {
        let mut output = ctx.run_ui(input, |ui| {
            driver.serve(ui.ctx(), window);
            window.draw(ui);
        });
        let handed_over = output.textures_delta.set.keys().copied().collect();
        output.textures_delta.clear();
        handed_over
    }

    /// As eframe has it for a window that is not in view: no pass, and the window is told
    /// to go on with what it does. The tick is at `now`.
    fn tick(
        ctx: &egui::Context,
        driver: &Driver,
        window: &mut Words,
        now: Instant,
    ) -> egui::LogicOutput {
        ctx.run_logic(&told(true), |ctx| {
            assert!(unseen(ctx));
            driver.serve_unseen_at(ctx, window, now);
        })
    }

    /// For a tick: no time has gone by for the window since its last pass. A moment before
    /// that pass counts as none.
    fn at_once() -> Instant {
        let now = Instant::now();
        now.checked_sub(Duration::from_secs(1)).unwrap_or(now)
    }

    /// For a tick: what had just come up has long since faded in.
    fn later() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    /// A time for the next frame of a window in view: `seconds` after its last pass.
    fn after(ctx: &egui::Context, seconds: f64) -> f64 {
        ctx.input(|input| input.time) + seconds
    }

    /// The picture in `reply` is `width` by `height` of the one color that [`Flat`] draws.
    fn is_flat(reply: &Reply, width: usize, height: usize) {
        let shot = drive::Shot::of(reply).unwrap_or_else(|| panic!("no picture: {reply:?}"));
        assert_eq!((shot.width, shot.height), (width, height));
        let flat = Picture::new(width, height, [10, 20, 30].repeat(width * height)).unwrap();
        assert!(shot.png == flat.png(), "the picture is what was drawn");
    }

    /// A picture is drawn from what a pass of the window puts out: the pass by which what
    /// had just come up has had its time to fade in. It is handed over at the window's size
    /// in points.
    #[test]
    fn a_picture_is_drawn_from_a_pass_once_what_fades_in_is_there() {
        let ctx = egui::Context::default();
        let mut window = Words::default();
        let driver = Driver::install(&ctx);

        // A window that was given nothing to draw with says so at once.
        let answer = driver.submit(Request::Shot);
        frame(&ctx, &driver, &mut window, 0.0);
        let reply = answer.try_recv().expect("answered in the frame");
        assert_eq!(reply.error.as_deref(), Some(NO_RENDERER));

        let flat = Flat::default();
        let driver = driver.draws_with(flat.clone());
        let answer = driver.submit(Request::Shot);
        let mut answered = None;
        for tenth in 10..30 {
            let time = f64::from(tenth) / 10.0;
            frame(&ctx, &driver, &mut window, time);
            if let Ok(reply) = answer.try_recv() {
                answered = Some((time, reply));
                break;
            }
        }
        let (time, reply) = answered.expect("the window answers");
        let drawn = flat.drawn();
        let [Drew { at, shapes, .. }] = drawn[..] else {
            panic!("drawn once: {drawn:?}");
        };
        // The request is taken up at 1.0 and gone on with at 1.1. What fades takes 0.2, and
        // one and a half times that is given: the first frame after 1.4.
        assert!((1.39..=1.51).contains(&at), "drawn at {at}");
        assert!(
            (time - at - 0.1).abs() < 0.01,
            "answered a frame later: {time}"
        );
        assert!(shapes > 0, "the pass had the window's words to draw");
        // drawn at 800 pixels by 400, two to a point
        is_flat(&reply, 400, 200);
        assert!(
            flat.freed.lock().unwrap().is_empty(),
            "whoever paints the window lets go of what its own passes are done with"
        );
    }

    /// A window that is not in view has no pass, and draws itself in one of the driver's
    /// own for a picture. What that pass asked of the window system, and what it changed of
    /// the textures, goes on to whoever runs the window.
    #[test]
    fn a_window_that_is_not_in_view_draws_itself_for_a_picture() {
        let ctx = egui::Context::default();
        let flat = Flat::default();
        let driver = Driver::install(&ctx).draws_with(flat.clone());
        let mut window = Words::default();
        frame(&ctx, &driver, &mut window, 1.0);
        // The last frame in view is told of a key that went down, of a file held over the
        // window and of one dropped on it.
        let busy = egui::RawInput {
            time: Some(1.5),
            events: vec![egui::Event::Key {
                key: egui::Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            hovered_files: vec![egui::HoveredFile::default()],
            dropped_files: vec![Arc::new(Dropped)],
            ..told(false)
        };
        frame_of(&ctx, &driver, &mut window, busy);
        assert_eq!((window.drawn, window.keys, window.files), (2, 1, (1, 1)));

        // Out of view, nothing draws it unasked.
        let nothing = tick(&ctx, &driver, &mut window, at_once());
        assert_eq!(window.drawn, 2);
        assert!(nothing.viewport_commands.is_empty());

        // Nothing in it moves: one pass, and the picture is of that. The pass is told of
        // nothing pressed, held or dropped: what the last frame was told is not told again.
        let answer = driver.submit(Request::Shot);
        let still = tick(&ctx, &driver, &mut window, at_once());
        assert_eq!((window.drawn, window.keys, window.files), (3, 1, (0, 0)));
        let reply = answer.try_recv().expect("answered in the same tick");
        is_flat(&reply, 400, 200);
        let drawn = flat.drawn();
        let [Drew { at, shapes, .. }] = drawn[..] else {
            panic!("drawn once: {drawn:?}");
        };
        assert!((1.5..1.6).contains(&at), "on the window's clock: {at}");
        assert!(shapes > 0);
        assert!(flat.freed.lock().unwrap().is_empty());
        assert!(
            still.platform_output.accesskit_update.is_some(),
            "what the pass says the window holds is passed on"
        );

        // The next pass asks something of the window system, which takes another pass, as
        // something that has just come up and fades in does. The picture is of that second
        // pass, once it is due: here five seconds on, by the window's clock.
        window.asks_on = 4;
        let answer = driver.submit(Request::Shot);
        let passed_on = tick(&ctx, &driver, &mut window, at_once());
        assert_eq!(window.drawn, 4);
        assert!(answer.try_recv().is_err(), "not of the first pass");
        drop(tick(&ctx, &driver, &mut window, at_once()));
        assert_eq!(window.drawn, 4, "no pass before it is due");
        drop(tick(&ctx, &driver, &mut window, later()));
        assert_eq!(window.drawn, 5);
        let reply = answer.try_recv().expect("answered once it is due");
        is_flat(&reply, 400, 200);
        let drawn = flat.drawn();
        assert_eq!(drawn.len(), 2, "no picture of the first of the two");
        assert!(
            (6.5..60.0).contains(&drawn[1].at),
            "the clock went on: {drawn:?}"
        );

        // What has just come up takes a few passes to find its size, each asking for the
        // next. Once the picture is due, they are run one after the other, and the picture
        // is of the first after which no other is called for.
        window.moves_until = window.drawn + 3;
        window.titles_on = window.drawn + 2;
        let answer = driver.submit(Request::Shot);
        drop(tick(&ctx, &driver, &mut window, at_once()));
        assert_eq!(window.drawn, 6, "one pass, which asks for another");
        let in_a_row = tick(&ctx, &driver, &mut window, later());
        // Two more that ask for another. egui calls for one more pass after any that asked,
        // for what it drew to settle. Then one that nothing called for another after.
        assert_eq!(window.drawn, 10);
        is_flat(&answer.try_recv().expect("answered"), 400, 200);
        let drawn = flat.drawn();
        assert_eq!(drawn.len(), 3, "a picture of the last pass alone");
        // Each pass of the driver's own sets the window's clock, as a pass in view does:
        // the clock is another five seconds on, and does not go back.
        assert!((11.5..60.0).contains(&drawn[2].at), "{drawn:?}");
        // What a pass in the middle of them asked of the window system is passed on, once.
        let asked: Vec<&egui::ViewportCommand> =
            in_a_row.viewport_commands.values().flatten().collect();
        assert!(
            matches!(asked[..], [egui::ViewportCommand::Title(title)] if title == ASKED_LATER),
            "{asked:?}"
        );
        // The letters that the same pass added to the fonts are among what the last pass
        // hands out: the picture is drawn with them.
        assert_eq!(
            drawn[2].textures,
            [egui::TextureId::default()],
            "the fonts' texture"
        );
        // Something that never comes to rest is drawn so many times, and no more.
        window.moves_until = u32::MAX;
        let answer = driver.submit(Request::Shot);
        drop(tick(&ctx, &driver, &mut window, at_once()));
        drop(tick(&ctx, &driver, &mut window, later()));
        assert_eq!(window.drawn, 10 + 1 + UNSEEN_PASSES);
        is_flat(&answer.try_recv().expect("answered"), 400, 200);
        window.moves_until = 0;

        // What the first pass of the second picture asked of the window system was passed
        // on.
        let titles: Vec<&egui::ViewportCommand> =
            passed_on.viewport_commands.values().flatten().collect();
        assert!(
            matches!(titles[..], [egui::ViewportCommand::Title(title)] if title == ASKED),
            "{titles:?}"
        );
        assert!(
            passed_on.platform_output.accesskit_update.is_some(),
            "and so was what it says the window holds"
        );
        // The texture that the pass was done with is let go of, and no other.
        let freed = flat.freed.lock().unwrap().clone();
        assert_eq!(freed.len(), 1, "{freed:?}");
        assert!(!freed.contains(&egui::TextureId::default()));
        // The letters that the pass added to the fonts are handed over by the next pass
        // that whoever paints the window runs.
        let next = after(&ctx, 0.5);
        let handed_over = frame(&ctx, &driver, &mut window, next);
        assert_eq!(
            handed_over,
            [egui::TextureId::default()],
            "the fonts' texture"
        );

        // A picture that was under way as the window went out of view is not given up on.
        let next = after(&ctx, 0.5);
        frame(&ctx, &driver, &mut window, next);
        let answer = driver.submit(Request::Shot);
        let next = after(&ctx, 0.1);
        frame(&ctx, &driver, &mut window, next);
        assert!(answer.try_recv().is_err(), "under way");
        drop(tick(&ctx, &driver, &mut window, at_once()));
        is_flat(&answer.try_recv().expect("drawn out of view"), 400, 200);

        // One that was drawn from the window's last pass in view is the picture: the window
        // is not drawn again for it.
        let answer = driver.submit(Request::Shot);
        for wait in [0.5, 0.1, 0.5] {
            // taken up, gone on with, and due
            let next = after(&ctx, wait);
            frame(&ctx, &driver, &mut window, next);
        }
        assert!(answer.try_recv().is_err(), "drawn, and not answered yet");
        let (pictures, passes) = (flat.drawn().len(), window.drawn);
        drop(tick(&ctx, &driver, &mut window, at_once()));
        is_flat(&answer.try_recv().expect("answered out of view"), 400, 200);
        assert_eq!(
            (flat.drawn().len(), window.drawn),
            (pictures, passes),
            "the picture that was drawn in view"
        );

        // One that is still waited for by the time the program has given up on its answer is
        // given up on here too.
        window.moves_until = window.drawn + 1;
        let answer = driver.submit(Request::Shot);
        drop(tick(&ctx, &driver, &mut window, at_once()));
        assert!(answer.try_recv().is_err(), "waited for");
        let an_hour_on = Instant::now() + Duration::from_secs(3600);
        drop(tick(&ctx, &driver, &mut window, an_hour_on));
        let reply = answer.try_recv().expect("answered");
        assert_eq!(reply.error.as_deref(), Some(TOO_LONG));
        window.moves_until = 0;

        // And the next passes in view find no picture left to draw.
        let before = flat.drawn().len();
        let next = after(&ctx, 0.5);
        frame(&ctx, &driver, &mut window, next);
        let next = after(&ctx, 0.1);
        frame(&ctx, &driver, &mut window, next);
        assert_eq!(flat.drawn().len(), before);
    }

    /// A window that has never been drawn is drawn at the size that the window system gives
    /// for it. Where it gives none, the window says why there is no picture.
    #[test]
    fn a_window_that_was_never_drawn_is_drawn_at_the_size_the_window_system_gives() {
        let ctx = egui::Context::default();
        let flat = Flat::default();
        let driver = Driver::install(&ctx).draws_with(flat.clone());
        let mut window = Words::default();

        let answer = driver.submit(Request::Shot);
        drop(tick(&ctx, &driver, &mut window, at_once()));
        let reply = answer.try_recv().expect("answered in the tick");
        assert_eq!(reply.error.as_deref(), Some(NO_SIZE_YET));
        assert_eq!(window.drawn, 0);

        let mut sized = told(true);
        let size = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(600.0, 300.0));
        sized
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .inner_rect = Some(size);
        let answer = driver.submit(Request::Shot);
        drop(ctx.run_logic(&sized, |ctx| {
            driver.serve_unseen_at(ctx, &mut window, at_once());
        }));
        // The first pass that anything has asks for a second: the picture is of that.
        assert!(answer.try_recv().is_err());
        drop(ctx.run_logic(&sized, |ctx| {
            driver.serve_unseen_at(ctx, &mut window, later());
        }));
        is_flat(&answer.try_recv().expect("answered"), 600, 300);
        assert_eq!(window.drawn, 2);

        // A pass of the window is under way: no other is begun inside it, and the frame
        // that is being drawn serves the program.
        let answer = driver.submit(Request::Shot);
        let covered = egui::RawInput {
            time: Some(after(&ctx, 0.5)),
            ..sized.clone()
        };
        let mut output = ctx.run_ui(covered, |ui| {
            assert!(unseen(ui.ctx()));
            driver.serve_unseen(ui.ctx(), &mut window);
            assert_eq!(window.drawn, 2, "no pass inside a pass");
            driver.serve(ui.ctx(), &mut window);
            window.draw(ui);
        });
        output.textures_delta.clear();
        assert!(answer.try_recv().is_err(), "under way, as in any frame");
    }

    /// A key that the made-up window counts, as a program asks for it.
    fn key_a() -> Request {
        Request::Key {
            keys: "a".to_owned(),
        }
    }

    /// A press must not happen long after it was asked for. What a request still had to
    /// put into the window's input when whoever asked stopped waiting is not put in,
    /// whenever the next frame comes.
    #[test]
    fn what_a_request_that_ran_out_of_time_had_still_to_send_is_not_sent() {
        let ctx = egui::Context::default();
        let driver = Driver::install(&ctx);
        let mut window = Words::default();
        frame(&ctx, &driver, &mut window, 1.0);

        let answer = driver.submit(key_a());
        // taken up, and then put where the next frame's input is taken from
        frame(&ctx, &driver, &mut window, 1.1);
        frame(&ctx, &driver, &mut window, 1.2);
        assert_eq!(driver.lock().outbox.len(), 1);
        assert_eq!(window.keys, 0);
        // No frame comes for so long that whoever asked has stopped waiting.
        driver
            .lock()
            .under_way
            .as_mut()
            .expect("the request is under way")
            .asked
            .expires = Instant::now();
        frame(&ctx, &driver, &mut window, 1.3);
        assert_eq!(window.keys, 0, "the key is not pressed");
        let reply = answer.try_recv().expect("answered");
        assert_eq!(reply.error.as_deref(), Some(TOO_LONG));
        frame(&ctx, &driver, &mut window, 1.4);
        assert_eq!(window.keys, 0, "nor is it later");
        assert!(driver.lock().outbox.is_empty());

        // One that is in time is pressed, once.
        let answer = driver.submit(key_a());
        for tenth in 15..30 {
            frame(&ctx, &driver, &mut window, f64::from(tenth) / 10.0);
        }
        assert!(answer.try_recv().expect("answered").ok);
        assert_eq!(window.keys, 1);
    }

    /// A press of the person's own is theirs to finish. While a button of the mouse is
    /// down, nothing of a program's goes into the window's input: a pointer that a program
    /// moved under the press would make it no click. What waits goes in once the button is
    /// up, and the request is answered after that.
    #[test]
    fn nothing_of_a_programs_goes_in_while_the_person_holds_a_button_down() {
        let ctx = egui::Context::default();
        let driver = Driver::install(&ctx);
        let mut window = Words::default();
        frame(&ctx, &driver, &mut window, 1.0);

        let answer = driver.submit(key_a());
        frame(&ctx, &driver, &mut window, 1.1);
        frame(&ctx, &driver, &mut window, 1.2);
        assert_eq!(driver.lock().outbox.len(), 1);

        let at = egui::pos2(50.0, 50.0);
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let told_of = |time: f64, events: Vec<egui::Event>| egui::RawInput {
            time: Some(time),
            events,
            ..told(false)
        };
        // The button goes down in the frame that the key would have gone in with.
        let down = told_of(1.3, vec![egui::Event::PointerMoved(at), button(true)]);
        frame_of(&ctx, &driver, &mut window, down);
        assert_eq!(window.keys, 0, "not in the frame of the press");
        for tenth in 14..20 {
            frame(&ctx, &driver, &mut window, f64::from(tenth) / 10.0);
        }
        assert_eq!(window.keys, 0, "not while the button is down");
        assert!(answer.try_recv().is_err(), "the request waits");
        assert!(
            driver.in_hands(),
            "and the window is in the program's hands"
        );
        frame_of(
            &ctx,
            &driver,
            &mut window,
            told_of(2.0, vec![button(false)]),
        );
        assert_eq!(
            window.keys, 0,
            "not in the frame that the button goes up in"
        );

        frame(&ctx, &driver, &mut window, 2.1);
        assert_eq!(window.keys, 1, "once the button is up");
        for tenth in 22..30 {
            frame(&ctx, &driver, &mut window, f64::from(tenth) / 10.0);
        }
        let reply = answer.try_recv().expect("answered");
        assert_eq!(reply.says(), Some("pressed a"));
        assert_eq!(window.keys, 1);

        // A key that waits for the person's button until whoever asked for it has stopped
        // waiting is not pressed once the button is up.
        let answer = driver.submit(key_a());
        frame(&ctx, &driver, &mut window, 3.0);
        frame(&ctx, &driver, &mut window, 3.1);
        assert_eq!(driver.lock().outbox.len(), 1);
        frame_of(&ctx, &driver, &mut window, told_of(3.2, vec![button(true)]));
        // The time runs out in a frame that has taken its input already.
        let mut output = ctx.run_ui(told_of(3.3, Vec::new()), |ui| {
            driver
                .lock()
                .under_way
                .as_mut()
                .expect("the request is under way")
                .asked
                .expires = Instant::now();
            driver.serve(ui.ctx(), &mut window);
            window.draw(ui);
        });
        output.textures_delta.clear();
        let reply = answer.try_recv().expect("answered");
        assert_eq!(
            reply.error.as_deref(),
            Some(HELD),
            "and the program is told why"
        );
        frame_of(
            &ctx,
            &driver,
            &mut window,
            told_of(3.4, vec![button(false)]),
        );
        frame(&ctx, &driver, &mut window, 3.5);
        frame(&ctx, &driver, &mut window, 3.6);
        assert_eq!(window.keys, 1, "the key that waited is not pressed");
    }

    /// A `wait` that names no words waits until the window has come to rest, and says so
    /// if its time is up before that.
    #[test]
    fn a_wait_for_no_words_waits_until_the_window_is_at_rest() {
        let ctx = egui::Context::default();
        let driver = Driver::install(&ctx);
        let mut window = Words {
            busy: true,
            ..Words::default()
        };
        frame(&ctx, &driver, &mut window, 1.0);
        let wait = |seconds: f64| Request::Wait {
            text: None,
            gone: None,
            seconds: Some(seconds),
        };

        let answer = driver.submit(wait(100.0));
        for tenth in 11..20 {
            frame(&ctx, &driver, &mut window, f64::from(tenth) / 10.0);
        }
        assert!(answer.try_recv().is_err(), "the window is still at work");
        window.busy = false;
        frame(&ctx, &driver, &mut window, 2.0);
        let reply = answer.try_recv().expect("answered once the window rests");
        assert_eq!(reply.says(), Some("the window is at rest"));

        // No time at all is up by the frame after the one that takes the wait up.
        window.busy = true;
        let answer = driver.submit(wait(0.0));
        frame(&ctx, &driver, &mut window, 2.1);
        frame(&ctx, &driver, &mut window, 2.2);
        let reply = answer.try_recv().expect("answered once the time is up");
        assert_eq!(
            reply.error.as_deref(),
            Some("the time is up: the window is still at work")
        );
    }

    /// Whoever asked for something may leave before it is done: a `retrace ctl` that was
    /// stopped, say. Its request goes no further, what it still had to send is not sent,
    /// and the window goes on to what was asked next.
    #[test]
    fn a_request_whose_caller_left_goes_no_further() {
        let ctx = egui::Context::default();
        let driver = Driver::install(&ctx);
        let mut window = Words::default();
        frame(&ctx, &driver, &mut window, 1.0);
        let an_hour = Duration::from_secs(3600);

        // One that is under way, with its key still to go in.
        let (_, left) = driver.submit_for(key_a(), an_hour);
        frame(&ctx, &driver, &mut window, 1.1);
        frame(&ctx, &driver, &mut window, 1.2);
        assert_eq!(driver.lock().outbox.len(), 1);
        left.store(true, Ordering::SeqCst);
        let next = driver.submit(Request::State);
        frame(&ctx, &driver, &mut window, 1.3);
        assert_eq!(window.keys, 0, "the key is not pressed");
        assert!(driver.lock().under_way.is_none(), "it is given up");
        frame(&ctx, &driver, &mut window, 1.4);
        assert!(next.try_recv().expect("the next is answered").ok);
        assert_eq!(window.keys, 0, "nor is it later");

        // One that waits behind another is never started.
        let under_way = driver.submit(Request::Wait {
            text: Some("words that never show".to_owned()),
            gone: None,
            seconds: Some(100.0),
        });
        frame(&ctx, &driver, &mut window, 2.0);
        let (behind, left) = driver.submit_for(key_a(), an_hour);
        left.store(true, Ordering::SeqCst);
        frame(&ctx, &driver, &mut window, 2.1);
        assert!(driver.lock().waiting.is_empty(), "it is out of the line");
        driver.stop(STOPPED);
        assert_eq!(
            under_way.try_recv().expect("answered").error.as_deref(),
            Some(STOPPED)
        );
        assert!(behind.try_recv().is_err(), "nobody answers it");
        frame(&ctx, &driver, &mut window, 2.2);
        frame(&ctx, &driver, &mut window, 2.3);
        assert_eq!(window.keys, 0);

        // One whose caller stays is carried out.
        let ctx = egui::Context::default();
        let driver = Driver::install(&ctx);
        frame(&ctx, &driver, &mut window, 1.0);
        let (stays, _there) = driver.submit_for(key_a(), an_hour);
        for tenth in 11..30 {
            frame(&ctx, &driver, &mut window, f64::from(tenth) / 10.0);
        }
        assert!(stays.try_recv().expect("answered").ok);
        assert_eq!(window.keys, 1);
    }

    /// The thread that listens waits for the window's answer with the caller who asked: for
    /// as long as that caller is given, and no longer than the caller is there.
    #[test]
    fn the_answer_is_waited_for_until_the_time_is_up_or_the_caller_has_left() {
        let an_hour = Duration::from_secs(3600);
        let (reply, answer) = mpsc::channel();
        reply.send(Reply::said("pressed it")).unwrap();
        assert_eq!(
            heard(&answer, Duration::ZERO, || true),
            Some(Reply::said("pressed it")),
            "an answer that is there is the answer"
        );
        assert_eq!(
            heard(&answer, Duration::ZERO, || false),
            Some(Reply::failed(NO_ANSWER)),
            "the time is up"
        );
        // The caller is looked for again and again, and has left by the second look.
        let looks = std::cell::Cell::new(0);
        let left = || {
            looks.set(looks.get() + 1);
            looks.get() == 2
        };
        assert_eq!(heard(&answer, an_hour, left), None);
        assert_eq!(looks.get(), 2);
        // The window gave the request up, and nothing will answer it.
        drop(reply);
        assert_eq!(
            heard(&answer, an_hour, || false),
            Some(Reply::failed(NO_ANSWER))
        );
        assert!(
            drive::manual_in_a_line().contains(NO_ANSWER),
            "docs/driving.md: {NO_ANSWER}"
        );
    }

    /// One frame of a window with its strip: the program is served, the strip is drawn, and
    /// then the window. Returns how long the frame asks to be drawn again after.
    fn frame_with_strip(
        ctx: &egui::Context,
        driver: &Driver,
        window: &mut Words,
        time: f64,
    ) -> Duration {
        let input = egui::RawInput {
            time: Some(time),
            ..told(false)
        };
        let mut output = ctx.run_ui(input, |ui| {
            driver.serve(ui.ctx(), window);
            driver.banner(ui);
            window.draw(ui);
        });
        output.textures_delta.clear();
        output
            .viewport_output
            .get(&ROOT)
            .map_or(Duration::MAX, |window| window.repaint_delay)
    }

    /// The strip says what a program last did. It says "is driving" while a program is at
    /// the window, and speaks in the past once none is. Asking which window this is is
    /// nothing that a program did to it: every `retrace ctl` asks every window that.
    #[test]
    fn the_strip_speaks_in_the_past_once_no_program_is_at_the_window() {
        const CAN: &str = "A program that you run on this machine can drive this window.";
        let ctx = egui::Context::default();
        let driver = Driver::install(&ctx);
        assert_eq!(
            driver.lock().hands_off,
            HANDS_OFF,
            "where nobody says otherwise"
        );
        let mut window = Words::default();
        let mut time = 1.0;
        // Frames until the window asks for no other at once. Returns what the last asked.
        let mut settled = |driver: &Driver, window: &mut Words| {
            for _ in 0..20 {
                time += 0.1;
                let again_after = frame_with_strip(&ctx, driver, window, time);
                if !again_after.is_zero() {
                    return again_after;
                }
            }
            panic!("the window never stopped asking for another frame");
        };
        let says = |driver: &Driver, words: &str| driver.lock().tree.says(words);

        settled(&driver, &mut window);
        assert!(says(&driver, CAN));
        let hello = driver.submit(Request::Hello);
        settled(&driver, &mut window);
        assert!(hello.try_recv().expect("answered").ok);
        assert!(says(&driver, CAN), "a program has done nothing to it");
        assert!(!says(&driver, "asked which window this is"));

        // A press, and the window is in the program's hands for an hour after it.
        let driver = driver.hands_off(Duration::from_secs(3600));
        let pressed = driver.submit(key_a());
        let again_after = settled(&driver, &mut window);
        assert!(pressed.try_recv().expect("answered").ok);
        assert!(says(
            &driver,
            "A program is driving this window. Last: it pressed \u{201c}a\u{201d}."
        ));
        // Nothing else draws the window again when the hour is up, and the strip says
        // something else then: it asks for that frame.
        assert!(
            (Duration::from_secs(3500)..=Duration::from_secs(3600)).contains(&again_after),
            "{again_after:?}"
        );

        // The hour is up.
        let driver = driver.hands_off(Duration::ZERO);
        let again_after = settled(&driver, &mut window);
        assert!(says(
            &driver,
            "A program drove this window. Last: it pressed \u{201c}a\u{201d}."
        ));
        assert!(
            again_after > Duration::from_secs(3600),
            "and it has no more to say later: {again_after:?}"
        );

        // A program that only looks is at the window for as long as it takes to answer.
        let looked = driver.submit(Request::State);
        settled(&driver, &mut window);
        assert!(looked.try_recv().expect("answered").ok);
        assert!(says(
            &driver,
            "A program drove this window. Last: it asked what is open."
        ));

        // One whose request is under way is at the window.
        let waits = driver.submit(Request::Wait {
            text: Some("words that never show".to_owned()),
            gone: None,
            seconds: Some(100.0),
        });
        frame_with_strip(&ctx, &driver, &mut window, time + 0.1);
        frame_with_strip(&ctx, &driver, &mut window, time + 0.2);
        assert!(waits.try_recv().is_err(), "under way");
        assert!(says(
            &driver,
            "A program is driving this window. Last: it waited."
        ));
    }

    /// A press with the pointer goes to whatever is on top where the pointer is. The answer
    /// says of a part that it was pressed with the pointer, where it was, and a part that is
    /// disabled takes no press of either kind.
    #[test]
    fn a_press_says_whether_it_went_to_the_part_itself_or_to_where_the_pointer_was() {
        let mut tree = tree(&[
            (1, Role::Window, "", &[2, 3, 4]),
            (2, Role::Button, "Open", &[]),
            (3, Role::Label, "ready", &[]),
            (4, Role::Button, "Save", &[]),
        ]);
        if let Some(save) = tree.nodes.get_mut(&NodeId(4)) {
            save.set_disabled();
        }
        let part = |id: u64| Aim::Part(tree.found(NodeId(id)).expect("the tree has it"));
        let said = |aim: Aim, how: Press| press_steps(aim, how, &tree).map(|(_, said)| said);
        let ok = |said: &str| Ok(said.to_owned());
        let quoted = |role: &str, words: &str| format!("{role} \u{201c}{words}\u{201d}");
        let (open, ready) = (quoted("button", "Open"), quoted("label", "ready"));

        assert_eq!(said(part(2), Press::Part), ok(&format!("pressed {open}")));
        assert_eq!(
            said(part(2), Press::Pointer),
            ok(&format!("pressed {open} with the pointer"))
        );
        assert_eq!(
            said(part(3), Press::Part),
            ok(&format!("pressed {ready} with the pointer")),
            "a label takes no press as itself"
        );
        assert_eq!(
            said(part(3), Press::Right),
            ok(&format!(
                "pressed {ready} with the second button of the mouse"
            ))
        );
        assert_eq!(
            said(part(2), Press::Double),
            ok(&format!("pressed {open} twice with the pointer"))
        );
        // A place is never pressed in another way than with the pointer.
        let place = || Aim::Place(egui::pos2(640.0, 300.0));
        assert_eq!(said(place(), Press::Part), ok("pressed the place 640,300"));
        assert_eq!(
            said(place(), Press::Pointer),
            ok("pressed the place 640,300")
        );
        assert_eq!(
            said(Aim::Selection, Press::Double),
            ok("pressed the selected action twice with the pointer")
        );

        // The part itself is asked, or the pointer goes there and presses.
        let asks = |aim: Aim, how: Press| {
            let (steps, _) = press_steps(aim, how, &tree).expect("it is pressed");
            steps
                .iter()
                .any(|step| matches!(step, Step::Send(batch) if !batch.events.is_empty()))
        };
        assert!(asks(part(2), Press::Part));
        assert!(!asks(part(2), Press::Pointer));
        assert!(!asks(part(3), Press::Part));

        for how in [Press::Part, Press::Pointer, Press::Right, Press::Double] {
            assert_eq!(
                said(part(4), how),
                Err(format!(
                    "{} is disabled: it takes no press now",
                    quoted("button", "Save")
                )),
                "{how:?}"
            );
        }
    }

    /// The manual gives the limits that a program can meet, and the words that it is told
    /// when it meets one. Each is the code's.
    #[test]
    fn the_manual_gives_the_limits_and_the_words_of_the_code() {
        let manual = drive::manual_in_a_line();
        assert_eq!(HANDS_OFF, Duration::from_secs(2));
        let patience = waited_for(&Request::State).as_secs();
        let wait_longest = drive::MAX_WAIT.as_secs();
        let opening = waited_for(&Request::Open {
            what: String::new(),
        })
        .as_secs();
        let limits = [
            "and for two seconds after, it is in the program's hands".to_owned(),
            format!("a window keeps {MAX_NOTES} notes at most"),
            format!("cut at {MAX_NOTE} characters"),
            format!("{MAX_PARTS} unless it is given"),
            format!("longer than {} bytes", drive::MAX_REQUEST_BYTES),
            format!("and {wait_longest} at most"),
            format!("within {patience} seconds"),
            format!("{opening} seconds"),
            "cut at 60 characters".to_owned(),
        ];
        let words = [
            TOO_LONG,
            HELD,
            STOPPED,
            NO_COMMAND,
            NO_ANSWER,
            "the window is covered by another window or minimized",
            "the window was closed",
            "the time is up: ",
            "the window is still at work",
            "is disabled: it takes no press now",
            "is not inside the window",
            "the command is still being opened",
            "is no longer there: look again",
            "is not a reference that look has given: look first",
            "no part says",
            "no popup is titled",
            "is not a text box",
            "no text box has the keyboard",
            "is not a number box or a slider",
            "is disabled: it takes no number now",
            "takes no number from a program",
            "is outside that",
            "it is no longer there to say what it holds",
            "is not a key",
            "is not a kind of part",
            "names nothing to open",
            "is being opened: wait for it, then ask again",
            "in their names",
            "in its name",
            "the longest of the",
            "took the oldest note away to make room",
            "no action is selected",
        ];
        for says in limits.iter().map(String::as_str).chain(words) {
            assert!(manual.contains(says), "docs/driving.md: {says}");
        }
        // every kind of part that `look` names
        let mut kinds: Vec<&str> = ROLES.iter().map(|(_, name)| *name).collect();
        kinds.extend(["part", "group"]);
        for kind in kinds {
            assert!(
                manual.contains(&format!("`{kind}`")),
                "docs/driving.md: the kind `{kind}`"
            );
        }
    }

    /// "Stop it" lets go of the socket last, with the driver's lock free and every request
    /// answered. To let go of it waits for the thread that listens, which waits for that
    /// lock and for those answers.
    #[test]
    fn stop_it_lets_go_of_the_socket_last_and_with_nothing_held() {
        let ctx = egui::Context::default();
        let driver = Driver::install(&ctx);
        let mut window = Words::default();
        frame(&ctx, &driver, &mut window, 1.0);
        let under_way = driver.submit(Request::Wait {
            text: Some("words that never show".to_owned()),
            gone: None,
            seconds: Some(100.0),
        });
        frame(&ctx, &driver, &mut window, 1.1);
        let waiting = driver.submit(Request::State);

        let mut let_go = 0;
        driver.stop_and(STOPPED, |_| {
            let_go += 1;
            assert!(driver.shared.try_lock().is_ok(), "the lock is free");
            for answer in [&under_way, &waiting] {
                let reply = answer.try_recv().expect("answered before");
                assert_eq!(reply.error.as_deref(), Some(STOPPED));
            }
        });
        assert_eq!(let_go, 1);
        assert!(!can_be_driven(&ctx));
    }

    /// A picture is handed over at the size in points that the window was drawn at. The
    /// answer goes out a frame after the picture is drawn, and the window may be another
    /// size by then: a place in the picture is still the place that it was drawn at.
    #[test]
    fn a_picture_is_at_the_size_that_the_window_was_drawn_at() {
        let ctx = egui::Context::default();
        let flat = Flat::default();
        let driver = Driver::install(&ctx).draws_with(flat.clone());
        let mut window = Words::default();
        frame(&ctx, &driver, &mut window, 1.0);

        let answer = driver.submit(Request::Shot);
        for wait in [0.5, 0.1, 0.5] {
            // taken up, gone on with, and due
            let next = after(&ctx, wait);
            frame(&ctx, &driver, &mut window, next);
        }
        let drawn = flat.drawn();
        assert_eq!(drawn.len(), 1, "{drawn:?}");
        assert_eq!(drawn[0].pixels, [800, 400]);
        assert!(answer.try_recv().is_err(), "drawn, and not answered yet");

        // The window is made smaller before the frame that answers.
        let smaller = egui::RawInput {
            time: Some(after(&ctx, 0.1)),
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(300.0, 150.0),
            )),
            ..told(false)
        };
        frame_of(&ctx, &driver, &mut window, smaller);
        assert_eq!(ctx.viewport_rect().size(), egui::vec2(300.0, 150.0));
        is_flat(&answer.try_recv().expect("answered"), 400, 200);
    }

    /// The manual says how long `shot` waits for a window that never starts on the picture.
    #[test]
    fn the_manual_says_how_long_a_picture_is_waited_for() {
        let seconds = waited_for(&Request::Shot).as_secs();
        let says = format!("After {seconds} seconds `shot` prints `not done: ");
        let manual = drive::manual_in_a_line();
        assert!(manual.contains(&says), "docs/driving.md: {says}");
    }

    /// The window system's own name for the window of these tests.
    const ROOT: egui::ViewportId = egui::ViewportId::ROOT;

    /// One tick of a window that is not in view, of which the window system says `says`:
    /// the first of a picture's, and then one by which what had just come up has faded in.
    /// Returns the answer.
    fn picture_out_of_view(
        ctx: &egui::Context,
        driver: &Driver,
        window: &mut Words,
        says: &egui::RawInput,
    ) -> Reply {
        let answer = driver.submit(Request::Shot);
        for now in [at_once(), later()] {
            drop(ctx.run_logic(says, |ctx| driver.serve_unseen_at(ctx, window, now)));
            if let Ok(reply) = answer.try_recv() {
                return reply;
            }
        }
        panic!("the window did not answer");
    }

    /// A window that is not in view is drawn as large as the window system says it is now,
    /// for the screen that it is on now. Its last pass may have had it another size, on
    /// another screen.
    #[test]
    fn a_window_that_is_not_in_view_is_drawn_as_large_as_it_is_now() {
        let ctx = egui::Context::default();
        let flat = Flat::default();
        let driver = Driver::install(&ctx).draws_with(flat.clone());
        let mut window = Words::default();
        frame(&ctx, &driver, &mut window, 1.0);
        frame(&ctx, &driver, &mut window, 1.5);
        let last = || flat.drawn().last().expect("drawn").pixels;

        // Out of view, it is made larger: 500 points by 260, where its last pass had 400
        // by 200.
        let mut larger = told(true);
        let now = egui::Rect::from_min_size(egui::pos2(30.0, 40.0), egui::vec2(500.0, 260.0));
        larger.viewports.get_mut(&ROOT).unwrap().inner_rect = Some(now);
        let reply = picture_out_of_view(&ctx, &driver, &mut window, &larger);
        is_flat(&reply, 500, 260);
        assert_eq!(last(), [1000, 520], "two pixels to a point");

        // Then it is moved to a screen of one pixel to a point.
        let mut other_screen = larger.clone();
        other_screen
            .viewports
            .get_mut(&ROOT)
            .unwrap()
            .native_pixels_per_point = Some(1.0);
        let reply = picture_out_of_view(&ctx, &driver, &mut window, &other_screen);
        is_flat(&reply, 500, 260);
        assert_eq!(last(), [500, 260]);

        // Where the window system does not say how large it is, as of a minimized window,
        // it is as large as its last pass had it.
        let reply = picture_out_of_view(&ctx, &driver, &mut window, &told(true));
        is_flat(&reply, 500, 260);
        assert_eq!(last(), [1000, 520]);

        // A pass is told a size that is a whole number of pixels, as a pass in view is. The
        // window system gives the window's place and size in pixels, over the pixels to a
        // point: 500 pixels by 300, 2 pixels in from the corner of a screen of one and a
        // half pixels to a point. Its far edge less its near edge is not quite its size.
        let mut uneven = told(true);
        let says = uneven.viewports.get_mut(&ROOT).unwrap();
        says.native_pixels_per_point = Some(1.5);
        let in_pixels = egui::Rect::from_min_size(egui::pos2(2.0, 2.0), egui::vec2(500.0, 300.0));
        says.inner_rect = Some(in_pixels / 1.5);
        let size = egui::vec2(500.0, 300.0) / 1.5;
        assert_ne!((in_pixels / 1.5).size(), size);
        let reply = picture_out_of_view(&ctx, &driver, &mut window, &uneven);
        is_flat(&reply, 333, 200);
        assert_eq!(last(), [500, 300]);
        let told_size = ctx
            .input(|input| input.raw.screen_rect)
            .map(|rect| rect.size());
        assert_eq!(told_size, Some(size));
    }

    /// The graphics card takes its time over a picture. The driver holds nothing of its
    /// own meanwhile, in view or out of it: a program that asks for something then is not
    /// kept from asking until the card is done.
    #[test]
    fn nothing_of_the_drivers_is_held_while_a_picture_is_drawn() {
        let ctx = egui::Context::default();
        let flat = Flat::default();
        let driver = Driver::install(&ctx).draws_with(flat.clone());
        assert!(flat.watched.set(Arc::downgrade(&driver.shared)).is_ok());
        let mut window = Words::default();
        frame(&ctx, &driver, &mut window, 1.0);

        let answer = driver.submit(Request::Shot);
        for wait in [0.5, 0.1, 0.5, 0.1] {
            // taken up, gone on with, due, and answered
            let next = after(&ctx, wait);
            frame(&ctx, &driver, &mut window, next);
        }
        is_flat(&answer.try_recv().expect("answered in view"), 400, 200);
        let reply = picture_out_of_view(&ctx, &driver, &mut window, &told(true));
        is_flat(&reply, 400, 200);

        let drawn = flat.drawn();
        assert_eq!(drawn.len(), 2, "{drawn:?}");
        assert!(!drawn[0].held, "in view");
        assert!(!drawn[1].held, "out of view");
        // What the test looks with sees a lock that is held.
        let held = driver.lock();
        // of no pass, and so of no size: only the look at the lock is of interest
        drop(flat.picture(&ctx, &egui::FullOutput::default()));
        drop(held);
        assert!(flat.drawn()[2].held);
    }

    #[test]
    fn a_key_is_named_as_a_person_names_it() {
        use egui::Key;
        use egui::Modifiers;
        for (keys, modifiers, key) in [
            ("cmd+f", COMMAND, Key::F),
            ("Shift+Escape", Modifiers::SHIFT, Key::Escape),
            ("esc", Modifiers::NONE, Key::Escape),
            ("enter", Modifiers::NONE, Key::Enter),
            ("left", Modifiers::NONE, Key::ArrowLeft),
            ("ctrl+alt+delete", CONTROL | Modifiers::ALT, Key::Delete),
            ("option+up", Modifiers::ALT, Key::ArrowUp),
            ("n", Modifiers::NONE, Key::N),
            ("N", Modifiers::NONE, Key::N),
            ("?", Modifiers::NONE, Key::Questionmark),
            ("]", Modifiers::NONE, Key::CloseBracket),
            ("f5", Modifiers::NONE, Key::F5),
            ("PageDown", Modifiers::NONE, Key::PageDown),
            // the plus sign is a key too
            ("+", Modifiers::NONE, Key::Plus),
            ("cmd++", COMMAND, Key::Plus),
            ("-", Modifiers::NONE, Key::Minus),
        ] {
            assert_eq!(chord(keys), Ok((modifiers, key)), "{keys}");
        }
        for (keys, why) in [
            ("hyper+f", "hyper is not a key to hold"),
            ("cmd+anykey", "anykey is not a key"),
            ("", " is not a key"),
        ] {
            let error = chord(keys).expect_err(keys);
            assert!(error.starts_with(why), "{keys}: {error}");
        }
    }

    /// A tree of nodes by hand: each with its number, its kind, the words on it and the
    /// numbers of the nodes inside it. The first is the window itself.
    fn tree(nodes: &[(u64, Role, &str, &[u64])]) -> Tree {
        Tree {
            root: nodes.first().map(|(id, ..)| NodeId(*id)),
            focus: None,
            nodes: nodes
                .iter()
                .map(|(id, role, words, children)| {
                    let mut node = accesskit::Node::new(*role);
                    if *role == Role::Label {
                        node.set_value(*words);
                    } else if !words.is_empty() {
                        node.set_label(*words);
                    }
                    if *role == Role::Button {
                        node.add_action(Action::Click);
                    }
                    node.set_children(
                        children
                            .iter()
                            .map(|child| NodeId(*child))
                            .collect::<Vec<_>>(),
                    );
                    (NodeId(*id), node)
                })
                .collect(),
        }
    }

    /// A window with one part in it, the node 2: of the kind `role`, with `words` on it,
    /// holding the number `holds`, and taking the numbers of `range` if it has one.
    fn with_a_number(role: Role, words: &str, holds: f64, range: Option<(f64, f64)>) -> Tree {
        let mut window = accesskit::Node::new(Role::Window);
        window.set_children(vec![NodeId(2)]);
        let mut part = accesskit::Node::new(role);
        if !words.is_empty() {
            part.set_label(words);
        }
        part.set_numeric_value(holds);
        if let Some((least, most)) = range {
            part.set_min_numeric_value(least);
            part.set_max_numeric_value(most);
        }
        if takes_a_number(role) {
            part.add_action(Action::SetValue);
        }
        Tree {
            root: Some(NodeId(1)),
            focus: None,
            nodes: [(NodeId(1), window), (NodeId(2), part)]
                .into_iter()
                .collect(),
        }
    }

    /// The part of [`with_a_number`].
    fn the_part(tree: &Tree) -> Found {
        tree.found(NodeId(2)).expect("the tree has the part")
    }

    #[test]
    fn a_part_that_takes_a_number_holds_it_and_one_that_only_shows_a_number_does_not() {
        let slider = the_part(&with_a_number(Role::Slider, "Step", 3.0, Some((1.0, 9.0))));
        assert_eq!(slider.called(), "slider \u{201c}Step\u{201d}");
        assert_eq!(slider.part.holds.as_deref(), Some("3"));
        assert!(slider.takes_a_number());
        // a number that is not whole is told in a few digits
        let fine = the_part(&with_a_number(Role::Slider, "", 0.1 + 0.2, None));
        assert_eq!(fine.part.holds.as_deref(), Some("0.3"));
        // a number box that says its number in words holds those words
        let mut boxed = with_a_number(Role::SpinButton, "", 100.0, None);
        boxed
            .nodes
            .get_mut(&NodeId(2))
            .expect("the tree has the part")
            .set_value("100 removals");
        let boxed = the_part(&boxed);
        assert_eq!(boxed.called(), "number box");
        assert_eq!(boxed.part.holds.as_deref(), Some("100 removals"));
        assert!(boxed.takes_a_number());
        // what only shows a number takes none, and holds none
        let progress = the_part(&with_a_number(Role::ProgressIndicator, "", 42.0, None));
        assert_eq!(progress.part.holds, None);
        assert!(!progress.takes_a_number());
    }

    #[test]
    fn a_number_is_set_in_a_part_that_takes_one_and_within_what_it_takes() {
        let tree = with_a_number(Role::Slider, "Step", 1.0, Some((1.0, 9.0)));
        let aimed = |tree: &Tree| Aim::Part(the_part(tree));
        let refused = |tree: &Tree, value: f64| {
            set_steps(aimed(tree), value, tree)
                .err()
                .expect("the number is not set")
        };
        let Ok((steps, said, set)) = set_steps(aimed(&tree), 3.0, &tree) else {
            panic!("3 is within what the slider takes");
        };
        assert_eq!(said, "set slider \u{201c}Step\u{201d} to 3");
        assert_eq!((set.part.node, set.value), (NodeId(2), 3.0));
        // one thing is sent: the part itself is asked to hold the number
        let sent: Vec<&egui::Event> = steps
            .iter()
            .filter_map(|step| match step {
                Step::Send(batch) => Some(&batch.events),
                _ => None,
            })
            .flatten()
            .collect();
        let [egui::Event::AccessKitActionRequest(asked)] = sent.as_slice() else {
            panic!("one request of the part: {sent:?}");
        };
        assert_eq!(asked.action, Action::SetValue);
        assert_eq!(asked.target_node, NodeId(2));
        assert!(
            matches!(asked.data, Some(accesskit::ActionData::NumericValue(number)) if number == 3.0)
        );
        assert!(
            matches!(steps.back(), Some(Step::Rest(SETTLE))),
            "the answer waits for what the number led to"
        );

        // both ends of what it takes are taken, and nothing past them is sent
        assert!(set_steps(aimed(&tree), 1.0, &tree).is_ok());
        assert!(set_steps(aimed(&tree), 9.0, &tree).is_ok());
        let outside = "slider \u{201c}Step\u{201d} takes 1 to 9: ";
        assert_eq!(refused(&tree, 40.0), format!("{outside}40 is outside that"));
        assert_eq!(refused(&tree, 0.5), format!("{outside}0.5 is outside that"));
        assert_eq!(refused(&tree, f64::NAN), "NaN is not a number");
        assert_eq!(refused(&tree, f64::INFINITY), "inf is not a number");
        // a part that says no end takes any number
        let open = with_a_number(Role::SpinButton, "", 100.0, None);
        assert!(set_steps(aimed(&open), -1e12, &open).is_ok());
        // and one that says one end says which
        let mut from_one = with_a_number(Role::SpinButton, "", 100.0, None);
        from_one
            .nodes
            .get_mut(&NodeId(2))
            .expect("the tree has the part")
            .set_min_numeric_value(1.0);
        assert_eq!(
            refused(&from_one, 0.0),
            "number box takes 1 or more: 0 is outside that"
        );
        let mut to_nine = with_a_number(Role::SpinButton, "", 5.0, None);
        to_nine
            .nodes
            .get_mut(&NodeId(2))
            .expect("the tree has the part")
            .set_max_numeric_value(9.0);
        assert_eq!(
            refused(&to_nine, 10.0),
            "number box takes 9 or less: 10 is outside that"
        );

        // a part that is disabled takes no number
        let mut disabled = with_a_number(Role::Slider, "Step", 1.0, Some((1.0, 9.0)));
        disabled
            .nodes
            .get_mut(&NodeId(2))
            .expect("the tree has the part")
            .set_disabled();
        assert_eq!(
            refused(&disabled, 3.0),
            "slider \u{201c}Step\u{201d} is disabled: it takes no number now"
        );
        // a slider that only the pointer moves takes none from a program
        let mut fixed = with_a_number(Role::Slider, "Step", 1.0, Some((1.0, 9.0)));
        fixed
            .nodes
            .get_mut(&NodeId(2))
            .expect("the tree has the part")
            .remove_action(Action::SetValue);
        assert_eq!(
            refused(&fixed, 3.0),
            "slider \u{201c}Step\u{201d} takes no number from a program"
        );
        // and says that it is disabled if it is that too: it may take one later
        fixed
            .nodes
            .get_mut(&NodeId(2))
            .expect("the tree has the part")
            .set_disabled();
        assert_eq!(
            refused(&fixed, 3.0),
            "slider \u{201c}Step\u{201d} is disabled: it takes no number now"
        );
        // only a number box and a slider take one: not what shows a number, a place or the
        // selected action
        let not_one = "is not a number box or a slider: a number is set in one";
        let progress = with_a_number(Role::ProgressIndicator, "", 42.0, Some((0.0, 100.0)));
        assert_eq!(refused(&progress, 50.0), format!("progress {not_one}"));
        let place = set_steps(Aim::Place(egui::pos2(10.0, 20.0)), 3.0, &tree).err();
        assert_eq!(place, Some(format!("the place 10,20 {not_one}")));
        let selection = set_steps(Aim::Selection, 3.0, &tree).err();
        assert_eq!(selection, Some(format!("the selected action {not_one}")));
    }

    #[test]
    fn the_answer_to_a_number_says_what_the_part_holds_if_that_is_another() {
        let holding = |holds: f64| with_a_number(Role::Slider, "Step", holds, Some((1.0, 9.0)));
        let set = Set {
            part: the_part(&holding(1.0)),
            value: 2.5,
        };
        assert_eq!(set.said("set it", &holding(2.5)), "set it");
        // a part of whole numbers
        assert_eq!(set.said("set it", &holding(3.0)), "set it: it holds 3");
        assert_eq!(set.said("set it", &holding(1.0)), "set it: it holds 1");
        // a part that keeps its number in fewer digits holds the number it was given
        let tenth = Set {
            part: the_part(&holding(1.0)),
            value: 0.1,
        };
        assert_eq!(tenth.said("set it", &holding(f64::from(0.1_f32))), "set it");
        assert!(same_number(1e12, 1e12 + 1.0));
        assert!(!same_number(0.0, 1e-3));
        assert!(!same_number(300.0, 301.0));
        // the part is gone, or what is there now is of another kind
        let gone = "set it: it is no longer there to say what it holds";
        let empty = Tree::default();
        assert_eq!(set.said("set it", &empty), gone);
        let another = with_a_number(Role::ProgressIndicator, "Step", 2.5, None);
        assert_eq!(set.said("set it", &another), gone);
    }

    fn outline(parts: &[Found]) -> Vec<(u16, String)> {
        parts
            .iter()
            .map(|part| (part.part.depth, part.called()))
            .collect()
    }

    #[test]
    fn the_parts_are_what_says_something_or_takes_a_press_each_as_deep_as_the_parts_around_it() {
        let tree = tree(&[
            (1, Role::Window, "", &[2, 5, 6]),
            (2, Role::GenericContainer, "", &[3, 4]),
            (3, Role::Button, "Open", &[]),
            (4, Role::Label, "ready", &[40]),
            // a label's text again, as the run it is drawn in
            (40, Role::TextRun, "ready", &[]),
            (5, Role::Window, "Critical Path", &[7]),
            (6, Role::Unknown, "", &[]),
            (7, Role::GenericContainer, "", &[8]),
            (8, Role::Button, "Open", &[]),
        ]);
        let quoted = |role: &str, words: &str| format!("{role} \u{201c}{words}\u{201d}");
        assert_eq!(
            outline(&tree.parts(false)),
            [
                (0, quoted("button", "Open")),
                (0, quoted("label", "ready")),
                (0, quoted("window", "Critical Path")),
                (1, quoted("button", "Open")),
            ],
            "what only holds parts together is no part, and adds no depth"
        );
        assert_eq!(
            outline(&tree.parts(true)),
            [
                (0, "group".to_owned()),
                (1, quoted("button", "Open")),
                (1, quoted("label", "ready")),
                (0, quoted("window", "Critical Path")),
                (1, "group".to_owned()),
                (2, quoted("button", "Open")),
                (0, "part".to_owned()),
            ]
        );
        assert_eq!(tree.windows(), ["Critical Path"]);
        assert!(tree.says("CRITICAL") && tree.says("ready") && !tree.says("gone"));

        let popup = inside(tree.parts(false), "critical path").unwrap();
        assert_eq!(
            outline(&popup),
            [
                (0, quoted("window", "Critical Path")),
                (1, quoted("button", "Open"))
            ]
        );
        let error = inside(tree.parts(false), "Help").err().unwrap();
        assert!(error.contains("the ones that are open are"), "{error}");
    }

    #[test]
    fn a_part_scrolls_when_a_scroll_bar_is_beside_what_it_is_inside() {
        let tree = tree(&[
            (1, Role::Window, "", &[2, 3]),
            (2, Role::Button, "on the bar", &[]),
            // something that scrolls: what it holds, and its scroll bar beside that
            (3, Role::GenericContainer, "", &[4, 5]),
            (4, Role::GenericContainer, "", &[6]),
            (5, Role::ScrollBar, "", &[]),
            (6, Role::Button, "in the list", &[]),
        ]);
        assert!(tree.scrolls(NodeId(6)));
        assert!(!tree.scrolls(NodeId(2)));
        assert!(
            !tree.scrolls(NodeId(5)),
            "the scroll bar is not inside what it scrolls"
        );
        assert!(!tree.scrolls(NodeId(99)), "a node the tree does not have");
    }

    #[test]
    fn a_reference_names_a_part_for_as_long_as_it_is_the_same_part() {
        let before = tree(&[
            (1, Role::Window, "", &[2, 3]),
            (2, Role::Button, "Open", &[]),
            (3, Role::Label, "3 matches", &[]),
        ]);
        let mut references = References::default();
        let parts = before.parts(false);
        assert_eq!(references.give(&parts[0]), 1);
        assert_eq!(references.give(&parts[1]), 2);
        assert_eq!(references.give(&parts[0]), 1, "a part keeps its number");
        assert_eq!(
            references.resolve(1, &before).map(|part| part.called()),
            Ok("button \u{201c}Open\u{201d}".to_owned())
        );

        let after = tree(&[
            (1, Role::Window, "", &[3]),
            (3, Role::Label, "no matches", &[]),
        ]);
        assert_eq!(
            references.resolve(1, &after).err().unwrap(),
            "@1 was button \u{201c}Open\u{201d}, and is no longer there: look again"
        );
        assert_eq!(
            references.resolve(2, &after).err().unwrap(),
            "@2 was label \u{201c}3 matches\u{201d}, and is now label \u{201c}no \
             matches\u{201d}: look again"
        );
        for never_given in [0, 3] {
            let error = references.resolve(never_given, &after).err().unwrap();
            assert!(
                error.contains("is not a reference that look has given"),
                "{error}"
            );
        }
    }

    /// How the window's code is written where it acts outside the window: it starts a
    /// program, shows a dialog of the system, removes from the cache, asks another machine,
    /// hands the system something to copy, to open or to do to the window, writes a file,
    /// or opens a socket.
    const ACTS_OUTSIDE: &[&str] = &[
        "rfd::",
        "Command::new",
        "store::remove(",
        "store::remove_all(",
        "store::trim(",
        "store::keep_under",
        "ingest::run",
        "loading::read",
        "rerun::runner",
        "runner.start",
        "remote::source",
        "Asked::start",
        "execution_fetch::run",
        ".copy_text(",
        ".copy_image(",
        ".open_url(",
        "hyperlink",
        "send_viewport_cmd",
        "prefs::save(",
        // a file that is written, or anything else done to what is on the disk
        "std::fs",
        "File::",
        "OpenOptions",
        "std::io::Write",
        ".write_all(",
        "write_new_file",
        ".copy_to(",
        // a socket, of this machine or to another
        "std::net",
        "UnixStream",
        "UnixListener",
        "socket::",
    ];

    /// Every place in the window's code that acts outside the window: the file, how it is
    /// written there, and how often. Each is one of [`Outside`], and is refused while the
    /// window is in a program's hands: by [`may`] where it is asked for, by the hooks where
    /// the window hands the system something to copy or to open, and by how a load that a
    /// program began is carried out. What the window is told to do to itself, which is its
    /// title, where it is among the windows and which of them has the keyboard, is listed
    /// too, so that a new thing of that kind is looked at. So is the one thing that is done
    /// for a program as for a person.
    const KNOWN: &[(&str, &str, usize)] = &[
        // The trim after an open is not refused: every open into the cache brings the cache
        // back under the limit that the person set.
        ("gui.rs", "store::keep_under", 1),
        // the fetch of a log, where a build is read by way of its log: not for a load a
        // program began
        ("gui.rs", "loading::read", 1),
        // the window's title, and its popups' place among the windows
        ("gui.rs", "send_viewport_cmd", 2),
        ("gui/widgets.rs", "send_viewport_cmd", 1),
        // what the window asked of the window system in a pass that the driver ran for a
        // picture is passed on
        ("gui/driver.rs", "send_viewport_cmd", 1),
        // Outside::Remove
        ("gui/cache_ui.rs", "store::remove(", 1),
        ("gui/cache_ui.rs", "store::remove_all(", 1),
        ("gui/cache_ui.rs", "store::trim(", 1),
        // Outside::Copy and Outside::OpenLink: taken out by the hooks
        ("gui/command_ui.rs", ".copy_text(", 3),
        ("gui/command_ui.rs", "hyperlink", 1),
        ("gui/detail_ui.rs", ".copy_text(", 5),
        ("gui/execution_ui.rs", ".copy_text(", 3),
        // the page of the test session, where a test's detail says that it has what the
        // test printed
        ("gui/execution_ui.rs", "hyperlink", 1),
        // the page that starts a report asks first, so that it does not say that it copied
        ("gui/help_menu.rs", ".copy_text(", 1),
        ("gui/help_menu.rs", "hyperlink", 3),
        // the ink that a look writes its links in: it opens nothing
        ("gui/looks.rs", "hyperlink", 3),
        // the page of the test session, in the overview
        ("gui/panels.rs", "hyperlink", 1),
        ("gui/rerun_ui.rs", ".copy_text(", 1),
        ("gui/rerun_ui.rs", "hyperlink", 1),
        // Outside::ChooseFile
        ("gui/execution_ui.rs", "rfd::", 1),
        ("gui/open.rs", "rfd::", 1),
        // The one file that the window writes: what an action ran, saved where a file dialog
        // says. No dialog is shown in a program's hands, so nothing is written.
        ("gui/execution_ui.rs", "std::io::Write", 1),
        ("gui/execution_ui.rs", ".write_all(", 1),
        ("gui/execution_ui.rs", "write_new_file", 1),
        ("gui/execution_ui.rs", ".copy_to(", 1),
        // The socket that a program reaches the window through: its kind, the two ways to
        // start listening on it, and the caller that the thread which listens waits with. It
        // is this user's alone, and "Stop it" closes it.
        ("gui/driver.rs", "socket::", 4),
        // Outside::LookUp
        ("gui/execution_ui.rs", "execution_fetch::run", 1),
        // Outside::AskRecord
        ("gui/open.rs", "remote::source", 1),
        ("gui/open.rs", "Asked::start", 2),
        // Outside::ChangeSettings
        ("gui/prefs_ui.rs", "prefs::save(", 1),
        // Outside::StartRun: the way to start one is looked for, and a run is started
        ("gui/rerun_ui.rs", "rerun::runner", 1),
        ("gui/rerun_ui.rs", "runner.start", 1),
    ];

    #[test]
    fn whatever_in_the_window_acts_outside_it_is_known_and_refused_to_a_program() {
        let mut found = Vec::new();
        for (file, source) in scanned::WINDOW {
            for written in ACTS_OUTSIDE {
                let times: usize = scanned::code(source)
                    .map(|line| line.matches(written).count())
                    .sum();
                if times > 0 {
                    found.push((*file, *written, times));
                }
            }
        }
        let mut known = KNOWN.to_vec();
        found.sort_unstable();
        known.sort_unstable();
        assert_eq!(
            found, known,
            "The window's code has something that acts outside the window where it was not \
             known to, or has it no longer. A program that drives the window may cause \
             nothing that acts outside it: see `drive::Outside`. Give what is new a variant \
             there, ask `gui::driver::may` before doing it, show the refusal where its result \
             would show, test that, and then list it in `KNOWN`."
        );
    }
}

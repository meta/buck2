/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! A window that another program can look at and drive.
//!
//! A window started with `--control` listens on a socket file that only its own user can reach.
//! A program asks it one thing at a time: what is on screen, to press something, to type, to
//! open a command, to point at something with a note. `retrace ctl` is the client, so that a
//! program needs nothing but a shell. [`MANUAL`] is the reference, for a person or a model.
//!
//! This module holds what both ends share: the requests and replies, the socket, the client and
//! the command line of `retrace ctl`. What a window does with a request is in
//! `gui::driver`.
//!
//! The rules a driven window keeps, each of them held by a test:
//!
//! - It is driven only when it was started to be, it says so while it is, and a person can stop
//!   it from the window.
//! - Only a program running as the same user on the same machine can ask: the socket is a file
//!   in a directory of that user's alone, and whoever connects is checked to be that user.
//! - A program can do what the mouse and keyboard do in the window, and nothing that acts
//!   outside it: see [`Outside`]. When you add something that reaches outside the window, give
//!   it a variant there and ask `gui::driver::may` before doing it.

use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;

/// How to drive a window: the page `retrace ctl help` prints, and a page of the Help menu.
pub const MANUAL: &str = include_str!("../docs/driving.md");

/// [`MANUAL`] with each run of spaces and line breaks as one space, for a test that holds
/// its words to the code's: its lines are broken where they are full.
#[cfg(test)]
pub(crate) fn manual_in_a_line() -> String {
    MANUAL.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The version of the requests and replies. A reply to `hello` carries it.
pub const PROTOCOL: u32 = 1;

/// The longest request a window reads, in bytes.
pub const MAX_REQUEST_BYTES: u64 = 64 * 1024;

/// The longest a `wait` may wait.
pub const MAX_WAIT: Duration = Duration::from_secs(120);

/// How long a window is given to answer anything but a `wait`.
pub const PATIENCE: Duration = Duration::from_secs(15);

/// Whether a window was asked for that a program can drive.
static ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Asks for the window this process opens to be one a program can drive. The command line
/// calls it for `--control`, before the window opens.
pub fn ask_for_control() {
    ASKED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Whether [`ask_for_control`] was called.
pub fn control_asked() -> bool {
    ASKED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Something retrace does that acts outside its own window: it starts a program, reaches
/// another machine, removes what it kept, or hands something to the system. A person at the
/// window may ask for any of them. A program that drives the window may ask for none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outside {
    /// Asking a record of commands what was run elsewhere, or by someone else.
    AskRecord,
    /// Fetching the log of a command that has none on this machine.
    FetchLog,
    /// Looking a command of a build up where it ran.
    LookUp,
    /// Starting a run of a command.
    StartRun,
    /// Removing from the local cache.
    Remove,
    /// Showing a file dialog of the system, to open a file or to save one.
    ChooseFile,
    /// Putting something on the clipboard.
    Copy,
    /// Opening a link in a browser.
    OpenLink,
    /// Writing the settings file, and putting what it then says in use.
    ChangeSettings,
}

impl Outside {
    /// What it is to do, as the end of "only a person may have it …".
    pub fn says(self) -> &'static str {
        match self {
            Self::AskRecord => "ask the record of commands",
            Self::FetchLog => "fetch a log that is not on this machine",
            Self::LookUp => "look a command up where it ran",
            Self::StartRun => "start a run",
            Self::Remove => "remove from the local cache",
            Self::ChooseFile => "show a file dialog",
            Self::Copy => "copy to the clipboard",
            Self::OpenLink => "open a link",
            Self::ChangeSettings => "change the settings",
        }
    }
}

/// Why something was not done: a program asked for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused(pub Outside);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "A program is driving this window, and only a person may have it {}.",
            self.0.says()
        )
    }
}

/// Which part of the window a request is about.
///
/// A part is named by its reference from the last `look`, or by the words on it. Something that
/// is drawn and not made of parts, as the timeline is, is named by where it is.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// The number `look` gave the part: `@12`.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<u32>,
    /// The words on the part, all of them: what a button says, what a label reads, what a text
    /// box holds or hints at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// What kind of part, as `look` names kinds: `button`, `label`, `text box`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The title of the window or popup the part is in.
    #[serde(default, rename = "in", skip_serializing_if = "Option::is_none")]
    pub within: Option<String>,
    /// Which one, counted from 0, when several parts fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nth: Option<usize>,
    /// A place in the window, in points from its top left corner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<[f32; 2]>,
    /// The bar of the selected action on the timeline: `@selection`.
    #[serde(default, skip_serializing_if = "is_default")]
    pub selection: bool,
}

impl Target {
    /// A target from one word of a command line: `@12`, `@selection`, `at:120,340`, or the words
    /// on a part.
    pub fn from_word(word: &str) -> Result<Self, String> {
        if word == SELECTION {
            return Ok(Self {
                selection: true,
                ..Self::default()
            });
        }
        if let Some(number) = word.strip_prefix('@') {
            let reference = number.parse().map_err(|_| {
                format!("{word}: a reference is @ and a number, as look prints it, or {SELECTION}")
            })?;
            return Ok(Self {
                reference: Some(reference),
                ..Self::default()
            });
        }
        if let Some(place) = word.strip_prefix("at:") {
            let at = place
                .split_once(',')
                .and_then(|(x, y)| Some([x.trim().parse().ok()?, y.trim().parse().ok()?]))
                .ok_or_else(|| format!("{word}: a place is at:X,Y, in points"))?;
            return Ok(Self {
                at: Some(at),
                ..Self::default()
            });
        }
        Ok(Self {
            text: Some(word.to_owned()),
            ..Self::default()
        })
    }

    /// The target in a few words, for a sentence about it.
    pub fn says(&self) -> String {
        if self.selection {
            return "the selected action".to_owned();
        }
        match (self.reference, &self.text, self.at) {
            (Some(reference), _, _) => format!("@{reference}"),
            (None, Some(text), _) => quoted(text, 40),
            (None, None, Some(at)) => place_said(at),
            (None, None, None) => "nothing".to_owned(),
        }
    }
}

/// How the bar of the selected action on the timeline is named where a part is named.
pub const SELECTION: &str = "@selection";

/// How a part is pressed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Press {
    /// As the part itself takes a press. It works on a part that is covered or scrolled out of
    /// sight, and says nothing of where the pointer was.
    #[default]
    Part,
    /// With the pointer, at the middle of the part: for what looks at where it was pressed.
    Pointer,
    /// With the pointer's second button: what opens a menu.
    Right,
    /// Twice with the pointer.
    Double,
}

/// Whether `value` is what its type starts as: such a field is left out of a request.
fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// What a program asks of a window: one of these, as one line of JSON.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "do", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Request {
    /// Which window this is.
    Hello,
    /// The parts of the window, as an outline: every button, label and box with its words.
    Look {
        /// Only the window or popup with this title.
        #[serde(default, rename = "in", skip_serializing_if = "Option::is_none")]
        within: Option<String>,
        /// Only parts whose words hold this text, whatever its case.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        find: Option<String>,
        /// Also the parts that only hold others together.
        #[serde(default, skip_serializing_if = "is_default")]
        all: bool,
        /// The most parts to answer with.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<usize>,
    },
    /// What the window has open: the command, what is selected, the stretch of time in view.
    State,
    /// A picture of the window, as the person at it sees it.
    Shot,
    /// Presses a part.
    Click {
        target: Target,
        #[serde(default, skip_serializing_if = "is_default")]
        how: Press,
    },
    /// Puts the pointer over a part, as for the text that shows when it rests there.
    Hover { target: Target },
    /// Types into a text box: the one named, or the one that has the keyboard.
    Type {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Target>,
        text: String,
        /// Adds to what the box holds, where it would otherwise replace it.
        #[serde(default, skip_serializing_if = "is_default")]
        keep: bool,
        /// Presses Enter after the text.
        #[serde(default, skip_serializing_if = "is_default")]
        enter: bool,
    },
    /// Presses keys: `escape`, `enter`, `cmd+f`, `shift+escape`.
    Key { keys: String },
    /// Sets the number of a number box or of a slider.
    Set { target: Target, value: f64 },
    /// Opens a command: the path of a log or of a trace, or a Command ID that has a log on this
    /// machine.
    Open { what: String },
    /// Selects an action of the command on screen and brings it into view: by its name, or a
    /// part of it that only one action has.
    Select { action: String },
    /// Shows a stretch of the command on the timeline, in seconds from its start.
    Show { from: f64, to: f64 },
    /// Draws a frame around a part, with a note beside it, for the person at the window.
    Point { target: Target, note: String },
    /// Takes the notes away.
    Unpoint,
    /// Waits until some text is on screen, or is gone, or the window has come to rest.
    Wait {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gone: Option<String>,
        /// How long to wait at most. Without it, 30 seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seconds: Option<f64>,
    },
}

impl Request {
    /// How long the one who asked should wait for the answer.
    pub fn patience(&self) -> Duration {
        match self {
            Self::Wait { seconds, .. } => wait_of(*seconds) + PATIENCE,
            // a window answers an open once the command is on screen
            Self::Open { .. } => MAX_WAIT + PATIENCE,
            _ => PATIENCE,
        }
    }

    /// Whether carrying this out does something to the window, as a person's mouse and
    /// keyboard do. A window is in a program's hands while it carries such a request out, and
    /// for a moment after: until then it lets nothing happen that acts outside it.
    pub fn acts(&self) -> bool {
        match self {
            Self::Click { .. }
            | Self::Hover { .. }
            | Self::Type { .. }
            | Self::Key { .. }
            | Self::Set { .. }
            | Self::Open { .. }
            | Self::Select { .. }
            | Self::Show { .. } => true,
            Self::Hello
            | Self::Look { .. }
            | Self::State
            | Self::Shot
            | Self::Point { .. }
            | Self::Unpoint
            | Self::Wait { .. } => false,
        }
    }

    /// Whether carrying this out takes the window to be drawn on a screen. A press, a key,
    /// text and a number go in with a frame, a command is opened over frames, and what is
    /// waited for is looked for in what is drawn. A window that is covered by another
    /// window or minimized is not drawn. A picture does not take that: the window draws
    /// one for itself.
    pub fn draws(&self) -> bool {
        match self {
            Self::Click { .. }
            | Self::Hover { .. }
            | Self::Type { .. }
            | Self::Key { .. }
            | Self::Set { .. }
            | Self::Open { .. }
            | Self::Wait { .. } => true,
            Self::Hello
            | Self::Look { .. }
            | Self::State
            | Self::Shot
            | Self::Select { .. }
            | Self::Show { .. }
            | Self::Point { .. }
            | Self::Unpoint => false,
        }
    }

    /// The request in a few words, for the window to say what a program last did.
    ///
    /// The window says this among words of its own, to the person at it. So whatever of it a
    /// program sent is short, on one line and in quotation marks, and a number is said in a
    /// few digits: a program has nothing here to say as the window with, and nothing to push
    /// the window's own words out of sight with.
    pub fn says(&self) -> String {
        match self {
            Self::Hello => "asked which window this is".to_owned(),
            Self::Look { .. } => "looked at the window".to_owned(),
            Self::Shot => "took a picture of the window".to_owned(),
            Self::State => "asked what is open".to_owned(),
            Self::Click { target, .. } => format!("pressed {}", target.says()),
            Self::Hover { target } => format!("pointed the mouse at {}", target.says()),
            Self::Type { text, .. } => format!("typed {}", quoted(text, 40)),
            Self::Key { keys } => format!("pressed {}", quoted(keys, 40)),
            Self::Set { target, value } => {
                format!("set {} to {}", target.says(), number_said(*value))
            }
            Self::Open { what } => format!("opened {}", quoted(what, 60)),
            Self::Select { action } => format!("selected {}", quoted(action, 60)),
            Self::Show { from, to } => {
                format!("showed {} s to {} s", number_said(*from), number_said(*to))
            }
            Self::Point { target, .. } => format!("left a note at {}", target.says()),
            Self::Unpoint => "took its notes away".to_owned(),
            Self::Wait { .. } => "waited".to_owned(),
        }
    }
}

/// How long a `wait` waits: what it asked for, within [`MAX_WAIT`].
///
/// The number is a program's, and is held to the longest wait before a time is made of it:
/// no time can be made of a number that is too large for one, and to try ends the thread
/// that tries.
pub fn wait_of(seconds: Option<f64>) -> Duration {
    let seconds = seconds.unwrap_or(30.0);
    // not a number, or none above zero: no wait
    if seconds > 0.0 {
        Duration::from_secs_f64(seconds.min(MAX_WAIT.as_secs_f64()))
    } else {
        Duration::ZERO
    }
}

/// `text` on one line, cut to `most` characters with an ellipsis where it was longer. A line
/// break is a space, and so is every other character that is not there to be read.
pub(crate) fn shortened(text: &str, most: usize) -> String {
    // the two characters that are there to break a line, or a paragraph, and nothing else
    let not_read = |c: char| c.is_control() || matches!(u32::from(c), 0x2028 | 0x2029);
    let mut out: String = text
        .chars()
        .take(most)
        .map(|c| if not_read(c) { ' ' } else { c })
        .collect();
    if text.chars().nth(most).is_some() {
        out.push('\u{2026}');
    }
    out
}

/// What a program sent, as the window says it among words of its own: [`shortened`], between
/// quotation marks. A mark of that kind in the text is told as a plain one, so that the
/// window's two marks are where the program's words begin and end.
fn quoted(text: &str, most: usize) -> String {
    let said = shortened(text, most).replace(['\u{201c}', '\u{201d}'], "\"");
    format!("\u{201c}{said}\u{201d}")
}

/// Farther than anything a request is about is from where it is counted from: a number
/// beyond it is said as this.
const FAR: f64 = 1e9;

/// A number that a program sent, as the window says it: as it is written where that is
/// short, and else in a few digits, however large it is and however many places it has.
pub(crate) fn number_said<Number: Copy + fmt::Display + Into<f64>>(number: Number) -> String {
    let written = number.to_string();
    if written.len() <= 12 {
        return written;
    }
    let number: f64 = number.into();
    let held = if number.is_nan() {
        0.0
    } else {
        number.clamp(-FAR, FAR)
    };
    let said = format!("{held:.3}");
    said.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// A place in the window in a few words, for a sentence about it.
pub(crate) fn place_said([x, y]: [f32; 2]) -> String {
    format!("the place {},{}", number_said(x), number_said(y))
}

/// What a window answers: one of these, as one line of JSON.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Reply {
    /// Whether what was asked was done.
    pub ok: bool,
    /// Why not, when it was not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What was asked for, when something was.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub result: serde_json::Value,
    /// What the window would not do because it was a program that asked. Each line says what.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<String>,
}

impl Reply {
    /// Done, with nothing to say.
    pub fn done() -> Self {
        Self {
            ok: true,
            ..Self::default()
        }
    }

    /// Done, and this is what the window says of it.
    pub fn said(sentence: impl Into<String>) -> Self {
        Self::with(serde_json::json!({ "said": sentence.into() }))
    }

    /// Done, with a result.
    pub fn with(result: serde_json::Value) -> Self {
        Self {
            ok: true,
            result,
            ..Self::default()
        }
    }

    /// Not done, and why.
    pub fn failed(why: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(why.into()),
            ..Self::default()
        }
    }

    /// Whether everything asked for happened: it was done, and nothing was refused on the way.
    pub fn went_through(&self) -> bool {
        self.ok && self.refused.is_empty()
    }

    /// What the window says of what it did, when that is all the reply holds.
    pub fn says(&self) -> Option<&str> {
        self.result.get("said")?.as_str()
    }

    /// The parts of the window, when this answers a `look`.
    pub fn look(&self) -> Option<Look> {
        serde_json::from_value(self.result.clone()).ok()
    }
}

/// One part of a window, as `look` answers with it.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Part {
    /// The number to name it by in a later request.
    #[serde(rename = "ref")]
    pub reference: u32,
    /// How deep it sits inside other parts.
    pub depth: u16,
    /// What kind of part: `button`, `label`, `text box`, `window`.
    pub role: String,
    /// The words on it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// What a text box holds, where that is not the words on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holds: Option<String>,
    /// What a text box hints at while it is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// `disabled`, `checked`, `unchecked`, `has the keyboard`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub is: Vec<String>,
    /// Where it is: left, top, width and height, in points from the window's top left corner.
    pub rect: [f32; 4],
    /// Whether a press does something to it.
    #[serde(default, skip_serializing_if = "is_default")]
    pub pressable: bool,
}

/// One window of retrace, as `look` answers with it: the main window, or a popup that is a
/// window of its own.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Seen {
    pub title: String,
    /// Whether it is the main window.
    pub main: bool,
    /// Its width and height, in points.
    pub size: [f32; 2],
    pub parts: Vec<Part>,
}

/// What `look` answers with.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Look {
    pub windows: Vec<Seen>,
    /// How many parts fit what was asked for and were left out to keep the answer short.
    #[serde(default)]
    pub left_out: usize,
    /// The window is covered by another window or minimized, and draws nothing: this is
    /// what it last drew.
    #[serde(default, skip_serializing_if = "is_default")]
    pub unseen: bool,
}

/// What the outline of a window that is not drawn starts with.
pub const LAST_DRAWN: &str =
    "(the window is covered by another window or minimized: this is what it last drew)";

/// The picture in the answer to a `shot`: its width and its height, in the window's points,
/// and the PNG file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shot {
    pub width: usize,
    pub height: usize,
    pub png: Vec<u8>,
}

impl Shot {
    /// The answer that hands `picture` to the program that asked.
    pub fn reply(picture: &crate::picture::Picture) -> Reply {
        Reply::with(serde_json::json!({
            "picture": {
                "width": picture.width(),
                "height": picture.height(),
                "png": crate::picture::base64(&picture.png()),
            },
        }))
    }

    /// The picture in `reply`, when it has one.
    pub fn of(reply: &Reply) -> Option<Self> {
        let picture = &reply.result["picture"];
        Some(Self {
            width: usize::try_from(picture["width"].as_u64()?).ok()?,
            height: usize::try_from(picture["height"].as_u64()?).ok()?,
            png: crate::picture::from_base64(picture["png"].as_str()?)?,
        })
    }

    /// What `retrace ctl shot` prints once the picture is in `file`.
    pub fn said(&self, file: &Path) -> String {
        format!(
            "wrote {}: a picture of the window, {}x{}",
            file.display(),
            self.width,
            self.height
        )
    }
}

/// The outline `retrace ctl look` prints.
pub fn outline(look: &Look) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if look.unseen {
        writeln!(out, "{LAST_DRAWN}").ok();
    }
    for window in &look.windows {
        let kind = if window.main {
            "window"
        } else {
            "popup window"
        };
        writeln!(
            out,
            "{kind} \u{201c}{}\u{201d} {:.0}x{:.0}",
            window.title, window.size[0], window.size[1]
        )
        .ok();
        for part in &window.parts {
            let indent = "  ".repeat(usize::from(part.depth) + 1);
            write!(out, "{indent}@{} {}", part.reference, part.role).ok();
            if !part.text.is_empty() {
                // the outline has a part to a line: a line break in a part's words is told
                write!(out, " \u{201c}{}\u{201d}", part.text.replace('\n', "\\n")).ok();
            }
            if let Some(holds) = &part.holds {
                write!(out, " holds \u{201c}{holds}\u{201d}").ok();
            }
            if let Some(hint) = &part.hint {
                write!(out, " hint \u{201c}{hint}\u{201d}").ok();
            }
            if !part.is.is_empty() {
                write!(out, " ({})", part.is.join(", ")).ok();
            }
            out.push('\n');
        }
    }
    if look.left_out > 0 {
        writeln!(
            out,
            "({} more parts are not shown: narrow it with --find=TEXT or --in=TITLE, or raise --max)",
            look.left_out
        )
        .ok();
    }
    out
}

/// What `retrace ctl` prints for a reply, when it is not asked for the JSON.
pub fn rendered(request: &Request, reply: &Reply) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if let Some(error) = &reply.error {
        writeln!(out, "not done: {error}").ok();
    }
    match request {
        Request::Look { .. } if reply.ok => match reply.look() {
            Some(look) => out.push_str(&outline(&look)),
            None => writeln!(out, "{}", reply.result).ok().unwrap_or(()),
        },
        // the picture is for a file, not for a terminal
        Request::Shot if reply.ok => match Shot::of(reply) {
            Some(shot) => writeln!(
                out,
                "a picture of the window, {}x{}",
                shot.width, shot.height
            )
            .ok()
            .unwrap_or(()),
            None => out.push_str("the window's answer had no picture in it\n"),
        },
        _ => match &reply.result {
            serde_json::Value::Null => {
                if reply.ok {
                    out.push_str("done\n");
                }
            }
            serde_json::Value::Object(fields)
                if fields.len() == 1 && fields.contains_key("said") =>
            {
                writeln!(out, "{}", reply.says().unwrap_or("done")).ok();
            }
            other => {
                let pretty =
                    serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string());
                writeln!(out, "{pretty}").ok();
            }
        },
    }
    for refused in &reply.refused {
        writeln!(out, "refused: {refused}").ok();
    }
    out
}

/// What `retrace ctl` was asked to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Ctl {
    /// Print [`MANUAL`].
    Manual,
    /// List the windows that can be driven.
    Windows,
    /// Ask a window.
    Ask {
        /// The process of the window to ask, when it was named.
        window: Option<u32>,
        /// Print the reply as the JSON it came as.
        json: bool,
        request: Request,
    },
    /// Ask a window for a picture of itself, and write it to a file.
    Shot {
        window: Option<u32>,
        /// Print what was written as JSON.
        json: bool,
        file: PathBuf,
    },
}

/// The short form of how `retrace ctl` is used, for beside an error.
pub const CTL_USAGE: &str = "usage: retrace ctl [--window=PID] [--json] COMMAND [ARGS]\n\
commands: help, windows, hello, look, state, shot, click, hover, type, key, set, open, select, \
show, point, unpoint, wait\n\
'retrace ctl help' is the manual.";

/// Every command of `retrace ctl`. The manual has each of them, and a test holds it to that.
#[cfg(test)]
pub const CTL_COMMANDS: [&str; 17] = [
    "help", "windows", "hello", "look", "state", "shot", "click", "hover", "type", "key", "set",
    "open", "select", "show", "point", "unpoint", "wait",
];

/// The options and the words of a command line of `retrace ctl`.
struct Given<'a> {
    /// Each `--name` or `--name=value` that nothing has taken yet.
    options: Vec<(&'a str, Option<&'a str>)>,
    words: Vec<&'a str>,
}

impl<'a> Given<'a> {
    /// Tells options from words. After a lone `--`, everything is a word.
    fn read(args: &'a [String]) -> Self {
        let mut given = Self {
            options: Vec::new(),
            words: Vec::new(),
        };
        let mut only_words = false;
        for arg in args {
            if only_words {
                given.words.push(arg);
            } else if arg == "--" {
                only_words = true;
            } else if let Some(option) = arg.strip_prefix("--") {
                given.options.push(match option.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (option, None),
                });
            } else {
                given.words.push(arg);
            }
        }
        given
    }

    /// Takes the option `name` out, if it was given.
    fn take(&mut self, name: &str) -> Option<Option<&'a str>> {
        let at = self
            .options
            .iter()
            .position(|(option, _)| *option == name)?;
        Some(self.options.remove(at).1)
    }

    /// Whether the switch `name` was given.
    fn flag(&mut self, name: &str) -> Result<bool, String> {
        match self.take(name) {
            None => Ok(false),
            Some(None) => Ok(true),
            Some(Some(_)) => Err(format!("--{name} takes no value")),
        }
    }

    /// The value of the option `name`, if it was given.
    fn value(&mut self, name: &str) -> Result<Option<&'a str>, String> {
        match self.take(name) {
            None => Ok(None),
            Some(Some(value)) if !value.is_empty() => Ok(Some(value)),
            Some(_) => Err(format!("--{name} wants a value: --{name}=VALUE")),
        }
    }

    /// The number the option `name` gives, if it was given. `wants` ends "--name wants …".
    fn number<T: std::str::FromStr>(
        &mut self,
        name: &str,
        wants: &str,
    ) -> Result<Option<T>, String> {
        self.value(name)?
            .map(|value| {
                value
                    .parse()
                    .map_err(|_| format!("--{name} wants {wants}, not {value}"))
            })
            .transpose()
    }

    /// `target` with what the options add to tell it from other parts that fit.
    fn narrowed(&mut self, mut target: Target) -> Result<Target, String> {
        target.role = self.value("role")?.map(str::to_owned);
        target.within = self.value("in")?.map(str::to_owned);
        target.nth = self.number("nth", "a number, from 0")?;
        Ok(target)
    }
}

/// The one argument of `command`. `what` says what it is, for when it is missing.
fn one_argument<'a>(command: &str, rest: &[&'a str], what: &str) -> Result<&'a str, String> {
    match rest {
        [word] => Ok(*word),
        [] => Err(format!("{command} wants {what}")),
        _ => Err(format!(
            "{command} wants {what} as one argument: put quotes around it"
        )),
    }
}

/// Checks that `command` was given no argument.
fn no_argument(command: &str, rest: &[&str]) -> Result<(), String> {
    if rest.is_empty() {
        Ok(())
    } else {
        Err(format!("{command} takes no argument"))
    }
}

/// A number of seconds from one word of a command line.
fn seconds_from(word: &str) -> Result<f64, String> {
    word.parse()
        .map_err(|_| format!("{word}: show wants seconds from the start"))
}

/// The number that a part is to hold, from one word of a command line. What reads as a
/// number and is none, as `inf` does, is not one to set.
fn number_from(word: &str) -> Result<f64, String> {
    word.parse()
        .ok()
        .filter(|number: &f64| number.is_finite())
        .ok_or_else(|| format!("{word}: set wants a number"))
}

/// Reads the command line of `retrace ctl`: everything after `ctl`.
pub fn ctl_from_args(args: &[String]) -> Result<Ctl, String> {
    let mut given = Given::read(args);
    let window = given.number("window", "the process ID of a window")?;
    let json = given.flag("json")?;
    let words = std::mem::take(&mut given.words);
    let Some((&command, rest)) = words.split_first() else {
        // an option that nothing took is a mistake, and not a way to ask for the manual
        return match given.options.first() {
            Some((unknown, _)) => Err(format!("--{unknown} is not an option of retrace ctl")),
            None => Ok(Ctl::Manual),
        };
    };
    let ask = |request| Ctl::Ask {
        window,
        json,
        request,
    };
    let ctl = match command {
        "help" => {
            no_argument(command, rest)?;
            Ctl::Manual
        }
        "windows" => {
            no_argument(command, rest)?;
            Ctl::Windows
        }
        "hello" => {
            no_argument(command, rest)?;
            ask(Request::Hello)
        }
        "state" => {
            no_argument(command, rest)?;
            ask(Request::State)
        }
        "unpoint" => {
            no_argument(command, rest)?;
            ask(Request::Unpoint)
        }
        "shot" => Ctl::Shot {
            window,
            json,
            file: PathBuf::from(one_argument(
                command,
                rest,
                "the file to write the picture to",
            )?),
        },
        "look" => {
            no_argument(command, rest)?;
            ask(Request::Look {
                within: given.value("in")?.map(str::to_owned),
                find: given.value("find")?.map(str::to_owned),
                all: given.flag("all")?,
                max: given.number("max", "a number")?,
            })
        }
        "click" => {
            let how = match (
                given.flag("pointer")?,
                given.flag("right")?,
                given.flag("double")?,
            ) {
                (false, false, false) => Press::Part,
                (true, false, false) => Press::Pointer,
                (false, true, false) => Press::Right,
                (false, false, true) => Press::Double,
                _ => return Err("choose one of --pointer, --right and --double".to_owned()),
            };
            let target = Target::from_word(one_argument(command, rest, "what to press")?)?;
            ask(Request::Click {
                target: given.narrowed(target)?,
                how,
            })
        }
        "hover" => {
            let word = one_argument(command, rest, "what to point the mouse at")?;
            ask(Request::Hover {
                target: given.narrowed(Target::from_word(word)?)?,
            })
        }
        "type" => {
            let target = match given.value("into")? {
                Some(word) => Some(given.narrowed(Target::from_word(word)?)?),
                None => None,
            };
            ask(Request::Type {
                target,
                text: one_argument(command, rest, "the text to type")?.to_owned(),
                keep: given.flag("keep")?,
                enter: given.flag("enter")?,
            })
        }
        "key" => ask(Request::Key {
            keys: one_argument(command, rest, "the keys to press, as in cmd+f")?.to_owned(),
        }),
        "set" => match rest {
            [word, number] => ask(Request::Set {
                target: given.narrowed(Target::from_word(word)?)?,
                value: number_from(number)?,
            }),
            _ => {
                return Err(
                    "set wants the part to set, and the number for it: set @4 300".to_owned(),
                );
            }
        },
        "open" => ask(Request::Open {
            what: one_argument(command, rest, "a log, a trace or a Command ID")?.to_owned(),
        }),
        "select" => ask(Request::Select {
            action: one_argument(command, rest, "the name of an action")?.to_owned(),
        }),
        "show" => match rest {
            [from, to] => ask(Request::Show {
                from: seconds_from(from)?,
                to: seconds_from(to)?,
            }),
            _ => {
                return Err(
                    "show wants two times, in seconds from the start: show 10 25".to_owned(),
                );
            }
        },
        "point" => match rest {
            [word, note @ ..] if !note.is_empty() => ask(Request::Point {
                target: given.narrowed(Target::from_word(word)?)?,
                note: note.join(" "),
            }),
            _ => {
                return Err("point wants what to point at, and the note to leave there".to_owned());
            }
        },
        "wait" => {
            no_argument(command, rest)?;
            ask(Request::Wait {
                text: given.value("for")?.map(str::to_owned),
                gone: given.value("gone")?.map(str::to_owned),
                seconds: given.number("seconds", "a number")?,
            })
        }
        unknown => return Err(format!("{unknown} is not a command of retrace ctl")),
    };
    if let Some((unknown, _)) = given.options.first() {
        return Err(format!("--{unknown} is not an option of {command}"));
    }
    Ok(ctl)
}

/// One command that the manual shows being run, with what the manual says it prints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Example<'a> {
    /// The words after `retrace ctl`, as a shell splits them.
    pub words: Vec<String>,
    /// The lines the manual shows under the command. A line of three dots stands for lines
    /// that it leaves out.
    pub prints: Vec<&'a str>,
}

/// The commands that `manual` shows being run: the lines of its code blocks that start with
/// `$ retrace ctl`, each with the lines under it. The tests hold the manual to the code with
/// them.
pub fn examples(manual: &str) -> Vec<Example<'_>> {
    let mut examples: Vec<Example<'_>> = Vec::new();
    let mut in_code = false;
    // whether the lines being read are what the last example prints
    let mut printing = false;
    for line in manual.lines() {
        if line.starts_with("```") {
            in_code = !in_code;
            printing = false;
        } else if !in_code {
            continue;
        } else if let Some(command) = line.strip_prefix("$ retrace ctl") {
            examples.push(Example {
                words: shell_words(command),
                prints: Vec::new(),
            });
            printing = true;
        } else if line.starts_with("$ ") {
            printing = false;
        } else if printing && let Some(example) = examples.last_mut() {
            example.prints.push(line);
        }
    }
    examples
}

/// The words of a command line as a shell splits them, for a line with nothing more in it
/// than words and quotes: a pair of quotes of either kind keeps a word together.
fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    // an empty pair of quotes is a word too
    let mut begun = false;
    let mut quote = None;
    for c in line.chars() {
        match (quote, c) {
            (Some(open), c) if c == open => quote = None,
            (Some(_), c) => word.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                begun = true;
            }
            (None, c) if c.is_whitespace() => {
                if std::mem::take(&mut begun) {
                    words.push(std::mem::take(&mut word));
                }
            }
            (None, c) => {
                word.push(c);
                begun = true;
            }
        }
    }
    if begun {
        words.push(word);
    }
    words
}

/// A window that can be driven, as `socket::windows` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    /// The process of the window.
    pub pid: u32,
    /// What its title bar says. Nothing for one that did not answer.
    pub title: String,
    /// Its socket.
    pub path: PathBuf,
    /// Whether it answered when it was asked which window it is. One that did not is busy,
    /// or is stopped: it is a window all the same.
    pub answers: bool,
}

impl Window {
    /// The line that lists the window: its process, then its title.
    pub fn listed(&self) -> String {
        if self.answers {
            format!("{}  {}", self.pid, self.title)
        } else {
            format!(
                "{}  (does not answer: it is busy, or it is stopped)",
                self.pid
            )
        }
    }
}

/// What `retrace ctl` says when it finds no window to ask in `dir`, the directory that it
/// looks for the sockets of windows in. A window that listens in another directory is not
/// found: the directory is said, to be compared with the one that the window names.
pub fn no_window(dir: &Path) -> String {
    format!(
        "no window can be driven: none listens in {}. Start one with: \
         retrace --control [LOG | COMMAND ID]",
        dir.display()
    )
}

/// What `retrace ctl` says when a window that listens did not take its request up within
/// `patience`. A window answers one caller at a time: it was at what another caller asked
/// for all that time, or its process is stopped.
pub fn unanswered(patience: Duration) -> String {
    format!(
        "the window did not answer in {} seconds: it is busy with what another program asked, \
         or its process is stopped",
        patience.as_secs()
    )
}

/// Why this build cannot have a window driven, where it cannot.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub const UNAVAILABLE: &str = "a window can be driven on Linux and macOS only";

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod socket {
    //! The socket file of a window, and both ends of it.

    use std::io::BufRead as _;
    use std::io::Read as _;
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::DirBuilderExt as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixListener;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use super::MAX_REQUEST_BYTES;
    use super::Reply;
    use super::Request;
    use super::Window;
    use super::unanswered;

    /// Names the directory the sockets are in, for a test or for a sandbox that keeps another.
    pub const DIRECTORY_VARIABLE: &str = "RETRACE_CONTROL_DIR";

    /// How long one end waits for the other to read or write a line.
    const LINE_PATIENCE: Duration = Duration::from_secs(5);

    /// The user this process runs as.
    fn own_user() -> u32 {
        // SAFETY: `getuid` takes nothing, changes nothing and cannot fail.
        unsafe { libc::getuid() }
    }

    /// The user at the other end of `stream`, as the system knows it.
    #[cfg(target_os = "linux")]
    fn peer_user(stream: &UnixStream) -> std::io::Result<u32> {
        let mut peer = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `peer` and `size` outlive the call, and the system writes no more than `size`
        // bytes into `peer`.
        let failed = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut peer).cast(),
                &raw mut size,
            )
        };
        if failed != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(peer.uid)
    }

    /// The user at the other end of `stream`, as the system knows it.
    #[cfg(target_os = "macos")]
    fn peer_user(stream: &UnixStream) -> std::io::Result<u32> {
        let mut user: libc::uid_t = 0;
        let mut group: libc::gid_t = 0;
        // SAFETY: both pointers are to values that outlive the call.
        let failed = unsafe { libc::getpeereid(stream.as_raw_fd(), &raw mut user, &raw mut group) };
        if failed != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(user)
    }

    /// The directory the sockets are in. It is this user's alone: it is made so, and one that
    /// is found open to others, or another user's, is not used.
    pub fn directory() -> anyhow::Result<PathBuf> {
        let dir = match std::env::var_os(DIRECTORY_VARIABLE) {
            Some(named) => PathBuf::from(named),
            None => base(|variable| std::env::var_os(variable))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "there is no place for the sockets of windows: neither HOME nor \
                         XDG_RUNTIME_DIR names a directory. Name one of your own with \
                         {DIRECTORY_VARIABLE}"
                    )
                })?
                .join("retrace-control"),
        };
        anyhow::ensure!(
            dir.is_absolute(),
            "{}: the directory of the sockets must be an absolute path",
            dir.display()
        );
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|error| anyhow::anyhow!("{}: {error}", dir.display()))?;
        private(&dir)?;
        Ok(dir)
    }

    /// Where the directory of the sockets is made when nothing names one: where the system
    /// keeps what lasts as long as the user is logged in, else beside the local cache. `named`
    /// is what the environment says of a variable.
    ///
    /// There is no such place where the environment names none. The directory that everyone
    /// keeps temporary files in is not one: another user could be there first.
    fn base(named: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
        let absolute = |variable: &str| {
            named(variable)
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute())
        };
        absolute("XDG_RUNTIME_DIR")
            .or_else(|| absolute("XDG_CACHE_HOME"))
            .or_else(|| absolute("HOME").map(|home| home.join(".cache")))
    }

    /// Checks that `dir` is this user's, and closed to everyone else.
    fn private(dir: &Path) -> anyhow::Result<()> {
        let found = std::fs::metadata(dir)
            .map_err(|error| anyhow::anyhow!("{}: {error}", dir.display()))?;
        anyhow::ensure!(found.is_dir(), "{} is not a directory", dir.display());
        anyhow::ensure!(
            found.uid() == own_user(),
            "{} belongs to another user: no window listens there",
            dir.display()
        );
        anyhow::ensure!(
            found.mode() & 0o077 == 0,
            "{} is open to other users (mode {:o}): no window listens there. \
             Close it with: chmod 700 {}",
            dir.display(),
            found.mode() & 0o777,
            dir.display()
        );
        Ok(())
    }

    /// The socket of the window that process `pid` shows.
    fn path_in(dir: &Path, pid: u32) -> PathBuf {
        dir.join(format!("{pid}.sock"))
    }

    /// A window's socket, while it listens. Dropping it stops the listening and removes the
    /// file.
    pub struct Listening {
        path: PathBuf,
        stopped: Arc<AtomicBool>,
    }

    impl Listening {
        /// The socket file.
        pub fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for Listening {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::SeqCst);
            // The thread that listens waits for someone to connect: this is someone, and it
            // finds the flag set.
            drop(UnixStream::connect(&self.path));
            drop(std::fs::remove_file(&self.path));
        }
    }

    /// Whoever asked for what is being answered, at the other end of the socket.
    pub struct Caller<'a> {
        stream: &'a UnixStream,
    }

    impl Caller<'_> {
        /// Whether the caller has hung up: it closed its end, or its process ended, and
        /// nobody reads the answer. A window that is busy with a long request looks now and
        /// then, so that the request of someone who left does not keep everyone else waiting.
        ///
        /// A caller sends one request and then only listens, as `retrace ctl` does. So the
        /// end of what it sends is the caller gone, and anything else is the caller there.
        pub fn hung_up(&self) -> bool {
            if self.stream.set_nonblocking(true).is_err() {
                return false;
            }
            let mut byte = [0];
            let mut end = self.stream;
            let read = end.read(&mut byte);
            // the answer is written as it would have been, with the time that it is given
            drop(self.stream.set_nonblocking(false));
            matches!(read, Ok(0))
        }
    }

    /// Listens for requests to this process's window. Each is handed to `answer`, on a thread
    /// that is not the window's, one at a time, with the caller who waits for the answer.
    pub fn listen(
        answer: impl Fn(Request, &Caller<'_>) -> Reply + Send + Sync + 'static,
    ) -> anyhow::Result<Listening> {
        listen_in(&directory()?, answer)
    }

    /// [`listen`], in the directory `dir`, which has to be this user's alone.
    pub fn listen_in(
        dir: &Path,
        answer: impl Fn(Request, &Caller<'_>) -> Reply + Send + Sync + 'static,
    ) -> anyhow::Result<Listening> {
        private(dir)?;
        let path = path_in(dir, std::process::id());
        // A file of this name is what an earlier process with this ID left behind.
        drop(std::fs::remove_file(&path));
        let listener = UnixListener::bind(&path)
            .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = stopped.clone();
        std::thread::Builder::new()
            .name("retrace-control".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if flag.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(stream) = stream {
                        // What goes wrong with one caller is that caller's loss, not the
                        // window's: the next one is listened to all the same.
                        drop(serve(own_user(), stream, &answer));
                    }
                }
            })
            .map_err(|error| anyhow::anyhow!("no thread to listen on: {error}"))?;
        Ok(Listening { path, stopped })
    }

    /// Reads one request from `stream` and writes the answer to it, for a window of `user`.
    /// Whoever else is at the other end is not read from and not answered.
    fn serve(
        user: u32,
        mut stream: UnixStream,
        answer: &impl Fn(Request, &Caller<'_>) -> Reply,
    ) -> std::io::Result<()> {
        stream.set_read_timeout(Some(LINE_PATIENCE))?;
        stream.set_write_timeout(Some(LINE_PATIENCE))?;
        // The directory lets nobody else in. This is asked all the same, so that a directory
        // someone opened up by hand does not hand the window to another user.
        if peer_user(&stream)? != user {
            return Ok(());
        }
        let mut line = Vec::new();
        std::io::BufReader::new((&stream).take(MAX_REQUEST_BYTES + 1))
            .read_until(b'\n', &mut line)?;
        let reply = if line.len() as u64 > MAX_REQUEST_BYTES {
            Reply::failed(format!(
                "the request is longer than {MAX_REQUEST_BYTES} bytes"
            ))
        } else {
            match serde_json::from_slice::<Request>(&line) {
                Ok(request) => answer(request, &Caller { stream: &stream }),
                Err(error) => Reply::failed(format!("the request was not understood: {error}")),
            }
        };
        let mut out = serde_json::to_vec(&reply).map_err(std::io::Error::other)?;
        out.push(b'\n');
        stream.write_all(&out)
    }

    /// Asks the window whose socket is `path`, and waits up to `patience` for its answer.
    pub fn ask(path: &Path, request: &Request, patience: Duration) -> anyhow::Result<Reply> {
        ask_as(own_user(), path, request, patience)
    }

    /// [`ask`], for a program of `user`. What listens on the socket has to be that user's
    /// too. A program tells a window what it is about to do and takes the answer for what
    /// the window shows, so it tells nothing to another user's, and takes nothing from it.
    fn ask_as(
        user: u32,
        path: &Path,
        request: &Request,
        patience: Duration,
    ) -> anyhow::Result<Reply> {
        let mut stream = UnixStream::connect(path)
            .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
        anyhow::ensure!(
            peer_user(&stream)? == user,
            "{} is listened on by another user: nothing is asked of it",
            path.display()
        );
        stream.set_write_timeout(Some(LINE_PATIENCE))?;
        stream.set_read_timeout(Some(patience))?;
        let mut line = serde_json::to_vec(request)?;
        line.push(b'\n');
        stream.write_all(&line)?;
        let mut answer = String::new();
        std::io::BufReader::new(&stream)
            .read_line(&mut answer)
            .map_err(|error| match error.kind() {
                // the time that the answer was given is up
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                    anyhow::anyhow!("{}", unanswered(patience))
                }
                _ => anyhow::anyhow!("the window did not answer: {error}"),
            })?;
        anyhow::ensure!(
            !answer.trim().is_empty(),
            "the window closed the connection without an answer: it may run as another user"
        );
        serde_json::from_str(&answer)
            .map_err(|error| anyhow::anyhow!("the window's answer was not understood: {error}"))
    }

    /// How long a window is given to say which window it is.
    const HELLO_PATIENCE: Duration = Duration::from_secs(2);

    /// The windows that can be driven: the ones whose socket is listened on. A socket file
    /// that nothing listens on is what a window left behind, and is removed.
    pub fn windows() -> anyhow::Result<Vec<Window>> {
        windows_in(&directory()?, HELLO_PATIENCE)
    }

    fn windows_in(dir: &Path, patience: Duration) -> anyhow::Result<Vec<Window>> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            let Some(pid) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".sock"))
                .and_then(|pid| pid.parse::<u32>().ok())
            else {
                continue;
            };
            match ask(&path, &Request::Hello, patience) {
                Ok(reply) => found.push(Window {
                    pid,
                    title: reply.result["title"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    path,
                    answers: true,
                }),
                Err(_) if UnixStream::connect(&path).is_err() => {
                    drop(std::fs::remove_file(&path));
                }
                // It is there, and does not answer: not one to remove. It is listed, so
                // that a program is told that the window does not answer, and not that
                // there is none.
                Err(_) => found.push(Window {
                    pid,
                    title: String::new(),
                    path,
                    answers: false,
                }),
            }
        }
        found.sort_by_key(|window| window.pid);
        Ok(found)
    }

    /// The window to ask: the one named by its process, or the only one there is.
    pub fn window(pid: Option<u32>) -> anyhow::Result<Window> {
        let dir = directory()?;
        chosen(windows_in(&dir, HELLO_PATIENCE)?, pid, &dir)
    }

    /// The one of `windows` to ask, which were found in `dir`: the one named by its process,
    /// or the only one there is.
    fn chosen(windows: Vec<Window>, pid: Option<u32>, dir: &Path) -> anyhow::Result<Window> {
        match pid {
            Some(pid) => windows
                .into_iter()
                .find(|window| window.pid == pid)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "no window of process {pid} can be driven: \
                         'retrace ctl windows' lists the ones that can"
                    )
                }),
            None => match windows.as_slice() {
                [] => anyhow::bail!("{}", super::no_window(dir)),
                [only] => Ok(only.clone()),
                several => anyhow::bail!(
                    "{} windows can be driven: name one with --window=PID\n{}",
                    several.len(),
                    several
                        .iter()
                        .map(|window| format!("  {}", window.listed()))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
            },
        }
    }

    #[cfg(test)]
    mod tests {
        use std::sync::Mutex;
        use std::time::Instant;

        use super::*;
        use crate::drive::Press;
        use crate::drive::Target;

        /// A directory of this user's alone, for one test.
        fn scratch(name: &str) -> PathBuf {
            // Short on purpose: the path of a socket has to fit in about a hundred bytes.
            let dir = std::env::temp_dir().join(format!("rc-{}-{name}", std::process::id()));
            drop(std::fs::remove_dir_all(&dir));
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            dir
        }

        #[test]
        fn a_request_is_answered_over_the_socket_and_the_socket_goes_with_the_window() {
            let dir = scratch("answer");
            let asked = Arc::new(Mutex::new(Vec::new()));
            let seen = asked.clone();
            let listening = listen_in(&dir, move |request, _| {
                seen.lock().unwrap().push(request.clone());
                match request {
                    Request::Hello => Reply::with(serde_json::json!({ "title": "a window" })),
                    _ => Reply::said("pressed it"),
                }
            })
            .unwrap();
            let path = listening.path().to_owned();
            assert_eq!(
                std::fs::metadata(&path).unwrap().mode() & 0o777,
                0o600,
                "the socket is its owner's alone"
            );

            let click = Request::Click {
                target: Target::from_word("Open").unwrap(),
                how: Press::Part,
            };
            let reply = ask(&path, &click, Duration::from_secs(5)).unwrap();
            assert_eq!(reply, Reply::said("pressed it"));
            assert_eq!(*asked.lock().unwrap(), [click]);

            let listed = windows_in(&dir, HELLO_PATIENCE).unwrap();
            assert_eq!(
                listed,
                [Window {
                    pid: std::process::id(),
                    title: "a window".to_owned(),
                    path: path.clone(),
                    answers: true,
                }]
            );
            assert_eq!(
                listed[0].listed(),
                format!("{}  a window", std::process::id())
            );

            drop(listening);
            assert!(!path.exists(), "the socket file goes with the window");
            assert!(ask(&path, &Request::Hello, Duration::from_secs(1)).is_err());
            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn what_is_not_a_request_is_answered_with_why_and_the_window_listens_on() {
            let dir = scratch("garbage");
            let listening = listen_in(&dir, |_, _| Reply::done()).unwrap();
            let send = |bytes: &[u8]| -> Reply {
                let mut stream = UnixStream::connect(listening.path()).unwrap();
                stream.write_all(bytes).unwrap();
                let mut answer = String::new();
                std::io::BufReader::new(&stream)
                    .read_line(&mut answer)
                    .unwrap();
                serde_json::from_str(&answer).unwrap()
            };

            let reply = send(b"press the big red button\n");
            assert!(!reply.ok);
            assert!(
                reply.error.as_deref().unwrap().contains("not understood"),
                "{reply:?}"
            );

            // A request that names something this window does not know of is not guessed at.
            let reply = send(b"{\"do\":\"click\",\"target\":{\"text\":\"Open\"},\"force\":true}\n");
            assert!(!reply.ok, "{reply:?}");
            let reply = send(b"{\"do\":\"run\",\"command\":\"rm -rf /\"}\n");
            assert!(!reply.ok, "{reply:?}");

            let mut long = vec![b' '; MAX_REQUEST_BYTES as usize + 10];
            long.push(b'\n');
            let reply = send(&long);
            assert!(
                reply.error.as_deref().unwrap().contains("longer than"),
                "{reply:?}"
            );

            assert_eq!(
                ask(listening.path(), &Request::State, Duration::from_secs(5)).unwrap(),
                Reply::done(),
                "the window still answers"
            );
            drop(listening);
            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_directory_that_others_can_enter_is_not_listened_in() {
            let dir = scratch("open");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            let error = private(&dir).unwrap_err().to_string();
            assert!(error.contains("open to other users"), "{error}");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            private(&dir).unwrap();
            let file = dir.join("file");
            std::fs::write(&file, b"").unwrap();
            assert!(
                private(&file).is_err(),
                "a file is no directory to listen in"
            );
            std::fs::remove_dir_all(&dir).unwrap();
        }

        /// A window that is busy, or stopped, does not answer. It is a window all the same:
        /// a program is told that it does not answer, and not that there is none.
        #[test]
        fn a_window_that_does_not_answer_is_listed_as_one_that_does_not() {
            let dir = scratch("silent");
            let path = path_in(&dir, 4_000_001);
            // listened on, and never answered
            let _silent = UnixListener::bind(&path).unwrap();
            let listed = windows_in(&dir, Duration::from_millis(50)).unwrap();
            assert_eq!(
                listed,
                [Window {
                    pid: 4_000_001,
                    title: String::new(),
                    path: path.clone(),
                    answers: false,
                }]
            );
            assert_eq!(
                listed[0].listed(),
                "4000001  (does not answer: it is busy, or it is stopped)"
            );
            assert!(path.exists(), "it is not cleared away");
            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_socket_file_that_nothing_listens_on_is_cleared_away() {
            let dir = scratch("stale");
            // What a window that was killed leaves: a socket file with nobody behind it.
            let stale = path_in(&dir, 4_000_000);
            drop(UnixListener::bind(&stale).unwrap());
            std::fs::write(dir.join("notes.txt"), b"not a socket").unwrap();
            assert!(stale.exists());
            assert_eq!(windows_in(&dir, HELLO_PATIENCE).unwrap(), []);
            assert!(!stale.exists());
            assert!(
                dir.join("notes.txt").exists(),
                "only sockets are cleared away"
            );
            std::fs::remove_dir_all(&dir).unwrap();
        }

        /// A window that is busy with a long request looks whether its caller is still
        /// there. One that waits for its answer is, and one that asked and left is not.
        #[test]
        fn a_caller_that_hung_up_is_told_from_one_that_waits() {
            let dir = scratch("gone");
            let saw = Arc::new(Mutex::new(Vec::new()));
            let seen = saw.clone();
            let (begun, waited_for) = std::sync::mpsc::channel();
            let listening = listen_in(&dir, move |request, caller| {
                seen.lock().unwrap().push(caller.hung_up());
                if matches!(request, Request::Wait { .. }) {
                    // the test may have given up
                    begun.send(()).ok();
                    // a wait is answered once its caller is seen to have left
                    let deadline = Instant::now() + Duration::from_secs(60);
                    while !caller.hung_up() && Instant::now() < deadline {
                        std::thread::yield_now();
                    }
                    seen.lock().unwrap().push(caller.hung_up());
                }
                Reply::done()
            })
            .unwrap();
            let patience = Duration::from_secs(60);

            assert!(ask(listening.path(), &Request::State, patience).unwrap().ok);
            assert_eq!(*saw.lock().unwrap(), [false], "it waits for its answer");

            // One that leaves while the window is at what it asked for.
            let mut left = UnixStream::connect(listening.path()).unwrap();
            left.write_all(b"{\"do\":\"wait\"}\n").unwrap();
            waited_for
                .recv_timeout(patience)
                .expect("the window starts on the wait");
            drop(left);
            // The next caller is answered once the window is done with the one that left,
            // and is seen to wait as the first was.
            assert!(ask(listening.path(), &Request::State, patience).unwrap().ok);
            assert_eq!(*saw.lock().unwrap(), [false, false, true, false]);
            drop(listening);
            std::fs::remove_dir_all(&dir).unwrap();
        }

        /// A window that listens and does not take a request up in the time it is given is
        /// said to be busy or stopped, in words and not as the system's error.
        #[test]
        fn a_window_that_takes_no_request_up_in_time_is_said_to_be_busy_or_stopped() {
            let dir = scratch("slow");
            let path = path_in(&dir, 4_000_002);
            // listened on, and never answered
            let _silent = UnixListener::bind(&path).unwrap();
            let patience = Duration::from_millis(50);
            let why = ask(&path, &Request::State, patience).expect_err("nothing answers");
            assert_eq!(why.to_string(), unanswered(patience));
            assert_eq!(
                unanswered(Duration::from_secs(15)),
                "the window did not answer in 15 seconds: it is busy with what another \
                 program asked, or its process is stopped"
            );
            std::fs::remove_dir_all(&dir).unwrap();
        }

        /// With one window, that is the window to ask. With none, or with several and none
        /// named, `retrace ctl` says what to do about it.
        #[test]
        fn the_window_to_ask_is_the_only_one_or_the_one_that_is_named() {
            let dir = Path::new("/run/user/7/retrace-control");
            let window = |pid: u32, answers: bool| Window {
                pid,
                title: format!("retrace \u{2014} build {pid}"),
                path: path_in(dir, pid),
                answers,
            };
            let why = |windows: Vec<Window>, pid: Option<u32>| {
                chosen(windows, pid, dir)
                    .expect_err("no window to ask")
                    .to_string()
            };
            assert_eq!(
                chosen(vec![window(41, true)], None, dir).unwrap(),
                window(41, true)
            );
            let two = || vec![window(41, true), window(42, false)];
            assert_eq!(chosen(two(), Some(42), dir).unwrap(), window(42, false));
            assert_eq!(
                why(two(), None),
                "2 windows can be driven: name one with --window=PID\n  \
                 41  retrace \u{2014} build 41\n  \
                 42  (does not answer: it is busy, or it is stopped)"
            );
            assert_eq!(
                why(two(), Some(7)),
                "no window of process 7 can be driven: 'retrace ctl windows' lists the ones \
                 that can"
            );
            assert_eq!(
                why(Vec::new(), None),
                "no window can be driven: none listens in /run/user/7/retrace-control. Start \
                 one with: retrace --control [LOG | COMMAND ID]"
            );
        }

        #[test]
        fn the_one_at_the_other_end_is_known_to_be_this_user() {
            let (here, there) = UnixStream::pair().unwrap();
            assert_eq!(peer_user(&here).unwrap(), own_user());
            assert_eq!(peer_user(&there).unwrap(), own_user());
        }

        /// A window answers its own user and nobody else: another user's request is not
        /// read, not carried out and not answered.
        #[test]
        fn a_window_answers_its_own_user_only() {
            let asked = Mutex::new(0);
            let answer = |_: Request, _: &Caller<'_>| {
                *asked.lock().unwrap() += 1;
                Reply::said("pressed it")
            };
            let request = b"{\"do\":\"state\"}\n";
            let answered = |user: u32| -> String {
                let (mut here, there) = UnixStream::pair().unwrap();
                here.write_all(request).unwrap();
                serve(user, there, &answer).unwrap();
                let mut line = String::new();
                // an end that is closed with a request unread is an error to read from
                drop(std::io::BufReader::new(&here).read_line(&mut line));
                line
            };

            // a window of some other user: whoever runs this test is not that user
            assert_eq!(answered(own_user() + 1), "");
            assert_eq!(*asked.lock().unwrap(), 0, "nothing was carried out");

            let reply: Reply = serde_json::from_str(&answered(own_user())).unwrap();
            assert_eq!(reply, Reply::said("pressed it"));
            assert_eq!(*asked.lock().unwrap(), 1);
        }

        /// A program asks a window of its own user only: what another user listens on is
        /// told nothing.
        #[test]
        fn a_program_asks_nothing_of_another_users_window() {
            let dir = scratch("whose");
            let asked = Arc::new(Mutex::new(0));
            let heard = asked.clone();
            let listening = listen_in(&dir, move |_, _| {
                *heard.lock().unwrap() += 1;
                Reply::done()
            })
            .unwrap();
            let patience = Duration::from_secs(5);

            // a program of some other user: the window is not that user's
            let why = ask_as(own_user() + 1, listening.path(), &Request::State, patience)
                .expect_err("the window is another user's");
            assert!(
                why.to_string()
                    .ends_with("is listened on by another user: nothing is asked of it"),
                "{why}"
            );
            assert_eq!(*asked.lock().unwrap(), 0, "the window was told nothing");

            assert!(ask(listening.path(), &Request::State, patience).unwrap().ok);
            assert_eq!(*asked.lock().unwrap(), 1);
            drop(listening);
            std::fs::remove_dir_all(&dir).unwrap();
        }

        /// The manual says where a window listens, which variable names another place, and
        /// what `retrace ctl` says when it finds no window or no answer.
        #[test]
        fn the_manual_says_where_a_window_listens_and_what_is_said_when_none_is_found() {
            let manual = crate::drive::manual_in_a_line();
            for says in [
                DIRECTORY_VARIABLE,
                "`XDG_RUNTIME_DIR`, then `XDG_CACHE_HOME`, then `.cache` in `HOME`",
                "a directory called `retrace-control`",
                "`41234.sock`",
                "no window can be driven: none listens in",
                "2 windows can be driven: name one with --window=PID",
                "no window of process 41234 can be driven",
                &unanswered(crate::drive::PATIENCE),
            ] {
                assert!(manual.contains(says), "docs/driving.md: {says}");
            }
            // as the manual has them
            assert_eq!(
                path_in(Path::new("/run/user/7/retrace-control"), 41234),
                Path::new("/run/user/7/retrace-control/41234.sock")
            );
            assert!(
                crate::drive::no_window(Path::new("/somewhere"))
                    .starts_with("no window can be driven: none listens in /somewhere.")
            );
        }

        /// The sockets are kept where the environment says this user keeps things, and
        /// nowhere when it says nothing: not under the directory everyone shares.
        #[test]
        fn the_sockets_are_kept_in_a_place_of_the_users_own_or_nowhere() {
            let environment = |set: &'static [(&'static str, &'static str)]| {
                move |variable: &str| {
                    set.iter()
                        .find(|(name, _)| *name == variable)
                        .map(|(_, value)| std::ffi::OsString::from(value))
                }
            };
            assert_eq!(
                base(environment(&[
                    ("XDG_RUNTIME_DIR", "/run/user/7"),
                    ("XDG_CACHE_HOME", "/home/me/caches"),
                    ("HOME", "/home/me"),
                ])),
                Some(PathBuf::from("/run/user/7"))
            );
            assert_eq!(
                base(environment(&[
                    ("XDG_CACHE_HOME", "/home/me/caches"),
                    ("HOME", "/home/me")
                ])),
                Some(PathBuf::from("/home/me/caches"))
            );
            assert_eq!(
                base(environment(&[("HOME", "/home/me")])),
                Some(PathBuf::from("/home/me/.cache"))
            );
            // a place that is not named from the root is no place
            assert_eq!(
                base(environment(&[
                    ("XDG_RUNTIME_DIR", "run"),
                    ("HOME", "/home/me")
                ])),
                Some(PathBuf::from("/home/me/.cache"))
            );
            assert_eq!(base(environment(&[("HOME", "me")])), None);
            assert_eq!(base(environment(&[])), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &[&str]) -> Vec<String> {
        line.iter().map(|word| (*word).to_owned()).collect()
    }

    /// Why the command line `line` is not understood.
    fn misread(line: &[&str]) -> String {
        ctl_from_args(&args(line)).err().unwrap_or_default()
    }

    #[test]
    fn the_list_of_commands_is_what_the_command_line_reads() {
        let not_a_command = "is not a command of retrace ctl";
        for command in CTL_COMMANDS {
            assert!(
                !misread(&[command]).contains(not_a_command),
                "{command} is listed, and the command line does not read it"
            );
            assert!(
                CTL_USAGE.contains(command),
                "{command} is missing from the usage"
            );
        }
        assert!(misread(&["frobnicate"]).contains(not_a_command));
        // what the usage lists is the list
        let listed = CTL_USAGE
            .lines()
            .find_map(|line| line.strip_prefix("commands: "))
            .expect("the usage lists the commands");
        assert_eq!(listed.split(", ").collect::<Vec<_>>(), CTL_COMMANDS);
    }

    /// The manual is what a program goes by: every command is in it, it names no command
    /// that there is not, and every command line it shows is one the command line reads.
    #[test]
    fn the_manual_has_every_command_and_no_other() {
        for command in CTL_COMMANDS {
            assert!(
                MANUAL.contains(&format!("retrace ctl {command}")),
                "the manual has no `retrace ctl {command}`"
            );
        }
        // Whatever follows `retrace ctl` in the manual, after its options, is a command.
        for (at, found) in MANUAL.match_indices("retrace ctl ") {
            let named = MANUAL[at + found.len()..]
                .split(|c: char| c.is_whitespace() || c == '`')
                .find(|word| !word.is_empty() && !word.starts_with("--"))
                .unwrap_or_default();
            assert!(
                CTL_COMMANDS.contains(&named),
                "the manual has `retrace ctl {named}`, and there is no such command"
            );
        }
        let shown = examples(MANUAL);
        assert!(
            shown.len() >= CTL_COMMANDS.len(),
            "the manual shows its commands being run"
        );
        for example in shown {
            if let Err(why) = ctl_from_args(&example.words) {
                panic!(
                    "the manual shows `retrace ctl {}`, which is not understood: {why}",
                    example.words.join(" ")
                );
            }
        }
    }

    #[test]
    fn the_examples_of_a_manual_are_its_commands_with_what_they_print() {
        let manual = "A line of prose with `$ retrace ctl state` in it.\n\
                      $ retrace ctl hello\n\
                      ```\n\
                      $ retrace ctl click --in=\"Critical Path\" 'Close window'\n\
                      pressed button\n\
                      \x20 ...\n\
                      $ retrace --control\n\
                      not what a command of ctl prints\n\
                      $ retrace ctl type \"\" --enter\n\
                      ```\n\
                      pressed nothing\n";
        assert_eq!(
            examples(manual),
            [
                Example {
                    words: args(&["click", "--in=Critical Path", "Close window"]),
                    prints: vec!["pressed button", "  ..."],
                },
                Example {
                    words: args(&["type", "", "--enter"]),
                    prints: vec![],
                },
            ]
        );
    }

    fn asked(line: &[&str]) -> Request {
        match ctl_from_args(&args(line)).unwrap() {
            Ctl::Ask { request, .. } => request,
            other => panic!("{line:?} asks no window: {other:?}"),
        }
    }

    #[test]
    fn a_request_is_one_line_of_json_and_reads_back_as_itself() {
        let requests = [
            Request::Hello,
            Request::Look {
                within: Some("Critical Path".to_owned()),
                find: None,
                all: false,
                max: Some(50),
            },
            Request::Click {
                target: Target {
                    text: Some("Open".to_owned()),
                    role: Some("button".to_owned()),
                    ..Target::default()
                },
                how: Press::Right,
            },
            Request::Type {
                target: None,
                text: "two\nlines".to_owned(),
                keep: false,
                enter: true,
            },
            Request::Show {
                from: 1.5,
                to: 20.0,
            },
            Request::Set {
                target: Target::from_word("@4").unwrap(),
                value: 300.0,
            },
            Request::Wait {
                text: None,
                gone: Some("Opening".to_owned()),
                seconds: None,
            },
        ];
        for request in requests {
            let line = serde_json::to_string(&request).unwrap();
            assert!(!line.contains('\n'), "{line}");
            assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), request);
        }
        assert_eq!(
            serde_json::to_string(&Request::Click {
                target: Target::from_word("@12").unwrap(),
                how: Press::Part,
            })
            .unwrap(),
            r#"{"do":"click","target":{"ref":12}}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::Look {
                within: Some("Help".to_owned()),
                find: None,
                all: false,
                max: None,
            })
            .unwrap(),
            r#"{"do":"look","in":"Help"}"#
        );
    }

    #[test]
    fn a_target_is_a_reference_a_place_or_the_words_on_a_part() {
        assert_eq!(Target::from_word("@7").unwrap().reference, Some(7));
        assert_eq!(
            Target::from_word("at:10, 20.5").unwrap().at,
            Some([10.0, 20.5])
        );
        assert_eq!(
            Target::from_word("Critical path").unwrap().text.as_deref(),
            Some("Critical path")
        );
        assert!(Target::from_word("@seven").is_err());
        assert!(Target::from_word("at:10").is_err());
    }

    #[test]
    fn the_command_line_of_ctl_is_read_into_a_request() {
        assert_eq!(ctl_from_args(&[]).unwrap(), Ctl::Manual);
        assert_eq!(ctl_from_args(&args(&["help"])).unwrap(), Ctl::Manual);
        assert_eq!(ctl_from_args(&args(&["windows"])).unwrap(), Ctl::Windows);
        assert_eq!(
            ctl_from_args(&args(&["--window=41", "look", "--json", "--find=path"])).unwrap(),
            Ctl::Ask {
                window: Some(41),
                json: true,
                request: Request::Look {
                    within: None,
                    find: Some("path".to_owned()),
                    all: false,
                    max: None,
                },
            }
        );
        assert_eq!(
            asked(&[
                "click",
                "--right",
                "--in=Critical Path",
                "--nth=2",
                "retrace"
            ]),
            Request::Click {
                target: Target {
                    text: Some("retrace".to_owned()),
                    within: Some("Critical Path".to_owned()),
                    nth: Some(2),
                    ..Target::default()
                },
                how: Press::Right,
            }
        );
        assert_eq!(
            asked(&["type", "--into=@3", "--enter", "link"]),
            Request::Type {
                target: Some(Target::from_word("@3").unwrap()),
                text: "link".to_owned(),
                keep: false,
                enter: true,
            }
        );
        // After `--`, a word that starts with dashes is a word.
        assert_eq!(
            asked(&["type", "--", "--log-action-graph"]),
            Request::Type {
                target: None,
                text: "--log-action-graph".to_owned(),
                keep: false,
                enter: false,
            }
        );
        assert_eq!(
            asked(&["point", "@9", "look", "here"]),
            Request::Point {
                target: Target::from_word("@9").unwrap(),
                note: "look here".to_owned(),
            }
        );
        assert_eq!(
            asked(&["show", "10", "25.5"]),
            Request::Show {
                from: 10.0,
                to: 25.5,
            }
        );
        assert_eq!(
            asked(&["set", "--in=Critical Path", "--role=slider", "Step", "3"]),
            Request::Set {
                target: Target {
                    text: Some("Step".to_owned()),
                    role: Some("slider".to_owned()),
                    within: Some("Critical Path".to_owned()),
                    ..Target::default()
                },
                value: 3.0,
            }
        );
        // a number below zero is a word, and not an option
        assert_eq!(
            asked(&["set", "@4", "-2.5"]),
            Request::Set {
                target: Target::from_word("@4").unwrap(),
                value: -2.5,
            }
        );
        assert_eq!(
            serde_json::to_string(&asked(&["set", "@4", "300"])).unwrap(),
            r#"{"do":"set","target":{"ref":4},"value":300.0}"#
        );
        assert_eq!(
            asked(&["wait", "--gone=Opening", "--seconds=60"]),
            Request::Wait {
                text: None,
                gone: Some("Opening".to_owned()),
                seconds: Some(60.0),
            }
        );
    }

    #[test]
    fn a_command_line_that_does_not_read_as_a_request_says_why() {
        for (line, why) in [
            (&["press", "Open"][..], "not a command"),
            (&["click"][..], "wants what to press"),
            (&["click", "Open", "the", "door"][..], "one argument"),
            (
                &["click", "--hard", "Open"][..],
                "--hard is not an option of click",
            ),
            (&["click", "--right", "--double", "Open"][..], "choose one"),
            (&["look", "--max=many"][..], "--max wants a number"),
            (&["look", "--in"][..], "--in wants a value"),
            (&["state", "now"][..], "takes no argument"),
            (&["show", "10"][..], "two times"),
            (&["set", "@4"][..], "the number for it"),
            (&["set", "@4", "300", "now"][..], "the number for it"),
            (&["set", "@4", "many"][..], "many: set wants a number"),
            // these read as numbers, and are none to set
            (&["set", "@4", "inf"][..], "inf: set wants a number"),
            (&["set", "@4", "NaN"][..], "NaN: set wants a number"),
            (&["set", "@seven", "3"][..], "a reference is @ and a number"),
            (
                &["set", "--hard", "@4", "3"][..],
                "--hard is not an option of set",
            ),
            (&["point", "@4"][..], "the note"),
            (&["--window=mine", "state"][..], "process ID"),
            (&["--json=yes", "state"][..], "--json takes no value"),
            // an option that is not one, with no command: not a way to ask for the manual
            (&["--jsno"][..], "--jsno is not an option of retrace ctl"),
            (
                &["--window=41", "--verbose"][..],
                "--verbose is not an option of retrace ctl",
            ),
            (&["help", "--jsno"][..], "--jsno is not an option of help"),
        ] {
            let error = ctl_from_args(&args(line)).unwrap_err();
            assert!(error.contains(why), "{line:?}: {error}");
        }
    }

    #[test]
    fn a_reply_is_printed_as_words_and_an_outline() {
        let look = Look {
            windows: vec![Seen {
                title: "retrace".to_owned(),
                main: true,
                size: [1500.0, 950.0],
                parts: vec![
                    Part {
                        reference: 3,
                        depth: 0,
                        role: "button".to_owned(),
                        text: "Open".to_owned(),
                        pressable: true,
                        ..Part::default()
                    },
                    Part {
                        reference: 9,
                        depth: 1,
                        role: "text box".to_owned(),
                        holds: Some("link".to_owned()),
                        hint: Some("substring, or a digest prefix".to_owned()),
                        is: vec!["has the keyboard".to_owned()],
                        ..Part::default()
                    },
                ],
            }],
            left_out: 12,
            unseen: false,
        };
        let request = Request::Look {
            within: None,
            find: None,
            all: false,
            max: None,
        };
        // What a window that is not drawn answers with says first that it is what was last
        // drawn.
        let unseen = Look {
            unseen: true,
            ..look.clone()
        };
        let reply = Reply::with(serde_json::to_value(&unseen).unwrap());
        let printed = rendered(&request, &reply);
        assert_eq!(printed.lines().next(), Some(LAST_DRAWN), "{printed}");
        assert!(printed.contains("@3 button"), "{printed}");
        let reply = Reply::with(serde_json::to_value(&look).unwrap());
        assert_eq!(
            rendered(&request, &reply),
            "window \u{201c}retrace\u{201d} 1500x950\n  \
             @3 button \u{201c}Open\u{201d}\n    \
             @9 text box holds \u{201c}link\u{201d} hint \u{201c}substring, or a digest prefix\u{201d} \
             (has the keyboard)\n\
             (12 more parts are not shown: narrow it with --find=TEXT or --in=TITLE, or raise --max)\n"
        );
        assert_eq!(rendered(&Request::Unpoint, &Reply::done()), "done\n");
        assert_eq!(
            rendered(
                &Request::Key {
                    keys: "escape".to_owned()
                },
                &Reply::said("pressed escape")
            ),
            "pressed escape\n"
        );
        let mut refused = Reply::said("pressed \u{201c}Copy\u{201d}");
        refused.refused.push(Refused(Outside::Copy).to_string());
        assert!(!refused.went_through());
        assert_eq!(
            rendered(&Request::Hello, &refused),
            "pressed \u{201c}Copy\u{201d}\nrefused: A program is driving this window, and only a \
             person may have it copy to the clipboard.\n"
        );
        assert_eq!(
            rendered(&Request::State, &Reply::failed("no command is open")),
            "not done: no command is open\n"
        );
    }

    #[test]
    fn a_wait_is_bounded_and_the_asker_waits_a_little_longer_than_the_window() {
        assert_eq!(wait_of(None), Duration::from_secs(30));
        assert_eq!(wait_of(Some(5.0)), Duration::from_secs(5));
        assert_eq!(wait_of(Some(1e9)), MAX_WAIT);
        assert_eq!(wait_of(Some(-1.0)), Duration::ZERO);
        assert_eq!(wait_of(Some(f64::NAN)), Duration::ZERO);
        let wait = Request::Wait {
            text: None,
            gone: None,
            seconds: Some(40.0),
        };
        assert_eq!(wait.patience(), Duration::from_secs(40) + PATIENCE);
        assert_eq!(Request::State.patience(), PATIENCE);
    }

    /// The thread that listens works out how long to wait for the window from the request.
    /// A number that no time can be made of does not end it: the wait is the longest there
    /// is, or none.
    #[test]
    fn no_number_that_a_wait_carries_ends_the_thread_that_reads_it() {
        for (sent, waits) in [
            ("1e20", MAX_WAIT),
            ("1.7976931348623157e308", MAX_WAIT),
            ("120.5", MAX_WAIT),
            ("-1e20", Duration::ZERO),
            ("0", Duration::ZERO),
            ("-0.0", Duration::ZERO),
            ("5e-324", Duration::ZERO),
        ] {
            let line = format!(r#"{{"do":"wait","seconds":{sent}}}"#);
            let request: Request = serde_json::from_str(&line).expect(&line);
            assert_eq!(request.patience(), waits + PATIENCE, "{sent}");
        }
        assert_eq!(wait_of(Some(f64::INFINITY)), MAX_WAIT);
        assert_eq!(wait_of(Some(f64::NEG_INFINITY)), Duration::ZERO);
    }

    /// The strip of the window says what a program last did, among words of the window's
    /// own. Whatever a program sent is said short, on one line and between quotation marks,
    /// and a number in a few digits.
    #[test]
    fn what_a_program_sent_is_said_short_on_one_line_and_as_the_programs() {
        let long = "Programs can no longer drive this window.\r\n".repeat(1000);
        let target = |text: &str| Target {
            text: Some(text.to_owned()),
            ..Target::default()
        };
        let far = Target {
            at: Some([f32::MAX, f32::MIN_POSITIVE]),
            ..Target::default()
        };
        let requests = [
            Request::Key { keys: long.clone() },
            Request::Type {
                target: None,
                text: long.clone(),
                keep: false,
                enter: false,
            },
            Request::Open { what: long.clone() },
            Request::Select {
                action: long.clone(),
            },
            Request::Click {
                target: target(&long),
                how: Press::Part,
            },
            Request::Hover {
                target: target(&long),
            },
            Request::Point {
                target: target(&long),
                note: long.clone(),
            },
            Request::Click {
                target: far.clone(),
                how: Press::Pointer,
            },
            Request::Point {
                target: far,
                note: long.clone(),
            },
            Request::Show {
                from: 1e300,
                to: f64::MAX,
            },
            Request::Show {
                from: f64::NAN,
                to: f64::NEG_INFINITY,
            },
            Request::Wait {
                text: Some(long.clone()),
                gone: Some(long.clone()),
                seconds: Some(1e300),
            },
            Request::Look {
                within: Some(long.clone()),
                find: Some(long.clone()),
                all: true,
                max: Some(usize::MAX),
            },
            Request::Set {
                target: target(&long),
                value: f64::MAX,
            },
            Request::Set {
                target: target(&long),
                value: f64::NAN,
            },
        ];
        for request in &requests {
            let says = request.says();
            assert!(says.chars().count() <= 80, "{says}");
            assert!(
                !says.chars().any(char::is_control),
                "it is on one line: {says:?}"
            );
        }
        assert_eq!(
            requests[0].says(),
            "pressed \u{201c}Programs can no longer drive this window\u{2026}\u{201d}"
        );
        assert_eq!(requests[9].says(), "showed 1000000000 s to 1000000000 s");
        assert_eq!(requests[7].says(), "pressed the place 1000000000,0");

        // What is sent as it should be is said as it was.
        let key = Request::Key {
            keys: "cmd+f".to_owned(),
        };
        assert_eq!(key.says(), "pressed \u{201c}cmd+f\u{201d}");
        let show = Request::Show {
            from: 5.0,
            to: 5.85,
        };
        assert_eq!(show.says(), "showed 5 s to 5.85 s");
        let set = Request::Set {
            target: Target::from_word("@4").unwrap(),
            value: 300.0,
        };
        assert_eq!(set.says(), "set @4 to 300");
        assert!(set.acts(), "a number set in a part is the program's doing");
        let place = Target {
            at: Some([640.0, 300.5]),
            ..Target::default()
        };
        assert_eq!(place.says(), "the place 640,300.5");

        // The window's quotation marks are the only ones: a program's words do not end
        // before the window's mark, to go on as the window's own.
        let open = Request::Open {
            what: "/tmp/a\u{201d}. Press \u{201c}Stop it\u{201d} later. \u{201c}".to_owned(),
        };
        assert_eq!(
            open.says(),
            "opened \u{201c}/tmp/a\". Press \"Stop it\" later. \"\u{201d}"
        );
        // A break of the line is a space, whichever it is: the line and paragraph
        // separators, and the next-line character, are told here by their numbers.
        let [line, paragraph, next] =
            [0x2028, 0x2029, 0x85].map(|c| char::from_u32(c).expect("a character"));
        assert_eq!(
            shortened(
                &format!("one\ntwo\rthree{line}four{paragraph}five\tsix{next}seven"),
                60
            ),
            "one two three four five six seven"
        );
        assert_eq!(shortened("abcdef", 3), "abc\u{2026}");
        assert_eq!(shortened("abc", 3), "abc");
    }

    /// A window that is not drawn still does what takes it no frame.
    #[test]
    fn what_takes_the_window_to_draw_is_told_from_what_does_not() {
        let part = || Target::from_word("Open").unwrap();
        let draws = [
            Request::Click {
                target: part(),
                how: Press::Part,
            },
            Request::Hover { target: part() },
            Request::Type {
                target: None,
                text: "link".to_owned(),
                keep: false,
                enter: false,
            },
            Request::Key {
                keys: "escape".to_owned(),
            },
            Request::Set {
                target: part(),
                value: 3.0,
            },
            Request::Open {
                what: "a-log.pb.zst".to_owned(),
            },
            Request::Wait {
                text: None,
                gone: None,
                seconds: None,
            },
        ];
        let does_not = [
            Request::Shot,
            Request::Hello,
            Request::Look {
                within: None,
                find: None,
                all: false,
                max: None,
            },
            Request::State,
            Request::Select {
                action: "link".to_owned(),
            },
            Request::Show { from: 0.0, to: 1.0 },
            Request::Point {
                target: part(),
                note: "here".to_owned(),
            },
            Request::Unpoint,
        ];
        for request in &draws {
            assert!(request.draws(), "{request:?}");
        }
        for request in &does_not {
            assert!(!request.draws(), "{request:?}");
        }
    }

    /// A picture goes from the window to the program in the answer, and `retrace ctl shot`
    /// is read as where to write it.
    #[test]
    fn a_picture_is_handed_over_in_the_answer_and_shot_names_the_file_for_it() {
        let picture = crate::picture::Picture::new(2, 1, vec![255, 0, 0, 0, 0, 255]).unwrap();
        let reply = Shot::reply(&picture);
        assert!(reply.ok);
        // one line of JSON, as every answer is
        let line = serde_json::to_string(&reply).unwrap();
        assert!(!line.contains('\n'));
        let reply: Reply = serde_json::from_str(&line).unwrap();
        let shot = Shot::of(&reply).expect("the answer has the picture");
        assert_eq!(
            shot,
            Shot {
                width: 2,
                height: 1,
                png: picture.png(),
            }
        );
        assert_eq!(
            shot.said(Path::new("out/window.png")),
            "wrote out/window.png: a picture of the window, 2x1"
        );
        // on a terminal the picture is not printed
        assert_eq!(
            rendered(&Request::Shot, &reply),
            "a picture of the window, 2x1\n"
        );
        assert_eq!(Shot::of(&Reply::done()), None);
        assert_eq!(Shot::of(&Reply::said("no picture")), None);
        let spoiled = Reply::with(serde_json::json!({
            "picture": { "width": 2, "height": 1, "png": "not base64!" },
        }));
        assert_eq!(Shot::of(&spoiled), None);
        assert_eq!(
            rendered(&Request::Shot, &spoiled),
            "the window's answer had no picture in it\n"
        );

        let words = |words: &[&str]| -> Vec<String> {
            words.iter().map(|word| (*word).to_owned()).collect()
        };
        assert_eq!(
            ctl_from_args(&words(&["--window=7", "shot", "window.png"])),
            Ok(Ctl::Shot {
                window: Some(7),
                json: false,
                file: PathBuf::from("window.png"),
            })
        );
        assert!(ctl_from_args(&words(&["shot"])).is_err());
        assert!(ctl_from_args(&words(&["shot", "a.png", "b.png"])).is_err());
        assert_eq!(
            serde_json::to_string(&Request::Shot).unwrap(),
            r#"{"do":"shot"}"#
        );
        assert!(
            !Request::Shot.acts(),
            "a picture does nothing to the window"
        );
    }

    #[test]
    fn everything_that_acts_outside_the_window_says_what_it_is() {
        for outside in [
            Outside::AskRecord,
            Outside::FetchLog,
            Outside::LookUp,
            Outside::StartRun,
            Outside::Remove,
            Outside::ChooseFile,
            Outside::Copy,
            Outside::OpenLink,
            Outside::ChangeSettings,
        ] {
            let says = Refused(outside).to_string();
            assert!(says.contains(outside.says()), "{says}");
            assert!(says.contains("only a person may"), "{says}");
        }
    }
}

/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! What the timeline does at a key. The View menu offers the same things, each with its key
//! beside it, and the keys page of Help lists them from here, so that there is one list.

/// One thing the timeline does at a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewAct {
    ZoomIn,
    ZoomOut,
    TallerRows,
    ShorterRows,
    FitTime,
    FitAll,
    OutlineCriticalPath,
    NextMatch,
    PreviousMatch,
    Back,
    CloseEveryPopup,
}

impl ViewAct {
    /// In the order the View menu and the keys page list them.
    pub const ALL: [Self; 11] = [
        Self::ZoomIn,
        Self::ZoomOut,
        Self::TallerRows,
        Self::ShorterRows,
        Self::FitTime,
        Self::FitAll,
        Self::OutlineCriticalPath,
        Self::NextMatch,
        Self::PreviousMatch,
        Self::Back,
        Self::CloseEveryPopup,
    ];

    /// What the View menu calls it.
    pub fn name(self) -> &'static str {
        match self {
            Self::ZoomIn => "Zoom in",
            Self::ZoomOut => "Zoom out",
            Self::TallerRows => "Taller rows",
            Self::ShorterRows => "Shorter rows",
            Self::FitTime => "Fit the whole command across the width",
            Self::FitAll => "Fit the width, and as many lanes as will fit",
            Self::OutlineCriticalPath => "Outline the critical path",
            Self::NextMatch => "Next Find match",
            Self::PreviousMatch => "Previous Find match",
            Self::Back => "Back to the action selected before",
            Self::CloseEveryPopup => "Close every popup",
        }
    }

    /// Its key: as the menu and the keys page show it, the key or keys of the keyboard that do
    /// it, and whether Shift is held with them (`None`: held or not).
    fn bound(self) -> (&'static str, &'static [egui::Key], Option<bool>) {
        use egui::Key;
        match self {
            // `=` too: on many keyboards `+` is that key with Shift
            Self::ZoomIn => ("+", &[Key::Plus, Key::Equals], None),
            Self::ZoomOut => ("-", &[Key::Minus], None),
            Self::TallerRows => ("]", &[Key::CloseBracket], None),
            Self::ShorterRows => ("[", &[Key::OpenBracket], None),
            Self::FitTime => ("F", &[Key::F], Some(false)),
            Self::FitAll => ("Shift+F", &[Key::F], Some(true)),
            Self::OutlineCriticalPath => ("C", &[Key::C], None),
            Self::NextMatch => ("N", &[Key::N], Some(false)),
            Self::PreviousMatch => ("Shift+N", &[Key::N], Some(true)),
            Self::Back => ("Backspace", &[Key::Backspace], None),
            Self::CloseEveryPopup => ("Shift+Esc", &[Key::Escape], Some(true)),
        }
    }

    /// Its key, as the menu and the keys page show it.
    pub fn key(self) -> &'static str {
        self.bound().0
    }

    /// Whether its key is pressed in `input`.
    pub fn is_pressed(self, input: &egui::InputState) -> bool {
        let (_, keys, shift) = self.bound();
        shift.is_none_or(|held| held == input.modifiers.shift)
            && keys.iter().any(|key| input.key_pressed(*key))
    }

    /// What the keys pressed in `input` ask of the timeline. Closing every popup is not among
    /// them: the window takes that key itself, whichever of its parts has the keyboard.
    pub fn pressed(input: &egui::InputState) -> Vec<Self> {
        // A key with Ctrl or Command asks for something else: Find, a copy, larger text. Ctrl
        // with Alt is no such chord: Windows reports AltGr so, and many keyboards write a
        // bracket with AltGr.
        let held = input.modifiers;
        let alt_gr = held.ctrl && held.alt && !held.mac_cmd;
        if (held.ctrl || held.command || held.mac_cmd) && !alt_gr {
            return Vec::new();
        }
        Self::ALL
            .into_iter()
            .filter(|act| *act != Self::CloseEveryPopup && act.is_pressed(input))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    /// What the window is given as `key` is pressed with `held`.
    fn input(held: egui::Modifiers, key: egui::Key) -> egui::InputState {
        let mut input = egui::InputState::default();
        input.modifiers = held;
        input.events.push(egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: held,
        });
        input
    }

    /// The timeline's acts, each with every way its key is pressed.
    fn presses() -> Vec<(ViewAct, egui::Modifiers, egui::Key)> {
        let (plain, shift) = (egui::Modifiers::NONE, egui::Modifiers::SHIFT);
        ViewAct::ALL
            .into_iter()
            .filter(|act| *act != ViewAct::CloseEveryPopup)
            .flat_map(|act| {
                let (_, keys, held) = act.bound();
                let held = match held {
                    Some(true) => vec![shift],
                    Some(false) => vec![plain],
                    None => vec![plain, shift],
                };
                keys.iter().flat_map(move |key| {
                    held.clone().into_iter().map(move |held| (act, held, *key))
                })
            })
            .collect()
    }

    #[test]
    fn the_key_shown_for_an_act_is_the_key_that_does_it() {
        for act in ViewAct::ALL {
            let (shown, keys, shift) = act.bound();
            let (with_shift, named) = match shown.strip_prefix("Shift+") {
                Some(named) => (true, named),
                None => (false, shown),
            };
            let named = egui::Key::from_name(named).expect("the name of a key");
            assert!(keys.contains(&named), "{act:?} is shown as {shown}");
            assert_eq!(
                shift == Some(true),
                with_shift,
                "{act:?} is shown as {shown}"
            );
        }
        for (act, held, key) in presses() {
            assert_eq!(
                ViewAct::pressed(&input(held, key)),
                [act],
                "{held:?} {key:?}"
            );
        }
        // The window takes this one itself, so the timeline is not asked for it.
        let close = input(egui::Modifiers::SHIFT, egui::Key::Escape);
        assert!(ViewAct::CloseEveryPopup.is_pressed(&close));
        assert!(
            !ViewAct::CloseEveryPopup.is_pressed(&input(egui::Modifiers::NONE, egui::Key::Escape))
        );
        assert!(ViewAct::pressed(&close).is_empty());
    }

    #[test]
    fn a_key_asks_nothing_of_the_timeline_while_ctrl_or_command_is_held() {
        let with = [
            egui::Modifiers::CTRL,
            egui::Modifiers::COMMAND,
            egui::Modifiers::MAC_CMD,
        ];
        for (act, held, key) in presses() {
            for with in with {
                let asked = ViewAct::pressed(&input(held | with, key));
                assert!(
                    asked.is_empty(),
                    "{act:?} with {with:?} asked for {asked:?}"
                );
            }
            // Alt is left alone: some keyboards write a bracket with it.
            let alt = held | egui::Modifiers::ALT;
            assert_eq!(
                ViewAct::pressed(&input(alt, key)),
                [act],
                "{act:?} with Alt"
            );
            // So is AltGr, which other keyboards write a bracket with. Windows reports it as
            // Ctrl and Alt, and Ctrl is Command too on every system but a Mac.
            let alt_gr = alt | egui::Modifiers::CTRL | egui::Modifiers::COMMAND;
            assert_eq!(
                ViewAct::pressed(&input(alt_gr, key)),
                [act],
                "{act:?} with AltGr"
            );
            // Command with Option on a Mac is a chord like any other with Command.
            let mac_chord = alt | egui::Modifiers::MAC_CMD | egui::Modifiers::COMMAND;
            let asked = ViewAct::pressed(&input(mac_chord, key));
            assert!(asked.is_empty(), "{act:?} with Command and Option");
        }
    }

    #[test]
    fn every_act_has_a_name_and_a_key_of_its_own() {
        let names: HashSet<_> = ViewAct::ALL.iter().map(|act| act.name()).collect();
        let keys: HashSet<_> = ViewAct::ALL.iter().map(|act| act.key()).collect();
        assert_eq!(names.len(), ViewAct::ALL.len());
        assert_eq!(keys.len(), ViewAct::ALL.len());
        assert!(names.iter().chain(&keys).all(|text| !text.is_empty()));
    }
}

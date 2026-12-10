/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The window's own source, for the tests that hold all of it to a rule: where a color may
//! be written out, what may make a window, and what acts outside the window.

/// Every file of the window, by its name under `src/`: `gui.rs` and what is under `gui/`.
pub(crate) const WINDOW: &[(&str, &str)] = &[
    ("gui.rs", include_str!("../gui.rs")),
    ("gui/cache_ui.rs", include_str!("cache_ui.rs")),
    ("gui/canvas.rs", include_str!("canvas.rs")),
    ("gui/cascade.rs", include_str!("cascade.rs")),
    ("gui/colors.rs", include_str!("colors.rs")),
    ("gui/command_ui.rs", include_str!("command_ui.rs")),
    ("gui/detail_ui.rs", include_str!("detail_ui.rs")),
    ("gui/driver.rs", include_str!("driver.rs")),
    ("gui/execution_ui.rs", include_str!("execution_ui.rs")),
    ("gui/help_menu.rs", include_str!("help_menu.rs")),
    ("gui/keys.rs", include_str!("keys.rs")),
    ("gui/looks.rs", include_str!("looks.rs")),
    ("gui/offscreen.rs", include_str!("offscreen.rs")),
    ("gui/load_pipeline.rs", include_str!("load_pipeline.rs")),
    ("gui/markdown.rs", include_str!("markdown.rs")),
    ("gui/open.rs", include_str!("open.rs")),
    ("gui/panels.rs", include_str!("panels.rs")),
    ("gui/prefs_ui.rs", include_str!("prefs_ui.rs")),
    ("gui/reported_path.rs", include_str!("reported_path.rs")),
    ("gui/rerun_ui.rs", include_str!("rerun_ui.rs")),
    ("gui/scanned.rs", include_str!("scanned.rs")),
    ("gui/stagebar.rs", include_str!("stagebar.rs")),
    ("gui/widgets.rs", include_str!("widgets.rs")),
];

/// The lines of `source` that are code of the window itself: not its comments, and not its
/// module of tests, wherever in the file that is.
pub(crate) fn code(source: &str) -> impl Iterator<Item = &str> {
    let mut in_tests = false;
    source.lines().filter(move |line| {
        in_tests |= *line == "mod tests {";
        let left_out = in_tests || line.trim_start().starts_with("//");
        // the module ends where a line is its closing brace and nothing else
        in_tests &= *line != "}";
        !left_out
    })
}

/// How often `text` is in the code of each file of the window that has it, but for the file
/// `home`, where it belongs.
pub(crate) fn written_outside(home: &str, text: &str) -> Vec<(&'static str, usize)> {
    WINDOW
        .iter()
        .filter(|(file, _)| *file != home)
        .map(|(file, source)| {
            let times = code(source).map(|line| line.matches(text).count()).sum();
            (*file, times)
        })
        .filter(|(_, times)| *times > 0)
        .collect()
}

/// The modules that `source`, the text of the window's file `file`, says are in files of
/// their own, each by the name its file has under `src/`: `mod x;`, whoever may see it.
#[cfg(test)]
fn declared_in(file: &str, source: &str) -> Vec<String> {
    let dir = file.trim_end_matches(".rs");
    code(source)
        .filter_map(|line| {
            let line = line.trim_start();
            let line = match line.strip_prefix("pub") {
                // `pub(crate)`, `pub(super)` and the like
                Some(seen_by) if seen_by.starts_with('(') => seen_by.split_once(')')?.1,
                Some(seen_by) => seen_by,
                None => line,
            };
            let module = line.trim_start().strip_prefix("mod ")?.strip_suffix(';')?;
            Some(format!("{dir}/{}.rs", module.trim()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `WINDOW` is written by hand: a module of the window that is not in it would be held
    /// to no rule. A module is one that any file of the window declares, not only the first.
    #[test]
    fn every_file_of_the_window_is_listed() {
        let listed: Vec<&str> = WINDOW.iter().map(|(file, _)| *file).collect();
        let missing: Vec<String> = WINDOW
            .iter()
            .flat_map(|(file, source)| declared_in(file, source))
            .filter(|module| !listed.contains(&module.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "These modules of the window are held to none of the rules that its source is \
             scanned for. Add them to `WINDOW`: {missing:?}"
        );
        assert!(
            declared_in("gui.rs", include_str!("../gui.rs")).len() >= 20,
            "the modules that `gui.rs` declares are found"
        );
    }

    #[test]
    fn a_module_in_a_file_of_its_own_is_found_however_it_is_declared() {
        let source = "pub mod a;\nmod b;\npub(crate) mod c;\npub(in crate::gui) mod d;\n\
                      #[cfg(test)]\nmod e;\n    mod f;\n// mod g;\nmod inline {\n}\n\
                      use h::mod_i;\nmod tests {\n    mod j;\n}\n";
        assert_eq!(
            declared_in("gui.rs", source),
            ["a", "b", "c", "d", "e", "f"].map(|module| format!("gui/{module}.rs"))
        );
        // a module that a file under `gui/` declares is in the directory of that file's name
        assert_eq!(
            declared_in("gui/open.rs", "mod table;\n"),
            ["gui/open/table.rs"]
        );
    }

    /// A name in `WINDOW` beside the text of another file would hold that other file to the
    /// rules twice, and the named one to none.
    #[test]
    fn each_listed_file_is_beside_its_own_text() {
        let pairs: Vec<(&str, &str)> = include_str!("scanned.rs")
            .lines()
            .filter_map(|line| {
                let listed = line.trim().strip_prefix("(\"")?;
                let (file, text) = listed.split_once("\", include_str!(\"")?;
                Some((file, text.strip_suffix("\")),")?))
            })
            .collect();
        assert_eq!(
            pairs.len(),
            WINDOW.len(),
            "each entry of `WINDOW` is on a line of its own, as `(\"name\", include_str!(\"file\")),`"
        );
        for (file, text) in pairs {
            // the text is named from `src/gui/`, where this file is
            let own = match file.strip_prefix("gui/") {
                Some(under_gui) => under_gui.to_owned(),
                None => format!("../{file}"),
            };
            assert_eq!(text, own, "`{file}` is beside the text of another file");
        }
    }

    #[test]
    fn code_is_what_is_neither_a_comment_nor_a_test() {
        let source = "//! About the file.\nfn drawn() {\n    // why\n    paint(); // how\n}\n\n\
                      #[cfg(test)]\nmod tests {\n    fn checked() {}\n}\n\nfn after_the_tests() {}\n";
        let kept: Vec<&str> = code(source).collect();
        assert_eq!(
            kept,
            [
                "fn drawn() {",
                "    paint(); // how",
                "}",
                "",
                "#[cfg(test)]",
                "",
                "fn after_the_tests() {}",
            ]
        );
    }

    #[test]
    fn what_is_written_is_counted_by_file_but_for_its_home() {
        // written once in the window: where this file defines it
        let defined = "fn written_outside(";
        assert_eq!(written_outside("gui/scanned.rs", defined), []);
        assert_eq!(
            written_outside("gui/widgets.rs", defined),
            [("gui/scanned.rs", 1)]
        );
    }
}

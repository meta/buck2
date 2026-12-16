/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! What a report of a problem with retrace starts as, and where it is sent.

/// Where a problem with retrace is reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    /// What its link shows.
    pub shown: &'static str,
    /// Where its link leads.
    pub url: &'static str,
}

/// Where the Buck2 that anyone can get takes reports. Retrace is a part of it.
pub const ISSUES: Place = Place {
    shown: "github.com/facebook/buck2/issues",
    url: "https://github.com/facebook/buck2/issues",
};

// The file is not part of the open-source tree, so the lines that name it are not either.
// @oss-disable: #[cfg(fbcode_build)]
// @oss-disable: #[path = "facebook/report.rs"]
// @oss-disable: mod inside;

/// Where a problem with this build of retrace is reported.
#[cfg(fbcode_build)]
pub fn place() -> Place {
    inside::PLACE
}

/// Where a problem with this build of retrace is reported.
#[cfg(not(fbcode_build))]
pub fn place() -> Place {
    ISSUES
}

/// A way to start a report with its lines already in it.
#[derive(Clone, Copy, Debug)]
pub struct Start {
    /// What its link shows.
    pub shown: &'static str,
    /// What a person is told of it: what the link opens, and what is left for them to do.
    pub says: &'static str,
    /// Where its link leads for a report that starts with these lines.
    pub link: fn(&str) -> String,
}

/// The way this build of retrace has of its own to start a report, if it has one. A build that
/// has one takes reports that way, and questions at its [`place`].
#[cfg(fbcode_build)]
pub fn start() -> Option<Start> {
    Some(inside::START)
}

/// The way this build of retrace has of its own to start a report, if it has one. A build that
/// has one takes reports that way, and questions at its [`place`].
#[cfg(not(fbcode_build))]
pub fn start() -> Option<Start> {
    None
}

/// What a report starts as: room for what happened, then what whoever looks into it needs to
/// know of this retrace. `version` is the version line, and `command` the Command ID of the
/// command on screen, where there is one.
pub fn template(version: &str, command: Option<&str>) -> String {
    let mut text = format!(
        "What I did:\n\nWhat I expected:\n\nWhat happened:\n\nretrace {version}, {} {}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    if let Some(command) = command {
        text.push_str(&format!("Command ID: {command}\n"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_starts_with_room_for_what_happened_and_ends_with_what_this_retrace_is() {
        let text = template("Beta (0123456789ab)", Some("aaaa-bbbb"));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[..6],
            [
                "What I did:",
                "",
                "What I expected:",
                "",
                "What happened:",
                ""
            ]
        );
        assert_eq!(
            lines[6],
            format!(
                "retrace Beta (0123456789ab), {} {}",
                std::env::consts::OS,
                std::env::consts::ARCH
            )
        );
        assert_eq!(lines[7..], ["Command ID: aaaa-bbbb"]);
        assert!(text.ends_with('\n'));

        // with no command on screen, there is none to name
        let text = template("Beta (0123456789ab)", None);
        assert_eq!(text.lines().count(), 7);
        assert!(!text.contains("Command ID"), "{text}");
    }

    #[test]
    fn a_problem_is_reported_at_a_place_on_the_web() {
        for place in [ISSUES, place()] {
            assert!(place.url.starts_with("https://"), "{}", place.url);
            assert!(!place.shown.is_empty());
        }
        assert_eq!(ISSUES.url, format!("https://{}", ISSUES.shown));
    }

    /// The build that anyone can get sends reports to the place that anyone can reach.
    #[cfg(not(fbcode_build))]
    #[test]
    fn the_open_source_build_reports_to_the_issue_tracker() {
        assert_eq!(place(), ISSUES);
    }

    /// That build's page stays as it is: a report is written at the issue tracker.
    #[cfg(not(fbcode_build))]
    #[test]
    fn the_open_source_build_has_no_way_of_its_own_to_start_a_report() {
        assert!(start().is_none());
    }
}

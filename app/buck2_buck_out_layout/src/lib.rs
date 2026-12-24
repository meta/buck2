/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! How buck2 lays out `buck-out`, for tools that read paths out of it.
//!
//! Every daemon owns `buck-out/<isolation dir>/` under the project root. The
//! default isolation dir, [`DEFAULT_ISOLATION_DIR`], keeps its outputs directly
//! under that directory and its actions resolve their paths against the project
//! root. A non-default isolation dir may instead be its actions' root: it then
//! mirrors the project root's entries and keeps its outputs at
//! `buck-out/<isolation dir>/buck-out/v2/`, so that an output path relative to
//! the action root reads exactly as the default daemon's would. A path recorded
//! by such an action, in debug info or a dep file, resolves from that action
//! root and nowhere else.
//!
//! This crate has no dependencies so that tools outside buck2 can share these
//! facts instead of restating them.

use std::ffi::OsStr;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

/// The directory under the project root that holds every daemon's state.
pub const BUCK_OUT: &str = "buck-out";

/// The isolation dir used when none is given. Its action root is always the
/// project root.
pub const DEFAULT_ISOLATION_DIR: &str = "v2";

/// The action root an output under `buck-out` was produced from, when that is
/// not the project root: `<project_root>/buck-out/<isolation dir>` for a path of
/// the form `buck-out/<isolation dir>/buck-out/v2/...`. `path` may be absolute
/// under `project_root` or relative to it.
pub fn action_root_of(path: &Path, project_root: &Path) -> Option<PathBuf> {
    let relative = path.strip_prefix(project_root).unwrap_or(path);
    let mut components = relative.components();
    let mut next_normal = || match components.next()? {
        Component::Normal(name) => Some(name),
        _ => None,
    };
    if next_normal()? != BUCK_OUT {
        return None;
    }
    let isolation = next_normal()?;
    if next_normal()? != BUCK_OUT || next_normal()? != DEFAULT_ISOLATION_DIR {
        return None;
    }
    Some(project_root.join(BUCK_OUT).join(OsStr::new(isolation)))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::path::PathBuf;

    use super::action_root_of;

    const ROOT: &str = "/data/source/fbsource";

    #[test]
    fn nested_output_names_its_action_root() {
        assert_eq!(
            action_root_of(
                Path::new("/data/source/fbsource/buck-out/foo/buck-out/v2/gen/fbcode/x/__x__/x"),
                Path::new(ROOT),
            ),
            Some(PathBuf::from("/data/source/fbsource/buck-out/foo"))
        );
        assert_eq!(
            action_root_of(Path::new("buck-out/foo/buck-out/v2/gen/x"), Path::new(ROOT)),
            Some(PathBuf::from("/data/source/fbsource/buck-out/foo"))
        );
    }

    #[test]
    fn flat_and_default_outputs_resolve_from_the_project_root() {
        for p in [
            "/data/source/fbsource/buck-out/v2/gen/fbcode/x/__x__/x",
            "/data/source/fbsource/buck-out/foo/gen/fbcode/x/__x__/x",
            "/data/source/fbsource/fbcode/x/x.cpp",
            "/elsewhere/buck-out/foo/buck-out/v2/gen/x",
        ] {
            assert_eq!(action_root_of(Path::new(p), Path::new(ROOT)), None, "{p}");
        }
    }
}

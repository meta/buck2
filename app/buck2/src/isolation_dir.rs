/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_cmd_debug_client::DebugCommand;
use buck2_common::invocation_paths::RESERVED_BUCK_OUT_PREFIX;
use buck2_core::warn_user;
use buck2_error::BuckErrorContext;
use buck2_fs::paths::file_name::FileNameBuf;

use crate::CommandKind;

#[derive(Debug, buck2_error::Error)]
#[error(
    "Invalid isolation dir name `{0}`. Isolation dir names can only contain lowercase ASCII \
     letters, digits, and symbols `_`, `.`, `=`, `-`, `~`, `@`, `!`, and `+`. \
     This will become a hard error in a future release."
)]
#[buck2(tag = Input)]
struct InvalidIsolationDirName(String);

fn is_valid_isolation_dir_byte(b: u8) -> bool {
    b.is_ascii_lowercase()
        || b.is_ascii_digit()
        || matches!(b, b'_' | b'.' | b'=' | b'-' | b'~' | b'@' | b'!' | b'+')
}

fn validate_isolation_dir_chars(s: &str) -> buck2_error::Result<()> {
    if !s.bytes().all(is_valid_isolation_dir_byte) {
        return Err(InvalidIsolationDirName(s.to_owned()).into());
    }
    Ok(())
}

/// Whether `cmd` validates `--isolation-dir` against the strict character set.
///
/// Cleanup and kill commands stay exempt so legacy isolation dirs can still be cleaned or
/// stopped, and internal helpers inherit the parent's environment without choosing an
/// isolation dir of their own.
fn validates_isolation_dir(cmd: &CommandKind) -> bool {
    match cmd {
        #[cfg(not(client_only))]
        CommandKind::Daemon(_)
        | CommandKind::Forkserver(_)
        | CommandKind::InternalTestRunner(_) => false,
        CommandKind::Clean(_)
        | CommandKind::Cleanall(_)
        | CommandKind::Kill(_)
        | CommandKind::Killall(_) => false,
        CommandKind::Debug(DebugCommand::PersistEventLogs(_) | DebugCommand::UploadReLogs(_)) => {
            false
        }
        _ => true,
    }
}

pub(crate) fn check_isolation_dir(
    cmd: &CommandKind,
    isolation_dir: &FileNameBuf,
) -> buck2_error::Result<()> {
    if validates_isolation_dir(cmd) {
        if let Err(err) = validate_isolation_dir_chars(isolation_dir.as_str()) {
            warn_user!("invalid_isolation_dir", err, task: false);
        }
    }
    Ok(())
}

pub(crate) fn parse_isolation_dir(s: &str) -> buck2_error::Result<FileNameBuf> {
    if s.starts_with(RESERVED_BUCK_OUT_PREFIX) {
        return Err(buck2_error::buck2_error!(
            buck2_error::ErrorTag::Input,
            "Isolation dir names starting with `{RESERVED_BUCK_OUT_PREFIX}` are reserved for buck2's internal use"
        ));
    }
    FileNameBuf::try_from(s.to_owned()).buck_error_context("isolation dir must be a directory name")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Opt;

    #[test]
    fn isolation_dir_char_validation() {
        for valid in ["v2", ".autodeps2", "a_z-0.9=~@!+"] {
            assert!(
                validate_isolation_dir_chars(valid).is_ok(),
                "`{valid}` should be a valid isolation dir"
            );
        }

        for invalid in [
            "foo bar",
            "test\u{2009}run",
            "caf\u{00E9}",
            "foo,bar",
            "foo$bar",
            "foo:bar",
            "V2",
            "Foo",
            "a_Z-0.9=~@!+",
        ] {
            assert!(
                validate_isolation_dir_chars(invalid).is_err(),
                "`{invalid:?}` should fail strict isolation dir validation"
            );
        }
    }

    #[test]
    fn isolation_dir_validation_skips_cleanup_and_helpers() {
        let parse_cmd = |args: &[&str]| {
            let matches = Opt::clap_command()
                .try_get_matches_from(std::iter::once("buck2").chain(args.iter().copied()))
                .expect("test arguments should parse");
            Opt::from_clap_matches(&matches)
                .expect("test arguments should construct Opt")
                .cmd
        };

        assert!(validates_isolation_dir(&parse_cmd(&["build"])));
        for exempt in [
            &["clean"][..],
            &["cleanall"][..],
            &["kill"][..],
            &["killall"][..],
            &[
                "debug",
                "persist-event-logs",
                "--manifold-name",
                "m",
                "--local-path",
                "/tmp/log",
                "--trace-id",
                "00000000-0000-0000-0000-000000000000",
            ][..],
            &[
                "debug",
                "upload-re-logs",
                "--session-id",
                "s",
                "--logs-dir",
                "/tmp/logs",
            ][..],
        ] {
            assert!(
                !validates_isolation_dir(&parse_cmd(exempt)),
                "`{exempt:?}` should be exempt from strict isolation dir validation"
            );
        }
    }
}

/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_interpreter_for_build::interpreter::testing::Tester;
use indoc::indoc;

#[test]
fn test_host_info() -> buck2_error::Result<()> {
    let mut tester = Tester::new().unwrap();
    tester.run_starlark_test(indoc!(
        r#"
            def test():
                assert_eq(True, host_info().os.is_linux)
                assert_eq(False, host_info().os.is_macos)
                assert_eq(False, host_info().os.is_macos)

                assert_eq(True, host_info().arch.is_x86_64)
                assert_eq(False, host_info().arch.is_arm)
                assert_eq(False, host_info().arch.is_mipsel64)

            "#
    ))?;
    Ok(())
}

#[test]
fn test_buck_v2() -> buck2_error::Result<()> {
    let mut tester = Tester::new().unwrap();
    tester.run_starlark_test(indoc!(
        r#"
            def test():
                assert_eq(True, hasattr(host_info(), "buck2"))
                assert_eq(False, hasattr(host_info(), "buck1"))
        "#
    ))?;
    Ok(())
}

/// What a `.bzl` file sees of the values, apart from their fields.
#[test]
fn test_host_info_values() -> buck2_error::Result<()> {
    let mut tester = Tester::new().unwrap();
    tester.run_starlark_test(indoc!(
        r#"
            def test():
                info = host_info()
                assert_eq("record", type(info))
                assert_eq(["arch", "buck2", "os", "xcode"], dir(info))
                assert_eq(True, info.buck2)

                assert_eq("record", type(info.os))
                assert_eq(
                    "record[HostInfoOs](is_linux=True, is_macos=False, is_windows=False, is_freebsd=False, is_unknown=False)",
                    repr(info.os),
                )
                assert_eq(
                    '{"is_linux":true,"is_macos":false,"is_windows":false,"is_freebsd":false,"is_unknown":false}',
                    json.encode(info.os),
                )
                assert_eq(info.os, host_info().os)

                # The typechecker refuses the comparison where it sees the types.
                def untyped(x):
                    return x

                assert_eq(
                    False,
                    info.os == untyped(struct(is_linux = True, is_macos = False, is_windows = False, is_freebsd = False, is_unknown = False)),
                )

                assert_eq("record", type(info.arch))
                assert_eq(13, len(dir(info.arch)))

                assert_eq(
                    "record[HostInfoXcode](version_string=None, major_version=None, minor_version=None, patch_version=None, build_number=None)",
                    repr(info.xcode),
                )
        "#
    ))?;
    Ok(())
}

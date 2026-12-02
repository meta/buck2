/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(test)]

use buck2_build_api::interpreter::rule_defs::provider::callable::register_provider;
use buck2_build_api::interpreter::rule_defs::provider::registration::register_builtin_providers;
use buck2_core::bzl::ImportPath;
use buck2_interpreter_for_build::interpreter::testing::Tester;
use buck2_interpreter_for_build::label::testing::label_creator;
use indoc::indoc;

/// Test `equals` in generated code for providers.
#[test]
fn test_equals() -> buck2_error::Result<()> {
    let mut tester = Tester::new()?;

    tester.additional_globals(register_builtin_providers);
    tester.additional_globals(label_creator);

    tester.run_starlark_bzl_test(indoc!(
        r#"
            def test():
                x = target_label("root//bar:baz")
                y = target_label("root//quux:corge")
                a0 = ConstraintSettingInfo(label = x)
                a1 = ConstraintSettingInfo(label = x)
                b = ConstraintSettingInfo(label = y)
                assert_eq(a0, a1)
                assert_ne(a0, b)
        "#
    ))?;

    Ok(())
}

/// A builtin provider hashes as a user-defined one does: equal providers are one key, frozen or
/// not, and a provider that holds a value that does not hash does not hash.
#[test]
fn test_hashes_as_a_user_defined_provider() -> buck2_error::Result<()> {
    let mut tester = Tester::new()?;

    tester.additional_globals(register_builtin_providers);
    tester.additional_globals(register_provider);
    tester.additional_globals(label_creator);

    // A loaded module's values are frozen.
    tester.add_import(
        &ImportPath::testing_new("root//provider:frozen.bzl"),
        indoc!(
            r#"
            UserInfo = provider(fields = ["label"])
            frozen = [
                {info(label = target_label("root//bar:baz")): "frozen"}
                for info in [ConstraintSettingInfo, UserInfo]
            ]
            "#
        ),
    )?;
    tester.run_starlark_bzl_test(indoc!(
        r#"
            load("//provider:frozen.bzl", "UserInfo", "frozen")

            def test():
                x = target_label("root//bar:baz")
                y = target_label("root//quux:corge")
                for info, frozen_dict in zip([ConstraintSettingInfo, UserInfo], frozen):
                    d = {info(label = x): "x"}
                    assert_eq(d[info(label = x)], "x")
                    assert_true(info(label = y) not in d)
                    d[info(label = y)] = "y"
                    assert_eq(len(d), 2)
                    assert_eq(frozen_dict[info(label = x)], "frozen")
        "#
    ))?;

    for unhashable in ["DefaultInfo()", "UserInfo(label = {})"] {
        tester.run_starlark_bzl_test_expecting_error(
            &format!(
                indoc!(
                    r#"
                    load("//provider:frozen.bzl", "UserInfo")

                    def test():
                        {{{}: 1}}
                    "#
                ),
                unhashable
            ),
            "Value of type `dict` is not hashable",
        );
    }

    Ok(())
}

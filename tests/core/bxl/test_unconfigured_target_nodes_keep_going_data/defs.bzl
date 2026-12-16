# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

def _library_impl(_ctx):
    return [DefaultInfo()]

_library = rule(
    impl = _library_impl,
    attrs = {
        "labels": attrs.list(attrs.string(), default = ["default"]),
        "mapping": attrs.dict(attrs.string(), attrs.string(), default = {}),
    },
)

_go_library = rule(
    impl = _library_impl,
    attrs = {},
)

_alias = rule(
    impl = _library_impl,
    attrs = {"actual": attrs.dep()},
)

def go_library(name):
    return _go_library(name = name)

def alias_fixture(name, actual):
    return _alias(name = name, actual = actual)

def library(name, success = True, **kwargs):
    if not success:
        fail("intentional failure")

    return _library(name = name, **kwargs)

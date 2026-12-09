# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

RootConfigInfo = provider(fields = ["value"])

def _value_impl(ctx):
    return [DefaultInfo(), RootConfigInfo(value = ctx.attrs.value)]

_value = rule(impl = _value_impl, attrs = {"value": attrs.string()})

def root_config_value(name, reads_config):
    value = "skipped"
    if reads_config:
        value = read_root_config("root_config", "value", "fallback")
    _value(name = name, value = value)

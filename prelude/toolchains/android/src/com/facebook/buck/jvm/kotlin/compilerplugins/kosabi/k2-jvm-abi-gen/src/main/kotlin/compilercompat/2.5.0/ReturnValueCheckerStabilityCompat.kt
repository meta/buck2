/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

@file:Suppress("PackageLocationMismatch")

package com.facebook

import org.jetbrains.kotlin.config.LanguageFeature
import org.jetbrains.kotlin.config.LanguageVersionSettings

/**
 * Whether a module at [settings] runs the return-value checker without `-Xreturn-value-checker`:
 * from language version 2.5 the checker is stable and runs in `check` mode by default (KT-87312).
 */
fun returnValueCheckerStableCompat(settings: LanguageVersionSettings): Boolean =
    settings.supportsFeature(LanguageFeature.ReturnValueCheckerIsStable)

/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

@file:Suppress("PackageLocationMismatch", "UNUSED_PARAMETER")

package com.facebook

import org.jetbrains.kotlin.config.LanguageVersionSettings

/**
 * Whether a module at [settings] runs the return-value checker without `-Xreturn-value-checker`:
 * never before Kotlin 2.5.
 */
fun returnValueCheckerStableCompat(settings: LanguageVersionSettings): Boolean = false

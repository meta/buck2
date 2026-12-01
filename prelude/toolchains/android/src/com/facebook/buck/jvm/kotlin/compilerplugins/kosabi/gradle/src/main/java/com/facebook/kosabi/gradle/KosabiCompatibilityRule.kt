/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle

import org.gradle.api.attributes.AttributeCompatibilityRule
import org.gradle.api.attributes.CompatibilityCheckDetails
import org.gradle.api.attributes.LibraryElements

/** A consumer asking for a Kosabi ABI also accepts plain classes or jars (external deps). */
abstract class KosabiCompatibilityRule : AttributeCompatibilityRule<LibraryElements> {
  override fun execute(d: CompatibilityCheckDetails<LibraryElements>) {
    val requested = d.consumerValue
    val candidate = d.producerValue
    if (requested == null || candidate == null) return
    val r = requested.name
    val c = candidate.name
    if (
        r == KosabiPlugin.KOSABI_ABI &&
            (c == KosabiPlugin.KOSABI_ABI ||
                c == LibraryElements.JAR ||
                c == LibraryElements.CLASSES)
    ) {
      d.compatible()
    }
    if (
        r.startsWith("kosabi-level-") &&
            (c == r ||
                c == KosabiPlugin.KOSABI_ABI_JAR ||
                c == LibraryElements.JAR ||
                c == LibraryElements.CLASSES)
    ) {
      d.compatible()
    }
    if (
        r == KosabiPlugin.KOSABI_ABI_JAR &&
            (c == KosabiPlugin.KOSABI_ABI_JAR ||
                c == LibraryElements.JAR ||
                c == LibraryElements.CLASSES)
    ) {
      d.compatible()
    }
  }
}

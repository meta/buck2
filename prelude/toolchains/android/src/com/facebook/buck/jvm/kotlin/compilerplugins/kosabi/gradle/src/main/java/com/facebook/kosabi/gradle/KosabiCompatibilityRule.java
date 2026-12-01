/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle;

import org.gradle.api.attributes.AttributeCompatibilityRule;
import org.gradle.api.attributes.CompatibilityCheckDetails;
import org.gradle.api.attributes.LibraryElements;

/** A consumer asking for a Kosabi ABI also accepts plain classes or jars (external deps). */
public abstract class KosabiCompatibilityRule
    implements AttributeCompatibilityRule<LibraryElements> {
  public KosabiCompatibilityRule() {}

  @Override
  public void execute(CompatibilityCheckDetails<LibraryElements> d) {
    LibraryElements requested = d.getConsumerValue();
    LibraryElements candidate = d.getProducerValue();
    if (requested == null || candidate == null) return;
    String r = requested.getName();
    String c = candidate.getName();
    if (r.equals(KosabiPlugin.KOSABI_ABI)
        && (c.equals(KosabiPlugin.KOSABI_ABI)
            || c.equals(LibraryElements.JAR)
            || c.equals(LibraryElements.CLASSES))) {
      d.compatible();
    }
    if (r.startsWith("kosabi-level-")
        && (c.equals(r)
            || c.equals(KosabiPlugin.KOSABI_ABI_JAR)
            || c.equals(LibraryElements.JAR)
            || c.equals(LibraryElements.CLASSES))) {
      d.compatible();
    }
    if (r.equals(KosabiPlugin.KOSABI_ABI_JAR)
        && (c.equals(KosabiPlugin.KOSABI_ABI_JAR)
            || c.equals(LibraryElements.JAR)
            || c.equals(LibraryElements.CLASSES))) {
      d.compatible();
    }
  }
}

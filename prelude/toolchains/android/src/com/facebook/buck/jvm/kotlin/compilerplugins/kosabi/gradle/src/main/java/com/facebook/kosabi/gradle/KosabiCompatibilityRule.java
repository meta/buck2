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

import java.util.List;
import org.gradle.api.attributes.AttributeCompatibilityRule;
import org.gradle.api.attributes.AttributeDisambiguationRule;
import org.gradle.api.attributes.CompatibilityCheckDetails;
import org.gradle.api.attributes.LibraryElements;
import org.gradle.api.attributes.MultipleCandidatesDetails;

/** A consumer asking for a Kosabi ABI also accepts plain classes or jars (external deps). */
public abstract class KosabiCompatibilityRule
    implements AttributeCompatibilityRule<LibraryElements> {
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

/** Prefer the Kosabi ABI, then class directories, then jars. */
abstract class KosabiDisambiguationRule implements AttributeDisambiguationRule<LibraryElements> {
  private static final List<String> ORDER =
      List.of(KosabiPlugin.KOSABI_ABI, LibraryElements.CLASSES, LibraryElements.JAR);
  private static final List<String> JAR_ORDER =
      List.of(KosabiPlugin.KOSABI_ABI_JAR, LibraryElements.CLASSES, LibraryElements.JAR);

  @Override
  public void execute(MultipleCandidatesDetails<LibraryElements> d) {
    LibraryElements requested = d.getConsumerValue();
    if (requested == null) return;
    List<String> order;
    if (KosabiPlugin.KOSABI_ABI.equals(requested.getName())) order = ORDER;
    else if (KosabiPlugin.KOSABI_ABI_JAR.equals(requested.getName())) order = JAR_ORDER;
    else if (requested.getName().startsWith("kosabi-level-"))
      order =
          List.of(
              requested.getName(),
              KosabiPlugin.KOSABI_ABI_JAR,
              LibraryElements.CLASSES,
              LibraryElements.JAR);
    else return;
    for (String name : order) {
      for (LibraryElements c : d.getCandidateValues()) {
        if (c.getName().equals(name)) {
          d.closestMatch(c);
          return;
        }
      }
    }
  }
}

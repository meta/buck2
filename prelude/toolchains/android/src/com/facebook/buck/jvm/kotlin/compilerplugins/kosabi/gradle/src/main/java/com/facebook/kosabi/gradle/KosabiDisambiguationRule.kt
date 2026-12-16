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

import org.gradle.api.attributes.AttributeDisambiguationRule
import org.gradle.api.attributes.LibraryElements
import org.gradle.api.attributes.MultipleCandidatesDetails

/** Prefer the Kosabi ABI, then class directories, then jars. */
abstract class KosabiDisambiguationRule : AttributeDisambiguationRule<LibraryElements> {
  companion object {
    private val ORDER =
        listOf(KosabiPlugin.KOSABI_ABI, LibraryElements.CLASSES, LibraryElements.JAR)
    private val JAR_ORDER =
        listOf(KosabiPlugin.KOSABI_ABI_JAR, LibraryElements.CLASSES, LibraryElements.JAR)
  }

  override fun execute(d: MultipleCandidatesDetails<LibraryElements>) {
    val requested = d.consumerValue
    if (requested == null) return
    val order: List<String>
    if (KosabiPlugin.KOSABI_ABI == requested.name) order = ORDER
    else if (KosabiPlugin.KOSABI_ABI_JAR == requested.name) order = JAR_ORDER
    else if (requested.name.startsWith("kosabi-level-")) {
      order =
          listOf(
              requested.name,
              KosabiPlugin.KOSABI_ABI_JAR,
              LibraryElements.CLASSES,
              LibraryElements.JAR,
          )
    } else return
    for (name in order) {
      for (c in d.candidateValues) {
        if (c.name == name) {
          d.closestMatch(c)
          return
        }
      }
    }
  }
}

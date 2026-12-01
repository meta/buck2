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

import org.gradle.testfixtures.ProjectBuilder
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Test

class KosabiAbiSlotsTest {
  @Test
  fun unsetOrBlankMeansNoBound() {
    assertNull(KosabiAbiSlots.parse(null))
    assertNull(KosabiAbiSlots.parse(""))
    assertNull(KosabiAbiSlots.parse("  "))
  }

  @Test
  fun parsesPositiveIntegers() {
    assertEquals(1, KosabiAbiSlots.parse("1"))
    assertEquals(32, KosabiAbiSlots.parse(" 32 "))
  }

  @Test
  fun rejectsZeroNegativeAndNonIntegers() {
    for (bad in arrayOf("0", "-8", "n/2", "8.5", "1e3")) {
      assertThrows(IllegalArgumentException::class.java, { KosabiAbiSlots.parse(bad) }, bad)
    }
  }

  @Test
  fun noServiceWhenUnset() {
    val p = ProjectBuilder.builder().build()
    assertNull(KosabiAbiSlots.register(p.gradle.sharedServices, null))
    assertNull(p.gradle.sharedServices.registrations.findByName(KosabiAbiSlots.NAME))
  }

  @Test
  fun serviceBoundsParallelUsages() {
    val p = ProjectBuilder.builder().build()
    val s = checkNotNull(KosabiAbiSlots.register(p.gradle.sharedServices, 24))
    val r = p.gradle.sharedServices.registrations.getByName(KosabiAbiSlots.NAME)
    assertEquals(24, r.maxParallelUsages.get())
    // Every project of the build shares the one service.
    assertEquals(s.get(), checkNotNull(KosabiAbiSlots.register(p.gradle.sharedServices, 24)).get())
  }
}

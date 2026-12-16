/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.example.frameworks.javaprocessors

import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

@RunWith(RobolectricTestRunner::class)
class JavaProcessorsTest {
  @Test
  fun autoValueEquality() {
    assertEquals(Point.create(1, 2), Point.create(1, 2))
    assertEquals("Point{x=1, y=2}", Point.create(1, 2).toString())
  }

  @Test
  fun daggerComponent() {
    assertEquals(Point.create(0, 0), DaggerOrigin.create().origin())
  }
}

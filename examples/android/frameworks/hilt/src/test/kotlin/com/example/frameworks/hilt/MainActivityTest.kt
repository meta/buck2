/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.example.frameworks.hilt

import org.junit.Assert.assertEquals
import org.junit.Assert.assertSame
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(application = App::class)
class MainActivityTest {
  @Test
  fun activityIsInjected() {
    val first = Robolectric.buildActivity(MainActivity::class.java).setup().get()
    val second = Robolectric.buildActivity(MainActivity::class.java).setup().get()
    assertEquals("Hello from Hilt", first.greeting.text())
    assertSame(first.counter, second.counter)
    assertEquals(2, second.counter.count)
  }
}

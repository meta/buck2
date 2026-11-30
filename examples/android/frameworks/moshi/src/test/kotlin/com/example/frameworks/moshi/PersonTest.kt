/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.example.frameworks.moshi

import com.squareup.moshi.Moshi
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

@RunWith(RobolectricTestRunner::class)
class PersonTest {
  @Test
  fun generatedAdapterRoundTrips() {
    val adapter = Moshi.Builder().build().adapter(Person::class.java)
    assertEquals("GeneratedJsonAdapter(Person).nullSafe()", adapter.toString())
    assertEquals("""{"name":"Ada","age":36}""", adapter.toJson(Person("Ada", 36)))
    assertEquals(Person("Ada", 36), adapter.fromJson("""{"name":"Ada","age":36}"""))
  }
}

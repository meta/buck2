/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.example.frameworks.serialization

import kotlinx.serialization.json.Json
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

@RunWith(RobolectricTestRunner::class)
class ProjectTest {
  @Test
  fun roundTrips() {
    val json = """{"name":"buck2","stars":4000,"tags":["build"]}"""
    assertEquals(
        json,
        Json.encodeToString(Project.serializer(), Project("buck2", 4000, listOf("build"))),
    )
    assertEquals(
        Project("buck2", 4000),
        Json.decodeFromString(Project.serializer(), """{"name":"buck2","stars":4000}"""),
    )
  }
}

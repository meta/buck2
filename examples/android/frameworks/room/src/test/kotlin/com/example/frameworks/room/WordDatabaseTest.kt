/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.example.frameworks.room

import androidx.room.Room
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment

@RunWith(RobolectricTestRunner::class)
class WordDatabaseTest {
  @Test
  fun insertAndQuery() {
    val db =
        Room.inMemoryDatabaseBuilder(RuntimeEnvironment.getApplication(), WordDatabase::class.java)
            .allowMainThreadQueries()
            .build()
    db.words().insert(Word(2, "buck2"))
    db.words().insert(Word(1, "room"))
    assertEquals(listOf(Word(1, "room"), Word(2, "buck2")), db.words().all())
    db.close()
  }
}

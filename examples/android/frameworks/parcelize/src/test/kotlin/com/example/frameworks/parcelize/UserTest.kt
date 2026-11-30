/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.example.frameworks.parcelize

import android.os.Parcel
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

@RunWith(RobolectricTestRunner::class)
class UserTest {
  @Test
  fun parcelRoundTrip() {
    val user = User("ada", listOf("admin"))
    val parcel = Parcel.obtain()
    parcel.writeParcelable(user, 0)
    parcel.setDataPosition(0)
    @Suppress("DEPRECATION") val read = parcel.readParcelable<User>(User::class.java.classLoader)
    assertEquals(user, read)
    parcel.recycle()
  }
}

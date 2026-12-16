/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.example.frameworks.viewbinding

import android.view.LayoutInflater
import android.widget.LinearLayout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
class ProfileTest {
  private fun inflate() =
      inflateProfile(LayoutInflater.from(RuntimeEnvironment.getApplication()), "Ada", "Engineer")

  @Test
  fun portrait() {
    val binding = inflate()
    assertEquals(LinearLayout.VERTICAL, binding.root.orientation)
    assertEquals("Ada", binding.userName.text.toString())
    assertEquals("admin", binding.badge.label.text.toString())
    assertNull(binding.bio)
  }

  @Test
  @Config(qualifiers = "land")
  fun landscape() {
    val binding = inflate()
    assertEquals(LinearLayout.HORIZONTAL, binding.root.orientation)
    assertEquals("Engineer", binding.bio!!.text.toString())
  }
}

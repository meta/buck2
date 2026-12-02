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
import com.example.frameworks.viewbinding.databinding.ProfileBinding

/** Inflates the profile layout through its generated binding class. */
fun inflateProfile(inflater: LayoutInflater, name: String, bio: String): ProfileBinding {
  val binding = ProfileBinding.inflate(inflater)
  binding.userName.text = name
  binding.badge.label.text = "admin"
  // Only the landscape layout has a bio.
  binding.bio?.text = bio
  return binding
}

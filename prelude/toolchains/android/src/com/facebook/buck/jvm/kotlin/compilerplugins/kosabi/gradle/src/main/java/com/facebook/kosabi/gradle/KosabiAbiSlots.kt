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

import org.gradle.api.provider.Provider
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.api.services.BuildServiceRegistry

/**
 * Bounds how many Kosabi ABI tasks run at once (Gradle property kosabi.maxParallelAbis=N, default
 * unset: no bound). The service has no state: every Kosabi ABI task declares it with usesService,
 * and Gradle runs at most maxParallelUsages = N of them at a time. In-process ABI compilations all
 * become ready at the start of the build; without a bound they all run at once in the Gradle
 * daemon, and their peak allocation rate costs stop-the-world GC.
 */
abstract class KosabiAbiSlots : BuildService<BuildServiceParameters.None> {
  companion object {
    const val NAME = "kosabiAbiSlots"
    const val PROPERTY = "kosabi.maxParallelAbis"

    /** The bound: null when the property is unset or blank, else a positive integer. */
    internal fun parse(value: String?): Int? {
      if (value == null || value.isBlank()) return null
      val n =
          try {
            value.trim().toInt()
          } catch (e: NumberFormatException) {
            0
          }
      if (n < 1) {
        throw IllegalArgumentException("$PROPERTY must be a positive integer, got '$value'")
      }
      return n
    }

    /** Registers the service with maxParallelUsages = max; null (no service) when max is null. */
    internal fun register(services: BuildServiceRegistry, max: Int?): Provider<KosabiAbiSlots>? {
      if (max == null) return null
      return services.registerIfAbsent(NAME, KosabiAbiSlots::class.java) { spec ->
        spec.maxParallelUsages.set(max)
      }
    }
  }
}

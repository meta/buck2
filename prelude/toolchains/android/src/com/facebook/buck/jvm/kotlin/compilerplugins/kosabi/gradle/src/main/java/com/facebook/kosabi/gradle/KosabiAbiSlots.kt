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

import com.sun.management.HotSpotDiagnosticMXBean
import java.lang.management.ManagementFactory
import org.gradle.api.provider.Provider
import org.gradle.api.provider.ValueSource
import org.gradle.api.provider.ValueSourceParameters
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.api.services.BuildServiceRegistry

/**
 * Bounds how many Kosabi ABI tasks run at once (Gradle property kosabi.maxParallelAbis=N). The
 * service has no state: every Kosabi ABI task declares it with usesService, and Gradle runs at most
 * maxParallelUsages = N of them at a time. In-process ABI compilations all become ready at the
 * start of the build; without a bound they all run at once in the Gradle daemon and fill its heap,
 * and every task of the daemon then waits on its garbage collector. With the property unset, ABIs
 * in the daemon get one slot per [HEAP_PER_ABI] of the daemon's maximum heap; ABIs in worker
 * processes get no bound.
 */
abstract class KosabiAbiSlots : BuildService<BuildServiceParameters.None> {
  companion object {
    const val NAME = "kosabiAbiSlots"
    const val PROPERTY = "kosabi.maxParallelAbis"

    /** The daemon heap budgeted for each in-daemon ABI compile that runs at once. */
    internal const val HEAP_PER_ABI: Long = 3L shl 30

    /**
     * Added to the heap before the division: the JVM reports somewhat less than `-Xmx` under some
     * collectors (Parallel GC leaves out a survivor space), and `-Xmx6g` must still give 2 slots.
     */
    private const val HEAP_SLACK: Long = 512L shl 20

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

    /**
     * The bound for a build: the property when it is set; else, for ABIs in the daemon, one slot
     * per [HEAP_PER_ABI] of [daemonMaxHeap] (at least one); else, under `kosabi.isolation=process`
     * or a daemon without a heap limit, no bound.
     */
    internal fun bound(property: String?, isolation: String, daemonMaxHeap: Long): Int? {
      parse(property)?.let {
        return it
      }
      if (isolation == "process" || daemonMaxHeap == Long.MAX_VALUE) return null
      return maxOf(1L, (daemonMaxHeap + HEAP_SLACK) / HEAP_PER_ABI).toInt()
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

/**
 * The maximum heap (`-Xmx`, the `MaxHeapSize` flag) of the JVM that configures the build. A value
 * source, not a direct read: a configuration cache entry that a daemon with another `-Xmx` loads is
 * then invalid, and the build reconfigures with the new bound. Not `Runtime.maxMemory()`: under the
 * Parallel collector that excludes a survivor space, which resizes, so the value would change
 * between builds of one daemon and every build would miss the configuration cache.
 */
abstract class DaemonMaxHeap : ValueSource<Long, ValueSourceParameters.None> {
  override fun obtain(): Long = maxHeapSize()

  internal companion object {
    fun maxHeapSize(): Long = runCatching {
      ManagementFactory.getPlatformMXBean(HotSpotDiagnosticMXBean::class.java)
          .getVMOption("MaxHeapSize")
          .value
          .toLong()
    }
        .getOrElse { Runtime.getRuntime().maxMemory() }
  }
}

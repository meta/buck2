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

import java.lang.management.ManagementFactory
import org.gradle.api.provider.ValueSource
import org.gradle.api.provider.ValueSourceParameters

/**
 * The maximum heap of each Kosabi worker process under `kosabi.isolation=process` (Gradle property
 * kosabi.workerHeap, a `-Xmx` size in `m` or `g` such as `8g` or `6144m`). Unset: half the
 * machine's memory shared by the ABIs that run at once, from [MIN] to [MAX]. Every ABI task of a
 * build asks for the same heap, so Gradle reuses its worker processes for all of them and keeps
 * them for the next build of the daemon.
 */
internal object KosabiWorkerHeap {
  const val PROPERTY = "kosabi.workerHeap"

  /** The fixed heap that workers had before the default followed the machine. */
  const val MIN: Long = 3L shl 30

  const val MAX: Long = 8L shl 30

  private val SIZE = Regex("[1-9][0-9]*[mMgG]")

  /** The ABIs that run at once: at most [maxWorkers], whatever [abiBound] allows. */
  fun parallel(abiBound: Int?, maxWorkers: Int): Int = minOf(abiBound ?: maxWorkers, maxWorkers)

  /**
   * The default compile servers under `kosabi.isolation=worker`: one per 2 x [MAX] of
   * [physicalMemory], so the pool at its default heap holds at most half the machine, and at most
   * [maxWorkers].
   */
  fun defaultSlots(maxWorkers: Int, physicalMemory: Long): Int =
      (physicalMemory / (2 * MAX)).coerceIn(1L, maxOf(1, maxWorkers).toLong()).toInt()

  /**
   * The `-Xmx` value: the property when it is set, else `<MiB>m` for [physicalMemory] / (2 x
   * [parallel]) within [MIN]..[MAX].
   */
  fun heap(property: String?, parallel: Int, physicalMemory: Long): String {
    if (property != null && property.isNotBlank()) {
      val v = property.trim()
      if (!SIZE.matches(v)) {
        throw IllegalArgumentException(
            "$PROPERTY must be a -Xmx size such as 8g or 6144m, got '$property'",
        )
      }
      return v
    }
    val share = physicalMemory / (2L * maxOf(1, parallel))
    return "${share.coerceIn(MIN, MAX) shr 20}m"
  }
}

/** The machine's physical memory (the container's limit inside a container). */
abstract class PhysicalMemory : ValueSource<Long, ValueSourceParameters.None> {
  override fun obtain(): Long =
      (ManagementFactory.getOperatingSystemMXBean() as com.sun.management.OperatingSystemMXBean)
          .totalMemorySize
}

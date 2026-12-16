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
import org.gradle.testfixtures.ProjectBuilder
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Test

class KosabiWorkerHeapTest {
  private val g = 1L shl 30

  @Test
  fun defaultSharesHalfTheMachineAmongParallelAbis() {
    assertEquals("5120m", KosabiWorkerHeap.heap(null, 3, 30 * g))
    assertEquals("4096m", KosabiWorkerHeap.heap("", 8, 64 * g))
  }

  @Test
  fun defaultStaysWithinThreeAndEightGib() {
    assertEquals("8192m", KosabiWorkerHeap.heap(null, 6, 313 * g))
    assertEquals("8192m", KosabiWorkerHeap.heap(null, 1, 16 * g))
    assertEquals("3072m", KosabiWorkerHeap.heap(null, 176, 313 * g))
    assertEquals("3072m", KosabiWorkerHeap.heap(null, 0, 2 * g))
  }

  @Test
  fun propertyOverridesTheDefault() {
    assertEquals("12g", KosabiWorkerHeap.heap(" 12g ", 6, 313 * g))
    assertEquals("6144m", KosabiWorkerHeap.heap("6144m", 176, 4 * g))
  }

  @Test
  fun rejectsSizesThatAreNotXmxValues() {
    for (bad in arrayOf("0", "8gb", "-3g", "8.5g", "g", "08g", "8", "1k", "512k")) {
      assertThrows(IllegalArgumentException::class.java, { KosabiWorkerHeap.heap(bad, 6, g) }, bad)
    }
  }

  @Test
  fun parallelAbisAreAtMostTheMaxWorkers() {
    assertEquals(16, KosabiWorkerHeap.parallel(null, 16))
    assertEquals(4, KosabiWorkerHeap.parallel(4, 16))
    assertEquals(16, KosabiWorkerHeap.parallel(64, 16))
  }

  @Test
  fun physicalMemoryIsTheOperatingSystemsTotal() {
    val p = ProjectBuilder.builder().build()
    assertEquals(
        (ManagementFactory.getOperatingSystemMXBean() as com.sun.management.OperatingSystemMXBean)
            .totalMemorySize,
        p.providers.of(PhysicalMemory::class.java) {}.get(),
    )
  }
}

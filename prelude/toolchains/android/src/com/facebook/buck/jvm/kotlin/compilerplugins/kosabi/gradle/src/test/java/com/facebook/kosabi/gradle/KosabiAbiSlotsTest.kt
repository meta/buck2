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
import org.gradle.testfixtures.ProjectBuilder
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class KosabiAbiSlotsTest {
  @Test
  fun unsetOrBlankMeansNoBound() {
    assertNull(KosabiAbiSlots.parse(null))
    assertNull(KosabiAbiSlots.parse(""))
    assertNull(KosabiAbiSlots.parse("  "))
  }

  @Test
  fun parsesPositiveIntegers() {
    assertEquals(1, KosabiAbiSlots.parse("1"))
    assertEquals(32, KosabiAbiSlots.parse(" 32 "))
  }

  @Test
  fun rejectsZeroNegativeAndNonIntegers() {
    for (bad in arrayOf("0", "-8", "n/2", "8.5", "1e3")) {
      assertThrows(IllegalArgumentException::class.java, { KosabiAbiSlots.parse(bad) }, bad)
    }
  }

  @Test
  fun inDaemonDefaultIsOneSlotPerThreeGibOfHeap() {
    val g = 1L shl 30
    assertEquals(1, KosabiAbiSlots.bound(null, "daemon", 2 * g))
    assertEquals(1, KosabiAbiSlots.bound(null, "daemon", 4 * g))
    assertEquals(2, KosabiAbiSlots.bound(null, "daemon", 6 * g))
    assertEquals(4, KosabiAbiSlots.bound("", "daemon", 12 * g))
    assertEquals(21, KosabiAbiSlots.bound(null, "daemon", 64 * g))
    // Parallel GC reports -Xmx6g less one survivor space.
    assertEquals(2, KosabiAbiSlots.bound(null, "daemon", 6 * g - (256L shl 20)))
  }

  @Test
  fun propertyOverridesTheHeapDefault() {
    assertEquals(8, KosabiAbiSlots.bound("8", "daemon", 6L shl 30))
    assertEquals(1, KosabiAbiSlots.bound("1", "daemon", 64L shl 30))
    assertEquals(3, KosabiAbiSlots.bound("3", "process", 6L shl 30))
    assertThrows(IllegalArgumentException::class.java) {
      KosabiAbiSlots.bound("0", "daemon", 6L shl 30)
    }
  }

  @Test
  fun noDefaultBoundInWorkerProcessesOrWithoutAHeapLimit() {
    assertNull(KosabiAbiSlots.bound(null, "process", 6L shl 30))
    assertNull(KosabiAbiSlots.bound(null, "daemon", Long.MAX_VALUE))
  }

  @Test
  fun smallDaemonHeapsDefaultToCompileServers() {
    val g = 1L shl 30
    assertEquals("worker", KosabiAbiSlots.defaultIsolation(6 * g, "Linux", true))
    assertEquals("worker", KosabiAbiSlots.defaultIsolation(12 * g - 1, "Mac OS X", true))
    assertEquals("daemon", KosabiAbiSlots.defaultIsolation(12 * g, "Linux", true))
    assertEquals("daemon", KosabiAbiSlots.defaultIsolation(64 * g, "Linux", true))
    assertEquals("daemon", KosabiAbiSlots.defaultIsolation(Long.MAX_VALUE, "Linux", true))
  }

  @Test
  fun windowsAndJvmsWithoutPeerCredentialsDefaultToTheDaemon() {
    val g = 1L shl 30
    assertEquals("daemon", KosabiAbiSlots.defaultIsolation(6 * g, "Windows 11", true))
    assertEquals("daemon", KosabiAbiSlots.defaultIsolation(6 * g, "Windows Server 2022", false))
    assertEquals("daemon", KosabiAbiSlots.defaultIsolation(6 * g, "Mac OS X", false))
    assertEquals(
        if (System.getProperty("os.name").startsWith("Windows")) "daemon" else "worker",
        KosabiAbiSlots.defaultIsolation(6 * g),
    )
  }

  @Test
  fun daemonMaxHeapIsThisJvmsMaxHeapFlag() {
    val p = ProjectBuilder.builder().build()
    val flag =
        ManagementFactory.getPlatformMXBean(HotSpotDiagnosticMXBean::class.java)
            .getVMOption("MaxHeapSize")
            .value
            .toLong()
    assertEquals(flag, p.providers.of(DaemonMaxHeap::class.java) {}.get())
    // Runtime.maxMemory() may leave out a survivor space; the flag never does.
    assertTrue(flag >= Runtime.getRuntime().maxMemory())
  }

  @Test
  fun noServiceWhenUnset() {
    val p = ProjectBuilder.builder().build()
    assertNull(KosabiAbiSlots.register(p.gradle.sharedServices, null))
    assertNull(p.gradle.sharedServices.registrations.findByName(KosabiAbiSlots.NAME))
  }

  @Test
  fun serviceBoundsParallelUsages() {
    val p = ProjectBuilder.builder().build()
    val s = checkNotNull(KosabiAbiSlots.register(p.gradle.sharedServices, 24))
    val r = p.gradle.sharedServices.registrations.getByName(KosabiAbiSlots.NAME)
    assertEquals(24, r.maxParallelUsages.get())
    // Every project of the build shares the one service.
    assertEquals(s.get(), checkNotNull(KosabiAbiSlots.register(p.gradle.sharedServices, 24)).get())
  }
}

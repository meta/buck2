/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.kotlin

import com.facebook.buck.jvm.kotlin.ksp.Ksp2NoOpDetector
import com.facebook.buck.jvm.kotlin.ksp.Ksp2Step
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

class Ksp2StepTest {

  @Test
  fun `the block runs on a new thread and its thread locals do not reach the caller`() {
    val local = ThreadLocal<String>()
    val caller = Thread.currentThread()
    val result =
        Ksp2Step.onOwnThread("ksp2 test") {
          local.set("set by the block")
          Thread.currentThread()
        }
    assertNotSame(caller, result)
    assertFalse(result.isAlive)
    assertNull(local.get())
  }

  @Test
  fun `a throwable from the block reaches the caller unchanged`() {
    val error = NoClassDefFoundError("x")
    try {
      Ksp2Step.onOwnThread<Unit>("ksp2 test") { throw error }
    } catch (e: NoClassDefFoundError) {
      assertSame(error, e)
      return
    }
    throw AssertionError("not thrown")
  }

  @Test
  fun `an interrupted caller waits until the block ends`() {
    val started = CountDownLatch(1)
    val release = CountDownLatch(1)
    val blockEnded = AtomicBoolean(false)
    val blockEndedBeforeRethrow = AtomicBoolean(false)
    val thrown = AtomicReference<Throwable>()
    val caller = Thread {
      try {
        Ksp2Step.onOwnThread("ksp2 test") {
          started.countDown()
          while (true) {
            try {
              release.await()
              break
            } catch (_: InterruptedException) {}
          }
          blockEnded.set(true)
        }
      } catch (e: InterruptedException) {
        blockEndedBeforeRethrow.set(blockEnded.get())
        thrown.set(e)
      }
    }
    caller.start()
    started.await()
    caller.interrupt()
    Thread.sleep(50)
    caller.interrupt()
    Thread.sleep(200)
    assertTrue(caller.isAlive)
    release.countDown()
    caller.join(10_000)
    assertFalse(caller.isAlive)
    assertTrue(thrown.get() is InterruptedException)
    assertTrue(blockEndedBeforeRethrow.get())
  }

  @Test
  fun `records counts for successful runs`() {
    assertTrue(Ksp2Step.shouldRecordProcessorCounts(true, true))
  }

  @Test
  fun `skips counts on failure`() {
    assertFalse(Ksp2Step.shouldRecordProcessorCounts(false, true))
  }

  @Test
  fun `skips counts when empty`() {
    assertFalse(Ksp2Step.shouldRecordProcessorCounts(true, false))
  }

  @Test
  fun `processor times format as create, process, finish and rounds per provider`() {
    assertEquals(
        "a.P=1;20;3;2,b.Q=0;0;0;1",
        Ksp2Step.formatProcessorTimes(
            linkedMapOf(
                "a.P" to Ksp2NoOpDetector.ProcessorTime(1, 20, 3, 2),
                "b.Q" to Ksp2NoOpDetector.ProcessorTime(0, 0, 0, 1),
            ),
        ),
    )
  }

  @Test
  fun `phases format in order and are omitted when not measured`() {
    assertEquals(
        "setup=100,processors=67,other=10",
        Ksp2Step.formatPhases(linkedMapOf("setup" to 100L, "processors" to 67L, "other" to 10L)),
    )
    assertNull(Ksp2Step.formatPhases(emptyMap()))
  }

  @Test
  fun `toolchain options become KSP options`() {
    assertEquals(
        mapOf("com.facebook.ultralight.native" to "on", "a.b" to "x=y"),
        Ksp2Step.kspOptions(listOf("com.facebook.ultralight.native=on", "a.b=x=y")),
    )
    assertEquals(emptyMap<String, String>(), Ksp2Step.kspOptions(emptyList()))
  }

  @Test(expected = IllegalStateException::class)
  fun `a toolchain option without a value is refused`() {
    Ksp2Step.kspOptions(listOf("com.facebook.ultralight.native"))
  }

  @Test
  fun `without friend paths the classpath is unchanged`() {
    assertEquals(
        listOf(LIB, FRIEND) to emptyList<File>(),
        Ksp2Step.librariesAndFriends(listOf(LIB, FRIEND), emptyList()),
    )
  }

  @Test
  fun `friend jars move from the libraries to the friends`() {
    assertEquals(
        listOf(OTHER, LIB) to listOf(FRIEND),
        Ksp2Step.librariesAndFriends(listOf(OTHER, FRIEND, LIB), listOf(FRIEND)),
    )
  }

  @Test
  fun `a friend jar missing from the classpath is still a friend`() {
    assertEquals(
        listOf(LIB) to listOf(FRIEND),
        Ksp2Step.librariesAndFriends(listOf(LIB), listOf(FRIEND)),
    )
  }

  private companion object {
    val LIB = File("/out/lib/class-abi.jar")
    val OTHER = File("/out/other/class-abi.jar")
    val FRIEND = File("/out/friend/class-abi.jar")
  }
}

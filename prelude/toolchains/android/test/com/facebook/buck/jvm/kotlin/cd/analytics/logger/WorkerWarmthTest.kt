/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.kotlin.cd.analytics

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

internal class WorkerWarmthTest {

  @Test
  fun `extras carry the start snapshot and the deltas since the action started`() {
    val warmth = WorkerWarmth(FakeJvmProbe(START_SAMPLE, END_SAMPLE))
    warmth.workerKind = WorkerKind.LOCAL_GRPC

    val extras = warmth.startAction().use { it.extras() }

    assertEquals(expectedExtras(warmth.workerId), extras)
  }

  @Test
  fun `values that the JVM does not report are not logged`() {
    val unreported = jvmSample(
        jitMs = null,
        heapMaxBytes = null,
        rssKb = null,
        rssHwmKb = null,
        actionThreadCpuNanos = null,
        processCpuNanos = null,
    )
    val warmth = WorkerWarmth(FakeJvmProbe(unreported, unreported))

    val keys = warmth.startAction().use { it.extras() }.map { it.first }

    assertEquals(
        listOf(
            "worker_id",
            "worker_uptime_ms",
            "worker_actions_served",
            "worker_first_action",
            "worker_concurrent_actions",
            "jvm_classes_total_loaded_start",
            "jvm_classes_loaded_delta",
            "gc_ms_delta",
            "gc_count_delta",
            "heap_used_mb_start",
            "heap_used_mb_end",
            "heap_committed_mb_end",
            "threads_start",
            "threads_delta",
            "sysprops_changed",
        ),
        keys,
    )
  }

  @Test
  fun `the first action logs the JVM uptime when main started and when the request was parsed`() {
    var nanos = 0L
    val warmth = WorkerWarmth(JvmProbe { jvmSample(uptimeMs = 900) }) { nanos }
    nanos = 100_000_000L
    warmth.mainStarted(WorkerKind.ONESHOT)
    nanos = 350_000_000L
    warmth.requestParsed()
    nanos = 500_000_000L

    val first = warmth.startAction().use { it.extras() }.toMap()
    val second = warmth.startAction().use { it.extras() }.toMap()

    assertEquals("oneshot", first["worker_kind"])
    assertEquals("500", first["jvm_uptime_at_main_ms"])
    assertEquals("750", first["jvm_uptime_at_request_ms"])
    assertFalse(second.containsKey("jvm_uptime_at_main_ms"))
    assertFalse(second.containsKey("jvm_uptime_at_request_ms"))
  }

  @Test
  fun `actions are counted per JVM, and concurrent actions include the new one`() {
    val warmth = WorkerWarmth { jvmSample() }

    val first = warmth.startAction()
    val second = warmth.startAction()
    first.close()
    first.close()
    val third = warmth.startAction()

    assertCounts(first, served = "1", firstAction = "true", concurrent = "1")
    assertCounts(second, served = "2", firstAction = "false", concurrent = "2")
    assertCounts(third, served = "3", firstAction = "false", concurrent = "2")
  }

  @Test
  fun `extras read the CPU time of the thread that started the action`() {
    val probe = FakeJvmProbe(START_SAMPLE, END_SAMPLE)
    val action = WorkerWarmth(probe).startAction()
    val actionThreadId = Thread.currentThread().id

    var extras: List<Pair<String, String>> = emptyList()
    val stepThread = Thread { extras = action.extras() }
    stepThread.start()
    stepThread.join()

    assertEquals(listOf(actionThreadId, actionThreadId), probe.sampledThreadIds)
    assertTrue(stepThread.id != actionThreadId)
    assertEquals("1200", extras.toMap()["action_thread_cpu_ms"])
  }

  @Test
  fun `a start that fails to read the JVM is not counted`() {
    var failing = true
    val warmth = WorkerWarmth {
      if (failing) {
        throw IllegalStateException("no MXBeans")
      }
      jvmSample()
    }

    val failure = runCatching { warmth.startAction() }
    failing = false

    assertTrue(failure.isFailure)
    assertCounts(warmth.startAction(), served = "1", firstAction = "true", concurrent = "1")
  }

  @Test
  fun `changed properties count additions, removals and changes`() {
    val before: Map<Any, Any> = mapOf("kept" to "1", "changed" to "a", "removed" to "x")
    val after: Map<Any, Any> = mapOf("kept" to "1", "changed" to "b", "added" to "y")

    assertEquals(3, countChangedProperties(before, after))
    assertEquals(0, countChangedProperties(before, before))
  }

  @Test
  fun `the stat parser sums utime and stime after a command name with spaces and parentheses`() {
    val stat = "1234 (my (odd) cmd) S 1 2 3 4 5 6 7 8 9 10 250 75 0 0 20 0 41 0 100 0\n"

    assertEquals(325L, parseProcStatCpuTicks(stat.toByteArray()))
    assertEquals(null, parseProcStatCpuTicks("1234 java S 1 2".toByteArray()))
    assertEquals(
        null,
        parseProcStatCpuTicks("1234 (java) S 1 2 3 4 5 6 7 8 9 10 250".toByteArray()),
    )
  }

  @Test
  fun `the status parser reads the number of the line with the key`() {
    val status =
        "Name:\tjava\nVmHWM:\t  866000 kB\nVmRSS:\t  831000 kB\nThreads:\t41\n".toByteArray()

    assertEquals(831000L, parseProcStatusValue(status, "VmRSS:"))
    assertEquals(866000L, parseProcStatusValue(status, "VmHWM:"))
    assertEquals(null, parseProcStatusValue(status, "VmSwap:"))
  }

  @Test
  fun `the JVM probe reads this JVM`() {
    val extras = WorkerWarmth.CURRENT.startAction().use { it.extras() }.toMap()

    assertEquals(WorkerWarmth.CURRENT.workerId, extras["worker_id"])
    assertTrue(extras.getValue("worker_uptime_ms").toLong() > 0)
    assertTrue(extras.getValue("jvm_classes_total_loaded_start").toLong() > 0)
    assertTrue(extras.getValue("threads_start").toInt() > 0)
    assertTrue(extras.getValue("heap_committed_mb_end").toLong() > 0)
    assertTrue(extras.getValue("action_thread_cpu_ms").toLong() >= 0)
    assertFalse(extras.containsKey("worker_kind"))
    if (System.getProperty("os.name") == "Linux") {
      assertTrue(extras.getValue("process_cpu_ms_delta").toLong() >= 0)
      assertTrue(extras.getValue("rss_mb_end").toLong() > 0)
      assertTrue(
          extras.getValue("rss_hwm_mb").toLong() >= extras.getValue("rss_mb_end").toLong(),
      )
    } else {
      assertFalse(extras.containsKey("process_cpu_ms_delta"))
      assertFalse(extras.containsKey("rss_mb_end"))
      assertFalse(extras.containsKey("rss_hwm_mb"))
    }
  }

  private fun assertCounts(
      action: ActionWarmth,
      served: String,
      firstAction: String,
      concurrent: String,
  ) {
    val extras = action.extras().toMap()
    assertEquals(served, extras["worker_actions_served"])
    assertEquals(firstAction, extras["worker_first_action"])
    assertEquals(concurrent, extras["worker_concurrent_actions"])
  }
}

internal class FakeJvmProbe(vararg samples: JvmSample) : JvmProbe {
  private val samples = ArrayDeque(samples.asList())
  val sampledThreadIds = mutableListOf<Long>()

  override fun sample(actionThreadId: Long): JvmSample {
    sampledThreadIds.add(actionThreadId)
    return samples.removeFirst()
  }
}

private const val MB = 1024L * 1024L

internal fun jvmSample(
    uptimeMs: Long = 1_000,
    totalLoadedClasses: Long = 5_000,
    jitMs: Long? = 200,
    gcMs: Long = 30,
    gcCount: Long = 3,
    heapUsedBytes: Long = 64 * MB,
    heapCommittedBytes: Long = 128 * MB,
    heapMaxBytes: Long? = 1024 * MB,
    rssKb: Long? = 300 * 1024,
    rssHwmKb: Long? = 310 * 1024,
    actionThreadCpuNanos: Long? = 50_000_000,
    processCpuNanos: Long? = 900_000_000,
    threads: Int = 20,
    systemProperties: Map<Any, Any> = mapOf("a" to "1", "b" to "2"),
): JvmSample = JvmSample(
    uptimeMs = uptimeMs,
    totalLoadedClasses = totalLoadedClasses,
    jitMs = jitMs,
    gcMs = gcMs,
    gcCount = gcCount,
    heapUsedBytes = heapUsedBytes,
    heapCommittedBytes = heapCommittedBytes,
    heapMaxBytes = heapMaxBytes,
    rssKb = rssKb,
    rssHwmKb = rssHwmKb,
    actionThreadCpuNanos = actionThreadCpuNanos,
    processCpuNanos = processCpuNanos,
    threads = threads,
    systemProperties = systemProperties,
)

internal val START_SAMPLE: JvmSample = jvmSample()

internal val END_SAMPLE: JvmSample = jvmSample(
    uptimeMs = 4_000,
    totalLoadedClasses = 5_600,
    jitMs = 260,
    gcMs = 45,
    gcCount = 5,
    heapUsedBytes = 96 * MB,
    heapCommittedBytes = 160 * MB,
    rssKb = 320 * 1024,
    rssHwmKb = 330 * 1024,
    actionThreadCpuNanos = 1_250_000_000,
    processCpuNanos = 2_400_000_000,
    threads = 23,
    systemProperties = mapOf("a" to "1", "b" to "3", "c" to "4"),
)

/** The extras of an action that started at [START_SAMPLE] and logged at [END_SAMPLE]. */
internal fun expectedExtras(workerId: String): List<Pair<String, String>> = listOf(
    "worker_id" to workerId,
    "worker_kind" to "local_grpc",
    "worker_uptime_ms" to "1000",
    "worker_actions_served" to "1",
    "worker_first_action" to "true",
    "worker_concurrent_actions" to "1",
    "jvm_classes_total_loaded_start" to "5000",
    "jvm_classes_loaded_delta" to "600",
    "jit_ms_start" to "200",
    "jit_ms_delta" to "60",
    "gc_ms_delta" to "15",
    "gc_count_delta" to "2",
    "heap_used_mb_start" to "64",
    "heap_used_mb_end" to "96",
    "heap_committed_mb_end" to "160",
    "heap_max_mb" to "1024",
    "rss_mb_end" to "320",
    "rss_hwm_mb" to "330",
    "action_thread_cpu_ms" to "1200",
    "process_cpu_ms_delta" to "1500",
    "threads_start" to "20",
    "threads_delta" to "3",
    "sysprops_changed" to "2",
)

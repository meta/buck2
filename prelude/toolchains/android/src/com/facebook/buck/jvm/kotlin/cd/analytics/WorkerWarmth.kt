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

import java.io.Closeable
import java.io.File
import java.io.FileInputStream
import java.io.IOException
import java.lang.management.ManagementFactory
import java.util.UUID
import java.util.concurrent.ThreadLocalRandom
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

/** The entry point that runs a KotlinCD JVM, logged as `worker_kind`. */
enum class WorkerKind(val value: String) {
  /** `KotlinCDMain`: one action per JVM. */
  ONESHOT("oneshot"),
  /** `KotlinCDGrpcWorkerToolMain`: a local buck2 worker. */
  LOCAL_GRPC("local_grpc"),
  /** `KotlinCDThriftWorkerToolMain`: a Remote Execution worker. */
  REMOTE_THRIFT("remote_thrift"),
}

/**
 * JVM-wide state behind the worker-warmth fields of the `kotlincd_actions` extras. The fields tell
 * actions that ran in a warm, reused JVM from cold ones, and show JVM state that one action leaves
 * behind for the next.
 */
class WorkerWarmth
internal constructor(private val probe: JvmProbe, private val nanoTime: () -> Long) {

  internal constructor(probe: JvmProbe) : this(probe, System::nanoTime)

  /**
   * Random, but not from `UUID.randomUUID()`: its `SecureRandom` costs about 20 ms in a cold JVM,
   * on the critical path of every one-shot action.
   */
  val workerId: String =
      ThreadLocalRandom.current().let { UUID(it.nextLong(), it.nextLong()).toString() }

  /** Null when no entry point set it; `worker_kind` is then not logged. */
  @Volatile var workerKind: WorkerKind? = null

  private val actionsStarted = AtomicLong()
  private val actionsInFlight = AtomicInteger()
  @Volatile private var mainStartedNanos: Long? = null
  @Volatile private var requestParsedNanos: Long? = null

  /** Called first thing in `main()` of each entry point. */
  fun mainStarted(kind: WorkerKind) {
    mainStartedNanos = nanoTime()
    workerKind = kind
  }

  /** Called by a one-shot entry point once it has parsed the action request. */
  fun requestParsed() {
    requestParsedNanos = nanoTime()
  }

  /**
   * Records the start of an action that runs on the calling thread. Close the result when the
   * action ends, whether or not it succeeds.
   */
  fun startAction(): ActionWarmth {
    val actionThreadId = Thread.currentThread().id
    val start = probe.sample(actionThreadId)
    val sampledNanos = nanoTime()
    val actionsServed = actionsStarted.incrementAndGet()
    val concurrentActions = actionsInFlight.incrementAndGet()
    // JVM uptime at an earlier instant: the uptime of this sample minus the time since then.
    fun uptimeAt(nanos: Long?): Long? = nanos?.let {
      start.uptimeMs - (sampledNanos - it) / NANOS_PER_MS
    }
    val startup =
        if (actionsServed == 1L) {
          JvmStartup(uptimeAt(mainStartedNanos), uptimeAt(requestParsedNanos))
        } else {
          null
        }
    return ActionWarmth(this, actionsServed, concurrentActions, actionThreadId, start, startup)
  }

  internal fun sample(actionThreadId: Long): JvmSample = probe.sample(actionThreadId)

  internal fun actionEnded() {
    actionsInFlight.decrementAndGet()
  }

  companion object {
    private const val NANOS_PER_MS = 1_000_000L

    /** The state of the current JVM. Its MXBeans are first read when an action starts. */
    @JvmField val CURRENT: WorkerWarmth = WorkerWarmth { ManagementJvmProbe.sample(it) }
  }
}

/**
 * The JVM snapshot taken when one action started, and the source of that action's warmth extras.
 * Safe to use from any thread: the steps of an action can log from threads other than the one that
 * started it.
 */
class ActionWarmth
internal constructor(
    private val worker: WorkerWarmth,
    private val actionsServed: Long,
    private val concurrentActions: Int,
    private val actionThreadId: Long,
    private val start: JvmSample,
    private val startup: JvmStartup? = null,
) : Closeable {

  private val closed = AtomicBoolean()

  override fun close() {
    if (closed.compareAndSet(false, true)) {
      worker.actionEnded()
    }
  }

  /**
   * The warmth extras now: the start snapshot of the action, and the deltas since then. Valid until
   * [close]: afterwards the thread that started the action can run another one.
   */
  fun extras(): List<Pair<String, String>> {
    val end = worker.sample(actionThreadId)
    val extras = mutableListOf<Pair<String, String>>()
    fun add(key: String, value: Any) {
      extras.add(key to value.toString())
    }

    add("worker_id", worker.workerId)
    worker.workerKind?.let { add("worker_kind", it.value) }
    add("worker_uptime_ms", start.uptimeMs)
    startup?.mainUptimeMs?.let { add("jvm_uptime_at_main_ms", it) }
    startup?.requestParsedUptimeMs?.let { add("jvm_uptime_at_request_ms", it) }
    add("worker_actions_served", actionsServed)
    add("worker_first_action", actionsServed == 1L)
    add("worker_concurrent_actions", concurrentActions)
    add("jvm_classes_total_loaded_start", start.totalLoadedClasses)
    add("jvm_classes_loaded_delta", end.totalLoadedClasses - start.totalLoadedClasses)
    if (start.jitMs != null && end.jitMs != null) {
      add("jit_ms_start", start.jitMs)
      add("jit_ms_delta", end.jitMs - start.jitMs)
    }
    add("gc_ms_delta", end.gcMs - start.gcMs)
    add("gc_count_delta", end.gcCount - start.gcCount)
    add("heap_used_mb_start", start.heapUsedBytes / BYTES_PER_MB)
    add("heap_used_mb_end", end.heapUsedBytes / BYTES_PER_MB)
    add("heap_committed_mb_end", end.heapCommittedBytes / BYTES_PER_MB)
    end.heapMaxBytes?.let { add("heap_max_mb", it / BYTES_PER_MB) }
    end.rssKb?.let { add("rss_mb_end", it / KB_PER_MB) }
    end.rssHwmKb?.let { add("rss_hwm_mb", it / KB_PER_MB) }
    if (start.actionThreadCpuNanos != null && end.actionThreadCpuNanos != null) {
      add(
          "action_thread_cpu_ms",
          (end.actionThreadCpuNanos - start.actionThreadCpuNanos) / NANOS_PER_MS,
      )
    }
    if (start.processCpuNanos != null && end.processCpuNanos != null) {
      add("process_cpu_ms_delta", (end.processCpuNanos - start.processCpuNanos) / NANOS_PER_MS)
    }
    add("threads_start", start.threads)
    add("threads_delta", end.threads - start.threads)
    add("sysprops_changed", countChangedProperties(start.systemProperties, end.systemProperties))
    return extras
  }

  private companion object {
    const val BYTES_PER_MB = 1024L * 1024L
    const val KB_PER_MB = 1024L
    const val NANOS_PER_MS = 1_000_000L
  }
}

/** JVM uptime when `main()` started and when the request was parsed, for the first action only. */
internal data class JvmStartup(val mainUptimeMs: Long?, val requestParsedUptimeMs: Long?)

/**
 * One reading of the JVM metrics behind the warmth extras. A null value is one that the JVM or the
 * OS does not report.
 */
internal data class JvmSample(
    val uptimeMs: Long,
    val totalLoadedClasses: Long,
    val jitMs: Long?,
    val gcMs: Long,
    val gcCount: Long,
    val heapUsedBytes: Long,
    val heapCommittedBytes: Long,
    val heapMaxBytes: Long?,
    val rssKb: Long?,
    val rssHwmKb: Long?,
    val actionThreadCpuNanos: Long?,
    val processCpuNanos: Long?,
    val threads: Int,
    val systemProperties: Map<Any, Any>,
)

internal fun interface JvmProbe {
  /** Reads the metrics of this JVM, with the CPU time of the thread [actionThreadId]. */
  fun sample(actionThreadId: Long): JvmSample
}

/** Counts the properties that [after] adds to, removes from or changes in [before]. */
internal fun countChangedProperties(before: Map<Any, Any>, after: Map<Any, Any>): Int {
  if (before == after) {
    return 0
  }
  var changed = 0
  for ((key, value) in before) {
    if (after[key] != value) {
      changed++
    }
  }
  for (key in after.keys) {
    if (!before.containsKey(key)) {
      changed++
    }
  }
  return changed
}

/**
 * Returns `utime` + `stime` (fields 14 and 15) of a `/proc/<pid>/stat` line, in clock ticks, or
 * null when the line does not have them.
 */
internal fun parseProcStatCpuTicks(stat: ByteArray): Long? {
  // Field 2, the command name, is in parentheses and can contain spaces and ')'. The fields after
  // it are separated by single spaces.
  var i = stat.size - 1
  while (i >= 0 && stat[i] != CLOSE_PAREN) {
    i--
  }
  if (i < 0) {
    return null
  }
  var field = 2
  var utime = -1L
  i++
  while (i < stat.size) {
    if (stat[i] == SPACE) {
      field++
      i++
      continue
    }
    if (field != 14 && field != 15) {
      i++
      continue
    }
    var value = 0L
    val first = i
    while (i < stat.size && stat[i] >= DIGIT_0 && stat[i] <= DIGIT_9) {
      value = value * 10 + (stat[i] - DIGIT_0)
      i++
    }
    if (i == first) {
      return null
    }
    if (field == 15) {
      return if (utime < 0) null else utime + value
    }
    utime = value
  }
  return null
}

/**
 * Returns the number on the line of a `/proc/<pid>/status` file that starts with [key], such as
 * `1234` for `VmRSS:\t 1234 kB`, or null when no line starts with [key].
 */
internal fun parseProcStatusValue(status: ByteArray, key: String): Long? {
  var lineStart = 0
  while (lineStart < status.size) {
    var matches = lineStart + key.length <= status.size
    var k = 0
    while (matches && k < key.length) {
      matches = status[lineStart + k].toInt() == key[k].code
      k++
    }
    if (matches) {
      var i = lineStart + key.length
      while (i < status.size && (status[i] == SPACE || status[i] == TAB)) {
        i++
      }
      var value = 0L
      val first = i
      while (i < status.size && status[i] >= DIGIT_0 && status[i] <= DIGIT_9) {
        value = value * 10 + (status[i] - DIGIT_0)
        i++
      }
      return if (i == first) null else value
    }
    while (lineStart < status.size && status[lineStart] != NEWLINE) {
      lineStart++
    }
    lineStart++
  }
  return null
}

private const val TAB: Byte = 9
private const val NEWLINE: Byte = 10
private const val SPACE: Byte = 32
private const val CLOSE_PAREN: Byte = 41
private const val DIGIT_0: Byte = 48
private const val DIGIT_9: Byte = 57

/**
 * Reads the platform MXBeans and, on Linux, `/proc/self/status` and `/proc/self/stat`.
 *
 * The first sample in a JVM is on the critical path of a one-shot action, so it avoids work that
 * loads classes the action does not load anyway: the process CPU time comes from `/proc/self/stat`
 * rather than the `OperatingSystemMXBean` (whose first use costs about 13 ms in a container), and
 * the `/proc` files are parsed as bytes.
 */
private object ManagementJvmProbe : JvmProbe {
  private val runtime = ManagementFactory.getRuntimeMXBean()
  private val classLoading = ManagementFactory.getClassLoadingMXBean()
  private val compilation =
      ManagementFactory.getCompilationMXBean()?.takeIf { it.isCompilationTimeMonitoringSupported }
  private val garbageCollectors = ManagementFactory.getGarbageCollectorMXBeans()
  private val memory = ManagementFactory.getMemoryMXBean()
  private val threads = ManagementFactory.getThreadMXBean()
  private val threadCpuTimeSupported = threads.isThreadCpuTimeSupported
  private const val PROC_SELF_STATUS = "/proc/self/status"
  private const val PROC_SELF_STAT = "/proc/self/stat"
  private val procReadable = File(PROC_SELF_STATUS).canRead() && File(PROC_SELF_STAT).canRead()

  // `/proc/<pid>/stat` counts CPU time in clock ticks of 1/USER_HZ s; USER_HZ is 100 on Linux.
  private const val NANOS_PER_CLOCK_TICK = 10_000_000L

  override fun sample(actionThreadId: Long): JvmSample {
    val heap = memory.heapMemoryUsage
    val status = readProc(PROC_SELF_STATUS)
    val stat = readProc(PROC_SELF_STAT)
    return JvmSample(
        uptimeMs = runtime.uptime,
        totalLoadedClasses = classLoading.totalLoadedClassCount,
        jitMs = compilation?.totalCompilationTime,
        gcMs = garbageCollectors.sumOf { it.collectionTime.coerceAtLeast(0) },
        gcCount = garbageCollectors.sumOf { it.collectionCount.coerceAtLeast(0) },
        heapUsedBytes = heap.used,
        heapCommittedBytes = heap.committed,
        heapMaxBytes = heap.max.takeIf { it >= 0 },
        rssKb = status?.let { parseProcStatusValue(it, "VmRSS:") },
        rssHwmKb = status?.let { parseProcStatusValue(it, "VmHWM:") },
        actionThreadCpuNanos =
            if (threadCpuTimeSupported) threads.getThreadCpuTime(actionThreadId).takeIf { it >= 0 }
            else null,
        processCpuNanos = stat?.let { parseProcStatCpuTicks(it) }?.times(NANOS_PER_CLOCK_TICK),
        threads = threads.threadCount,
        systemProperties = HashMap(System.getProperties()),
    )
  }

  /** Reads a `/proc` file, or returns null when `/proc` is unavailable or the read fails. */
  private fun readProc(path: String): ByteArray? {
    if (!procReadable) {
      return null
    }
    return try {
      FileInputStream(path).use { it.readAllBytes() }
    } catch (e: IOException) {
      null
    }
  }
}

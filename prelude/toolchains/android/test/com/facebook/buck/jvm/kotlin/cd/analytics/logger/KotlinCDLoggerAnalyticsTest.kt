/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.kotlin.cd.analytics.logger

import com.facebook.buck.core.filesystems.AbsPath
import com.facebook.buck.jvm.cd.command.kotlin.LanguageVersion
import com.facebook.buck.jvm.kotlin.cd.analytics.ActionHost
import com.facebook.buck.jvm.kotlin.cd.analytics.ClasspathChangesParam
import com.facebook.buck.jvm.kotlin.cd.analytics.END_SAMPLE
import com.facebook.buck.jvm.kotlin.cd.analytics.FakeJvmProbe
import com.facebook.buck.jvm.kotlin.cd.analytics.KotlinCDLoggingContext
import com.facebook.buck.jvm.kotlin.cd.analytics.ModeParam
import com.facebook.buck.jvm.kotlin.cd.analytics.START_SAMPLE
import com.facebook.buck.jvm.kotlin.cd.analytics.StepParam
import com.facebook.buck.jvm.kotlin.cd.analytics.WorkerKind
import com.facebook.buck.jvm.kotlin.cd.analytics.WorkerWarmth
import com.facebook.buck.jvm.kotlin.cd.analytics.expectedExtras
import com.facebook.buck.jvm.kotlin.cd.analytics.logger.model.KotlinCDLogEntry
import java.time.Clock
import java.time.Instant
import java.time.ZoneOffset
import java.util.concurrent.Executor
import java.util.logging.Level
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.mockito.kotlin.any
import org.mockito.kotlin.argumentCaptor
import org.mockito.kotlin.mock
import org.mockito.kotlin.never
import org.mockito.kotlin.times
import org.mockito.kotlin.verify

internal class KotlinCDLoggerAnalyticsTest {

  private val kotlinCDLogger: KotlinCDLogger = mock()

  private val clock = Clock.fixed(Instant.parse("2018-08-22T10:00:00Z"), ZoneOffset.UTC)

  private val directExecutor = Executor { it.run() }

  @Test
  fun `when buildUuid is null, data are not logged`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics(buildUuid = null)
    kotlinCDAnalytics.log(createKotlinCDLoggingContext())

    verify(kotlinCDLogger, never()).log(any())
  }

  @Test
  fun `when buildUuid is not null, data are logged`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics()
    kotlinCDAnalytics.log(createKotlinCDLoggingContext())

    verify(kotlinCDLogger, times(1)).log(any())
  }

  @Test
  fun `when language version has major-minor format, it is logged`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics()
    val expectedEntry = createExpectedKotlinCDLogEntry(languageVersion = "2.0")

    kotlinCDAnalytics.log(createKotlinCDLoggingContext(languageVersion = "2.0"))

    verify(kotlinCDLogger, times(1)).log(expectedEntry)
  }

  @Test
  fun `when language version has major-minor-path format, it is logged`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics()
    val expectedEntry = createExpectedKotlinCDLogEntry(languageVersion = "2.0.0")

    kotlinCDAnalytics.log(createKotlinCDLoggingContext(languageVersion = "2.0.0"))

    verify(kotlinCDLogger, times(1)).log(expectedEntry)
  }

  @Test(expected = IllegalArgumentException::class)
  fun `when language version is not valid, exception is thrown`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics()

    kotlinCDAnalytics.log(createKotlinCDLoggingContext(languageVersion = "languageVersion"))
  }

  @Test
  fun `the host kind and the agent follow the step extras`() {
    val kotlinCDAnalytics =
        createFakeKotlinCDAnalytics(actionHost = ActionHost("faas", "agentcloud"))
    val expectedEntry = createExpectedKotlinCDLogEntry(
        extras = """{"testKey": ["testValue"], "host_kind": ["faas"], "agent": ["agentcloud"]}""",
    )

    kotlinCDAnalytics.log(
        createKotlinCDLoggingContext(extras = mapOf("testKey" to listOf("testValue"))),
    )

    verify(kotlinCDLogger, times(1)).log(expectedEntry)
  }

  @Test
  fun `when extras contains a single key-value pair, correct json data are logged`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics()
    val expectedEntry = createExpectedKotlinCDLogEntry(extras = """{"testKey": ["testValue"]}""")

    kotlinCDAnalytics.log(
        createKotlinCDLoggingContext(extras = mapOf("testKey" to listOf("testValue"))),
    )

    verify(kotlinCDLogger, times(1)).log(expectedEntry)
  }

  @Test
  fun `when extras contains a single key-list pair, correct json data are logged`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics()
    val expectedEntry =
        createExpectedKotlinCDLogEntry(extras = """{"testKey": ["testValue1", "testValue2"]}""")

    kotlinCDAnalytics.log(
        createKotlinCDLoggingContext(
            extras = mapOf("testKey" to listOf("testValue1", "testValue2")),
        ),
    )

    verify(kotlinCDLogger, times(1)).log(expectedEntry)
  }

  @Test
  fun `when extras contains a list of key-list pairs, correct json data are logged`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics()
    val expectedEntry = createExpectedKotlinCDLogEntry(
        extras =
            """{"testKey1": ["testValue1", "testValue2"], "testKey2": ["testValue3", "testValue4"]}""",
    )

    kotlinCDAnalytics.log(
        createKotlinCDLoggingContext(
            extras =
                mapOf(
                    "testKey1" to listOf("testValue1", "testValue2"),
                    "testKey2" to listOf("testValue3", "testValue4"),
                ),
        ),
    )

    verify(kotlinCDLogger, times(1)).log(expectedEntry)
  }

  @Test
  fun `when there are modified files, they are logged`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics()

    val expectedEntry = createExpectedKotlinCDLogEntry(modifiedFiles = setOf("/A", "/B"))

    kotlinCDAnalytics.log(
        createKotlinCDLoggingContext(
            kotlincMode =
                ModeParam.Incremental(
                    ClasspathChangesParam.NO_CHANGES,
                    setOf(AbsPath.get("/B"), AbsPath.get("/A")),
                    emptySet(),
                ),
        ),
    )

    verify(kotlinCDLogger, times(1)).log(expectedEntry)
  }

  @Test
  fun `when there are removed files, they are logged`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics()

    val expectedEntry = createExpectedKotlinCDLogEntry(removedFiles = setOf("/A", "/B"))

    kotlinCDAnalytics.log(
        createKotlinCDLoggingContext(
            kotlincMode =
                ModeParam.Incremental(
                    ClasspathChangesParam.NO_CHANGES,
                    emptySet(),
                    setOf(AbsPath.get("/B"), AbsPath.get("/A")),
                ),
        ),
    )

    verify(kotlinCDLogger, times(1)).log(expectedEntry)
  }

  @Test
  fun `when token counts are set, they are logged`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics()
    val expectedEntry =
        createExpectedKotlinCDLogEntry(numKotlinTokens = 1000L, numJavaTokens = 500L)

    kotlinCDAnalytics.log(
        createKotlinCDLoggingContext(numKotlinTokens = 1000L, numJavaTokens = 500L),
    )

    verify(kotlinCDLogger, times(1)).log(expectedEntry)
  }

  @Test
  fun `when token counts are zero, they are not logged`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics()
    val expectedEntry = createExpectedKotlinCDLogEntry()

    kotlinCDAnalytics.log(createKotlinCDLoggingContext(numKotlinTokens = 0L, numJavaTokens = 0L))

    verify(kotlinCDLogger, times(1)).log(expectedEntry)
  }

  @Test
  fun `when a step duration is set, it is logged`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics()
    val expectedEntry = createExpectedKotlinCDLogEntry(durationMs = 1234L)

    kotlinCDAnalytics.log(createKotlinCDLoggingContext(durationMs = 1234L))

    verify(kotlinCDLogger, times(1)).log(expectedEntry)
  }

  @Test
  fun `when no step duration is set, none is logged`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics()
    val expectedEntry = createExpectedKotlinCDLogEntry()

    kotlinCDAnalytics.log(createKotlinCDLoggingContext())

    verify(kotlinCDLogger, times(1)).log(expectedEntry)
  }

  @Test
  fun `when an action started, its warmth extras follow the step extras`() {
    val warmth = WorkerWarmth(FakeJvmProbe(START_SAMPLE, END_SAMPLE))
    warmth.workerKind = WorkerKind.LOCAL_GRPC
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics(workerWarmth = warmth)
    val expectedEntry = createExpectedKotlinCDLogEntry(
        extras = json(listOf("testKey" to "testValue") + expectedExtras(warmth.workerId)),
    )

    kotlinCDAnalytics.startAction().use {
      kotlinCDAnalytics.log(
          createKotlinCDLoggingContext(extras = mapOf("testKey" to listOf("testValue"))),
      )
    }

    verify(kotlinCDLogger, times(1)).log(expectedEntry)
  }

  @Test
  fun `every entry of an action carries the start snapshot of the action and its own deltas`() {
    val laterEnd = END_SAMPLE.copy(totalLoadedClasses = 7_000, threads = 25)
    val warmth = WorkerWarmth(FakeJvmProbe(START_SAMPLE, END_SAMPLE, laterEnd))
    warmth.workerKind = WorkerKind.LOCAL_GRPC
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics(workerWarmth = warmth)
    val firstExtras = expectedExtras(warmth.workerId)
    val secondExtras = firstExtras.map { (key, value) ->
      when (key) {
        "jvm_classes_loaded_delta" -> key to "2000"
        "threads_delta" -> key to "5"
        else -> key to value
      }
    }

    kotlinCDAnalytics.startAction().use {
      kotlinCDAnalytics.log(createKotlinCDLoggingContext(step = StepParam.KSP2))
      kotlinCDAnalytics.log(createKotlinCDLoggingContext(step = StepParam.KOTLINC))
    }

    verify(kotlinCDLogger, times(1))
        .log(createExpectedKotlinCDLogEntry(step = StepParam.KSP2, extras = json(firstExtras)))
    verify(kotlinCDLogger, times(1))
        .log(createExpectedKotlinCDLogEntry(step = StepParam.KOTLINC, extras = json(secondExtras)))
  }

  @Test
  fun `unsampled successful remote steps retain core fields and preserve full failure diagnostics`() {
    val probe = FakeJvmProbe(START_SAMPLE, END_SAMPLE)
    val warmth = WorkerWarmth(probe).apply { workerKind = WorkerKind.REMOTE_THRIFT }
    val analytics = createFakeKotlinCDAnalytics(
        buildUuid = "build-0",
        workerWarmth = warmth,
        actionHost = ActionHost("faas", "agentcloud"),
        executionPlatform = "remote_execution",
    )
    val stepExtras = mapOf("timing" to listOf("duration: 1234 ms"))

    analytics.startAction().use {
      analytics.log(
          createKotlinCDLoggingContext(StepParam.KSP2, extras = stepExtras, durationMs = 1234L)
              .apply {
                successful = true
              },
      )
      analytics.log(
          createKotlinCDLoggingContext(extras = stepExtras, durationMs = 1234L).apply {
            successful = true
          },
      )
      assertEquals(1, probe.sampledThreadIds.size)
      analytics.log(createKotlinCDLoggingContext(extras = stepExtras, durationMs = 1234L))
    }

    val entries = argumentCaptor<KotlinCDLogEntry>()
    verify(kotlinCDLogger, times(3)).log(entries.capture())
    val (ksp2, kotlinc, failure) = entries.allValues
    val coreExtras =
        listOf("timing" to "duration: 1234 ms", "host_kind" to "faas", "agent" to "agentcloud") +
            expectedExtras(warmth.workerId)
                .filter { (key, _) -> key.startsWith("worker_") }
                .map { (key, value) -> key to if (key == "worker_kind") "remote_thrift" else value }
    assertEquals(json(coreExtras), kotlinc.extras)
    assertEquals(kotlinc.copy(step = StepParam.KSP2.value), ksp2)
    assertEquals(failure.copy(extras = kotlinc.extras), kotlinc)
    assertTrue(checkNotNull(failure.extras).contains("\"jvm_classes_loaded_delta\""))
    assertTrue(
        checkNotNull(kotlinc.extras).encodeToByteArray().size * 2 <
            checkNotNull(failure.extras).encodeToByteArray().size,
    )
    assertEquals(2, probe.sampledThreadIds.size)
  }

  @Test
  fun `sampled remote steps and local successes both retain detail`() {
    for ((build, platform) in listOf("build-9" to "remote_execution", "build-0" to "local")) {
      val probe = FakeJvmProbe(START_SAMPLE, END_SAMPLE, END_SAMPLE)
      val analytics = createFakeKotlinCDAnalytics(
          buildUuid = build,
          workerWarmth = WorkerWarmth(probe),
          executionPlatform = platform,
      )
      analytics.startAction().use {
        for (step in listOf(StepParam.KSP2, StepParam.KOTLINC)) {
          analytics.log(createKotlinCDLoggingContext(step).apply { successful = true })
        }
      }
      assertEquals(3, probe.sampledThreadIds.size)
    }
    val entries = argumentCaptor<KotlinCDLogEntry>()
    verify(kotlinCDLogger, times(4)).log(entries.capture())
    assertTrue(entries.allValues.all { checkNotNull(it.extras).contains("\"heap_used_mb_end\"") })
  }

  @Test
  fun `when the JVM cannot be read at action start, the entry has no warmth extras`() {
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics(
        workerWarmth = WorkerWarmth { throw NoClassDefFoundError("ManagementFactory") },
    )

    kotlinCDAnalytics.startAction().use { kotlinCDAnalytics.log(createKotlinCDLoggingContext()) }

    verify(kotlinCDLogger, times(1)).log(createExpectedKotlinCDLogEntry())
  }

  @Test
  fun `when the JVM cannot be read at log time, the entry has no warmth extras`() {
    var started = false
    val kotlinCDAnalytics = createFakeKotlinCDAnalytics(
        workerWarmth =
            WorkerWarmth {
              if (started) {
                throw UnsupportedOperationException("no thread CPU time")
              }
              started = true
              START_SAMPLE
            },
    )

    kotlinCDAnalytics.startAction().use { kotlinCDAnalytics.log(createKotlinCDLoggingContext()) }

    verify(kotlinCDLogger, times(1)).log(createExpectedKotlinCDLogEntry())
  }

  @Test
  fun `when buildUuid is null and debug logging is off, the JVM is not read`() {
    val probe = FakeJvmProbe(START_SAMPLE, END_SAMPLE)
    val kotlinCDAnalytics =
        createFakeKotlinCDAnalytics(buildUuid = null, workerWarmth = WorkerWarmth(probe))

    withAnalyticsLogLevel(Level.INFO) {
      kotlinCDAnalytics.startAction().use { kotlinCDAnalytics.log(createKotlinCDLoggingContext()) }
    }

    assertEquals(emptyList<Long>(), probe.sampledThreadIds)
    verify(kotlinCDLogger, never()).log(any())
  }

  @Test
  fun `when buildUuid is null and debug logging is on, the JVM is read but nothing is logged`() {
    val probe = FakeJvmProbe(START_SAMPLE, END_SAMPLE)
    val kotlinCDAnalytics =
        createFakeKotlinCDAnalytics(buildUuid = null, workerWarmth = WorkerWarmth(probe))

    withAnalyticsLogLevel(Level.FINE) {
      kotlinCDAnalytics.startAction().use { kotlinCDAnalytics.log(createKotlinCDLoggingContext()) }
    }

    assertEquals(2, probe.sampledThreadIds.size)
    verify(kotlinCDLogger, never()).log(any())
  }

  private fun withAnalyticsLogLevel(level: Level, block: () -> Unit) {
    val logger = java.util.logging.Logger.getLogger(KotlinCDLoggerAnalytics::class.java.name)
    val previous = logger.level
    logger.level = level
    try {
      block()
    } finally {
      logger.level = previous
    }
  }

  private fun json(extras: List<Pair<String, String>>): String =
      extras.joinToString(prefix = "{", postfix = "}") { (key, value) -> "\"$key\": [\"$value\"]" }

  private fun createKotlinCDLoggingContext(
      step: StepParam = StepParam.KOTLINC,
      languageVersion: String = DEFAULT_LANGUAGE_VERSION,
      kotlincMode: ModeParam? =
          ModeParam.Incremental(ClasspathChangesParam.NO_CHANGES, emptySet(), emptySet()),
      extras: Map<String, List<String>> = mapOf(),
      numKotlinTokens: Long = 0L,
      numJavaTokens: Long = 0L,
      durationMs: Long? = null,
  ): KotlinCDLoggingContext {
    val context = KotlinCDLoggingContext(step, LanguageVersion(languageVersion), kotlincMode)
    extras.forEach { (key, extras) -> extras.forEach { item -> context.addExtras(key, item) } }
    context.numKotlinTokens = numKotlinTokens
    context.numJavaTokens = numJavaTokens
    context.durationMs = durationMs
    return context
  }

  private fun createFakeKotlinCDAnalytics(
      buildUuid: String? = DEFAULT_BUILDUUID,
      workerWarmth: WorkerWarmth = WorkerWarmth(FakeJvmProbe()),
      actionHost: ActionHost? = null,
      executionPlatform: String = EXECTION_PLATFORM,
  ) = KotlinCDLoggerAnalytics(
      kotlinCDLogger = kotlinCDLogger,
      buildUuid = buildUuid,
      target = TARGET,
      subtarget = SUBTARGET,
      executionPlatform = executionPlatform,
      numJavaFiles = NUM_JAVA_FILES,
      numKotlinFiles = NUM_KOTLIN_FILES,
      incremental = INCREMENTAL,
      actionHost = actionHost,
      clock = clock,
      executor = directExecutor,
      workerWarmth = workerWarmth,
  )

  private fun createExpectedKotlinCDLogEntry(
      step: StepParam = StepParam.KOTLINC,
      languageVersion: String? = DEFAULT_LANGUAGE_VERSION,
      kotlincMode: ModeParam? =
          ModeParam.Incremental(ClasspathChangesParam.NO_CHANGES, emptySet(), emptySet()),
      extras: String? = null,
      modifiedFiles: Set<String> = emptySet(),
      removedFiles: Set<String> = emptySet(),
      numKotlinTokens: Long? = null,
      numJavaTokens: Long? = null,
      durationMs: Long? = null,
  ) = KotlinCDLogEntry(
      time = Instant.now(clock).epochSecond,
      eventTime = Instant.now(clock).epochSecond.toDouble(),
      target = TARGET,
      subtarget = SUBTARGET,
      buildUuid = BUILD_UUID,
      executionPlatform = EXECTION_PLATFORM,
      numKotlinFiles = NUM_KOTLIN_FILES,
      numJavaFiles = NUM_JAVA_FILES,
      incremental = INCREMENTAL,
      mode = kotlincMode?.value,
      classpathChanges = (kotlincMode as? ModeParam.Incremental)?.classpathChangesParam?.value,
      step = step.value,
      languageVersion = languageVersion,
      extras = extras,
      addedAndModifiedFiles = modifiedFiles,
      removedFiles = removedFiles,
      numKotlinTokens = numKotlinTokens,
      numJavaTokens = numJavaTokens,
      durationMs = durationMs,
  )

  companion object TestParams {
    private const val TARGET = "target"
    private const val SUBTARGET = "subtarget"
    private const val BUILD_UUID = "buildUuid"
    private const val EXECTION_PLATFORM = "executionPlatform"
    private const val NUM_KOTLIN_FILES = 5L
    private const val NUM_JAVA_FILES = 10L
    private const val INCREMENTAL = true
    private const val DEFAULT_BUILDUUID = "buildUuid"
    private const val DEFAULT_LANGUAGE_VERSION = "2.0.0"
  }
}

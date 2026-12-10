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

import java.io.File
import java.io.IOException
import java.lang.reflect.InvocationTargetException
import java.nio.file.AtomicMoveNotSupportedException
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardCopyOption
import java.security.MessageDigest
import java.util.concurrent.ConcurrentHashMap
import org.gradle.api.Project
import org.gradle.api.Task
import org.gradle.api.provider.ListProperty

/**
 * abi-gen's `unknownReturnValueStatus` for Gradle builds: what the plugin passes when the user does
 * not say.
 *
 * `resolved` writes the status the compile resolved, which is exact where the providing module does
 * not run the return-value checker. Where any Kotlin compilation of the build passes
 * `-Xreturn-value-checker`, the default is `mustUse` instead, with one warning per build naming the
 * modules. `-Dkosabi.unknownReturnValueStatus` overrides both.
 */
internal object KosabiReturnValueStatus {
  const val CHECKER_FLAG = "-Xreturn-value-checker"
  const val MUST_USE = "mustUse"
  const val RESOLVED = "resolved"

  /** Kotlin compile tasks, by name: every copy resolves it through its own loader (see [join]). */
  private const val KOTLIN_COMPILE_TASK = "org.jetbrains.kotlin.gradle.tasks.AbstractKotlinCompile"

  private const val HOOK_KEY = "kosabi.returnValueCheckerHook"

  /** The record's location for this build, as a path string ("" when none is writable). */
  private const val RECORD_KEY = "kosabi.checkerModulesRecord"

  /**
   * The checker-flag record, relative to the root project dir: one sorted project path per line for
   * every module with [CHECKER_FLAG] on a Kotlin compile task. Under `.gradle`, where `clean` does
   * not reach, so a configuration-cache hit after a clean still reads the recording build's flags.
   * When that directory is not writable, the record lives under the Gradle user home instead (see
   * [resolveRecordFile]).
   */
  internal const val CHECKER_MODULES_PATH = ".gradle/kosabi/checker-modules.txt"

  /**
   * Kotlin plugin ids whose modules can carry [CHECKER_FLAG]: JVM, Android, multiplatform (all its
   * targets' compilations), and standalone JS. `kapt` runs no Kotlin compilation of its own.
   */
  private val CHECKED_PLUGIN_IDS = listOf(
      "org.jetbrains.kotlin.jvm",
      "org.jetbrains.kotlin.android",
      "org.jetbrains.kotlin.multiplatform",
      "org.jetbrains.kotlin.js",
  )

  /**
   * Records every module's checker flag, once per build: the hook each module's `apply` registers
   * on the task graph, guarded so only the first applies it. The recording runs in `whenReady`,
   * after every module is configured and sequential on one thread: it never iterates another
   * project's task container during configuration (which races parallel configuration and per-task
   * realization at execution), and it sees every module's final args whatever applied Kosabi to it
   * and whatever its mode. A parallel apply racing the guard re-registers an idempotent write.
   */
  internal fun registerCheckerRecorder(project: Project) {
    val root = project.rootProject
    if (root.extensions.extraProperties.has(HOOK_KEY)) return
    checkerRecordFile(root)
    root.extensions.extraProperties.set(HOOK_KEY, true)
    root.gradle.taskGraph.whenReady { graph ->
      val explicit = System.getProperty(KosabiPlugin.UNKNOWN_RETURN_VALUE_STATUS)
      if (!explicit.isNullOrEmpty()) return@whenReady
      if (graph.allTasks.none(::isKosabiAbiTask)) {
        return@whenReady
      }
      recordCheckerModules(root)
    }
  }

  /**
   * Matches [KosabiAbiTask] across Gradle's generated `_Decorated` subclasses and per-project
   * plugin classloaders by walking the superclass chain by name.
   */
  internal fun isKosabiAbiTask(task: Task): Boolean {
    val target = KosabiAbiTask::class.java.name
    var current: Class<*>? = task.javaClass
    while (current != null) {
      if (current.name == target) return true
      current = current.superclass
    }
    return false
  }

  /**
   * Where this build records the checker modules, or null when no candidate directory is writable:
   * the ABI tasks then default to `mustUse` with one warning. Resolved once per build and kept in
   * the root project's extra properties as a plain string, so the recording and every module's
   * wiring, whichever plugin copy runs them, agree on one file. A parallel first call resolves the
   * same answer.
   */
  internal fun checkerRecordFile(root: Project): File? {
    val extra = root.extensions.extraProperties
    if (!extra.has(RECORD_KEY)) {
      extra.set(
          RECORD_KEY,
          resolveRecordFile(root.projectDir, root.gradle.gradleUserHomeDir)?.path ?: "",
      )
    }
    return (extra.get(RECORD_KEY) as String).takeIf { it.isNotEmpty() }?.let { File(it) }
  }

  /**
   * The first record whose directory takes a new file: [CHECKER_MODULES_PATH] under [rootDir], else
   * `kosabi/checker-modules/<hash of the canonical root path>.txt` under [gradleUserHome]. Both
   * outlive `clean`, so a configuration-cache hit after a clean reads the recording build's flags.
   * Null when neither is writable. The probe only creates and deletes a file: no existence check,
   * which the configuration cache would track as an input.
   */
  internal fun resolveRecordFile(rootDir: File, gradleUserHome: File): File? {
    val candidates = listOf(
        rootDir.resolve(CHECKER_MODULES_PATH),
        gradleUserHome.resolve("kosabi/checker-modules/${rootHash(rootDir)}.txt"),
    )
    return candidates.firstOrNull { takesNewFiles(it.parentFile.toPath()) }
  }

  private fun takesNewFiles(dir: Path): Boolean =
      try {
        Files.createDirectories(dir)
        Files.delete(Files.createTempFile(dir, "checker-modules", ".probe"))
        true
      } catch (e: IOException) {
        false
      }

  private fun rootHash(rootDir: File): String {
    val path =
        try {
          rootDir.canonicalPath
        } catch (e: IOException) {
          rootDir.absolutePath
        }
    return MessageDigest.getInstance("SHA-256")
        .digest(path.toByteArray(Charsets.UTF_8))
        .joinToString("") { "%02x".format(it) }
  }

  /**
   * Writes the record ([checkerRecordFile]): the sorted project paths (":lib") with [CHECKER_FLAG]
   * on any Kotlin compile task. Reads every module's tasks reflectively (each module's base class
   * resolved through its own buildscript loader, so per-project plugin copies see every copy's
   * tasks) and writes atomically through a unique temp file, so concurrent same-checkout builds
   * cannot tear it. Call only after configuration (the `whenReady` action): task containers are
   * stable then. Writes nothing when no location is writable, and never fails the build: a record
   * it cannot write is deleted where it can be, and a missing record reads as `mustUse`.
   */
  internal fun recordCheckerModules(root: Project) {
    val target = checkerRecordFile(root) ?: return
    val found = sortedSetOf<String>()
    // The project set is fixed at settings time; the Kotlin check skips Java-only modules
    // without touching their loaders.
    val baseByLoader = java.util.IdentityHashMap<ClassLoader, Class<*>?>()
    val getOptionsByClass = java.util.IdentityHashMap<Class<*>, java.lang.reflect.Method>()
    val getFreeArgsByClass = java.util.IdentityHashMap<Class<*>, java.lang.reflect.Method>()
    for (p in root.allprojects) {
      if (CHECKED_PLUGIN_IDS.none { p.pluginManager.hasPlugin(it) }) continue
      val cl = p.buildscript.classLoader
      val base =
          if (baseByLoader.containsKey(cl)) {
            baseByLoader[cl]
          } else {
            val loaded =
                try {
                  cl.loadClass(KOTLIN_COMPILE_TASK)
                } catch (e: ClassNotFoundException) {
                  null
                }
            baseByLoader[cl] = loaded
            loaded
          } ?: continue
      @Suppress("UNCHECKED_CAST")
      for (t in p.tasks.withType(base as Class<Task>)) {
        if (taskHasCheckerFlag(t, getOptionsByClass, getFreeArgsByClass)) found.add(t.project.path)
      }
    }
    // A unique temp name per recording: concurrent same-checkout builds must not share it.
    // Atomic replace, falling back to plain replace where the filesystem declines it
    // (`File.renameTo` neither replaces on Windows nor reports why).
    var tmp: Path? = null
    try {
      Files.createDirectories(target.parentFile.toPath())
      tmp = Files.createTempFile(target.parentFile.toPath(), target.name, ".tmp")
      Files.writeString(tmp, found.joinToString("\n", postfix = if (found.isEmpty()) "" else "\n"))
      try {
        Files.move(tmp, target.toPath(), StandardCopyOption.ATOMIC_MOVE)
      } catch (e: AtomicMoveNotSupportedException) {
        Files.move(tmp, target.toPath(), StandardCopyOption.REPLACE_EXISTING)
      }
    } catch (e: IOException) {
      // The probe passed but the write did not: drop what is left, so no stale record answers.
      for (f in listOfNotNull(tmp, target.toPath())) {
        try {
          Files.deleteIfExists(f)
        } catch (ignored: IOException) {}
      }
      root.logger.warn("kosabi: cannot write {}: {}", target, e.toString())
    }
  }

  /**
   * Whether a Kotlin compile task's final args enable the checker, read reflectively: the static
   * type is [Task] (a literal Kotlin type would miss every other plugin copy's tasks under
   * per-project classloaders), but every iterated task is an `AbstractKotlinCompile`, so the
   * methods exist by construction.
   */
  private fun taskHasCheckerFlag(
      t: Task,
      getOptionsByClass: java.util.IdentityHashMap<Class<*>, java.lang.reflect.Method>,
      getFreeArgsByClass: java.util.IdentityHashMap<Class<*>, java.lang.reflect.Method>,
  ): Boolean {
    val getOptions =
        getOptionsByClass.computeIfAbsent(t.javaClass) { it.getMethod("getCompilerOptions") }
    val options = getOptions.invoke(t)
    val getFreeArgs =
        getFreeArgsByClass.computeIfAbsent(options.javaClass) {
          it.getMethod("getFreeCompilerArgs")
        }
    @Suppress("UNCHECKED_CAST") val freeArgs = getFreeArgs.invoke(options) as ListProperty<String>
    return hasCheckerFlag(freeArgs.get())
  }

  /**
   * The recorded checker modules, or null when the record is missing (a wiped `.gradle` on a
   * configuration-cache hit, which skips the recording): the caller falls back to `mustUse`, the
   * safe value, never silently `resolved`.
   */
  internal fun readCheckerModules(file: File): List<String>? {
    if (!file.isFile) return null
    return file.readLines().map { it.trim() }.filter { it.isNotEmpty() }.sorted()
  }

  /**
   * Whether `freeCompilerArgs` enables the checker: the flag with any value but `disable`
   * (`-Xreturn-value-checker=disable` passes the flag with the checker off, which `resolved` stays
   * exact under). A bare flag counts: kotlinc rejects it, so the module's own compile fails, but
   * the attempt names the module.
   */
  internal fun hasCheckerFlag(args: List<String>): Boolean {
    for (a in args) {
      if (a == CHECKER_FLAG) return true
      if (a.startsWith("$CHECKER_FLAG=") && a.substring(CHECKER_FLAG.length + 1) != "disable") {
        return true
      }
    }
    return false
  }

  /** The default for a build whose checker modules are [checkerModules]. */
  internal fun defaultFor(checkerModules: Collection<String>): String {
    return if (checkerModules.isEmpty()) RESOLVED else MUST_USE
  }

  /**
   * The default for a recorded build: the record's default, or `mustUse` when the record is missing
   * (never silently `resolved`).
   */
  internal fun defaultFromRecord(file: File): String {
    return readCheckerModules(file)?.let { defaultFor(it) } ?: MUST_USE
  }

  /** The effective value: the `-D...` override when set, else the default. */
  internal fun effective(override: String, checkerModules: Collection<String>): String {
    return if (override.isNotEmpty()) override else defaultFor(checkerModules)
  }

  private data class ProbeKey(
      val jar: String,
      val size: Long,
      val modified: Long,
      val classpath: List<String>,
      val option: String,
      val value: String?,
  )

  /**
   * A probe answer with the unexpected failure behind a `false`, if any, and the option's value
   * description when supported. The memo outlives the build, so the failure rides it: every call
   * re-records the memoized failure for the build's info line (see [supports]).
   */
  internal data class ProbeOutcome(
      val supported: Boolean,
      val error: String?,
      val valueDescription: String? = null,
  )

  private val PROBE = ConcurrentHashMap<ProbeKey, ProbeOutcome>()

  /**
   * Whether the abi-gen jar accepts `unknownReturnValueStatus=[value]`: its
   * `K2JvmAbiGradleCommandLineProcessor` declares the option and its `processOption` takes the
   * value. A jar that predates the option fails the first half, a jar that predates the value the
   * second, and an unreadable jar fails to load: all three answer false, and the caller passes no
   * option instead of failing the build with `unsupported plugin option`. Any probe failure is
   * conservative for the same reason; results are memoized per jar stamp, classpath stamp, and
   * value. Failures outside the known absences (a missing class, member, or option, or a rejected
   * value) are recorded for the info line. The memo outlives the build but the recorded failure
   * must not: the memoized failure is re-recorded on every call, so a reused daemon's info line
   * still carries it.
   */
  internal fun supports(
      abiGenJar: File,
      compilerClasspath: Collection<File>,
      value: String,
  ): Boolean {
    val outcome = outcome(abiGenJar, compilerClasspath, "unknownReturnValueStatus", value)
    outcome.error?.let { KosabiReturnValueNotices.recordProbeError(abiGenJar.absolutePath, it) }
    return outcome.supported
  }

  /**
   * Whether the abi-gen jar's `K2JvmAbiGradleCommandLineProcessor` declares [option] and its
   * `processOption` takes [value] (only the declaration when null), probed and memoized as in
   * [supports]; any failure answers false, with the unexpected ones in [ProbeOutcome.error].
   */
  internal fun accepts(
      abiGenJar: File,
      compilerClasspath: Collection<File>,
      option: String,
      value: String?,
  ): ProbeOutcome {
    return outcome(abiGenJar, compilerClasspath, option, value)
  }

  /** [value] null: only whether [option] is declared. */
  private fun outcome(
      abiGenJar: File,
      compilerClasspath: Collection<File>,
      option: String,
      value: String?,
  ): ProbeOutcome {
    // The classpath too, sorted: the same jar under another compiler is another probe.
    val classpath =
        compilerClasspath
            .map { f -> "${f.absolutePath}:${f.length()}:${f.lastModified()}" }
            .sorted()
    val key = ProbeKey(
        abiGenJar.absolutePath,
        abiGenJar.length(),
        abiGenJar.lastModified(),
        classpath,
        option,
        value,
    )
    return PROBE.computeIfAbsent(key) { probe(abiGenJar, compilerClasspath, option, value) }
  }

  private fun probe(
      abiGenJar: File,
      compilerClasspath: Collection<File>,
      option: String,
      value: String?,
  ): ProbeOutcome {
    try {
      val files = ArrayList(compilerClasspath)
      if (files.none { it.absolutePath == abiGenJar.absolutePath }) files.add(abiGenJar)
      // The task's compiler classpath carries the abi-gen jar, so the memoized loader doubles
      // for the probe; only the processor and the option types load. (Under process isolation
      // kotlinc runs worker-side while this loader is daemon-side.)
      val cl = CompilerLoaders.get(files)
      val procClass =
          try {
            Class.forName("com.facebook.K2JvmAbiGradleCommandLineProcessor", true, cl)
          } catch (e: ClassNotFoundException) {
            // Pre-split abi-gen jars declared Gradle-only options on K2JvmAbiCommandLineProcessor.
            Class.forName("com.facebook.K2JvmAbiCommandLineProcessor", true, cl)
          }
      val proc = procClass.getDeclaredConstructor().newInstance()
      @Suppress("UNCHECKED_CAST")
      val options = procClass.getMethod("getPluginOptions").invoke(proc) as Collection<Any>
      var target: Any? = null
      for (o in options) {
        val name = o.javaClass.getMethod("getOptionName").invoke(o) as String
        if (name == option) {
          target = o
          break
        }
      }
      if (target == null) return ProbeOutcome(false, null)
      val description =
          try {
            target.javaClass.getMethod("getValueDescription").invoke(target) as? String
          } catch (e: ReflectiveOperationException) {
            null
          }
      if (value == null) return ProbeOutcome(true, null, description)
      val configClass = Class.forName("org.jetbrains.kotlin.config.CompilerConfiguration", true, cl)
      val config = configClass.getDeclaredConstructor().newInstance()
      val cliOptionClass =
          Class.forName("org.jetbrains.kotlin.compiler.plugin.AbstractCliOption", true, cl)
      return try {
        procClass
            .getMethod("processOption", cliOptionClass, String::class.java, configClass)
            .invoke(proc, target, value, config)
        ProbeOutcome(true, null, description)
      } catch (e: InvocationTargetException) {
        // `CliOptionProcessingException`: declared, but this value rejected. Anything else the
        // option's processing throws is unexpected: same answer, but the failure rides the
        // outcome for the info line.
        val error =
            if (
                e.cause?.javaClass?.name !=
                    "org.jetbrains.kotlin.compiler.plugin.CliOptionProcessingException"
            ) {
              formatProbeError(e.cause ?: e)
            } else {
              null
            }
        ProbeOutcome(false, error)
      }
    } catch (e: LinkageError) {
      return ProbeOutcome(false, formatProbeError(e))
    } catch (e: ClassNotFoundException) {
      // The jar predates the processor class: unsupported, as known.
      return ProbeOutcome(false, null)
    } catch (e: NoSuchMethodException) {
      // The jar predates the option API: unsupported, as known.
      return ProbeOutcome(false, null)
    } catch (e: InvocationTargetException) {
      return ProbeOutcome(false, formatProbeError(e))
    } catch (e: Exception) {
      return ProbeOutcome(false, formatProbeError(e))
    }
  }

  /** Formats an unexpected probe failure for [KosabiReturnValueNotices] to carry. */
  private fun formatProbeError(e: Throwable): String {
    val msg = (e.message ?: "").replace('\n', ' ').replace('\r', ' ').trim().take(200)
    return "${e.javaClass.name}: $msg"
  }
}

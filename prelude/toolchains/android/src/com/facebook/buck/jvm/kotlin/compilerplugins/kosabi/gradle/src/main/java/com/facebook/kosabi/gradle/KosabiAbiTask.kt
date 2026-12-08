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
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardCopyOption
import javax.inject.Inject
import org.gradle.api.DefaultTask
import org.gradle.api.GradleException
import org.gradle.api.file.ConfigurableFileCollection
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.ListProperty
import org.gradle.api.provider.Property
import org.gradle.api.tasks.CacheableTask
import org.gradle.api.tasks.Classpath
import org.gradle.api.tasks.IgnoreEmptyDirectories
import org.gradle.api.tasks.Input
import org.gradle.api.tasks.InputFile
import org.gradle.api.tasks.InputFiles
import org.gradle.api.tasks.Internal
import org.gradle.api.tasks.Optional
import org.gradle.api.tasks.OutputDirectory
import org.gradle.api.tasks.OutputFile
import org.gradle.api.tasks.PathSensitive
import org.gradle.api.tasks.PathSensitivity
import org.gradle.api.tasks.SkipWhenEmpty
import org.gradle.api.tasks.TaskAction
import org.gradle.workers.WorkQueue
import org.gradle.workers.WorkerExecutor

/** Kosabi phase C: stubsgen (kotlinc #1) then k2-jvm-abi-gen (kotlinc #2) to an ABI jar. */
@CacheableTask
abstract class KosabiAbiTask : DefaultTask() {
  @get:InputFiles
  @get:SkipWhenEmpty
  @get:IgnoreEmptyDirectories
  @get:PathSensitive(PathSensitivity.RELATIVE)
  abstract val sources: ConfigurableFileCollection

  /** Java sources of a mixed module: visible to both kotlinc runs, then compiled by javac. */
  @get:InputFiles
  @get:IgnoreEmptyDirectories
  @get:PathSensitive(PathSensitivity.RELATIVE)
  abstract val javaSources: ConfigurableFileCollection

  /** The ABI-shaping options of the module's compileJava. */
  @get:Input abstract val javacArgs: ListProperty<String>

  /** External jars (plus opted-in sibling Kosabi ABIs): never sibling-module classes. */
  @get:Classpath abstract val classpath: ConfigurableFileCollection

  @get:Classpath abstract val compilerClasspath: ConfigurableFileCollection

  @get:InputFiles
  @get:IgnoreEmptyDirectories
  @get:PathSensitive(PathSensitivity.RELATIVE)
  abstract val depAliases: ConfigurableFileCollection

  /** Sibling skeleton indexes and body-stripped skeleton directories ([KosabiAliasesTask]). */
  @get:InputFiles
  @get:IgnoreEmptyDirectories
  @get:PathSensitive(PathSensitivity.RELATIVE)
  abstract val depSkeletons: ConfigurableFileCollection

  /** `kosabi.standInSelection` (`lazy` enables FIR-driven lazy skeleton resolution). */
  @get:Input abstract val standInSelection: Property<String>

  /** `kosabi.skeletonStandIns` (replaces raw `.kt` stand-ins with body-stripped skeletons). */
  @get:Input abstract val skeletonStandIns: Property<Boolean>

  /** flatsi: the selected sibling sources that stand in for their ABIs (one path per line). */
  @get:InputFile
  @get:Optional
  @get:PathSensitive(PathSensitivity.NONE)
  abstract val standInList: RegularFileProperty

  @get:InputFiles
  @get:PathSensitive(PathSensitivity.ABSOLUTE)
  abstract val standInFiles: ConfigurableFileCollection

  @get:InputFile
  @get:PathSensitive(PathSensitivity.NONE)
  abstract val stubsgenPlugin: RegularFileProperty

  @get:InputFile
  @get:PathSensitive(PathSensitivity.NONE)
  abstract val abiGenPlugin: RegularFileProperty

  @get:Input abstract val compilerArgs: ListProperty<String>

  /**
   * The compile task's `-jdk-home` ("" for none). The path is machine-specific; [jdkVersion] is the
   * input, as in KGP's own compile task.
   */
  @get:Internal abstract val jdkHome: Property<String>

  /** The Java version of the compile task's Kotlin toolchain. */
  @get:Input abstract val jdkVersion: Property<String>

  @get:Input abstract val mode: Property<String>

  /** Every sibling the module compiles against is on [classpath] as its ABI. */
  @get:Input abstract val completeClasspath: Property<Boolean>

  /**
   * The `<shell>=<project>` `kosabi.compileClasspathSubstitutions` entries applied to this module's
   * compile classpaths.
   */
  @get:Input abstract val compileSubstitutions: ListProperty<String>

  /**
   * Java ABI of a mixed module: "javac" (full classes) or "stripped" (javac on body-stripped
   * copies).
   */
  @get:Input abstract val javaAbi: Property<String>

  /**
   * abi-gen's `unknownReturnValueStatus`: the `-Dkosabi.unknownReturnValueStatus` override when
   * set, else the build-wide default (`resolved` when no Kotlin compilation passes
   * `-Xreturn-value-checker`, `mustUse` when one does). An input, so flipping it re-runs the ABI
   * rather than leaving an up-to-date one that the check never saw. The task action still passes
   * nothing to jars whose abi-gen predates the option or the value.
   */
  @get:Input abstract val unknownReturnValueStatus: Property<String>

  /**
   * Whether [unknownReturnValueStatus] came from the override (else the default). An input: an
   * explicit value passes verbatim and fails loud on jars that reject it, while the default
   * degrades to passing nothing, so the same value means different args.
   */
  @get:Input abstract val unknownReturnValueStatusExplicit: Property<Boolean>

  /**
   * `-Dkosabi.abiValidationMode`: `off`, `warn`, or `error`; empty passes the option not at all.
   */
  @get:Input abstract val abiValidationMode: Property<String>

  /**
   * The recorded checker modules (one project path per line): the `whenReady` recording every copy
   * registers, read as plain strings. Unset for `header`, which runs no abi-gen and must not rerun
   * when checker flags elsewhere change the record, and when no location for the record is
   * writable. A missing file falls back to `mustUse` with a warning, never silently `resolved`:
   * `@InputFiles`, not `@InputFile`, which fails validation on a set path with no file behind it.
   */
  @get:InputFiles
  @get:Optional
  @get:PathSensitive(PathSensitivity.NONE)
  abstract val checkerModulesFile: RegularFileProperty

  /**
   * `kosabi.unreadableDeclarations`: pass abi-gen the top-level functions and properties of the
   * siblings this ABI stubs ([topLevels] minus the stand-ins), so it refuses a kept inline body
   * whose call one of them could shadow. Jars whose abi-gen lacks the option get nothing.
   */
  @get:Input abstract val unreadableDeclarations: Property<Boolean>

  /** Whether the build set `kosabi.unreadableDeclarations`: a jar lacking it then warns. */
  @get:Internal abstract val unreadableDeclarationsExplicit: Property<Boolean>

  /**
   * The paths under the [rootDir] whose existence decides which [TopLevels] list entries a stand-in
   * outside the root makes readable ([TopLevels.probes]): a file that appears or goes there reruns
   * the task. With [unreadableDeclarations] only.
   */
  @get:InputFiles
  @get:PathSensitive(PathSensitivity.ABSOLUTE)
  abstract val standInProbes: ConfigurableFileCollection

  /** The [TopLevels] lists of the siblings this ABI stubs; with [unreadableDeclarations] only. */
  @get:InputFiles
  @get:PathSensitive(PathSensitivity.NONE)
  abstract val topLevels: ConfigurableFileCollection

  /** The build's root directory, against which the [topLevels] lists name their sources. */
  @get:Internal abstract val rootDir: DirectoryProperty

  /** Flat mode: the siblings' sources stand in for their ABIs (Kosabi standInSources). */
  @get:Input abstract val standIns: Property<Boolean>

  /**
   * Wave 1: a tolerant draft ABI (Kosabi draft=true; a failing javac leaves the Java classes out).
   */
  @get:Input abstract val draft: Property<Boolean>

  /**
   * kotlinc-run options from `-D` flags, read in the plugin: a forked worker does not inherit the
   * daemon's system properties, so the work action must not read them itself. Inputs, so flipping
   * one re-runs the ABI instead of leaving an up-to-date one the flag never saw.
   */
  /** `-Dkosabi.headerModeType` (`header` mode only; kotlinc `-Xheader-mode-type`). */
  @get:Input abstract val headerModeType: Property<String>

  /** `-Dkosabi.draftOption`: pass abi-gen `draft=true` for draft ABIs. */
  @get:Input abstract val draftOption: Property<String>

  /** `-Dkosabi.inProcessStubsgen`: run stubgen inside the ABI compile (empty: the default). */
  @get:Input abstract val inProcessStubsgen: Property<String>

  /** `-Dkosabi.standInJvmDefault` (Kosabi `standInJvmDefault`). */
  @get:Input abstract val standInJvmDefault: Property<String>

  /** `-Dkosabi.standInJvmDefaultPaths` (Kosabi `standInJvmDefaultPaths`). */
  @get:Input abstract val standInJvmDefaultPaths: Property<String>

  /** `-Dkosabi.lazyStandIns` (Kosabi `lazyStandIns`). */
  @get:Input abstract val lazyStandIns: Property<String>

  /**
   * The `-Dkosabi.standInJvmDefaultPaths` file, when the flag names one: abi-gen reads its content,
   * so the content is an input, not just the path string.
   */
  @get:InputFile
  @get:Optional
  @get:PathSensitive(PathSensitivity.NONE)
  abstract val standInJvmDefaultPathsFile: RegularFileProperty

  /** A draft that fails publishes this (the module's previous level) instead. */
  @get:InputFile
  @get:Optional
  @get:PathSensitive(PathSensitivity.NONE)
  abstract val fallbackJar: RegularFileProperty

  /**
   * The `kosabi.abiClasspathSubstitutions` projects this ABI reads as it would without the
   * substitution, each with the reason.
   */
  @get:Internal abstract val substitutionFallbacks: ListProperty<String>

  /** The `<project path>=<jar>` substitutions this ABI reads. */
  @get:Internal abstract val substitutions: ListProperty<String>

  /**
   * A multiplatform compilation's `<fragment>:<absolute path>` Kotlin sources, as its compile
   * passes them in `-Xfragment-sources`; empty for a Kotlin JVM module.
   */
  @get:Input abstract val fragmentSources: ListProperty<String>

  /** The fragment of the Kotlin sources [fragmentSources] does not name (generated ones). */
  @get:Input abstract val defaultFragment: Property<String>

  /**
   * `kosabi.declarationCompilations`: the Kotlin sources of a compilation whose classes this ABI
   * compiles itself instead of reading them from the classpath. Empty for none.
   */
  @get:InputFiles
  @get:IgnoreEmptyDirectories
  @get:PathSensitive(PathSensitivity.RELATIVE)
  abstract val declarationSources: ConfigurableFileCollection

  /** The kotlinc arguments of that compilation's compile, as for [compilerArgs]. */
  @get:Input abstract val declarationArgs: ListProperty<String>

  @get:Classpath abstract val declarationClasspath: ConfigurableFileCollection

  /** As [jdkHome], for that compilation's compile. */
  @get:Internal abstract val declarationJdkHome: Property<String>

  @get:Input abstract val declarationJdkVersion: Property<String>

  /** "process" (default): reused worker JVMs. "classloader": inside the Gradle daemon. */
  @get:Internal abstract val isolation: Property<String>

  /** The `-Xmx` of the worker processes under `isolation` "process" or "worker". */
  @get:Internal abstract val workerHeap: Property<String>

  /** The compile servers of the pool under `isolation` "worker" ([KosabiCompileWorkers]). */
  @get:Internal abstract val workerSlots: Property<Int>

  @get:OutputFile abstract val abiJar: RegularFileProperty

  /**
   * The ABI unpacked: consumers compile against a directory, which no compile shares a jar lock on.
   */
  @get:OutputDirectory abstract val abiDir: DirectoryProperty

  @get:Internal abstract val workDir: DirectoryProperty

  @Inject protected abstract fun getWorkerExecutor(): WorkerExecutor

  internal companion object {
    const val UNREADABLE_DECLARATIONS = "unreadableDeclarations"
    const val UNREADABLE_PROBE_LINE = "<root> fun kosabiProbe 0-1 ctx=1\n"
    private val UNREADABLE_RULES = Regex("""\bkosabi-unreadable-v(\d+)\b""")

    /**
     * Whether an `unreadableDeclarations` option's value description names rules version 2 or
     * later: from version 2 abi-gen does not refuse a call resolved to the declaration it lists.
     */
    fun unreadableRulesCurrent(valueDescription: String?): Boolean =
        UNREADABLE_RULES.findAll(valueDescription ?: "").any {
          (it.groupValues[1].toIntOrNull() ?: Int.MAX_VALUE) >= 2
        }

    /**
     * Whether the task passes `unreadableDeclarations` to [jar], given the jar's [probe] answer
     * (null when [sampleError] kept the probe sample from being written). [explicit] when the build
     * set `kosabi.unreadableDeclarations`: a jar that cannot take the option then fails the task,
     * and one that predates `kosabi-unreadable-v2` takes it with a warning. [notice] gets each line
     * to log, and whether it warns.
     */
    fun unreadableUse(
        jar: File,
        explicit: Boolean,
        probe: KosabiReturnValueStatus.ProbeOutcome?,
        sampleError: IOException?,
        notice: (String, Boolean) -> Unit,
    ): Boolean {
      if (probe == null) {
        val text = "kosabi: cannot write the $UNREADABLE_DECLARATIONS probe sample ($sampleError)"
        if (explicit)
            throw GradleException("$text, which kosabi.unreadableDeclarations=true needs.")
        notice("$text: passing no option instead.", false)
        return false
      }
      if (!probe.supported) {
        if (explicit) {
          throw GradleException(
              "kosabi: ${jar.absolutePath} lacks abi-gen's $UNREADABLE_DECLARATIONS option (with " +
                  "shapes), which kosabi.unreadableDeclarations=true needs." +
                  (probe.error?.let { " Probe error: $it." } ?: ""),
          )
        }
        KosabiReturnValueNotices.lacksOptionWarning(jar, UNREADABLE_DECLARATIONS, probe.error)
            ?.let {
              notice(it, false)
            }
        return false
      }
      if (!unreadableRulesCurrent(probe.valueDescription)) {
        KosabiReturnValueNotices.predatesUnreadableRules(jar, explicit)?.let {
          notice(it, explicit)
        }
        return explicit
      }
      return true
    }

    /**
     * The probe file, written whole by a rename so a concurrent probe never reads half: shared
     * under [root]'s `.gradle/kosabi`, else in [fallback]. Throws when neither directory is
     * writable.
     */
    fun unreadableProbeSample(root: File, fallback: File): File =
        try {
          writeProbeSample(root.toPath().resolve(".gradle/kosabi"))
        } catch (e: IOException) {
          writeProbeSample(fallback.toPath())
        }

    private fun writeProbeSample(dir: Path): File {
      val file = dir.resolve("unreadable-declarations-probe.txt")
      if (Files.isRegularFile(file) && Files.readString(file) == UNREADABLE_PROBE_LINE) {
        return file.toFile()
      }
      Files.createDirectories(dir)
      val tmp = Files.createTempFile(dir, "unreadable-declarations-probe", ".tmp")
      try {
        Files.writeString(tmp, UNREADABLE_PROBE_LINE)
        Files.move(tmp, file, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE)
      } finally {
        Files.deleteIfExists(tmp)
      }
      return file.toFile()
    }
  }

  @TaskAction
  fun run() {
    // "daemon" (default): run in the Gradle daemon with a JVM-wide cached compiler classloader.
    // "process": the same, inside reused Gradle worker processes. "worker": in the daemon, with
    // each kotlinc run in a long-lived compile server.
    val queue: WorkQueue =
        if (isolation.get() == "process") processQueue() else getWorkerExecutor().noIsolation()
    for (f in substitutionFallbacks.get()) {
      logger.warn("kosabi: {} does not substitute {}", path, f)
    }
    // Explicit passes verbatim; the default passes only to jars whose abi-gen accepts it, so
    // older jars get no option (and one info line) instead of `unsupported plugin option`.
    // `header` runs no abi-gen: nothing to gate and nothing to announce.
    val header = mode.get() == "header"
    val explicit = unknownReturnValueStatusExplicit.get()
    val value = unknownReturnValueStatus.get()
    val passing =
        if (explicit || header) {
          value
        } else if (
            KosabiReturnValueStatus.supports(
                abiGenPlugin.get().asFile,
                compilerClasspath.files,
                value,
            )
        ) {
          value
        } else {
          KosabiReturnValueNotices.oldJarInfo(abiGenPlugin.get().asFile, value)?.let {
            logger.info(it)
          }
          ""
        }
    if (!explicit && !header) {
      val file = checkerModulesFile.orNull?.asFile
      val mods = file?.let { KosabiReturnValueStatus.readCheckerModules(it) }
      if (file == null) {
        KosabiReturnValueNotices.unrecordedCheckers()?.let { logger.warn(it) }
      } else if (mods == null) {
        KosabiReturnValueNotices.missingCheckerFile(file.absolutePath)?.let { logger.warn(it) }
      } else {
        KosabiReturnValueNotices.checkersWarning(mods)?.let { logger.warn(it) }
      }
    }
    var unreadable = unreadableDeclarations.get()
    if (unreadable) {
      // abi-gen reads the file in `processOption`: a jar that predates the shape fields rejects it.
      // One sample per build root, else per task: the probe memo answers a jar's tasks at once.
      var sampleError: IOException? = null
      val sample =
          try {
            unreadableProbeSample(rootDir.get().asFile, temporaryDir)
          } catch (e: IOException) {
            sampleError = e
            null
          }
      val probe = sample?.let {
        KosabiReturnValueStatus.accepts(
            abiGenPlugin.get().asFile,
            compilerClasspath.files,
            UNREADABLE_DECLARATIONS,
            it.absolutePath,
        )
      }
      unreadable =
          unreadableUse(
              abiGenPlugin.get().asFile,
              unreadableDeclarationsExplicit.get(),
              probe,
              sampleError,
          ) { text, warn ->
            if (warn) logger.warn(text) else logger.info(text)
          }
    }
    queue.submit(KosabiWorkAction::class.java) { p ->
      p.sources.from(sources)
      p.javaSources.from(javaSources)
      p.javacArgs.set(javacArgs)
      p.javaAbi.set(javaAbi)
      p.unknownReturnValueStatus.set(passing)
      p.abiValidationMode.set(abiValidationMode)
      p.unreadableDeclarations.set(unreadable)
      if (unreadable) p.topLevels.from(topLevels)
      p.rootDir.set(rootDir)
      p.standIns.set(standIns)
      p.draft.set(draft)
      p.headerModeType.set(headerModeType)
      p.draftOption.set(draftOption)
      p.inProcessStubsgen.set(inProcessStubsgen)
      p.standInJvmDefault.set(standInJvmDefault)
      p.standInJvmDefaultPaths.set(standInJvmDefaultPaths)
      p.lazyStandIns.set(lazyStandIns)
      if (standInJvmDefaultPathsFile.isPresent) {
        p.standInJvmDefaultPathsFile.set(standInJvmDefaultPathsFile)
      }
      if (fallbackJar.isPresent) p.fallbackJar.set(fallbackJar)
      p.classpath.from(classpath)
      p.stubsgenPlugin.set(stubsgenPlugin)
      p.abiGenPlugin.set(abiGenPlugin)
      p.compilerArgs.set(compilerArgs)
      p.jdkHome.set(jdkHome)
      p.jdkVersion.set(jdkVersion)
      p.mode.set(mode)
      p.completeClasspath.set(completeClasspath)
      p.compilerClasspath.from(compilerClasspath)
      p.depAliases.from(depAliases)
      p.depSkeletons.from(depSkeletons)
      p.standInSelection.set(standInSelection)
      p.skeletonStandIns.set(skeletonStandIns)
      p.substitutions.set(substitutions)
      p.compileSubstitutions.set(compileSubstitutions)
      p.fragmentSources.set(fragmentSources)
      p.defaultFragment.set(defaultFragment)
      if (standInList.isPresent) p.standInList.set(standInList)
      p.declarationSources.from(declarationSources)
      p.declarationArgs.set(declarationArgs)
      p.declarationClasspath.from(declarationClasspath)
      p.declarationJdkHome.set(declarationJdkHome)
      p.declarationJdkVersion.set(declarationJdkVersion)
      p.abiJar.set(abiJar)
      p.abiDir.set(abiDir)
      p.isolation.set(isolation)
      p.workerSlots.set(workerSlots)
      p.workerHeap.set(workerHeap)
      p.workDir.set(workDir)
    }
  }

  private fun processQueue(): WorkQueue {
    return getWorkerExecutor()
        // Worker processes are reused across tasks; each kotlinc run loads the plugin jars in a
        // fresh classloader, so in-daemon runs exhaust class space at high parallelism.
        .processIsolation { s ->
          s.forkOptions { f ->
            f.maxHeapSize = workerHeap.get()
            f.jvmArgs(
                "-XX:CompressedClassSpaceSize=1g",
                "-XX:+UseParallelGC",
                "-Dkotlin.environment.keepalive=true",
            )
          }
        }
  }
}

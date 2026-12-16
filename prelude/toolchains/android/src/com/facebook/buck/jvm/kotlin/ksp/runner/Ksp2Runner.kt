/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.kotlin.ksp.runner

import com.facebook.buck.jvm.kotlin.ksp.BuckKsp2Logger
import com.facebook.buck.jvm.kotlin.ksp.FilteringClassLoader
import com.facebook.buck.jvm.kotlin.ksp.Ksp2Step
import com.facebook.buck.jvm.kotlin.ksp.KspInertShortcut
import com.google.devtools.ksp.impl.KotlinSymbolProcessing
import com.google.devtools.ksp.processing.KSPJvmConfig
import com.google.devtools.ksp.processing.SymbolProcessorProvider
import java.io.File
import java.net.URLClassLoader
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardCopyOption
import java.time.LocalDateTime
import java.util.ServiceLoader
import java.util.zip.ZipEntry
import java.util.zip.ZipInputStream
import java.util.zip.ZipOutputStream
import kotlin.system.exitProcess

/**
 * Runs KSP2 as a standalone JVM process without loading `kotlinc`, matching `kotlincd`'s `Ksp2Step`
 * and `KspStepsBuilder` configuration. Writes generated Kotlin and Java sources to a deterministic
 * `.src.zip` (and, with `--generated_sources_dir`, also as plain files to that directory),
 * generated classes and resources to `--classes_and_resources_output`, and optional class-usage
 * access history to `--ksp_dep_file`.
 *
 * Supports `KspInertShortcut` (`META-INF/kotlincd/ksp-inert-shortcut`): in `skip` mode on Remote
 * Execution (or with `--executes_remotely`), answered shortcuts bypass `KotlinSymbolProcessing`.
 */
object Ksp2Runner {
  private val FILTERING_CLASS_LOADER = FilteringClassLoader(
      Ksp2Runner::class.java.classLoader,
      ClassLoader.getPlatformClassLoader(),
      "com.google.devtools.ksp.",
      "kotlin.",
      "ksp.",
  )

  private const val FINAL_ROUND_PLACEHOLDER = KspInertShortcut.FINAL_ROUND_PLACEHOLDER
  private const val FILE_ACCESS_HISTORY_REPORT_OPTION = "fileAccessHistoryReportFile"
  private const val GENERATING_ABI_OPTION = "com.facebook.buck.kotlin.generating_abi"
  private const val KSP_GENERATED_OUT_PATH_OPTION =
      "com.facebook.buck.kotlin.ksp_generated_out_path"
  private const val INSIDE_RE_WORKER_ENV = "INSIDE_RE_WORKER"
  private const val IDE_PROPAGATE_CONTEXT_PROPERTY = "ide.propagate.context"

  init {
    // KSP2's embedded IntelliJ platform propagates thread contexts unless this is false, and
    // that path requires kotlinx.coroutines.internal.intellij.IntellijCoroutines, which this
    // runtime does not bundle. Set it in static initialization before KSP2 reads it in Holder.
    disableIdeContextPropagation()
  }

  private fun disableIdeContextPropagation() {
    System.setProperty(IDE_PROPAGATE_CONTEXT_PROPERTY, "false")
  }

  private val PROCESSORS_USING_FINAL_ROUND_PLACEHOLDER = setOf(
      "KSP:com.facebook.annotationprocessors.inject.ksp.InjectorKspProcessorProvider",
      "KSP:com.facebook.metagen.processor.kspmetagen.MetagenKspProcessorProvider",
  )

  private val BOOLEAN_FLAGS = setOf(
      "is_source_only_abi",
      "no_jdk",
      "executes_remotely",
  )

  private val ZIP_TIME = LocalDateTime.of(1985, 2, 1, 0, 0)

  data class ParsedArgs(
      val values: Map<String, String>,
      val flags: Set<String>,
  ) {
    fun require(name: String): String = values[name] ?: error("missing --$name")

    fun optional(name: String): String? = values[name]

    fun hasFlag(name: String): Boolean = name in flags
  }

  @JvmStatic
  fun main(argv: Array<String>) {
    val workDir = Files.createTempDirectory("ksp2").toFile()
    val exitCode =
        try {
          execute(argv, workDir)
        } catch (e: Throwable) {
          e.printStackTrace()
          1
        } finally {
          workDir.deleteRecursively()
        }
    // KSP2's IntelliJ application leaves non-daemon pool threads running.
    exitProcess(exitCode)
  }

  /** Executes KSP2 with intermediate files in [workDir] and returns the process exit code. */
  fun execute(argv: Array<String>, workDir: File): Int {
    disableIdeContextPropagation()
    val parsed = parseArgs(argv)
    val moduleName = parsed.require("module_name")
    return Ksp2Step.onOwnThread("ksp2 $moduleName") { run(parsed, workDir) }
  }

  private fun run(args: ParsedArgs, workDir: File): Int {
    fun lines(name: String): List<String> =
        args.optional(name)?.let {
          File(it).readLines().map(String::trim).filter(String::isNotEmpty)
        } ?: emptyList()

    val isSourceOnlyAbi = args.hasFlag("is_source_only_abi")
    val executesRemotely =
        args.hasFlag("executes_remotely") || System.getenv(INSIDE_RE_WORKER_ENV) != null

    val projectBaseDir = File(".").absoluteFile.normalize()
    val kotlinOutput = File(workDir, "kotlin").apply { mkdirs() }
    val javaOutput = File(workDir, "java").apply { mkdirs() }
    val outputBaseDir = File(workDir, "base").apply { mkdirs() }
    val cachesDir = File(workDir, "caches").apply { mkdirs() }
    val generatedOutDir = File(workDir, "plugin_generated").apply { mkdirs() }
    val classesOutput =
        File(args.require("classes_and_resources_output")).absoluteFile.apply {
          mkdirs()
        }

    val sources = expandSources(
        lines("sources"),
        File(workDir, "expanded_sources"),
        ignoreKosabiStubs = isSourceOnlyAbi,
    )
    val classpath = lines("classpath").map { File(it).absoluteFile }
    val friends = lines("friends").map { File(it).absoluteFile }
    val (kspLibraries, kspFriends) = Ksp2Step.librariesAndFriends(classpath, friends)
    val processorClasspath = lines("processor_classpath").map { File(it).absoluteFile }
    val processorNames = lines("processor_names")

    val apOptions = linkedMapOf<String, String>()
    apOptions["cp"] = classpath.joinToString(File.pathSeparator).replace(',', '-')
    val kspDepFile = args.optional("ksp_dep_file")?.let { File(it).absoluteFile }
    if (kspDepFile != null) {
      kspDepFile.parentFile?.mkdirs()
      apOptions[FILE_ACCESS_HISTORY_REPORT_OPTION] = kspDepFile.path
    }
    if (isSourceOnlyAbi) {
      apOptions[GENERATING_ABI_OPTION] = "true"
    }
    for (param in lines("ap_options")) {
      val (key, value) = parseApOption(param)
      apOptions[key] = value
    }
    apOptions.putAll(Ksp2Step.kspOptions(lines("ksp_options")))
    apOptions[KSP_GENERATED_OUT_PATH_OPTION] = generatedOutDir.path

    val outputDirs = KspInertShortcut.OutputDirs(classesOutput, kotlinOutput, javaOutput)

    return URLClassLoader(
        processorClasspath.map { it.toURI().toURL() }.toTypedArray(),
        FILTERING_CLASS_LOADER,
    )
        .use { processorClassLoader ->
          @Suppress("UNCHECKED_CAST")
          val providers =
              ServiceLoader.load(
                      processorClassLoader.loadClass(SymbolProcessorProvider::class.java.name),
                      processorClassLoader,
                  )
                  .toList() as List<SymbolProcessorProvider>

          if (
              providers.isEmpty() &&
                  (processorNames.isNotEmpty() || processorClasspath.isNotEmpty())
          ) {
            System.err.println(
                "Ksp2Runner: requested KSP processors (names=$processorNames, " +
                    "classpath=${processorClasspath.size} entries) but ServiceLoader discovered " +
                    "0 SymbolProcessorProvider implementations",
            )
            return@use 1
          }

          val providerClassNames = providers.map { it::class.java.name }
          val shortcutResult = runShortcutOrKsp2(
              processorClassLoader = processorClassLoader,
              providers = providers,
              providerClassNames = providerClassNames,
              sources = sources,
              apOptions = apOptions,
              outputDirs = outputDirs,
              reportFile = kspDepFile,
              executesRemotely = executesRemotely,
              runKsp2 = {
                val resolvedJdkHome =
                    when {
                      args.hasFlag("no_jdk") -> null
                      args.optional("jdk_home") != null -> File(args.require("jdk_home"))
                      else -> File(System.getProperty("java.home"))
                    }
                val config =
                    KSPJvmConfig.Builder()
                        .apply {
                          this.projectBaseDir = projectBaseDir
                          classOutputDir = classesOutput
                          kotlinOutputDir = kotlinOutput
                          javaOutputDir = javaOutput
                          resourceOutputDir = classesOutput
                          this.outputBaseDir = outputBaseDir
                          processorOptions = apOptions
                          moduleName = args.require("module_name")
                          jvmTarget = args.optional("jvm_target") ?: "1.8"
                          sourceRoots = sources
                          javaSourceRoots = sources
                          languageVersion = args.require("language_version")
                          apiVersion = args.require("language_version")
                          libraries = kspLibraries
                          this.friends = kspFriends
                          jvmDefaultMode = args.optional("jvm_default_mode") ?: "disabled"
                          if (resolvedJdkHome != null) {
                            jdkHome = resolvedJdkHome
                          }
                          this.cachesDir = cachesDir
                        }
                        .build()
                val logger = BuckKsp2Logger(System.err)
                KotlinSymbolProcessing(config, providers, logger).execute()
              },
          )

          if (shortcutResult != KotlinSymbolProcessing.ExitCode.OK) {
            return@use 1
          }

          if (kspDepFile != null && !kspDepFile.exists()) {
            kspDepFile.writeText("", StandardCharsets.UTF_8)
          }

          val stripPlaceholder =
              processorNames.any { it in PROCESSORS_USING_FINAL_ROUND_PLACEHOLDER } ||
                  providerClassNames.any { "KSP:$it" in PROCESSORS_USING_FINAL_ROUND_PLACEHOLDER }
          if (stripPlaceholder) {
            File(javaOutput, FINAL_ROUND_PLACEHOLDER).delete()
            File(kotlinOutput, FINAL_ROUND_PLACEHOLDER).delete()
          }
          val generatedRoots = listOf(kotlinOutput, javaOutput)
          zipSources(generatedRoots, File(args.require("generated_sources_zip")))
          args.optional("generated_sources_dir")?.let { copySources(generatedRoots, File(it)) }
          0
        }
  }

  private fun runShortcutOrKsp2(
      processorClassLoader: ClassLoader,
      providers: List<SymbolProcessorProvider>,
      providerClassNames: List<String>,
      sources: List<File>,
      apOptions: Map<String, String>,
      outputDirs: KspInertShortcut.OutputDirs,
      reportFile: File?,
      executesRemotely: Boolean,
      runKsp2: () -> KotlinSymbolProcessing.ExitCode,
  ): KotlinSymbolProcessing.ExitCode {
    if (providers.isEmpty()) {
      return KotlinSymbolProcessing.ExitCode.OK
    }
    val lookup =
        KspInertShortcut.lookup(
            processorClassLoader,
            providerClassNames,
            sources,
            apOptions,
        )
    if (lookup is KspInertShortcut.Lookup.Failed) {
      System.err.println("KspInertShortcut lookup failed: ${lookup.error}")
    }
    val found = lookup as? KspInertShortcut.Lookup.Found
    val shortcut = found?.shortcut
    val answer = found?.answer
    val shortcutMode = found?.mode(executesRemotely)

    if (
        shortcut != null &&
            answer != null &&
            answer.declined == null &&
            shortcutMode == KspInertShortcut.Mode.SKIP
    ) {
      val written =
          KspInertShortcut.guarded(
              { error ->
                System.err.println("KspInertShortcut skip-error: $error")
                false
              },
          ) {
            shortcut.write(answer, outputDirs, reportFile)
            true
          }
      if (written) {
        return KotlinSymbolProcessing.ExitCode.OK
      }
    }

    var compare =
        shortcut != null &&
            answer != null &&
            answer.declined == null &&
            shortcutMode != KspInertShortcut.Mode.SKIP
    val reportBefore =
        if (!compare) {
          null
        } else {
          KspInertShortcut.guarded(
              {
                compare = false
                null
              },
          ) {
            reportFile?.takeIf { it.exists() }?.readText(StandardCharsets.UTF_8)
          }
        }

    val exitCode = runKsp2()
    if (
        !compare ||
            shortcut == null ||
            answer == null ||
            exitCode != KotlinSymbolProcessing.ExitCode.OK
    ) {
      return exitCode
    }
    val comparison =
        KspInertShortcut.guarded(
            { error ->
              System.err.println("KspInertShortcut compare-error: $error")
              null
            },
        ) {
          shortcut.compare(answer, outputDirs, reportFile, reportBefore)
        } ?: return exitCode
    if (comparison.mismatch != null) {
      val mismatchLine = "${KspInertShortcut.MISMATCH}|${comparison.mismatch}"
      System.err.println(mismatchLine)
      if (shortcutMode == KspInertShortcut.Mode.VERIFY) {
        return KotlinSymbolProcessing.ExitCode.PROCESSING_ERROR
      }
    }
    return exitCode
  }

  /** Splits an annotation processor option `key=value` at the first `=`: values may contain `=`. */
  fun parseApOption(param: String): Pair<String, String> {
    val separator = param.indexOf('=')
    require(separator > 0) { "AP option must be key=value: $param" }
    return param.substring(0, separator) to param.substring(separator + 1)
  }

  /**
   * Parses `--name value` pairs and boolean flags (`--is_source_only_abi`, `--no_jdk`,
   * `--executes_remotely`).
   */
  fun parseArgs(argv: Array<String>): ParsedArgs {
    val values = linkedMapOf<String, String>()
    val flags = linkedSetOf<String>()
    var i = 0
    while (i < argv.size) {
      val token = argv[i]
      require(token.startsWith("--")) { "unexpected argument $token" }
      val name = token.removePrefix("--")
      if (name in BOOLEAN_FLAGS) {
        flags.add(name)
        i += 1
      } else {
        require(i + 1 < argv.size) { "missing value for $token" }
        values[name] = argv[i + 1]
        i += 2
      }
    }
    return ParsedArgs(values, flags)
  }

  /**
   * Matches `Ksp2Step`'s ignored Android Kosabi stub filter (`kosabi_stub.android.*.kt`) for
   * source-only ABI.
   */
  fun isIgnoredKosabiStub(path: String): Boolean {
    val normalized = path.replace('\\', '/')
    val fileName = normalized.substringAfterLast('/')
    return fileName.startsWith("kosabi_stub.android.") && fileName.endsWith(".kt")
  }

  /** Source zips (`.src.zip`, `-sources.jar`) are extracted; KSP2 only reads plain files. */
  private fun expandSources(
      sources: List<String>,
      extractDir: File,
      ignoreKosabiStubs: Boolean,
  ): List<File> {
    val result = mutableListOf<File>()
    for (source in sources) {
      if (source.endsWith(".src.zip") || source.endsWith("-sources.jar")) {
        val dest = File(extractDir, result.size.toString())
        ZipInputStream(Files.newInputStream(Path.of(source))).use { zip ->
          generateSequence { zip.nextEntry }
              .filter {
                !it.isDirectory &&
                    (it.name.endsWith(".kt") || it.name.endsWith(".java")) &&
                    (!ignoreKosabiStubs || !isIgnoredKosabiStub(it.name))
              }
              .forEach { entry ->
                val out = File(dest, entry.name)
                out.parentFile.mkdirs()
                Files.copy(zip, out.toPath(), StandardCopyOption.REPLACE_EXISTING)
                result.add(out)
              }
        }
      } else {
        if (!ignoreKosabiStubs || !isIgnoredKosabiStub(source)) {
          result.add(File(source).absoluteFile)
        }
      }
    }
    return result
  }

  /** Generated files by path relative to their root; the first root that has a path wins. */
  private fun generatedEntries(roots: List<File>): Map<String, File> {
    val entries = sortedMapOf<String, File>()
    for (root in roots) {
      root
          .walkTopDown()
          .filter { it.isFile }
          .forEach {
            entries.putIfAbsent(it.relativeTo(root).invariantSeparatorsPath, it)
          }
    }
    return entries
  }

  /** Copies the entries [zipSources] would write into [output], as plain files. */
  private fun copySources(roots: List<File>, output: File) {
    output.mkdirs()
    for ((name, file) in generatedEntries(roots)) {
      val target = File(output, name)
      target.parentFile.mkdirs()
      Files.copy(file.toPath(), target.toPath(), StandardCopyOption.REPLACE_EXISTING)
    }
  }

  private fun zipSources(roots: List<File>, output: File) {
    val entries = generatedEntries(roots)
    output.parentFile?.mkdirs()
    ZipOutputStream(Files.newOutputStream(output.toPath())).use { zip ->
      for ((name, file) in entries) {
        zip.putNextEntry(ZipEntry(name).apply { timeLocal = ZIP_TIME })
        file.inputStream().use { it.copyTo(zip) }
        zip.closeEntry()
      }
    }
  }
}

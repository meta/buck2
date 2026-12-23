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

import java.io.File
import java.io.IOException
import java.nio.file.Files
import java.util.jar.Attributes
import java.util.jar.JarFile
import java.util.zip.ZipFile
import java.util.zip.ZipInputStream
import kotlin.system.exitProcess

/**
 * Runs native stubgen and standalone KSP2 in one `ksp2_abi` action. Stub classes are private to
 * this action. Its generated source ZIP, classes/resources and raw KSP class-usage report are
 * consumed by the separate Kosabi action. The report does not narrow this action's inputs.
 */
object SplitKsp2AbiRunner {
  private const val PROCESSOR_SERVICE =
      "META-INF/services/com.google.devtools.ksp.processing.SymbolProcessorProvider"
  private val KOTLIN_VERSION = Regex("""([0-9]+)\.([0-9]+)\.[0-9]+""")
  private val RESERVED_PROCESSOR_OPTIONS =
      setOf("cp", "fileAccessHistoryReportFile", "com.facebook.buck.kotlin.generating_abi")

  @JvmStatic
  fun main(argv: Array<String>) {
    val code =
        try {
          val work = Files.createTempDirectory("split-ksp2-abi").toFile()
          try {
            execute(argv, work)
          } finally {
            work.deleteRecursively()
          }
        } catch (failure: Throwable) {
          failure.printStackTrace(System.err)
          1
        }
    // KSP2 can leave non-daemon IntelliJ threads running, including after an Error.
    exitProcess(code)
  }

  fun execute(argv: Array<String>, work: File): Int {
    val invocation =
        try {
          validate(Ksp2Runner.parseArgs(argv))
        } catch (e: IllegalArgumentException) {
          return reject(e.message ?: "invalid arguments")
        } catch (e: IllegalStateException) {
          return reject(e.message ?: "missing arguments")
        } catch (e: IOException) {
          return reject(e.message ?: "cannot read inputs")
        }
    return try {
      run(invocation, work)
    } catch (e: InterruptedException) {
      Thread.currentThread().interrupt()
      reject("interrupted")
    }
  }

  private data class Invocation(
      val args: Ksp2Runner.ParsedArgs,
      val stubgen: File,
      val sources: List<String>,
      val classpath: List<String>,
  )

  private fun validate(args: Ksp2Runner.ParsedArgs): Invocation {
    val version = args.require("kotlinc_version")
    val parts = KOTLIN_VERSION.matchEntire(version)?.groupValues
    val major = parts?.get(1)?.toIntOrNull()
    val minor = parts?.get(2)?.toIntOrNull()
    require(major != null && minor != null && (major > 2 || major == 2 && minor >= 5)) {
      "split KSP2 ABI requires Kotlin 2.5.0 or newer, got $version"
    }
    require(args.require("language_version") == "2.5") {
      "split KSP2 ABI requires language version 2.5"
    }
    require(args.require("module_name").isNotBlank()) { "empty --module_name" }
    require(args.require("generated_sources_zip").endsWith(".src.zip")) {
      "--generated_sources_zip must end in .src.zip"
    }
    args.require("classes_and_resources_output")
    args.require("ksp_dep_file")
    val stubgen = File(args.require("stubgen_executable")).absoluteFile
    require(stubgen.isFile && stubgen.canExecute()) { "not an executable stub generator: $stubgen" }

    val sources = lines(args.require("sources")).sorted()
    require(sources.isNotEmpty()) { "empty --sources file" }
    for (source in sources) {
      require(!source.endsWith("-sources.jar")) {
        "split KSP2 ABI does not support -sources.jar inputs; use .src.zip: $source"
      }
      require(File(source).isFile && ',' !in source) { "invalid stubgen source path: $source" }
      if (source.endsWith(".no_stubgen.src.zip")) validateExemptArchive(File(source))
    }
    val classpath = args.optional("classpath")?.let(::lines).orEmpty()
    for (entry in classpath) {
      val path = File(entry)
      require((path.isFile || path.isDirectory) && File.pathSeparatorChar !in entry) {
        "invalid classpath entry: $entry"
      }
    }
    validateProcessors(
        lines(args.require("processor_names")),
        lines(args.require("processor_classpath")),
    )
    for (list in listOf("ap_options", "ksp_options")) {
      for (option in args.optional(list)?.let(::lines).orEmpty()) {
        require(Ksp2Runner.parseApOption(option).first !in RESERVED_PROCESSOR_OPTIONS) {
          "--$list cannot override an ABI runner option: ${option.substringBefore('=')}"
        }
      }
    }

    return Invocation(args, stubgen, sources, classpath)
  }

  private fun run(invocation: Invocation, work: File): Int {
    val (args, stubgen, sources, classpath) = invocation
    val stubs = File(work, "stub_classes").absoluteFile
    // An all-exempt input legitimately produces no stubs.
    Files.createDirectory(stubs.toPath())
    val argfile = File(work, "stubgen.args")
    val stubgenArgs = listOf(
        "--sources",
        sources.joinToString(","),
        "--classpath",
        classpath.joinToString(File.pathSeparator),
        "--classes-out",
        stubs.path,
    )
    argfile.writeText(stubgenArgs.joinToString("\n", postfix = "\n", transform = ::quoteArgfile))
    val builder = ProcessBuilder(stubgen.path, "@${argfile.absolutePath}").inheritIO()
    builder.environment().remove("ROKOKO_REPEAT")
    val process = builder.start()
    val exitCode =
        try {
          process.waitFor()
        } finally {
          if (process.isAlive) process.destroyForcibly()
        }
    if (exitCode != 0) {
      System.err.println("SplitKsp2AbiRunner: rokoko-stubgen-cli exited $exitCode")
      return exitCode
    }
    if (!stubs.isDirectory) throw IOException("stub generator did not produce $stubs")

    // Match the existing Tier 2 order: real classpath entries win over generated stubs.
    val combined = File(work, "ksp2_classpath.txt")
    combined.writeText((classpath + stubs.path).joinToString("\n", postfix = "\n"))
    val sourceManifest = File(work, "ksp2_sources.txt")
    sourceManifest.writeText(sources.joinToString("\n", postfix = "\n"))
    val forwarded =
        (args.values - setOf("stubgen_executable", "kotlinc_version")) +
            ("classpath" to combined.absolutePath) +
            ("sources" to sourceManifest.absolutePath)
    val forwardedArgs =
        forwarded.flatMap { (key, value) -> listOf("--$key", value) } +
            (args.flags + "is_source_only_abi").map { "--$it" }
    return Ksp2Runner.execute(forwardedArgs.toTypedArray(), work)
  }

  /** Stubgen does not open exempt archives; check the local records Ksp2Runner will extract. */
  private fun validateExemptArchive(file: File) {
    ZipFile(file).use { central ->
      val seen = mutableSetOf<String>()
      ZipInputStream(file.inputStream().buffered()).use { zip ->
        for (entry in generateSequence { zip.nextEntry }) {
          val name = entry.name.removeSuffix("/")
          require(
              '\\' !in name &&
                  ':' !in name &&
                  name.split('/').none { it.isEmpty() || it == "." || it == ".." } &&
                  central.getEntry(entry.name) != null &&
                  seen.add(entry.name),
          ) {
            "invalid entry in exempt source archive $file: ${entry.name}"
          }
        }
      }
      require(seen.size == central.size()) {
        "missing local entries in exempt source archive $file"
      }
    }
  }

  /** A processor JAR may bundle more providers than the toolchain selected for ABI generation. */
  private fun validateProcessors(names: List<String>, classpath: List<String>) {
    require(names.isNotEmpty() && names.all { it.startsWith("KSP:") && it.length > 4 }) {
      "--processor_names must name at least one ABI-affecting KSP provider"
    }
    val expected = names.map { it.removePrefix("KSP:") }.toSet()
    val found =
        classpath
            .flatMap { path ->
              JarFile(path).use { jar ->
                require(
                    jar.manifest?.mainAttributes?.getValue(Attributes.Name.CLASS_PATH) == null,
                ) {
                  "processor JAR must not add undeclared manifest classpath entries: $path"
                }
                jar.getJarEntry(PROCESSOR_SERVICE)
                    ?.let { service ->
                      jar.getInputStream(service).bufferedReader().useLines { lines ->
                        lines
                            .map { it.substringBefore('#').trim() }
                            .filter { it.isNotEmpty() }
                            .toList()
                      }
                    }
                    .orEmpty()
              }
            }
            .toSet()
    require(found == expected) {
      "KSP provider mismatch: missing=${(expected - found).sorted()}, undeclared=${(found - expected).sorted()}"
    }
  }

  private fun lines(path: String): List<String> =
      File(path).readLines().map(String::trim).filter(String::isNotEmpty)

  private fun quoteArgfile(arg: String): String =
      "\"${arg.replace("\\", "\\\\").replace("\"", "\\\"")}\""

  private fun reject(message: String): Int {
    System.err.println("SplitKsp2AbiRunner: $message")
    return 1
  }
}

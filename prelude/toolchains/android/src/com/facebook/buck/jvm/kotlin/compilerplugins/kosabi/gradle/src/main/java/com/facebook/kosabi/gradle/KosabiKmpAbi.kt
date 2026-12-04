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
import java.util.concurrent.ConcurrentHashMap
import org.gradle.api.GradleException
import org.gradle.api.Project
import org.gradle.api.file.Directory
import org.gradle.api.file.FileCollection
import org.gradle.api.provider.ListProperty
import org.gradle.api.provider.Property
import org.gradle.api.provider.ValueSource
import org.gradle.api.provider.ValueSourceParameters

/**
 * The guard for the opt-in multiplatform ABI features (mode `abidep` on a multiplatform module,
 * `kosabi.declarationCompilations`): they write correct ABIs only with an abi-gen jar that carries
 * the W4 fixes, and an older jar miscompiles silently. Such a jar marks itself with [TOKEN] in the
 * value description of its `outputDir` option; [require] fails the configuration when the jar does
 * not.
 */
internal object KosabiKmpAbi {
  const val TOKEN = "kosabi-kmp-abi-v1"

  private val MARKER = Regex("""\bkosabi-kmp-abi-v(\d+)\b""")

  private const val OUTPUT_DIR_OPTION = "outputDir"

  /** The marker version in an option's value description, or null without one. */
  internal fun version(description: String): Int? {
    return MARKER.find(description)?.groupValues?.get(1)?.toIntOrNull()
  }

  /**
   * Replaces the probe in unit tests, which have neither real Kosabi jars nor a repository for the
   * compiler: the jar to the [problem] answer.
   */
  @Volatile internal var probeForTests: ((File) -> String?)? = null

  /**
   * Fails the configuration of [project] when the abi-gen processor of [pluginJars] carries no
   * marker of version 1 or later. [feature] names the opt-in that needs it. The probe loads the
   * processor from the ABI task's compiler classpath, in its order ([compiler], then the plugin
   * jars), so it reads the processor class that the task's kotlinc loads. The answer comes from a
   * [ValueSource], which the configuration cache re-runs before it reuses an entry: an older jar
   * copied over the probed one misses the cache and fails here instead of building with the cached
   * configuration.
   */
  internal fun require(
      project: Project,
      feature: String,
      pluginJars: Directory,
      compiler: FileCollection,
  ) {
    val abiGenJar = pluginJars.file("k2-jvm-abi-gen.jar").asFile
    project.logger.info("kosabi: {}: probing {} for {}", project.path, abiGenJar, TOKEN)
    val test = probeForTests
    val problem =
        if (test != null) {
          test(abiGenJar)
        } else {
          project.providers
              .of(ProbeSource::class.java) { s ->
                s.parameters.abiGenJar.set(abiGenJar.absolutePath)
                s.parameters.classpath.set(
                    compiler.files.map { it.absolutePath } +
                        pluginJars.file("stubsgen_k2.jar").asFile.absolutePath +
                        abiGenJar.absolutePath,
                )
              }
              .get()
              .ifEmpty { null }
        }
    if (problem != null) {
      throw GradleException(
          "kosabi: ${project.path}: $feature needs Kosabi with the W4 fixes ($TOKEN): $problem",
      )
    }
  }

  /** The probe as a configuration input: "" when the jar carries the marker, else [problem]. */
  abstract class ProbeSource : ValueSource<String, ProbeSource.Params> {
    interface Params : ValueSourceParameters {
      val abiGenJar: Property<String>
      /** The ABI task's compiler classpath, in its order. */
      val classpath: ListProperty<String>
    }

    override fun obtain(): String {
      return problem(
          File(parameters.abiGenJar.get()),
          parameters.classpath.get().map { File(it) },
      ) ?: ""
    }
  }

  /** Deterministic answers, per jar stamp and classpath stamps in order: "" for a marked jar. */
  private val PROBE = ConcurrentHashMap<List<String>, String>()

  /**
   * Null when the processor that [classpath] loads declares `outputDir` with a marker of version 1
   * or later, else what is wrong: no marker, an older one, or the probe's failure (an unreadable
   * jar, a missing class or member). [abiGenJar] is appended to [classpath] when absent. Answers
   * from a loaded processor are memoized; failures are not, so a transient one does not outlive its
   * build.
   */
  internal fun problem(abiGenJar: File, classpath: List<File>): String? {
    val files = ArrayList(classpath)
    if (files.none { it.absolutePath == abiGenJar.absolutePath }) files.add(abiGenJar)
    val key = files.map { f -> "${f.absolutePath}:${f.length()}:${f.lastModified()}" }
    PROBE[key]?.let {
      return it.ifEmpty { null }
    }
    val (answer, deterministic) = probe(abiGenJar, files)
    if (deterministic) PROBE[key] = answer ?: ""
    return answer
  }

  /** The [problem] answer, and whether a loaded processor gave it. */
  private fun probe(abiGenJar: File, files: List<File>): Pair<String?, Boolean> {
    val description =
        try {
          if (!abiGenJar.isFile) return Pair("${abiGenJar.absolutePath} does not exist", false)
          val cl = CompilerLoaders.get(files)
          val procClass = Class.forName("com.facebook.K2JvmAbiCommandLineProcessor", true, cl)
          val proc = procClass.getDeclaredConstructor().newInstance()
          @Suppress("UNCHECKED_CAST")
          val options = procClass.getMethod("getPluginOptions").invoke(proc) as Collection<Any>
          val option =
              options.firstOrNull { o ->
                o.javaClass.getMethod("getOptionName").invoke(o) == OUTPUT_DIR_OPTION
              }
                  ?: return Pair(
                      "${abiGenJar.absolutePath} declares no '$OUTPUT_DIR_OPTION' option",
                      true,
                  )
          option.javaClass.getMethod("getValueDescription").invoke(option) as String
        } catch (e: Throwable) {
          if (e is VirtualMachineError) throw e
          val cause = (e as? java.lang.reflect.InvocationTargetException)?.cause ?: e
          val msg = (cause.message ?: "").replace('\n', ' ').replace('\r', ' ').trim().take(200)
          return Pair(
              "probing ${abiGenJar.absolutePath} failed: ${cause.javaClass.name}: $msg",
              false,
          )
        }
    val v = version(description)
    val answer =
        when {
          v == null -> "${abiGenJar.absolutePath} carries no marker"
          v < 1 -> "${abiGenJar.absolutePath} carries kosabi-kmp-abi-v$v"
          else -> null
        }
    return Pair(answer, true)
  }
}

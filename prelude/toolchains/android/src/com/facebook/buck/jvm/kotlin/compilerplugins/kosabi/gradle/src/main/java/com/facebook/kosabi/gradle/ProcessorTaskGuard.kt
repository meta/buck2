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

import org.gradle.api.Project
import org.gradle.api.Task
import org.gradle.api.artifacts.Configuration
import org.gradle.api.attributes.LibraryElements
import org.gradle.api.file.ConfigurableFileCollection
import org.jetbrains.kotlin.gradle.tasks.BaseKapt

/**
 * kapt and KSP run processors against the main compile classpath. A processor sees what a Kosabi
 * ABI leaves out (private members), and generates different code from it without an error, so their
 * main tasks read the siblings' real classes.
 */
internal object ProcessorTaskGuard {
  /** The kapt and KSP task names of a Kotlin JVM module's main compilation, with their reasons. */
  val mainTasks = tasks("kaptKotlin", "kspKotlin")

  /**
   * The kapt and KSP task names of [compilation] of the multiplatform JVM target [target], with
   * their reasons: `kaptKotlinJvm` and `kspKotlinJvm` for `main` of `jvm`.
   */
  fun multiplatformTasks(target: String, compilation: String): Map<String, String> {
    val t = target.replaceFirstChar { it.uppercaseChar() }
    val c = if (compilation == "main") "" else compilation.replaceFirstChar { it.uppercaseChar() }
    return tasks("kapt${c}Kotlin$t", "ksp${c}Kotlin$t")
  }

  private fun tasks(kapt: String, ksp: String) =
      mapOf(kapt to "it runs annotation processors", ksp to "it runs symbol processors")

  /**
   * Makes the kapt and KSP tasks named in [reasons] read [compileClasspath], which requests Kosabi
   * ABIs, as [stock] library elements, with one log line per task.
   */
  fun guard(
      project: Project,
      compileClasspath: Configuration,
      stock: LibraryElements,
      reasons: Map<String, String> = mainTasks,
      guardKsp: Boolean = true,
  ) {
    val activeReasons =
        if (guardKsp) {
          reasons
        } else {
          reasons.filterKeys { !it.startsWith("ksp") }
        }
    if (activeReasons.isEmpty()) return
    val logger = project.logger
    val real =
        compileClasspath.incoming
            .artifactView { v ->
              v.attributes { a -> a.attribute(LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE, stock) }
            }
            .files
    // kapt and KSP fill these classpaths in their own after-evaluate actions.
    project.afterEvaluate {
      project.tasks
          .matching { it.name in activeReasons }
          .configureEach { t ->
            val classpath = processorClasspath(t)
            if (classpath == null) {
              logger.warn("kosabi: {} may read ABIs: its processor classpath is unknown", t.path)
              return@configureEach
            }
            val abis = project.files(classpath.from.toList())
            classpath.setFrom(project.provider { real.plus(abis.minus(compileClasspath)) })
            logger.lifecycle(
                "kosabi: {} reads the real classes, not ABIs: {}",
                t.path,
                activeReasons.getValue(t.name),
            )
          }
    }
  }

  /** The classpath [t]'s processors resolve symbols against, or null for an unknown task. */
  private fun processorClasspath(t: Task): ConfigurableFileCollection? {
    if (t is BaseKapt) return t.classpath
    // KSP's KspAATask, which this plugin does not compile against.
    return try {
      val config = t.javaClass.getMethod("getKspConfig").invoke(t)
      config.javaClass.getMethod("getLibraries").invoke(config) as? ConfigurableFileCollection
    } catch (e: ReflectiveOperationException) {
      null
    }
  }
}

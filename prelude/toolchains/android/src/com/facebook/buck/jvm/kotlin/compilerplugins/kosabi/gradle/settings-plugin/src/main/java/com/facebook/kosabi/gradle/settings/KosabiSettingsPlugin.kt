/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle.settings

import java.io.IOException
import java.io.UncheckedIOException
import java.nio.file.Files
import org.gradle.StartParameter
import org.gradle.api.Plugin
import org.gradle.api.initialization.ProjectDescriptor
import org.gradle.api.initialization.Settings

/**
 * Requests the compiles of the largest Kotlin modules first.
 *
 * With Kosabi most compiles become ready together, once the few ABI jars they read exist, and
 * Gradle starts ready tasks in request order while every worker is busy. The largest compile is
 * then usually the end of the critical path, so it should not queue behind smaller ones.
 * `kosabi.firstCompiles` sets how many compiles go first (default 3; 0 turns it off).
 */
abstract class KosabiSettingsPlugin : Plugin<Settings> {
  companion object {
    private val COMPILING =
        setOf("compileKotlin", "classes", "jar", "assemble", "build", "check", "test")

    private fun collect(project: ProjectDescriptor, sizes: MutableMap<String, Long>) {
      val src = project.projectDir.toPath().resolve("src/main/kotlin")
      if (Files.isDirectory(src)) {
        try {
          Files.walk(src).use { files ->
            var bytes = 0L
            for (f in files.filter { it.toString().endsWith(".kt") }.toList()) {
              try {
                bytes += Files.size(f)
              } catch (e: IOException) {
                throw UncheckedIOException(e)
              }
            }
            if (bytes > 0) sizes[project.path] = bytes
          }
        } catch (e: IOException) {
          throw UncheckedIOException(e)
        }
      }
      for (child in project.children) collect(child, sizes)
    }
  }

  override fun apply(settings: Settings) {
    settings.gradle.settingsEvaluated { s ->
      val first = s.providers.gradleProperty("kosabi.firstCompiles").getOrElse("3").toInt()
      val start: StartParameter = s.startParameter
      val requested = start.taskNames
      val compiles = requested.any { t -> COMPILING.contains(t.substring(t.lastIndexOf(':') + 1)) }
      if (first <= 0 || !compiles) return@settingsEvaluated
      val sizes = HashMap<String, Long>()
      collect(s.rootProject, sizes)
      val tasks = ArrayList<String>()
      sizes.entries
          .sortedByDescending { e -> e.value }
          .take(first)
          .forEach { e -> tasks.add(e.key + ":compileKotlin") }
      tasks.addAll(requested)
      start.setTaskNames(tasks)
    }
  }
}

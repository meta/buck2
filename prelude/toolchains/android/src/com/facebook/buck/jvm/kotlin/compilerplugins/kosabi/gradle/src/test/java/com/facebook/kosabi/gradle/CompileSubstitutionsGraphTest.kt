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

import java.nio.file.Files
import java.nio.file.Path
import org.gradle.api.Project
import org.gradle.api.internal.project.ProjectInternal
import org.gradle.testfixtures.ProjectBuilder
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir

/**
 * A class-less shell project that re-exports a library: `kosabi.compileClasspathSubstitutions`
 * takes its jar, and what that jar waits for, off its consumers' compiles.
 */
class CompileSubstitutionsGraphTest {
  @TempDir lateinit var tmpDir: Path

  /** `:lib`, `:shell` (api `:lib`, no sources) and `:app` (implementation `:shell`, Kosabi). */
  internal fun shellBuild(properties: String, shellSource: Boolean = false): Map<String, Project> {
    Files.writeString(
        tmpDir.resolve("gradle.properties"),
        "kotlin.stdlib.default.dependency=false\nkosabi.consume=false\n$properties\n",
    )
    val root = ProjectBuilder.builder().withProjectDir(tmpDir.toFile()).build()
    val out = LinkedHashMap<String, Project>()
    for (name in listOf("lib", "shell", "app")) {
      val dir = tmpDir.resolve(name)
      if (name != "shell" || shellSource) {
        val src = dir.resolve("src/main/kotlin/$name")
        Files.createDirectories(src)
        Files.writeString(src.resolve("A.kt"), "package $name\nclass A\n")
      }
      Files.createDirectories(dir)
      out[name] =
          ProjectBuilder.builder()
              .withName(name)
              .withParent(root)
              .withProjectDir(dir.toFile())
              .build()
    }
    for (p in out.values) {
      p.pluginManager.apply("org.jetbrains.kotlin.jvm")
      if (p.name == "app") p.pluginManager.apply(KosabiPlugin::class.java)
    }
    out.getValue("shell").dependencies.add("api", out.getValue("lib"))
    out.getValue("app").dependencies.add("implementation", out.getValue("shell"))
    for (p in out.values) (p as ProjectInternal).evaluate()
    return out
  }

  private fun compileWaitsFor(app: Project, configuration: String): Set<String> =
      app.configurations
          .getByName(configuration)
          .buildDependencies
          .getDependencies(null)
          .map { it.path }
          .toSet()

  @Test
  fun withoutTheSubstitutionTheConsumersCompileWaitsForTheShellsJar() {
    val app = shellBuild("").getValue("app")
    assertTrue(compileWaitsFor(app, "compileClasspath").contains(":shell:jar"))
  }

  @Test
  fun theSubstitutionTakesTheShellsJarOffTheConsumersCompileClasspaths() {
    val app = shellBuild("kosabi.compileClasspathSubstitutions=:shell=:lib").getValue("app")
    for (c in listOf("compileClasspath", "testCompileClasspath")) {
      val waits = compileWaitsFor(app, c)
      assertFalse(waits.contains(":shell:jar"), "$c: $waits")
      assertTrue(waits.contains(":lib:jar"), "$c: $waits")
    }
    // Runtime and packaging keep the shell.
    assertTrue(compileWaitsFor(app, "runtimeClasspath").contains(":shell:jar"))
  }
}

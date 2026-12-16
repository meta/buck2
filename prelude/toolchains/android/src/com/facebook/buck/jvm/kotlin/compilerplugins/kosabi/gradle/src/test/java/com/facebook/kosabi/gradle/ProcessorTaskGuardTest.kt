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
import org.gradle.api.Task
import org.gradle.api.internal.project.ProjectInternal
import org.gradle.testfixtures.ProjectBuilder
import org.jetbrains.kotlin.gradle.tasks.BaseKapt
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir

/** kapt's main task reads the siblings' real classes; the Kotlin compile keeps reading ABIs. */
class ProcessorTaskGuardTest {
  @TempDir lateinit var tmpDir: Path

  /** `:lib` and `:app` (implementation `:lib`, kapt), Kotlin JVM modules with Kosabi. */
  private fun app(properties: String = ""): Project {
    Files.writeString(
        tmpDir.resolve("gradle.properties"),
        "kotlin.stdlib.default.dependency=false\n$properties\n",
    )
    val root = ProjectBuilder.builder().withProjectDir(tmpDir.toFile()).build()
    val projects = LinkedHashMap<String, Project>()
    for (name in listOf("lib", "app")) {
      val dir = tmpDir.resolve(name)
      val src = dir.resolve("src/main/kotlin/$name")
      Files.createDirectories(src)
      Files.writeString(src.resolve("A.kt"), "package $name\nopen class A\n")
      val p =
          ProjectBuilder.builder()
              .withName(name)
              .withParent(root)
              .withProjectDir(dir.toFile())
              .build()
      p.pluginManager.apply("org.jetbrains.kotlin.jvm")
      p.pluginManager.apply(KosabiPlugin::class.java)
      projects[name] = p
    }
    val app = projects.getValue("app")
    app.pluginManager.apply("org.jetbrains.kotlin.kapt")
    app.dependencies.add("implementation", projects.getValue("lib"))
    for (p in projects.values) (p as ProjectInternal).evaluate()
    return app
  }

  private fun waitsFor(t: Task, files: org.gradle.api.file.FileCollection): Set<String> =
      files.buildDependencies.getDependencies(t).map { it.path }.toSet()

  @Test
  fun kaptReadsTheRealClasses() {
    val app = app()
    val kapt = app.tasks.getByName("kaptKotlin") as BaseKapt
    assertTrue(waitsFor(kapt, kapt.classpath).contains(":lib:jar"))
    val files = kapt.classpath.files.map { it.path }
    assertTrue(files.any { it.endsWith("lib/build/libs/lib.jar") }, "$files")
    assertFalse(files.any { it.contains("/kosabi/") }, "$files")
    val compile = app.tasks.getByName("compileKotlin")
    val waits = compile.taskDependencies.getDependencies(compile).map { it.path }
    assertTrue(waits.contains(":lib:kosabiAbi"), "$waits")
    assertFalse(waits.contains(":lib:jar"), "$waits")
  }

  @Test
  fun withoutConsumingAbisKaptIsUnchanged() {
    val kapt = app("kosabi.consume=false").tasks.getByName("kaptKotlin") as BaseKapt
    val files = kapt.classpath.files.map { it.path }
    assertTrue(files.any { it.endsWith("lib/build/libs/lib.jar") }, "$files")
  }

  @Test
  fun kspUseAbiSkipsKspGuardWhileKeepingKaptGuarded() {
    val app = app("kosabi.kspUseAbi=true")
    val kapt = app.tasks.getByName("kaptKotlin") as BaseKapt
    assertTrue(waitsFor(kapt, kapt.classpath).contains(":lib:jar"))
    val kspReasons = ProcessorTaskGuard.mainTasks.filterKeys { !it.startsWith("ksp") }
    assertTrue("kaptKotlin" in kspReasons)
    assertFalse("kspKotlin" in kspReasons)
  }
}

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
import org.gradle.api.file.FileCollection
import org.gradle.api.internal.project.ProjectInternal
import org.gradle.api.tasks.compile.JavaCompile
import org.gradle.testfixtures.ProjectBuilder
import org.jetbrains.kotlin.gradle.tasks.BaseKapt
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir

/**
 * A listed multiplatform module's JVM target compiles Kotlin against sibling ABIs, while its kapt
 * task and its Java compile read the siblings' real classes.
 */
class MultiplatformGuardTest {
  @TempDir lateinit var tmpDir: Path
  private var builds = 0

  /**
   * `:lib` (Kotlin JVM) and `:app` (multiplatform, JVM target, listed `flat`, implementation
   * `:lib`, Java sources); [kapt] applies kapt to `:app`. Returns `:app`.
   */
  private fun app(
      kapt: Boolean = false,
      properties: String = "",
  ): Project {
    val rootDir = Files.createDirectories(tmpDir.resolve("build${builds++}"))
    Files.writeString(
        rootDir.resolve("gradle.properties"),
        "kotlin.stdlib.default.dependency=false\n$properties\n",
    )
    Files.writeString(rootDir.resolve("kosabi-modes.properties"), "app=flat\n")
    val root = ProjectBuilder.builder().withProjectDir(rootDir.toFile()).build()
    val libDir = rootDir.resolve("lib")
    Files.createDirectories(libDir.resolve("src/main/kotlin/lib"))
    Files.writeString(libDir.resolve("src/main/kotlin/lib/A.kt"), "package lib\nopen class A\n")
    val lib =
        ProjectBuilder.builder()
            .withName("lib")
            .withParent(root)
            .withProjectDir(libDir.toFile())
            .build()
    lib.pluginManager.apply("org.jetbrains.kotlin.jvm")
    lib.pluginManager.apply(KosabiPlugin::class.java)
    val appDir = rootDir.resolve("app")
    Files.createDirectories(appDir.resolve("src/jvmMain/kotlin/app"))
    Files.writeString(appDir.resolve("src/jvmMain/kotlin/app/B.kt"), "package app\nclass B\n")
    val java = Files.createDirectories(appDir.resolve("src/jvmMain/java/app"))
    Files.writeString(java.resolve("J.java"), "package app;\npublic class J {}\n")
    val app =
        ProjectBuilder.builder()
            .withName("app")
            .withParent(root)
            .withProjectDir(appDir.toFile())
            .build()
    app.pluginManager.apply("org.jetbrains.kotlin.multiplatform")
    if (kapt) app.pluginManager.apply("org.jetbrains.kotlin.kapt")
    app.extensions
        .getByType(org.jetbrains.kotlin.gradle.dsl.KotlinMultiplatformExtension::class.java)
        .jvm()
    app.pluginManager.apply(KosabiPlugin::class.java)
    app.dependencies.add("jvmMainImplementation", lib)
    (lib as ProjectInternal).evaluate()
    (app as ProjectInternal).evaluate()
    return app
  }

  private fun waitsFor(t: Task, files: FileCollection): Set<String> =
      files.buildDependencies.getDependencies(t).map { it.path }.toSet()

  private fun javaCompile(app: Project, configure: (JavaCompile) -> Unit = {}): JavaCompile {
    val t = app.tasks.withType(JavaCompile::class.java).getByName("compileJvmMainJava")
    configure(t)
    return t
  }

  private fun assertReadsClasses(t: Task, classpath: FileCollection) {
    assertTrue(waitsFor(t, classpath).contains(":lib:jar"), "${waitsFor(t, classpath)}")
    val files = classpath.files.map { it.path }
    assertTrue(files.any { it.endsWith("lib/build/libs/lib.jar") }, "$files")
    assertFalse(files.any { it.contains("/kosabi/") }, "$files")
  }

  @Test
  fun theJavaCompileReadsTheRealClasses() {
    // KGP builds the target's Java classpath from the real classes, whatever javac runs.
    val plain =
        javaCompile(app()) {
          it.options.annotationProcessorPath = it.project.files()
          it.options.compilerArgs.add("-proc:none")
        }
    assertReadsClasses(plain, plain.classpath)
    val processors =
        javaCompile(app()) {
          it.options.annotationProcessorPath = it.project.files("p.jar")
        }
    assertReadsClasses(processors, processors.classpath)
  }

  @Test
  fun kaptReadsTheRealClasses() {
    val app = app(kapt = true)
    val kapt = app.tasks.getByName("kaptKotlinJvm") as BaseKapt
    assertReadsClasses(kapt, kapt.classpath)
    val compile = app.tasks.getByName("compileKotlinJvm")
    val waits = compile.taskDependencies.getDependencies(compile).map { it.path }
    assertTrue(waits.contains(":lib:kosabiAbi"), "$waits")
    assertFalse(waits.contains(":lib:jar"), "$waits")
  }

  @Test
  fun withoutConsumingAbisKaptIsUnchanged() {
    val kapt =
        app(kapt = true, properties = "kosabi.consume=false").tasks.getByName("kaptKotlinJvm")
            as BaseKapt
    assertTrue(kapt.classpath.files.any { it.path.endsWith("lib/build/libs/lib.jar") })
  }

  @Test
  fun theProcessorTaskNamesFollowTheTargetAndTheCompilation() {
    assertEquals(
        setOf("kaptKotlinJvm", "kspKotlinJvm"),
        ProcessorTaskGuard.multiplatformTasks("jvm", "main").keys,
    )
    assertEquals(
        setOf("kaptExtraKotlinDesktop", "kspExtraKotlinDesktop"),
        ProcessorTaskGuard.multiplatformTasks("desktop", "extra").keys,
    )
  }
}

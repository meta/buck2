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
import org.gradle.api.tasks.compile.JavaCompile
import org.gradle.testfixtures.ProjectBuilder
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir

/**
 * A Kotlin JVM module's `compileJava` reads sibling ABIs, unless it runs annotation processors or
 * compiles a module: then it reads the siblings' real classes.
 */
class JavaCompileGuardTest {
  @TempDir lateinit var tmpDir: Path
  private var builds = 0

  /**
   * `:lib` and `:app` (implementation `:lib`, Java sources), Kotlin JVM modules with Kosabi;
   * [configure] runs on `:app`'s `compileJava`, which this returns.
   */
  private fun javaCompile(
      properties: String = "",
      moduleInfo: Boolean = false,
      configure: (JavaCompile) -> Unit = {},
  ): JavaCompile {
    val rootDir = Files.createDirectories(tmpDir.resolve("build${builds++}"))
    Files.writeString(
        rootDir.resolve("gradle.properties"),
        "kotlin.stdlib.default.dependency=false\n$properties\n",
    )
    val root = ProjectBuilder.builder().withProjectDir(rootDir.toFile()).build()
    val projects = LinkedHashMap<String, Project>()
    for (name in listOf("lib", "app")) {
      val dir = rootDir.resolve(name)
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
    val java = rootDir.resolve("app/src/main/java/app")
    Files.createDirectories(java)
    Files.writeString(java.resolve("J.java"), "package app;\npublic class J extends A {}\n")
    if (moduleInfo) {
      Files.writeString(java.parent.resolve("module-info.java"), "module app {}\n")
    }
    app.dependencies.add("implementation", projects.getValue("lib"))
    for (p in projects.values) (p as ProjectInternal).evaluate()
    val t = app.tasks.getByName("compileJava") as JavaCompile
    configure(t)
    return t
  }

  private fun waitsFor(t: JavaCompile): Set<String> =
      t.classpath.buildDependencies.getDependencies(t).map { it.path }.toSet()

  private fun assertReadsAbi(t: JavaCompile) {
    val waits = waitsFor(t)
    assertTrue(waits.contains(":lib:kosabiAbi"), "$waits")
    assertFalse(waits.contains(":lib:jar"), "$waits")
    val files = t.classpath.files.map { it.path }
    assertTrue(files.any { it.endsWith("lib/build/kosabi/abi-classes") }, "$files")
  }

  private fun assertReadsClasses(t: JavaCompile) {
    val waits = waitsFor(t)
    assertTrue(waits.contains(":lib:jar"), "$waits")
    assertTrue(waits.contains(":app:compileKotlin"), "$waits")
    val files = t.classpath.files.map { it.path }
    assertTrue(files.any { it.endsWith("lib/build/libs/lib.jar") }, "$files")
    assertFalse(files.any { it.contains("/kosabi/") }, "$files")
    assertTrue(files.last().endsWith("app/build/classes/kotlin/main"), "$files")
  }

  @Test
  fun aJavaCompileWithoutProcessorsReadsTheAbi() {
    assertReadsAbi(javaCompile())
    assertReadsAbi(javaCompile { it.options.compilerArgs.add("-proc:none") })
    // javac runs no processors under -proc:none, whatever is on the processor path.
    assertReadsAbi(
        javaCompile {
          it.options.annotationProcessorPath = it.project.files("processor.jar")
          it.options.compilerArgs.addAll(listOf("-proc:full", "-proc:none"))
        },
    )
  }

  @Test
  fun aJavaCompileWithAnnotationProcessorsReadsTheRealClasses() {
    assertReadsClasses(
        javaCompile { it.options.annotationProcessorPath = it.project.files("processor.jar") },
    )
    assertReadsClasses(javaCompile { it.options.annotationProcessorPath = null })
    for (args in
        listOf(
            listOf("-proc:full"),
            listOf("-processorpath", "processor.jar"),
            listOf("--processor-path", "processor.jar"),
            listOf("--processor-path=processor.jar"),
            listOf("--processor-module-path", "processors"),
        )) {
      assertReadsClasses(javaCompile { it.options.compilerArgs.addAll(args) })
    }
    assertReadsClasses(
        javaCompile { it.options.compilerArgumentProviders.add { listOf("-proc:only") } },
    )
  }

  @Test
  fun aModuleCompileReadsTheRealClasses() {
    assertReadsClasses(javaCompile(moduleInfo = true))
    for (args in
        listOf(
            listOf("--module-path", "m.jar"),
            listOf("--module-path=m.jar"),
            listOf("-p", "m.jar"),
            listOf("--module-source-path", "src"),
        )) {
      assertReadsClasses(javaCompile { it.options.compilerArgs.addAll(args) })
    }
  }

  @Test
  fun theGuardKeepsWhatTheBuildAddsToTheClasspathInStockOrder() {
    val extra = { t: JavaCompile -> t.classpath += t.project.files("extra.jar") }
    val stock =
        javaCompile("kosabi.enabled=false") {
              extra(it)
              it.options.annotationProcessorPath = it.project.files("processor.jar")
            }
            .classpath
            .files
            .map { it.name }
    val guarded = javaCompile {
      extra(it)
      it.options.annotationProcessorPath = it.project.files("processor.jar")
    }
        .classpath
        .files
        .map { it.name }
    assertEquals(stock, guarded)
  }

  @Test
  fun withoutConsumingAbisTheGuardChangesNothing() {
    val t =
        javaCompile("kosabi.consume=false") {
          it.options.annotationProcessorPath = it.project.files("processor.jar")
        }
    assertTrue(waitsFor(t).contains(":lib:jar"))
  }
}

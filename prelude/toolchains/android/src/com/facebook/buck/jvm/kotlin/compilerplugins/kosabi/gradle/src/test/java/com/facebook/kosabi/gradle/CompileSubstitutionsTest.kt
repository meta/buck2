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
import org.gradle.api.GradleException
import org.gradle.api.Project
import org.gradle.api.internal.project.ProjectInternal
import org.gradle.testfixtures.ProjectBuilder
import org.jetbrains.kotlin.gradle.dsl.KotlinMultiplatformExtension
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.assertThrows
import org.junit.jupiter.api.io.TempDir

class CompileSubstitutionsTest {
  @TempDir lateinit var tmpDir: Path

  private fun root(vararg names: String): Project {
    val root = ProjectBuilder.builder().withProjectDir(tmpDir.toFile()).build()
    for (n in names) ProjectBuilder.builder().withName(n).withParent(root).build()
    return root
  }

  private fun graph(properties: String = "", shellSource: Boolean = false) =
      CompileSubstitutionsGraphTest()
          .also { it.tmpDir = tmpDir }
          .shellBuild(properties, shellSource)

  private fun fails(root: Project, spec: String): String =
      assertThrows<GradleException> { KosabiPlugin.compileSubstitutions(root, spec) }.message!!

  @Test
  fun entriesMapEachShellToItsProject() {
    val root = root("a", "b", "s")
    assertEquals(
        mapOf(":a" to ":s", ":b" to ":s"),
        KosabiPlugin.compileSubstitutions(root, " :a=:s, :b=:s ,"),
    )
    assertEquals(emptyMap<String, String>(), KosabiPlugin.compileSubstitutions(root, null))
    assertEquals(emptyMap<String, String>(), KosabiPlugin.compileSubstitutions(root, " "))
  }

  @Test
  fun malformedEntriesFail() {
    val root = root("a", "s")
    for (spec in listOf(":a", ":a=", "=:s", ":a=:s=:s")) {
      assertTrue(fails(root, spec).contains("<project path>=<project path>"), spec)
    }
  }

  @Test
  fun bothProjectsMustExist() {
    val root = root("a", "s")
    assertTrue(fails(root, ":nope=:s").contains("':nope' is no project"))
    assertTrue(fails(root, ":a=:nope").contains("':nope' is no project"))
    assertTrue(fails(root, "a=:s").contains("that project's path is ':a'"))
  }

  @Test
  fun aShellNamedTwiceReplacedByItselfOrReplacingAShellFails() {
    val root = root("a", "b", "s")
    assertTrue(fails(root, ":a=:s,:a=:b").contains("names ':a' twice"))
    assertTrue(fails(root, ":a=:a").contains("replaces itself"))
    assertTrue(fails(root, ":a=:b,:b=:s").contains("itself replaced"))
  }

  @Test
  fun onlyCompileClasspathsAreSubstituted() {
    for (n in listOf("compileClasspath", "testCompileClasspath", "jvmMainJdk7CompileClasspath")) {
      assertTrue(KosabiPlugin.isCompileClasspath(n), n)
    }
    for (n in listOf("runtimeClasspath", "apiElements", "kotlinCompilerPluginClasspathMain")) {
      assertFalse(KosabiPlugin.isCompileClasspath(n), n)
    }
  }

  @Test
  fun theShellsAndTheirProjectsKeepTheirOwnClasspaths() {
    val p = graph("kosabi.compileClasspathSubstitutions=:shell=:lib")
    assertEquals(
        mapOf(":shell" to ":lib"),
        KosabiPlugin.appliedCompileSubstitutions(p.getValue("app")),
    )
    assertEquals(
        emptyMap<String, String>(),
        KosabiPlugin.appliedCompileSubstitutions(p.getValue("shell")),
    )
    assertEquals(
        emptyMap<String, String>(),
        KosabiPlugin.appliedCompileSubstitutions(p.getValue("lib")),
    )
  }

  @Test
  fun theSubstitutionIsAnAbiTaskInput() {
    val with = graph("kosabi.compileClasspathSubstitutions=:shell=:lib").getValue("app")
    val abi = with.tasks.getByName("kosabiAbi") as KosabiAbiTask
    assertEquals(listOf(":shell=:lib"), abi.compileSubstitutions.get())
  }

  @Test
  fun aClassLessShellPassesTheCheck() {
    val p = graph("kosabi.compileClasspathSubstitutions=:shell=:lib")
    KosabiPlugin.checkShell(p.getValue("app").rootProject, ":shell", mapOf(":shell" to ":lib"))
  }

  @Test
  fun aShellWithSourcesFailsTheCheck() {
    val p = graph("kosabi.compileClasspathSubstitutions=:shell=:lib", shellSource = true)
    val e =
        assertThrows<GradleException> {
          KosabiPlugin.checkShell(
              p.getValue("app").rootProject,
              ":shell",
              mapOf(":shell" to ":lib"),
          )
        }
    assertTrue(e.message!!.contains("has main sources"), e.message)
    assertTrue(e.message!!.contains("A.kt"), e.message)
  }

  @Test
  fun aShellWithAnotherApiDependencyFailsTheCheck() {
    val p = graph("kosabi.compileClasspathSubstitutions=:shell=:lib")
    p.getValue("shell").dependencies.add("api", "com.example:extra:1.0")
    val e =
        assertThrows<GradleException> {
          KosabiPlugin.checkShell(
              p.getValue("app").rootProject,
              ":shell",
              mapOf(":shell" to ":lib"),
          )
        }
    assertTrue(e.message!!.contains("com.example:extra[version=1.0]"), e.message)
  }

  @Test
  fun aShellMayShareAnApiDependencyWithItsProject() {
    val p = graph("kosabi.compileClasspathSubstitutions=:shell=:lib")
    p.getValue("shell").dependencies.add("api", "com.example:extra:1.0")
    p.getValue("lib").dependencies.add("api", "com.example:extra:1.0")
    KosabiPlugin.checkShell(p.getValue("app").rootProject, ":shell", mapOf(":shell" to ":lib"))
    p.getValue("shell").dependencies.add("api", "com.example:extra:2.0")
    assertThrows<GradleException> {
      KosabiPlugin.checkShell(p.getValue("app").rootProject, ":shell", mapOf(":shell" to ":lib"))
    }
  }

  @Test
  fun onlyTheJvmApiOfAMultiplatformProjectCoversAShellsApiDependency() {
    Files.writeString(
        tmpDir.resolve("gradle.properties"),
        "kotlin.stdlib.default.dependency=false\n",
    )
    val root = ProjectBuilder.builder().withProjectDir(tmpDir.toFile()).build()
    val lib = ProjectBuilder.builder().withName("lib").withParent(root).build()
    val shell = ProjectBuilder.builder().withName("shell").withParent(root).build()
    lib.pluginManager.apply("org.jetbrains.kotlin.multiplatform")
    val kotlin = lib.extensions.getByType(KotlinMultiplatformExtension::class.java)
    kotlin.jvm()
    kotlin.js { nodejs() }
    shell.pluginManager.apply("org.jetbrains.kotlin.jvm")
    shell.dependencies.add("api", lib)
    shell.dependencies.add("api", "com.example:extra:1.0")
    (lib as ProjectInternal).evaluate()
    (shell as ProjectInternal).evaluate()
    val subs = mapOf(":shell" to ":lib")
    lib.dependencies.add("jsMainApi", "com.example:extra:1.0")
    assertThrows<GradleException> { KosabiPlugin.checkShell(root, ":shell", subs) }
    lib.dependencies.add("jvmMainApi", "com.example:extra:1.0")
    KosabiPlugin.checkShell(root, ":shell", subs)
  }

  private val shellToLib = mapOf(":shell" to ":lib")

  private fun shellFails(p: Map<String, Project>, subs: Map<String, String> = shellToLib): String =
      assertThrows<GradleException> {
            KosabiPlugin.checkShell(p.getValue("app").rootProject, subs.keys.first(), subs)
          }
          .message!!

  @Test
  fun aShellWithResourcesFailsTheCheck() {
    val p = graph()
    val res = p.getValue("shell").projectDir.resolve("src/main/resources/META-INF/services")
    res.mkdirs()
    res.resolve("x.Y").writeText("x.Z\n")
    assertTrue(shellFails(p).contains("x.Y"))
  }

  @Test
  fun aShellMayReExportAnotherShellOfTheSameProject() {
    val p = graph()
    // :app becomes a second shell: no sources, api :shell, which :lib also replaces.
    val app = p.getValue("app")
    app.projectDir.resolve("src/main/kotlin/app/A.kt").delete()
    app.dependencies.add("api", p.getValue("shell"))
    KosabiPlugin.checkShell(app.rootProject, ":app", mapOf(":app" to ":lib", ":shell" to ":lib"))
    assertTrue(shellFails(p, mapOf(":app" to ":lib")).contains("api dependency :shell"))
  }

  @Test
  fun aPlatformOrCapabilityDependencyOnTheProjectFailsTheCheck() {
    val p = graph()
    val shell = p.getValue("shell")
    shell.dependencies.add("api", shell.dependencies.platform(p.getValue("lib")))
    assertTrue(shellFails(p).contains("api dependency :lib["), shellFails(p))
  }

  @Test
  fun aShellsDependencyConstraintFailsTheCheck() {
    val p = graph()
    p.getValue("shell").dependencies.constraints.add("api", "com.example:extra:1.0")
    assertTrue(shellFails(p).contains("dependency constraint com.example:extra:1.0"))
  }

  @Test
  fun aShellWithoutTheJavaPluginFailsTheCheck() {
    val root = root("lib", "shell")
    (root.project(":shell") as ProjectInternal).evaluate()
    val e = assertThrows<GradleException> { KosabiPlugin.checkShell(root, ":shell", shellToLib) }
    assertTrue(e.message!!.contains("has no apiElements"), e.message)
  }

  @Test
  fun anUnconfiguredShellFailsTheCheck() {
    val root = root("lib", "shell")
    val e = assertThrows<GradleException> { KosabiPlugin.checkShell(root, ":shell", shellToLib) }
    assertTrue(e.message!!.contains("was not configured"), e.message)
  }

  @Test
  fun aMultiplatformShellFailsTheCheck() {
    val root = root("lib", "shell")
    val shell = root.project(":shell")
    shell.pluginManager.apply("org.jetbrains.kotlin.multiplatform")
    shell.extensions.getByType(KotlinMultiplatformExtension::class.java).jvm()
    (shell as ProjectInternal).evaluate()
    val e = assertThrows<GradleException> { KosabiPlugin.checkShell(root, ":shell", shellToLib) }
    assertTrue(e.message!!.contains("multiplatform"), e.message)
  }

  @Test
  fun aProjectDependencyThatIsNotPlainFailsTheCheck() {
    val edits: List<(Project, Project) -> Unit> = listOf(
        { shell, lib ->
          shell.dependencies.add(
              "api",
              shell.dependencies.project(
                  mapOf("path" to lib.path, "configuration" to "apiElements"),
              ),
          )
        },
        { shell, lib ->
          (shell.dependencies.add("api", lib) as org.gradle.api.artifacts.ModuleDependency).exclude(
              mapOf("group" to "com.example"),
          )
        },
        { shell, lib ->
          (shell.dependencies.add("api", lib) as org.gradle.api.artifacts.ModuleDependency)
              .isTransitive = false
        },
        { shell, lib ->
          (shell.dependencies.add("api", lib) as org.gradle.api.artifacts.ModuleDependency)
              .capabilities { it.requireFeature("test-fixtures") }
        },
    )
    for ((i, edit) in edits.withIndex()) {
      val dir = Files.createDirectories(tmpDir.resolve("b$i"))
      val p = CompileSubstitutionsGraphTest().also { it.tmpDir = dir }.shellBuild("")
      val shell = p.getValue("shell")
      shell.configurations.getByName("api").dependencies.clear()
      edit(shell, p.getValue("lib"))
      assertTrue(shellFails(p).contains("api dependency :lib["), "$i: ${shellFails(p)}")
    }
  }

  @Test
  fun anExternalDependencyMatchesOnlyWithTheSameArtifactAndVersionConstraint() {
    val p = graph()
    p.getValue("lib").dependencies.add("api", "com.example:extra:1.0")
    p.getValue("shell").dependencies.add("api", "com.example:extra:1.0:all")
    assertTrue(shellFails(p).contains("artifact=extra:all@jar"), shellFails(p))
  }

  @Test
  fun aFileDependencyFailsTheCheckEvenWhenTheProjectHasOne() {
    val p = graph()
    p.getValue("lib").dependencies.add("api", p.getValue("lib").files("a.jar"))
    p.getValue("shell").dependencies.add("api", p.getValue("shell").files("b.jar"))
    assertTrue(shellFails(p).contains("api dependency"), shellFails(p))
  }

  @Test
  fun aShellThatDoesNotReExportItsProjectFailsTheCheck() {
    val p = graph()
    p.getValue("shell").configurations.getByName("api").dependencies.clear()
    assertTrue(shellFails(p).contains("has no api dependency on :lib"), shellFails(p))
  }

  @Test
  fun aShellWithGeneratedSourcesFailsTheCheck() {
    val p = graph()
    val shell = p.getValue("shell")
    val gen = shell.tasks.register("gen") { it.outputs.dir(shell.layout.buildDirectory.dir("gen")) }
    shell.extensions
        .getByType(org.jetbrains.kotlin.gradle.dsl.KotlinJvmProjectExtension::class.java)
        .sourceSets
        .getByName("main")
        .kotlin
        .srcDir(gen)
    assertTrue(shellFails(p).contains("that tasks generate: :shell:gen"), shellFails(p))
  }
}

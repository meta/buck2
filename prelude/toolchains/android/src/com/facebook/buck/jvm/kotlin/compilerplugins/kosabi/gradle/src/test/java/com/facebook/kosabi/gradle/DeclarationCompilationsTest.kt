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
import org.jetbrains.kotlin.gradle.dsl.KotlinJvmProjectExtension
import org.jetbrains.kotlin.gradle.dsl.KotlinMultiplatformExtension
import org.junit.jupiter.api.AfterEach
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.BeforeEach
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.assertThrows
import org.junit.jupiter.api.io.TempDir

/**
 * `kosabi.declarationCompilations`: an ABI compiles a compile-only compilation's sources itself
 * instead of waiting for its compile.
 */
class DeclarationCompilationsTest {
  @TempDir lateinit var tmpDir: Path

  /** Jars carry the marker unless a test says otherwise; [probed] lists the probed jars. */
  private val probed = ArrayList<String>()

  @BeforeEach
  fun markedJars() {
    KosabiKmpAbi.probeForTests = { jar ->
      probed.add(jar.name)
      null
    }
  }

  @AfterEach
  fun realProbe() {
    KosabiKmpAbi.probeForTests = null
  }

  /**
   * `:lib` with a compilation `decls` whose classes its main compilation reads as `compileOnly`, as
   * `:kotlin-stdlib` reads `compileOnlyDeclarations`; [properties] are the build's.
   */
  private fun lib(
      properties: String,
      multiplatform: Boolean = true,
      modes: String? = "lib=abidep\n",
      java: Boolean = false,
  ): Project {
    val root = tmpDir.resolve("root")
    val main =
        root.resolve(if (multiplatform) "lib/src/jvmMain/kotlin/foo" else "lib/src/main/kotlin/foo")
    val decls =
        root.resolve(
            if (multiplatform) "lib/src/jvmDecls/kotlin/jdkish" else "lib/src/decls/kotlin/jdkish",
        )
    Files.createDirectories(main)
    Files.createDirectories(decls)
    Files.writeString(
        main.resolve("Res.kt"),
        "package foo\nclass Res : jdkish.Closeable2 { override fun close() {} }\n",
    )
    Files.writeString(
        decls.resolve("Decls.kt"),
        "package jdkish\nfun interface Closeable2 { fun close() }\n",
    )
    Files.writeString(
        root.resolve("gradle.properties"),
        "kotlin.stdlib.default.dependency=false\n$properties\n",
    )
    if (multiplatform && modes != null) {
      Files.writeString(root.resolve("kosabi-modes.properties"), modes)
    }
    if (java) {
      val j = root.resolve("lib/src/decls/java/jdkish")
      Files.createDirectories(j)
      Files.writeString(j.resolve("J.java"), "package jdkish;\nclass J {}\n")
    }
    val parent = ProjectBuilder.builder().withProjectDir(root.toFile()).build()
    val lib =
        ProjectBuilder.builder()
            .withName("lib")
            .withParent(parent)
            .withProjectDir(root.resolve("lib").toFile())
            .build()
    if (multiplatform) {
      lib.pluginManager.apply("org.jetbrains.kotlin.multiplatform")
      val jvm = lib.extensions.getByType(KotlinMultiplatformExtension::class.java).jvm()
      val d = jvm.compilations.create("decls")
      lib.dependencies.add(
          jvm.compilations.getByName("main").defaultSourceSet.compileOnlyConfigurationName,
          d.output.allOutputs,
      )
    } else {
      lib.pluginManager.apply("org.jetbrains.kotlin.jvm")
      val target = lib.extensions.getByType(KotlinJvmProjectExtension::class.java).target
      val d = target.compilations.create("decls")
      lib.dependencies.add("compileOnly", d.output.allOutputs)
    }
    lib.pluginManager.apply(KosabiPlugin::class.java)
    (lib as ProjectInternal).evaluate()
    return lib
  }

  private fun waitsFor(abi: KosabiAbiTask): Set<String> =
      abi.taskDependencies.getDependencies(abi).map { it.name }.toSet()

  @Test
  fun withoutThePropertyTheAbiWaitsForTheDeclarationCompile() {
    val abi = lib("").tasks.getByName("kosabiJvmAbi") as KosabiAbiTask
    assertTrue(waitsFor(abi).contains("compileDeclsKotlinJvm"), waitsFor(abi).toString())
    assertTrue(abi.declarationSources.isEmpty)
  }

  @Test
  fun theAbiOfAMultiplatformModuleCompilesTheDeclarationsItself() {
    val lib = lib("kosabi.declarationCompilations=:lib:decls")
    val abi = lib.tasks.getByName("kosabiJvmAbi") as KosabiAbiTask
    assertFalse(waitsFor(abi).contains("compileDeclsKotlinJvm"), waitsFor(abi).toString())
    assertFalse(
        abi.classpath.files.any { it.path.contains("classes/kotlin/jvm/decls") },
        abi.classpath.files.toString(),
    )
    assertEquals(listOf("Decls.kt"), abi.declarationSources.files.map { it.name })
    val args = abi.declarationArgs.get()
    assertTrue(args.contains("-Xmulti-platform"), args.toString())
    assertTrue(
        args.any { it.startsWith("-Xfragment-sources=") && it.endsWith("Decls.kt") },
        args.toString(),
    )
  }

  @Test
  fun theAbiOfAKotlinJvmModuleCompilesTheDeclarationsItself() {
    val lib = lib("kosabi.declarationCompilations=:lib:decls", multiplatform = false)
    val abi = lib.tasks.getByName("kosabiAbi") as KosabiAbiTask
    assertFalse(waitsFor(abi).contains("compileDeclsKotlin"), waitsFor(abi).toString())
    assertEquals(listOf("Decls.kt"), abi.declarationSources.files.map { it.name })
    assertFalse(abi.declarationArgs.get().contains("-Xmulti-platform"))
  }

  @Test
  fun aCompilationWithItsOwnAbiIsNoDeclarationCompilation() {
    val e = assertThrows<Exception> { lib("kosabi.declarationCompilations=:lib:main") }
    assertTrue(causes(e).any { it.message?.contains("has its own ABI") == true }, e.toString())
  }

  @Test
  fun aDeclarationCompilationOffEveryAbiClasspathFails() {
    val e = assertThrows<Exception> { lib("kosabi.declarationCompilations=:lib:test") }
    assertTrue(
        causes(e).any {
          it.message?.contains("on the compile classpath of no compilation") == true
        },
        e.toString(),
    )
  }

  @Test
  fun aKotlinJvmDeclarationCompilationOffTheClasspathFails() {
    val e =
        assertThrows<Exception> {
          lib("kosabi.declarationCompilations=:lib:test", multiplatform = false)
        }
    assertTrue(
        causes(e).any {
          it.message?.contains("on the compile classpath of no compilation") == true
        },
        e.toString(),
    )
  }

  @Test
  fun aMissingDeclarationCompilationFails() {
    val e = assertThrows<Exception> { lib("kosabi.declarationCompilations=:lib:nope") }
    assertTrue(
        causes(e).any { it.message?.contains("is no compilation of a JVM target") == true },
        e.toString(),
    )
  }

  @Test
  fun aFurtherCompilationWithItsOwnAbiIsNoDeclarationCompilation() {
    Files.createDirectories(tmpDir.resolve("root"))
    Files.writeString(tmpDir.resolve("root/kosabi-modes.properties"), "lib=abidep+decls\n")
    val e =
        assertThrows<Exception> { lib("kosabi.declarationCompilations=:lib:decls", modes = null) }
    assertTrue(causes(e).any { it.message?.contains("has its own ABI") == true }, e.toString())
  }

  @Test
  fun aDeclarationCompilationWithJavaSourcesFails() {
    val e =
        assertThrows<Exception> {
          lib("kosabi.declarationCompilations=:lib:decls", multiplatform = false, java = true)
        }
    assertTrue(causes(e).any { it.message?.contains("has Java sources") == true }, e.toString())
  }

  @Test
  fun theCompilationNameFollowsTheLastColon() {
    assertEquals(
        mapOf(":a:b" to "decls", ":" to "x"),
        KosabiPlugin.declarationCompilations(":a:b:decls, :x"),
    )
    assertThrows<GradleException> { KosabiPlugin.declarationCompilations("a:decls") }
    assertThrows<GradleException> { KosabiPlugin.declarationCompilations(":a:") }
    assertThrows<GradleException> { KosabiPlugin.declarationCompilations(":a:x,:a:y") }
  }

  @Test
  fun declarationsOnAJarWithoutTheMarkerFail() {
    KosabiKmpAbi.probeForTests = { jar -> "${jar.name} carries no marker" }
    val e =
        assertThrows<Exception> {
          lib("kosabi.declarationCompilations=:lib:decls", multiplatform = false)
        }
    assertTrue(
        causes(e).any {
          it.message ==
              "kosabi: :lib: kosabi.declarationCompilations needs Kosabi with the W4 fixes " +
                  "(kosabi-kmp-abi-v1): k2-jvm-abi-gen.jar carries no marker"
        },
        e.toString(),
    )
  }

  @Test
  fun aKotlinJvmModuleWithoutThePropertyRunsNoProbe() {
    lib("", multiplatform = false)
    assertEquals(emptyList<String>(), probed)
  }

  private fun causes(e: Throwable): Sequence<Throwable> = generateSequence(e) { it.cause }
}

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
import java.nio.file.Files
import java.nio.file.Path
import java.util.jar.JarEntry
import java.util.jar.JarOutputStream
import org.gradle.api.Project
import org.gradle.testfixtures.ProjectBuilder
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import org.objectweb.asm.ClassWriter
import org.objectweb.asm.Opcodes

class SubstitutionsTest {
  @TempDir lateinit var tmpDir: Path

  private fun source(name: String, text: String): File {
    val f = tmpDir.resolve(name).toFile()
    f.parentFile.mkdirs()
    f.writeText(text)
    return f
  }

  @Test
  fun aKotlinSourceDeclaresItsTopLevelClassifiers() {
    val f = source(
        "A.kt",
        """
        |@file:JvmName("AKt")
        |package a.`b`
        |
        |@SinceKotlin("2.3") @Retention(AnnotationRetention.BINARY)
        |public annotation class Marker
        |@Deprecated("not (yet)") internal data class Pair2(val x: Int) {
        |  class Nested
        |  companion object
        |}
        |fun interface Action { fun run() }
        |@JvmInline value class Id(val v: Int)
        |sealed interface Shape
        |data object None : Shape
        |private typealias Words = List<String>
        |@Deprecated("x", ReplaceWith("y(1)")) public class Replaced
        |@Suppress("a\"b") class Escaped
        |expect class OnlyOnOtherPlatforms
        |public actual class Actualized
        |fun notAClass() = 1
        |"""
            .trimMargin(),
    )
    assertEquals(
        listOf(
            "a.b.Marker",
            "a.b.Pair2",
            "a.b.Action",
            "a.b.Id",
            "a.b.Shape",
            "a.b.None",
            "a.b.Words",
            "a.b.Replaced",
            "a.b.Escaped",
            "a.b.Actualized",
        ),
        Substitutions.declared(f),
    )
  }

  @Test
  fun aJavaSourceDeclaresItsTopLevelTypes() {
    val f = source(
        "J.java",
        """
        |package j.k;
        |
        |public final class J {
        |  static class Inner {}
        |}
        |@interface Note {}
        |@Deprecated(since = "9") public class Old {}
        |record R(int x) {}
        |"""
            .trimMargin(),
    )
    assertEquals(listOf("j.k.J", "j.k.Note", "j.k.Old", "j.k.R"), Substitutions.declared(f))
  }

  @Test
  fun aSourceThatIsNotUtf8IsStillRead() {
    val f = tmpDir.resolve("L.java").toFile()
    f.writeBytes("package l;\n// caf\u00e9\npublic class L {}\n".toByteArray(Charsets.ISO_8859_1))
    assertEquals(listOf("l.L"), Substitutions.declared(f))
    assertEquals(listOf("l.L"), Substitutions.used(listOf(f), listOf("l.L")))
  }

  @Test
  fun aSourceReadAgainAfterItChangesDeclaresItsNewClassifiers() {
    val f = source("B.kt", "package b\nclass One\n")
    assertEquals(listOf("b.One"), Substitutions.declared(f))
    f.writeText("package b\nclass One\nclass Two\n")
    assertEquals(listOf("b.One", "b.Two"), Substitutions.declared(f))
  }

  @Test
  fun aJarLacksWhatItHasNoClassTypealiasOrBuiltinFor() {
    // The Kotlin standard library this test runs on: kotlin.KotlinVersion is a class,
    // kotlin.collections.ArrayList and kotlin.AutoCloseable typealiases and kotlin.Int a builtin
    // without a class file.
    val stdlib = File(KotlinVersion::class.java.protectionDomain.codeSource.location.toURI())
    assertEquals(
        setOf("kotlin.collections.Lis", "kotlin.experimental.ExperimentalRichErrors"),
        Substitutions.missing(
            setOf(
                "kotlin.KotlinVersion",
                "kotlin.collections.ArrayList",
                // A typealias whose facade class is in another JVM package (@file:JvmPackageName).
                "kotlin.AutoCloseable",
                "kotlin.Int",
                "kotlin.collections.List",
                // A prefix of the builtin "List": not in the builtins string table.
                "kotlin.collections.Lis",
                "kotlin.experimental.ExperimentalRichErrors",
            ),
            stdlib,
        ),
    )
  }

  @Test
  fun aModuleUsesAMissingDeclarationItsSourcesNameAsAWord() {
    val uses = source("u/Use.kt", "package u\nimport fx.p1.Marker\nval m: Marker? = null\n")
    val near = source("n/Near.kt", "package n\nclass MarkerX\nval s = \"Markers\"\n")
    assertEquals(
        listOf("fx.p1.Marker"),
        Substitutions.used(listOf(uses), listOf("fx.p1.Marker", "fx.p1.Other")),
    )
    assertEquals(emptyList<String>(), Substitutions.used(listOf(near), listOf("fx.p1.Marker")))
  }

  /** A jar holding one empty interface class per name (`a/b/C`). */
  private fun classJar(file: File, vararg names: String): File {
    JarOutputStream(Files.newOutputStream(file.toPath())).use { out ->
      for (n in names) {
        val cw = ClassWriter(0)
        cw.visit(
            Opcodes.V17,
            Opcodes.ACC_PUBLIC or Opcodes.ACC_INTERFACE or Opcodes.ACC_ABSTRACT,
            n,
            null,
            "java/lang/Object",
            null,
        )
        cw.visitEnd()
        out.putNextEntry(JarEntry("$n.class"))
        out.write(cw.toByteArray())
        out.closeEntry()
      }
    }
    return file
  }

  private fun kotlinProject(root: Project, name: String, source: String): Project {
    val dir = tmpDir.resolve(name)
    val src = dir.resolve("src/main/kotlin/fx/$name")
    Files.createDirectories(src)
    Files.writeString(src.resolve("Main.kt"), source)
    val p =
        ProjectBuilder.builder()
            .withName(name)
            .withParent(root)
            .withProjectDir(dir.toFile())
            .build()
    p.pluginManager.apply("org.jetbrains.kotlin.jvm")
    return p
  }

  @Test
  fun onlyAModuleUsingADeclarationTheJarLacksReadsTheSubstitutedProject() {
    val jar = classJar(tmpDir.resolve("p1.jar").toFile(), "fx/p1/Shape")
    Files.writeString(
        tmpDir.resolve("gradle.properties"),
        "kosabi.abiClasspathSubstitutions=:p1=p1.jar\nkotlin.stdlib.default.dependency=false\n",
    )
    Files.writeString(tmpDir.resolve("kosabi-modes.properties"), "p1=class\n")
    val jars = tmpDir.resolve("jars")
    Files.createDirectories(jars)
    Files.writeString(jars.resolve("stubsgen_k2.jar"), "")
    Files.writeString(jars.resolve("k2-jvm-abi-gen.jar"), "")
    val root = ProjectBuilder.builder().withProjectDir(tmpDir.toFile()).build()
    val p1 = kotlinProject(root, "p1", "package fx.p1\ninterface Shape\nclass Marker\n")
    val p3 = kotlinProject(root, "p3", "package fx.p3\nval m: fx.p1.Marker? = null\n")
    val p4 = kotlinProject(root, "p4", "package fx.p4\nval s: fx.p1.Shape? = null\n")
    for (p in listOf(p3, p4)) {
      p.dependencies.add("implementation", p.dependencies.project(mapOf("path" to ":p1")))
      p.pluginManager.apply(KosabiPlugin::class.java)
      p.extensions.getByType(KosabiExtension::class.java).pluginDir.set(jars.toFile())
    }
    for (p in listOf(p1, p3, p4)) (p as org.gradle.api.internal.project.ProjectInternal).evaluate()
    val abi3 = p3.tasks.getByName("kosabiAbi") as KosabiAbiTask
    val abi4 = p4.tasks.getByName("kosabiAbi") as KosabiAbiTask

    assertEquals(
        listOf(":p1, because ${jar.absolutePath} lacks fx.p1.Marker"),
        abi3.substitutionFallbacks.get(),
    )
    assertEquals(emptyList<String>(), abi3.substitutions.get())
    assertFalse(abi3.classpath.files.contains(jar), "${abi3.classpath.files}")

    assertEquals(emptyList<String>(), abi4.substitutionFallbacks.get())
    assertEquals(listOf(":p1=${jar.absolutePath}"), abi4.substitutions.get())
    assertTrue(abi4.classpath.files.contains(jar), "${abi4.classpath.files}")
  }
}

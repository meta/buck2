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
import java.util.concurrent.atomic.AtomicReference
import org.gradle.api.Project
import org.gradle.api.attributes.LibraryElements
import org.gradle.testfixtures.ProjectBuilder
import org.jetbrains.kotlin.gradle.dsl.KotlinJvmProjectExtension
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotEquals
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir

class KosabiPluginTest {
  @TempDir lateinit var tmpDir: Path

  /** A project with one Kotlin source, KGP and the Kosabi plugin; consume left unset when null. */
  private fun wireProject(consume: Boolean?): Project {
    val src = tmpDir.resolve("src/main/kotlin/foo")
    Files.createDirectories(src)
    Files.writeString(src.resolve("Foo.kt"), "package foo\nfun f(): Int = 1\n")
    val p = ProjectBuilder.builder().withProjectDir(tmpDir.toFile()).build()
    p.pluginManager.apply("org.jetbrains.kotlin.jvm")
    p.pluginManager.apply(KosabiPlugin::class.java)
    if (consume != null) {
      p.extensions.getByType(KosabiExtension::class.java).consume.set(consume)
    }
    return p
  }

  /** The compileClasspath's requested library elements, read during evaluation. */
  private fun requestedElements(p: Project): String? {
    val requested = AtomicReference<String>()
    // Runs after KosabiPlugin's own afterEvaluate action (registration order).
    p.afterEvaluate {
      val e =
          it.configurations
              .getByName("compileClasspath")
              .attributes
              .getAttribute(LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE)
      requested.set(e?.name)
    }
    (p as org.gradle.api.internal.project.ProjectInternal).evaluate()
    return requested.get()
  }

  @Test
  fun compilerVersionFollowsKgpByDefault() {
    assertEquals("2.4.21", KosabiPlugin.compilerVersion("2.4.21", null))
    assertEquals("2.4.21", KosabiPlugin.compilerVersion("2.4.21", "  "))
  }

  @Test
  fun compilerVersionOverrideWins() {
    assertEquals("2.4.21", KosabiPlugin.compilerVersion("2.5.20-dev", "2.4.21"))
    assertEquals("2.4.21", KosabiPlugin.compilerVersion("2.5.20-dev", " 2.4.21 "))
  }

  @Test
  fun compilerArgsPassesModuleNameVerbatim() {
    // A moduleName with a colon (JetBrains: "org.jetbrains.kotlin:semantics.api"): the
    // compiler writes the .kotlin_module file name sanitized itself, while metadata d2
    // records the name verbatim. Sanitizing here would change the ABI's d2 (and the
    // classes regenerated from kept inline bodies) away from stock.
    val p = ProjectBuilder.builder().build()
    p.pluginManager.apply("org.jetbrains.kotlin.jvm")
    val kotlin = p.extensions.getByType(KotlinJvmProjectExtension::class.java)
    kotlin.compilerOptions.moduleName.set("org.example:foo")
    val args = KosabiPlugin.compilerArgs(kotlin.compilerOptions)
    val i = args.indexOf("-module-name")
    assertEquals("org.example:foo", args[i + 1])
  }

  @Test
  fun siblingsWithoutModesEntryOrInClassModeHaveNoKosabiAbi() {
    // No modes file at all: no sibling has an ABI.
    assertFalse(KosabiPlugin.hasKosabiAbi(null, ":lib"))
    val modes = java.util.Properties()
    // Absent from the modes file (e.g. a multiplatform module): no ABI.
    assertFalse(KosabiPlugin.hasKosabiAbi(modes, ":stdlib"))
    modes.setProperty("cls", "class")
    modes.setProperty("ws", "  class  ")
    assertFalse(KosabiPlugin.hasKosabiAbi(modes, ":cls"))
    assertFalse(KosabiPlugin.hasKosabiAbi(modes, ":ws"))
  }

  @Test
  fun siblingsWithAnyOtherModeHaveAKosabiAbi() {
    val modes = java.util.Properties()
    modes.setProperty("a", "flat")
    modes.setProperty("b", "flat:x,y")
    modes.setProperty("c", "flatsi")
    modes.setProperty("d", "standin")
    modes.setProperty("e", "chained")
    modes.setProperty("f", "wave")
    modes.setProperty("g", "wave3")
    modes.setProperty("h", "header")
    for (m in arrayOf("a", "b", "c", "d", "e", "f", "g", "h")) {
      assertTrue(KosabiPlugin.hasKosabiAbi(modes, ":$m"), m)
    }
  }

  @Test
  fun consumeFalseLeavesCompileClasspathOffKosabiAbiButStillRegistersAbiTasks() {
    val p = wireProject(false)
    // Not wired to the ABI variant: the consumer resolves the real class jars.
    assertNotEquals(KosabiPlugin.KOSABI_ABI, requestedElements(p))
    // The ABI tasks still run and publish.
    assertNotNull(p.tasks.findByName("kosabiAbi"))
    assertNotNull(p.tasks.findByName("kosabiAliases"))
  }

  @Test
  fun consumeDefaultsToTrueAndWiresKosabiAbi() {
    val p = wireProject(null)
    assertEquals(KosabiPlugin.KOSABI_ABI, requestedElements(p))
    assertNotNull(p.tasks.findByName("kosabiAbi"))
  }
}

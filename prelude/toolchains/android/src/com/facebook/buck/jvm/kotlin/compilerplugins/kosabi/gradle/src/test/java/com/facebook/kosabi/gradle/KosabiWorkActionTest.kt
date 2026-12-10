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
import java.util.Collections
import java.util.zip.ZipEntry
import java.util.zip.ZipFile
import java.util.zip.ZipOutputStream
import org.gradle.api.GradleException
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertSame
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir

class KosabiWorkActionTest {

  @TempDir lateinit var tmpDir: Path

  private fun jar(name: String, entries: Map<String, String>): Path {
    val f = tmpDir.resolve(name)
    ZipOutputStream(Files.newOutputStream(f)).use { o ->
      for ((n, text) in entries) {
        o.putNextEntry(ZipEntry(n))
        o.write(text.toByteArray())
        o.closeEntry()
      }
    }
    return f
  }

  private fun names(jar: Path): List<String> =
      ZipFile(jar.toFile()).use { z -> Collections.list(z.entries()).map { it.name }.sorted() }

  @Test
  fun aFlatAbiListsTheValueClassesOfEverySibling() {
    val a = Files.createDirectories(tmpDir.resolve("a"))
    val b = Files.createDirectories(tmpDir.resolve("b"))
    val none = Files.createDirectories(tmpDir.resolve("none"))
    Files.writeString(a.resolve(KosabiAliasesTask.VALUE_CLASSES), "p.Foo\np.FooAlias\n")
    Files.writeString(b.resolve(KosabiAliasesTask.VALUE_CLASSES), "\nq.Bar\np.Foo\n")
    assertEquals(
        listOf("p.Foo", "p.FooAlias", "q.Bar"),
        KosabiWorkAction.stubbedValueClasses(setOf(a.toFile(), b.toFile(), none.toFile())),
    )
  }

  @Test
  fun aPluginJarIsNamedByItsServiceEntriesAlone() {
    val plugin = jar(
        "plugin.jar",
        mapOf(
            "META-INF/services/org.jetbrains.kotlin.compiler.plugin.CompilerPluginRegistrar" to
                "com.facebook.Registrar",
            "META-INF/services/org.jetbrains.kotlin.compiler.plugin.CommandLineProcessor" to
                "com.facebook.Processor",
            "META-INF/services/other.Service" to "com.facebook.Other",
            "com/facebook/Registrar.class" to "not really a class",
        ),
    )
    val out = tmpDir.resolve("work/plugin-services.jar")
    val services = KosabiWorkAction.servicesJar(plugin, out)
    assertEquals(out, services)
    assertEquals(
        listOf(
            "META-INF/services/org.jetbrains.kotlin.compiler.plugin.CommandLineProcessor",
            "META-INF/services/org.jetbrains.kotlin.compiler.plugin.CompilerPluginRegistrar",
        ),
        names(services),
    )
    ZipFile(services.toFile()).use { z ->
      val e =
          z.getEntry(
              "META-INF/services/org.jetbrains.kotlin.compiler.plugin.CompilerPluginRegistrar",
          )
      assertEquals("com.facebook.Registrar", z.getInputStream(e).readBytes().decodeToString())
    }
  }

  @Test
  fun aJarWithoutCompilerPluginServicesStaysTheJarItself() {
    val plugin = jar("plain.jar", mapOf("com/facebook/A.class" to "x"))
    val out = tmpDir.resolve("work/plain-services.jar")
    assertSame(plugin, KosabiWorkAction.servicesJar(plugin, out))
  }

  private val cli = "META-INF/services/org.jetbrains.kotlin.compiler.plugin.CommandLineProcessor"

  /** A class file whose constant pool holds [s] (ASCII, under 256 characters) as a whole entry. */
  private fun utf8(s: String): String = "\u0001\u0000" + s.length.toChar() + s

  @Test
  fun aProcessorThatDeclaresTheOptionSupportsIt() {
    val j = jar(
        "new.jar",
        mapOf(cli to "com.facebook.P\n", "com/facebook/P.class" to "x" + utf8("stubsgenDir") + "y"),
    )
    assertTrue(KosabiWorkAction.declaresOption(j.toFile(), "stubsgenDir"))
  }

  @Test
  fun anOptionOfTheProcessorsCompanionCounts() {
    val j = jar(
        "companion.jar",
        mapOf(cli to "com.facebook.P", "com/facebook/P\$Companion.class" to utf8("stubsgenDir")),
    )
    assertTrue(KosabiWorkAction.declaresOption(j.toFile(), "stubsgenDir"))
  }

  @Test
  fun aNameInsideLongerTextOrInAnotherClassIsNoOption() {
    val j = jar(
        "old.jar",
        mapOf(
            cli to "com.facebook.P",
            "com/facebook/P.class" to utf8("see `stubsgenDir`") + utf8("stubsgenDirX"),
            "com/facebook/Other.class" to utf8("stubsgenDir"),
        ),
    )
    assertFalse(KosabiWorkAction.declaresOption(j.toFile(), "stubsgenDir"))
  }

  @Test
  fun gradlePluginIdMatchesJarSplitAndFallsBackForLegacyJars() {
    val split = jar(
        "split-plugin-id.jar",
        mapOf(
            cli to
                "com.facebook.K2JvmAbiGradleCommandLineProcessor\n" +
                    "com.facebook.K2JvmAbiCommandLineProcessor\n",
        ),
    )
    assertEquals(
        "plugin:com.facebook.k2.jvm.abi.gen.gradle",
        KosabiWorkAction.gradleAbiGenPlugin(split.toFile()),
    )
    val legacy = jar(
        "legacy-plugin-id.jar",
        mapOf(cli to "com.facebook.K2JvmAbiCommandLineProcessor\n"),
    )
    assertEquals(
        "plugin:com.facebook.k2.jvm.abi.gen",
        KosabiWorkAction.gradleAbiGenPlugin(legacy.toFile()),
    )
    assertEquals(
        "plugin:com.facebook.k2.jvm.abi.gen",
        KosabiWorkAction.gradleAbiGenPlugin(tmpDir.resolve("missing-plugin-id.jar").toFile()),
    )
  }

  @Test
  fun aProcessorFilterMatchesOnlyThatRegisteredProcessor() {
    val split = jar(
        "split.jar",
        mapOf(
            cli to
                "com.facebook.K2JvmAbiGradleCommandLineProcessor\n" +
                    "com.facebook.K2JvmAbiCommandLineProcessor\n",
            "com/facebook/K2JvmAbiCommandLineProcessor.class" to utf8("outputDir"),
            "com/facebook/K2JvmAbiGradleCommandLineProcessor\$Companion.class" to
                utf8("stubsgenDir"),
        ),
    )
    assertTrue(
        KosabiWorkAction.declaresOption(
            split.toFile(),
            "stubsgenDir",
            "com.facebook.K2JvmAbiGradleCommandLineProcessor",
        ),
    )
    assertFalse(
        KosabiWorkAction.declaresOption(
            split.toFile(),
            "stubsgenDir",
            "com.facebook.K2JvmAbiCommandLineProcessor",
        ),
    )
    val legacy = jar(
        "legacy.jar",
        mapOf(
            cli to "com.facebook.K2JvmAbiCommandLineProcessor\n",
            "com/facebook/K2JvmAbiCommandLineProcessor.class" to utf8("stubsgenDir"),
        ),
    )
    assertFalse(
        KosabiWorkAction.declaresOption(
            legacy.toFile(),
            "stubsgenDir",
            "com.facebook.K2JvmAbiGradleCommandLineProcessor",
        ),
    )
  }

  @Test
  fun aJarWithoutAProcessorOrNoJarSupportsNothing() {
    val j = jar("plain.jar", mapOf("com/facebook/P.class" to utf8("stubsgenDir")))
    assertFalse(KosabiWorkAction.declaresOption(j.toFile(), "stubsgenDir"))
    assertFalse(KosabiWorkAction.declaresOption(tmpDir.resolve("missing.jar").toFile(), "x"))
  }

  @Test
  fun inProcessStubsgenNeedsTheOptionAndWarnsOnlyWhenAskedFor() {
    var probes = 0
    var warnings = 0
    fun run(value: String, supported: Boolean): Boolean =
        KosabiWorkAction.inProcessStubsgen(
            value,
            {
              probes++
              supported
            },
        ) {
          warnings++
        }
    assertTrue(run("true", true))
    assertFalse(run("true", false))
    assertEquals(1, warnings)
    assertFalse(run("false", true))
    assertEquals(2, probes) // false never reads the jar
    assertEquals(KosabiWorkAction.IN_PROCESS_STUBSGEN_DEFAULT, run("", true))
    assertFalse(run("", false))
    assertEquals(1, warnings) // the default falls back silently
    assertThrows(GradleException::class.java) { run("yes", true) }
  }

  @Test
  fun decideAndRecordReuseSkipHashingWhenDisabledAndHashBeforeCompileWhenEnabled() {
    val state = tmpDir.resolve("work.key")
    val abiJar = tmpDir.resolve("abi.jar")
    var keyComputes = 0
    var decideCalls = 0
    var recordedKey: String? = null

    // KOSABI_REUSE=false: neither decideReuse nor recordReuse computes a key or records state.
    val (kDisabled, dDisabled) =
        KosabiWorkAction.decideReuse(
            reuseDisabled = true,
            state = state,
            abiJar = abiJar,
            computeKey = {
              keyComputes++
              "k1"
            },
            decide = {
              decideCalls++
              AbiReuse.Decision(true, "reused")
            },
        )
    assertEquals(null, kDisabled)
    assertFalse(dDisabled.reuse)
    assertEquals("disabled", dDisabled.why)
    KosabiWorkAction.recordReuse(
        reuseDisabled = true,
        existingKey = kDisabled,
        record = { recordedKey = it },
    )
    assertEquals(0, keyComputes)
    assertEquals(0, decideCalls)
    assertEquals(null, recordedKey)

    // Clean build (abi.jar missing) with reuse enabled: decideReuse computes the key BEFORE
    // compilation (avoiding TOCTOU stale reuse on mid-build edits) while skipping AbiReuse.decide,
    // and recordReuse records that exact pre-compile key without rehashing.
    val (kClean, dClean) =
        KosabiWorkAction.decideReuse(
            reuseDisabled = false,
            state = state,
            abiJar = abiJar,
            computeKey = {
              keyComputes++
              "k-clean-precompile"
            },
            decide = {
              decideCalls++
              AbiReuse.Decision(true, "reused")
            },
        )
    assertEquals("k-clean-precompile", kClean)
    assertFalse(dClean.reuse)
    assertEquals("no ABI jar", dClean.why)
    assertEquals(1, keyComputes)
    assertEquals(0, decideCalls)
    KosabiWorkAction.recordReuse(
        reuseDisabled = false,
        existingKey = kClean,
        record = { recordedKey = it },
    )
    assertEquals(1, keyComputes)
    assertEquals("k-clean-precompile", recordedKey)

    // Missing state file with existing abi.jar: computes pre-compile key and skips decide.
    Files.writeString(abiJar, "jar")
    val (kNoState, dNoState) =
        KosabiWorkAction.decideReuse(
            reuseDisabled = false,
            state = state,
            abiJar = abiJar,
            computeKey = {
              keyComputes++
              "k-nostate-precompile"
            },
            decide = {
              decideCalls++
              AbiReuse.Decision(true, "reused")
            },
        )
    assertEquals("k-nostate-precompile", kNoState)
    assertFalse(dNoState.reuse)
    assertEquals("no state", dNoState.why)
    assertEquals(2, keyComputes)
    assertEquals(0, decideCalls)

    // Incremental build (both abi.jar and state exist): decideReuse computes key once and
    // recordReuse reuses it without hashing a second time.
    Files.writeString(state, "src old\n")
    val (kInc, dInc) =
        KosabiWorkAction.decideReuse(
            reuseDisabled = false,
            state = state,
            abiJar = abiJar,
            computeKey = {
              keyComputes++
              "k-inc"
            },
            decide = { key ->
              decideCalls++
              AbiReuse.Decision(false, "changed:$key")
            },
        )
    assertEquals("k-inc", kInc)
    assertFalse(dInc.reuse)
    assertEquals("changed:k-inc", dInc.why)
    assertEquals(3, keyComputes)
    assertEquals(1, decideCalls)
    KosabiWorkAction.recordReuse(
        reuseDisabled = false,
        existingKey = kInc,
        record = { recordedKey = it },
    )
    assertEquals(3, keyComputes)
    assertEquals("k-inc", recordedKey)
  }

  @Test
  fun abiValidationModeArgChecksAndFormats() {
    assertEquals(null, KosabiWorkAction.abiValidationModeArg(""))
    assertEquals(
        "plugin:com.facebook.k2.jvm.abi.gen:abiValidationMode=off",
        KosabiWorkAction.abiValidationModeArg("off"),
    )
    assertEquals(
        "plugin:com.facebook.k2.jvm.abi.gen:abiValidationMode=warn",
        KosabiWorkAction.abiValidationModeArg("warn"),
    )
    assertEquals(
        "plugin:com.facebook.k2.jvm.abi.gen:abiValidationMode=error",
        KosabiWorkAction.abiValidationModeArg("error"),
    )
    assertThrows(GradleException::class.java) { KosabiWorkAction.abiValidationModeArg("fail") }
  }
}

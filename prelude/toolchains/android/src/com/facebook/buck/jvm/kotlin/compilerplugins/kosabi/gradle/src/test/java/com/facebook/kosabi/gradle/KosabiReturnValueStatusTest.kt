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

import java.io.IOException
import java.nio.file.Files
import java.nio.file.Path
import java.util.jar.JarEntry
import java.util.jar.JarOutputStream
import org.gradle.api.DefaultTask
import org.gradle.api.GradleException
import org.gradle.testfixtures.ProjectBuilder
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotEquals
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir

class KosabiReturnValueStatusTest {
  @Test
  fun checkerFlagForms() {
    assertTrue(KosabiReturnValueStatus.hasCheckerFlag(listOf("-Xreturn-value-checker=check")))
    assertTrue(KosabiReturnValueStatus.hasCheckerFlag(listOf("-Xreturn-value-checker=full")))
    assertTrue(KosabiReturnValueStatus.hasCheckerFlag(listOf("-other", "-Xreturn-value-checker")))
    // `disable` passes the flag with the checker off: `resolved` stays exact under it.
    assertFalse(KosabiReturnValueStatus.hasCheckerFlag(listOf("-Xreturn-value-checker=disable")))
    // A longer flag that merely starts the same way is not the checker.
    assertFalse(KosabiReturnValueStatus.hasCheckerFlag(listOf("-Xreturn-value-checkerX")))
    assertFalse(KosabiReturnValueStatus.hasCheckerFlag(listOf("-Xreturn-value-checkerfoo=check")))
    assertFalse(KosabiReturnValueStatus.hasCheckerFlag(emptyList()))
    assertFalse(KosabiReturnValueStatus.hasCheckerFlag(listOf("-opt-in=foo")))
  }

  @Test
  fun defaultNeedsNoChecker() {
    assertEquals("resolved", KosabiReturnValueStatus.defaultFor(emptyList()))
    assertEquals("mustUse", KosabiReturnValueStatus.defaultFor(listOf(":b")))
  }

  @Test
  fun overrideWinsOverDetection() {
    assertEquals("resolved", KosabiReturnValueStatus.effective("resolved", listOf(":b")))
    assertEquals("mustUse", KosabiReturnValueStatus.effective("mustUse", emptyList()))
    assertEquals("resolved", KosabiReturnValueStatus.effective("", emptyList()))
    assertEquals("mustUse", KosabiReturnValueStatus.effective("", listOf(":b")))
  }

  @Test
  fun unreadableJarsDoNotSupportTheOption(@TempDir tmp: Path) {
    val empty = tmp.resolve("k2-jvm-abi-gen.jar")
    Files.writeString(empty, "")
    assertFalse(KosabiReturnValueStatus.supports(empty.toFile(), emptyList(), "resolved"))
    assertFalse(
        KosabiReturnValueStatus.supports(
            tmp.resolve("missing.jar").toFile(),
            emptyList(),
            "resolved",
        ),
    )
  }

  @Test
  fun unreadableJarsDeclareNoOption(@TempDir tmp: Path) {
    KosabiReturnValueNotices.clearForTests()
    val jar = tmp.resolve("k2-jvm-abi-gen.jar").toFile()
    JarOutputStream(Files.newOutputStream(jar.toPath())).use { jos ->
      jos.putNextEntry(JarEntry("com/facebook/K2JvmAbiGradleCommandLineProcessor.class"))
      jos.write("not a class".toByteArray())
      jos.closeEntry()
    }
    val broken = KosabiReturnValueStatus.accepts(jar, emptyList(), "unreadableDeclarations", null)
    assertFalse(broken.supported)
    // The unexpected failure rides the answer, not the return-value status probe's record.
    assertNotNull(broken.error)
    assertNull(KosabiReturnValueNotices.probeError(jar.absolutePath))
    assertFalse(
        KosabiReturnValueStatus.accepts(
                tmp.resolve("missing.jar").toFile(),
                emptyList(),
                "unreadableDeclarations",
                null,
            )
            .supported,
    )
  }

  @Test
  fun aJarLackingAnOptionIsNamedOncePerBuild(@TempDir tmp: Path) {
    KosabiReturnValueNotices.clearForTests()
    val jar = tmp.resolve("k2-jvm-abi-gen.jar").toFile()
    val first = KosabiReturnValueNotices.lacksOptionWarning(jar, "unreadableDeclarations", "boom")
    assertNotNull(first)
    assertTrue(first!!.contains("boom"))
    assertNull(KosabiReturnValueNotices.lacksOptionWarning(jar, "unreadableDeclarations", null))
    val other = tmp.resolve("other.jar").toFile()
    assertNotNull(
        KosabiReturnValueNotices.lacksOptionWarning(other, "unreadableDeclarations", null),
    )
    KosabiReturnValueNotices.clearForTests()
  }

  @Test
  fun preSplitJarFallsBackToCoreProcessorClass(@TempDir tmp: Path) {
    KosabiReturnValueNotices.clearForTests()
    // No K2JvmAbiGradleCommandLineProcessor entry: probe falls back to
    // K2JvmAbiCommandLineProcessor,
    // surfacing ClassFormatError on the corrupt legacy processor class rather than silently missing
    // it.
    val jar = tmp.resolve("pre-split-k2-jvm-abi-gen.jar").toFile()
    JarOutputStream(Files.newOutputStream(jar.toPath())).use { jos ->
      jos.putNextEntry(JarEntry("com/facebook/K2JvmAbiCommandLineProcessor.class"))
      jos.write("not a class".toByteArray())
      jos.closeEntry()
    }
    val broken = KosabiReturnValueStatus.accepts(jar, emptyList(), "unreadableDeclarations", null)
    assertFalse(broken.supported)
    assertNotNull(broken.error)
    assertFalse(KosabiReturnValueStatus.supports(jar, emptyList(), "resolved"))
    assertNotNull(KosabiReturnValueNotices.probeError(jar.absolutePath))
    KosabiReturnValueNotices.clearForTests()
  }

  @Test
  fun probeErrorSurvivesDaemonReuse(@TempDir tmp: Path) {
    KosabiReturnValueNotices.clearForTests()
    // A jar whose processor entry is not a class: defining it fails with ClassFormatError,
    // an unexpected probe failure the info line must carry.
    val jar = tmp.resolve("k2-jvm-abi-gen.jar").toFile()
    JarOutputStream(Files.newOutputStream(jar.toPath())).use { jos ->
      jos.putNextEntry(JarEntry("com/facebook/K2JvmAbiGradleCommandLineProcessor.class"))
      jos.write("not a class".toByteArray())
      jos.closeEntry()
    }
    assertFalse(KosabiReturnValueStatus.supports(jar, emptyList(), "resolved"))
    val first = KosabiReturnValueNotices.probeError(jar.absolutePath)
    assertNotNull(first)
    // A reused daemon resets the properties between builds but keeps the probe memo.
    KosabiReturnValueNotices.clearForTests()
    assertFalse(KosabiReturnValueStatus.supports(jar, emptyList(), "resolved"))
    assertEquals(first, KosabiReturnValueNotices.probeError(jar.absolutePath))
  }

  @Test
  fun checkerWarningGoesOutOnce() {
    KosabiReturnValueNotices.clearForTests()
    assertNull(KosabiReturnValueNotices.checkersWarning(emptyList()))
    val first = KosabiReturnValueNotices.checkersWarning(listOf(":b", ":c"))
    assertNotNull(first)
    assertTrue(first!!.contains(":b") && first.contains(":c"), first)
    assertTrue(first.contains("mustUse"), first)
    assertNull(KosabiReturnValueNotices.checkersWarning(listOf(":b", ":c")))
  }

  @Test
  fun oldJarInfoGoesOutOncePerJar(@TempDir tmp: Path) {
    KosabiReturnValueNotices.clearForTests()
    val a = tmp.resolve("a.jar").toFile()
    val b = tmp.resolve("b.jar").toFile()
    val first = KosabiReturnValueNotices.oldJarInfo(a, "resolved")
    assertNotNull(first)
    assertTrue(first!!.contains("resolved"), first)
    assertNull(KosabiReturnValueNotices.oldJarInfo(a, "resolved"))
    assertNotNull(KosabiReturnValueNotices.oldJarInfo(b, "resolved"))
  }

  @Test
  fun checkerModulesFileRoundTrip(@TempDir tmp: Path) {
    val file = tmp.resolve("checker-modules.txt").toFile()
    Files.writeString(file.toPath(), ":c\n:d\n\n")
    assertEquals(listOf(":c", ":d"), KosabiReturnValueStatus.readCheckerModules(file))
  }

  @Test
  fun missingCheckerModulesFileReadsNull(@TempDir tmp: Path) {
    assertNull(KosabiReturnValueStatus.readCheckerModules(tmp.resolve("absent.txt").toFile()))
  }

  @Test
  fun defaultFromRecordFallsBackToMustUse(@TempDir tmp: Path) {
    assertEquals(
        "mustUse",
        KosabiReturnValueStatus.defaultFromRecord(tmp.resolve("absent.txt").toFile()),
    )
    val empty = tmp.resolve("empty.txt").toFile()
    Files.writeString(empty.toPath(), "")
    assertEquals("resolved", KosabiReturnValueStatus.defaultFromRecord(empty))
    val flagged = tmp.resolve("flagged.txt").toFile()
    Files.writeString(flagged.toPath(), ":b\n")
    assertEquals("mustUse", KosabiReturnValueStatus.defaultFromRecord(flagged))
  }

  @Test
  fun missingCheckerFileWarnsOnce() {
    KosabiReturnValueNotices.clearForTests()
    val first = KosabiReturnValueNotices.missingCheckerFile("/r/.gradle/kosabi/checker-modules.txt")
    assertNotNull(first)
    assertTrue(first!!.contains("mustUse"), first)
    assertNull(KosabiReturnValueNotices.missingCheckerFile("/r/.gradle/kosabi/checker-modules.txt"))
  }

  @Test
  fun aWritableRootHoldsTheRecord(@TempDir tmp: Path) {
    val root = Files.createDirectories(tmp.resolve("root")).toFile()
    val home = Files.createDirectories(tmp.resolve("home")).toFile()
    assertEquals(
        root.resolve(".gradle/kosabi/checker-modules.txt"),
        KosabiReturnValueStatus.resolveRecordFile(root, home),
    )
    // The probe leaves nothing behind.
    assertTrue(root.resolve(".gradle/kosabi").listFiles()!!.isEmpty())
  }

  @Test
  fun anUnwritableRootFallsBackToTheGradleUserHome(@TempDir tmp: Path) {
    val root = Files.createDirectories(tmp.resolve("root"))
    // A file where `.gradle` should be: no `.gradle/kosabi` can exist, whoever runs the test.
    Files.writeString(root.resolve(".gradle"), "")
    val other = Files.createDirectories(tmp.resolve("other"))
    Files.writeString(other.resolve(".gradle"), "")
    val home = Files.createDirectories(tmp.resolve("home")).toFile()
    val record = KosabiReturnValueStatus.resolveRecordFile(root.toFile(), home)
    assertNotNull(record)
    assertEquals(home.resolve("kosabi/checker-modules"), record!!.parentFile)
    // Keyed by the root: the same root finds the same record, another root another one.
    assertEquals(record, KosabiReturnValueStatus.resolveRecordFile(root.toFile(), home))
    assertNotEquals(record, KosabiReturnValueStatus.resolveRecordFile(other.toFile(), home))
  }

  @Test
  fun noWritableLocationResolvesNull(@TempDir tmp: Path) {
    val root = Files.createDirectories(tmp.resolve("root"))
    Files.writeString(root.resolve(".gradle"), "")
    val home = Files.createDirectories(tmp.resolve("home"))
    Files.writeString(home.resolve("kosabi"), "")
    assertNull(KosabiReturnValueStatus.resolveRecordFile(root.toFile(), home.toFile()))
  }

  @Test
  fun unrecordedCheckersWarnsOnce() {
    KosabiReturnValueNotices.clearForTests()
    val first = KosabiReturnValueNotices.unrecordedCheckers()
    assertNotNull(first)
    assertTrue(first!!.contains("mustUse"), first)
    assertNull(KosabiReturnValueNotices.unrecordedCheckers())
  }

  @Test
  fun theDefaultNeedsUnreadableRulesV2OrLater() {
    assertFalse(KosabiAbiTask.unreadableRulesCurrent(null))
    assertFalse(KosabiAbiTask.unreadableRulesCurrent("<path>"))
    assertFalse(KosabiAbiTask.unreadableRulesCurrent("<path> (kosabi-unreadable-v1)"))
    assertFalse(KosabiAbiTask.unreadableRulesCurrent("<path> (kosabi-unreadable-v2x)"))
    assertTrue(KosabiAbiTask.unreadableRulesCurrent("<path> (kosabi-unreadable-v2)"))
    assertTrue(KosabiAbiTask.unreadableRulesCurrent("<path> (kosabi-unreadable-v3)"))
    assertTrue(KosabiAbiTask.unreadableRulesCurrent("<path> (kosabi-unreadable-v10)"))
  }

  @Test
  fun aJarBeforeUnreadableRulesV2IsNamedOncePerBuild(@TempDir tmp: Path) {
    KosabiReturnValueNotices.clearForTests()
    val jar = tmp.resolve("k2-jvm-abi-gen.jar").toFile()
    val skipped = KosabiReturnValueNotices.predatesUnreadableRules(jar, passed = false)
    assertNotNull(skipped)
    assertTrue(skipped!!.contains("passing no option"))
    assertNull(KosabiReturnValueNotices.predatesUnreadableRules(jar, passed = false))
    val passed = KosabiReturnValueNotices.predatesUnreadableRules(jar, passed = true)
    assertNotNull(passed)
    assertTrue(passed!!.contains("passing the option"))
    KosabiReturnValueNotices.clearForTests()
  }

  @Test
  fun anExplicitRequestFailsOnAJarLackingTheOption(@TempDir tmp: Path) {
    KosabiReturnValueNotices.clearForTests()
    val jar = tmp.resolve("lacks.jar").toFile()
    val lacks = KosabiReturnValueStatus.ProbeOutcome(supported = false, error = "boom")
    val e =
        assertThrows(GradleException::class.java) {
          KosabiAbiTask.unreadableUse(jar, true, lacks, null) { _, _ -> }
        }
    assertTrue(e.message!!.contains("kosabi.unreadableDeclarations=true"))
    assertTrue(e.message!!.contains("boom"))
    val notices = ArrayList<Pair<String, Boolean>>()
    assertFalse(
        KosabiAbiTask.unreadableUse(jar, false, lacks, null) { t, w ->
          notices.add(t to w)
        },
    )
    assertEquals(listOf(false), notices.map { it.second })
    KosabiReturnValueNotices.clearForTests()
  }

  @Test
  fun anExplicitRequestFailsWhenNoProbeSampleCanBeWritten(@TempDir tmp: Path) {
    val jar = tmp.resolve("k2-jvm-abi-gen.jar").toFile()
    val error = IOException("read-only")
    val e =
        assertThrows(GradleException::class.java) {
          KosabiAbiTask.unreadableUse(jar, true, null, error) { _, _ -> }
        }
    assertTrue(e.message!!.contains("read-only"))
    val notices = ArrayList<Pair<String, Boolean>>()
    assertFalse(
        KosabiAbiTask.unreadableUse(jar, false, null, error) { t, w ->
          notices.add(t to w)
        },
    )
    assertEquals(listOf(false), notices.map { it.second })
  }

  @Test
  fun anExplicitRequestOnAJarBeforeRulesV2WarnsOncePerBuild(@TempDir tmp: Path) {
    KosabiReturnValueNotices.clearForTests()
    val jar = tmp.resolve("pre-v2.jar").toFile()
    val old = KosabiReturnValueStatus.ProbeOutcome(supported = true, error = null, "<path>")
    val warnings = ArrayList<String>()
    val log: (String, Boolean) -> Unit = { t, w -> if (w) warnings.add(t) }
    assertTrue(KosabiAbiTask.unreadableUse(jar, true, old, null, log))
    assertTrue(KosabiAbiTask.unreadableUse(jar, true, old, null, log))
    assertEquals(1, warnings.size)
    assertTrue(warnings[0].contains("passing the option"))
    KosabiReturnValueNotices.clearForTests()
  }

  @Test
  fun isKosabiAbiTaskMatchesGradleDecoratedTask(@TempDir tmp: Path) {
    val project = ProjectBuilder.builder().withProjectDir(tmp.toFile()).build()
    val abiTask = project.tasks.register("kosabiAbi", KosabiAbiTask::class.java).get()
    val plainTask = project.tasks.register("plain", DefaultTask::class.java).get()
    assertNotEquals(KosabiAbiTask::class.java.name, abiTask.javaClass.name)
    assertTrue(KosabiReturnValueStatus.isKosabiAbiTask(abiTask))
    assertFalse(KosabiReturnValueStatus.isKosabiAbiTask(plainTask))
  }
}

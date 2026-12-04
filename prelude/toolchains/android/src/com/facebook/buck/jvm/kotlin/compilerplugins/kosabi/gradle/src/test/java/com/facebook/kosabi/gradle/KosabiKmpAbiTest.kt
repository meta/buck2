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
import java.util.jar.JarOutputStream
import org.gradle.testfixtures.ProjectBuilder
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir

class KosabiKmpAbiTest {
  @Test
  fun markerVersions() {
    assertEquals(1, KosabiKmpAbi.version("<path> (kosabi-kmp-abi-v1)"))
    assertEquals(12, KosabiKmpAbi.version("<path> (kosabi-kmp-abi-v12)"))
    assertEquals(0, KosabiKmpAbi.version("<path> (kosabi-kmp-abi-v0)"))
    assertNull(KosabiKmpAbi.version("<path>"))
    assertNull(KosabiKmpAbi.version("<path> (xkosabi-kmp-abi-v1)"))
    assertNull(KosabiKmpAbi.version("<path> (kosabi-kmp-abi-v1x)"))
  }

  @Test
  fun jarsThatCannotBeProbedFail(@TempDir tmp: Path) {
    val missing = tmp.resolve("missing.jar").toFile()
    assertTrue(KosabiKmpAbi.problem(missing, emptyList())!!.endsWith("does not exist"))
    // No processor class: the probe fails, and so does the check.
    val empty = tmp.resolve("empty.jar").toFile()
    JarOutputStream(Files.newOutputStream(empty.toPath())).use {}
    val problem = KosabiKmpAbi.problem(empty, emptyList())!!
    assertTrue(problem.contains("ClassNotFoundException"), problem)
  }

  @Test
  fun theProbeSourceAnswersForTheConfigurationCache(@TempDir tmp: Path) {
    val project = ProjectBuilder.builder().withProjectDir(tmp.resolve("p").toFile()).build()
    val empty = tmp.resolve("empty.jar").toFile()
    JarOutputStream(Files.newOutputStream(empty.toPath())).use {}
    val answer =
        project.providers
            .of(KosabiKmpAbi.ProbeSource::class.java) { s ->
              s.parameters.abiGenJar.set(empty.absolutePath)
              s.parameters.classpath.set(listOf(empty.absolutePath))
            }
            .get()
    assertTrue(answer.contains("ClassNotFoundException"), answer)
  }
}

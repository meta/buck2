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
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Test

class UnreadableProbeSampleTest {
  @Test
  fun aWritableRootHoldsTheSample() {
    val root = Files.createTempDirectory("probe-root")
    val fallback = Files.createTempDirectory("probe-fallback")
    val sample = KosabiAbiTask.unreadableProbeSample(root.toFile(), fallback.toFile())
    assertEquals(root.resolve(".gradle/kosabi").toFile(), sample.parentFile)
    assertEquals("<root> fun kosabiProbe 0-1 ctx=1\n", Files.readString(sample.toPath()))
  }

  @Test
  fun anUnwritableRootFallsBackToTheTaskDirectory() {
    val root = Files.createTempDirectory("probe-root")
    // A file where `.gradle` should be: no `.gradle/kosabi` can exist, whoever runs the test.
    Files.writeString(root.resolve(".gradle"), "")
    val fallback = Files.createTempDirectory("probe-fallback")
    val sample = KosabiAbiTask.unreadableProbeSample(root.toFile(), fallback.toFile())
    assertEquals(fallback.toFile(), sample.parentFile)
    assertEquals("<root> fun kosabiProbe 0-1 ctx=1\n", Files.readString(sample.toPath()))
  }

  @Test
  fun aFailedMoveLeavesNoTemporaryFile() {
    val root = Files.createTempDirectory("probe-root")
    val dir = root.resolve(".gradle/kosabi")
    // A non-empty directory where the sample should go: the move onto it fails.
    Files.createDirectories(dir.resolve("unreadable-declarations-probe.txt"))
    Files.writeString(dir.resolve("unreadable-declarations-probe.txt/x"), "")
    val fallback = Files.createTempDirectory("probe-fallback")
    val sample = KosabiAbiTask.unreadableProbeSample(root.toFile(), fallback.toFile())
    assertEquals(fallback.toFile(), sample.parentFile)
    assertEquals(
        listOf("unreadable-declarations-probe.txt"),
        Files.list(dir).use { s -> s.map { it.fileName.toString() }.toList() },
    )
  }

  @Test
  fun noWritableDirectoryThrowsForTheTaskToPassNoOption() {
    val root = Files.createTempDirectory("probe-root")
    Files.writeString(root.resolve(".gradle"), "")
    val fallback = Files.createTempFile("probe-fallback", ".file")
    assertThrows(IOException::class.java) {
      KosabiAbiTask.unreadableProbeSample(root.toFile(), fallback.toFile())
    }
  }
}

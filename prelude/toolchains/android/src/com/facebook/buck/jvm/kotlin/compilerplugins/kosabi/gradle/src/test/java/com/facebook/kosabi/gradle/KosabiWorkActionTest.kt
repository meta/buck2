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
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertSame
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
}

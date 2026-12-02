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
import java.lang.management.ManagementFactory
import java.lang.ref.WeakReference
import java.net.URLClassLoader
import java.nio.file.Files
import java.nio.file.Path
import java.util.Properties
import javax.management.ObjectName
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotSame
import org.junit.jupiter.api.Assertions.assertSame
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Assumptions.assumeTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir

class CompilerLoadersTest {

  @TempDir lateinit var tmpDir: Path

  /** The registry every copy of the plugin in this JVM shares. */
  private fun registry(): Map<*, *>? {
    val server = ManagementFactory.getPlatformMBeanServer()
    val name = ObjectName("com.facebook.kosabi.gradle:type=CompilerLoaders,layout=v1")
    if (!server.isRegistered(name)) return null
    return server.getAttribute(name, "Value") as Map<*, *>?
  }

  /**
   * A fresh copy of the plugin's classes, as Gradle loads one per distinct buildscript classpath
   * and again when it reloads that classpath for a later build; the rest comes from [parent].
   */
  private class PluginCopy(parent: ClassLoader) :
      URLClassLoader(
          arrayOf(CompilerLoaders::class.java.protectionDomain.codeSource.location),
          parent,
      ) {
    override fun loadClass(name: String, resolve: Boolean): Class<*> =
        synchronized(getClassLoadingLock(name)) {
          if (!name.startsWith("com.facebook.kosabi.gradle.")) return super.loadClass(name, resolve)
          findLoadedClass(name) ?: findClass(name)
        }

    /** `CompilerLoaders.load` of this copy: the loader, and whether it was created for the call. */
    fun load(classpath: List<File>): Pair<ClassLoader, Boolean> {
      val type = loadClass(CompilerLoaders::class.java.name)
      val loaded =
          type
              .getMethod("load", List::class.java)
              .invoke(type.getField("INSTANCE").get(null), classpath)
      return Pair(
          loaded.javaClass.getMethod("getLoader").invoke(loaded) as ClassLoader,
          loaded.javaClass.getMethod("getFresh").invoke(loaded) as Boolean,
      )
    }
  }

  private fun jar(name: String, bytes: Int = 16): File {
    val f = tmpDir.resolve(name)
    Files.write(f, ByteArray(bytes))
    return f.toFile()
  }

  @Test
  fun oneClasspathKeepsOneLoader() {
    val cp = listOf(jar("a.jar"), jar("b.jar"))
    assertSame(CompilerLoaders.get(cp), CompilerLoaders.get(ArrayList(cp)))
  }

  @Test
  fun theLoadersLiveInTheDaemonNotInThisClassesStatics() {
    // Every project that applies the plugin itself gets its own copy of this class; a map per
    // copy would load a cold compiler for each.
    val loader = CompilerLoaders.get(listOf(jar("daemon.jar")))
    val registry = registry()
    assertTrue(registry != null, "no shared registry in the JVM")
    assertTrue(registry!!.values.contains(loader), "the loader is not in the shared registry")
  }

  @Test
  fun theNextBuildReusesTheLoadersAfterGradleReloadsThePluginAndResetsTheSystemProperties() {
    // Between two builds of a daemon, Gradle replaces the system properties and may load the
    // plugin's classes again: neither may cost the next build a cold compiler.
    val cp = listOf(jar("nextBuild.jar"))
    val parent = CompilerLoadersTest::class.java.classLoader
    val (first, created) = PluginCopy(parent).use { it.load(cp) }
    assertTrue(created)
    val saved = System.getProperties()
    val next = Properties()
    for (key in saved.stringPropertyNames()) next.setProperty(key, saved.getProperty(key))
    System.setProperties(next)
    try {
      val (second, secondCreated) = PluginCopy(parent).use { it.load(cp) }
      assertFalse(secondCreated, "the next build created the compiler loader again")
      assertSame(first, second)
    } finally {
      System.setProperties(saved)
    }
  }

  @Test
  fun aCopyThatReusesALoaderIsNotKeptLoaded() {
    // Each build may load the plugin again; the registry must not keep every such copy alive.
    val parent = CompilerLoadersTest::class.java.classLoader
    val cp = listOf(jar("unpinned.jar"))
    val loader = PluginCopy(parent).use { it.load(cp).first }
    var copy: PluginCopy? = PluginCopy(parent)
    assertSame(loader, copy!!.load(cp).first)
    val gone = WeakReference<ClassLoader>(copy)
    copy.close()
    copy = null
    // An object nothing holds shows whether this JVM collects at all (-XX:+DisableExplicitGC).
    val canary = WeakReference(Any())
    for (i in 0 until 50) {
      if (gone.get() == null && canary.get() == null) break
      System.gc()
      Thread.sleep(20)
    }
    assumeTrue(canary.get() == null, "System.gc() collected nothing")
    assertTrue(gone.get() == null, "the registry keeps a copy of the plugin loaded")
  }

  @Test
  fun aJarRebuiltAtTheSamePathGetsItsOwnLoader() {
    val f = jar("rebuilt.jar")
    val first = CompilerLoaders.get(listOf(f))
    Files.write(f.toPath(), ByteArray(64))
    f.setLastModified(f.lastModified() + 4000)
    assertNotSame(first, CompilerLoaders.get(listOf(f)))
  }

  @Test
  fun theRegistryKeepsOnlyTheNewestLoaders() {
    for (i in 0..7) CompilerLoaders.get(listOf(jar("keep$i.jar", 16 + i)))
    assertEquals(4, registry()?.size, "the registry does not cap its loaders")
  }

  @Test
  fun theLoaderUsedLastSurvivesEviction() {
    val paths = (0..3).map { i -> listOf(jar("evict$i.jar", 128 + i)) }
    val loaders = paths.map { CompilerLoaders.get(it) }
    // The oldest by use, not by insertion: reading it again puts it last in line.
    val oldest = CompilerLoaders.get(paths[0])
    assertSame(loaders[0], oldest)
    CompilerLoaders.get(listOf(jar("evict4.jar", 140)))
    val held = registry()!!.values.toList()
    assertSame(oldest, CompilerLoaders.get(paths[0]), "the loader used last was evicted")
    assertFalse(held.contains(loaders[1]), "the loader used longest ago was kept")
  }
}

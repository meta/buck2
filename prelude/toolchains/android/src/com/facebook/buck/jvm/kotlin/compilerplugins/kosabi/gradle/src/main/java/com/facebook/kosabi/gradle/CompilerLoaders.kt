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
import java.net.MalformedURLException
import java.net.URLClassLoader
import java.util.AbstractMap
import java.util.LinkedHashMap
import javax.management.ObjectName
import javax.management.StandardMBean

/**
 * One classloader per compiler classpath for the life of the JVM (the Gradle daemon or a worker
 * process), so the compiler and the Kosabi plugins load and JIT once, as in the Kotlin daemon.
 * Gradle's classloader isolation builds a fresh loader per work item instead: every task then runs
 * a cold compiler, and parallel tasks exhaust class space.
 *
 * The loaders hang off the JVM, not off this class: a project that applies the plugin from its own
 * buildscript classpath gets its own copy of these classes, and Gradle may load them again for the
 * next build of a daemon, so a map held by any copy would load a cold compiler for each copy and
 * each build. The map is the value of an MBean of the platform MBean server ([NAME]), which the JVM
 * keeps until it is unregistered. The MBean, the map and its keys and values are JDK classes alone,
 * so every copy reads them and the map holds no class of any copy. A compiler loader does keep the
 * classloader that defined the copy that created it loaded, with every class on its classpath,
 * through the `AccessControlContext` that `URLClassLoader` records while the JDK carries a Security
 * Manager (up to JDK 23): at most [KEEP] such classloaders, however many builds the daemon runs.
 *
 * Other anchors do not hold: Gradle replaces the system properties between builds; a build service
 * ends with its build; a `java.security.Provider` needs a subclass, which pins the plugin copy that
 * defined it, and joins the provider list that every JCA lookup walks; a thread holds no map
 * without a subclass or a misused field. JMX clients of the daemon (`jconsole`) see the MBean.
 */
internal object CompilerLoaders {
  /** The MBean holding the map: a `java.util.Map.Entry` whose value is the map. */
  internal const val NAME = "com.facebook.kosabi.gradle:type=CompilerLoaders,layout=v1"

  /** Loaders kept: enough for the compiler lines a build uses, few enough to bound the heap. */
  internal const val KEEP = 4

  /**
   * The lock every copy of this class takes. The platform classloader is one object in the JVM; the
   * classes of this copy are not.
   */
  private val LOCK: Any = ClassLoader.getPlatformClassLoader()

  /** The shared map; call it under [LOCK]. */
  @Suppress("UNCHECKED_CAST")
  private fun registry(): MutableMap<List<String>, ClassLoader> {
    val server = ManagementFactory.getPlatformMBeanServer()
    val name = ObjectName(NAME)
    if (!server.isRegistered(name)) {
      val entry: Map.Entry<Any, Any> =
          AbstractMap.SimpleEntry<Any, Any>(NAME, LinkedHashMap<List<String>, ClassLoader>())
      server.registerMBean(StandardMBean(entry, Map.Entry::class.java), name)
    }
    return server.getAttribute(name, "Value") as MutableMap<List<String>, ClassLoader>
  }

  /** A compiler loader, and what the registry held when it was handed out. */
  internal class Loaded(val loader: ClassLoader, val fresh: Boolean, val count: Int)

  fun get(classpath: List<File>): ClassLoader = load(classpath).loader

  /** [get], with the registry's state at the moment it answered; for the ABI task's own log. */
  fun load(classpath: List<File>): Loaded {
    // Size and timestamp too: a jar rebuilt at the same path must not reuse the old classes.
    val key = classpath.map { f -> "${f.absolutePath}:${f.length()}:${f.lastModified()}" }
    synchronized(LOCK) {
      val LOADERS = registry()
      // Re-inserting keeps the map in use order, so eviction drops the loader used longest ago.
      val hit = LOADERS.remove(key)
      if (hit != null) {
        LOADERS[key] = hit
        return Loaded(hit, false, LOADERS.size)
      }
      val urls =
          classpath
              .map { f ->
                try {
                  f.toURI().toURL()
                } catch (e: MalformedURLException) {
                  throw IllegalArgumentException(e)
                }
              }
              .toTypedArray()
      val loader = URLClassLoader(urls, ClassLoader.getPlatformClassLoader())
      LOADERS[key] = loader
      while (LOADERS.size > KEEP) {
        // Dropped, never closed: a compile running on it in another thread would lose its
        // classes. Nothing else holds it, so the JVM collects it once that compile ends.
        LOADERS.remove(LOADERS.keys.first())
      }
      return Loaded(loader, true, LOADERS.size)
    }
  }
}

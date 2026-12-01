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
import java.net.MalformedURLException
import java.net.URLClassLoader
import java.util.concurrent.ConcurrentHashMap

/**
 * One classloader per compiler classpath for the life of the JVM (the Gradle daemon or a worker
 * process), so the compiler and the Kosabi plugins load and JIT once, as in the Kotlin daemon.
 * Gradle's classloader isolation builds a fresh loader per work item instead: every task then runs
 * a cold compiler, and parallel tasks exhaust class space.
 */
internal object CompilerLoaders {
  private val LOADERS = ConcurrentHashMap<List<String>, ClassLoader>()

  fun get(classpath: List<File>): ClassLoader {
    // Size and timestamp too: a jar rebuilt at the same path must not reuse the old classes.
    val key = classpath.map { f -> "${f.absolutePath}:${f.length()}:${f.lastModified()}" }
    return LOADERS.computeIfAbsent(key) {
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
      URLClassLoader(urls, ClassLoader.getPlatformClassLoader())
    }
  }
}

/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle;

import java.io.File;
import java.net.MalformedURLException;
import java.net.URL;
import java.net.URLClassLoader;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;

/**
 * One classloader per compiler classpath for the life of the JVM (the Gradle daemon or a worker
 * process), so the compiler and the Kosabi plugins load and JIT once, as in the Kotlin daemon.
 * Gradle's classloader isolation builds a fresh loader per work item instead: every task then runs
 * a cold compiler, and parallel tasks exhaust class space.
 */
final class CompilerLoaders {
  private static final Map<List<String>, ClassLoader> LOADERS = new ConcurrentHashMap<>();

  private CompilerLoaders() {}

  static ClassLoader get(List<File> classpath) {
    // Size and timestamp too: a jar rebuilt at the same path must not reuse the old classes.
    List<String> key =
        classpath.stream()
            .map(f -> f.getAbsolutePath() + ":" + f.length() + ":" + f.lastModified())
            .toList();
    return LOADERS.computeIfAbsent(
        key,
        k -> {
          URL[] urls =
              classpath.stream()
                  .map(
                      f -> {
                        try {
                          return f.toURI().toURL();
                        } catch (MalformedURLException e) {
                          throw new IllegalArgumentException(e);
                        }
                      })
                  .toArray(URL[]::new);
          return new URLClassLoader(urls, ClassLoader.getPlatformClassLoader());
        });
  }
}

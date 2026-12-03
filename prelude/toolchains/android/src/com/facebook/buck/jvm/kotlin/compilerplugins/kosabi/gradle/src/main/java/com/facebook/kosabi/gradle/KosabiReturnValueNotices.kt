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

/**
 * The `unknownReturnValueStatus` default, once per build: the warning that names the checker
 * modules, and the info that an abi-gen jar the default skips. Every ABI task asks; the first
 * answer carries the text and the rest get null.
 *
 * Plain system properties, not a build service: with the plugin jar on per-project buildscript
 * classpaths, each module loads its own copy of these classes, and a service registered by one copy
 * fails every other copy's task wiring with a classloader mismatch. The flags are JDK strings, so
 * every copy dedupes against the same entries, and Gradle replaces the properties between builds,
 * so the next build on a reused daemon warns again. The task actions that ask run in the daemon
 * under both `kosabi.isolation` modes. The lock every copy takes is the platform classloader, the
 * one object in the JVM that is not a class of some copy.
 */
internal object KosabiReturnValueNotices {
  private const val PREFIX = "com.facebook.kosabi.gradle.return-value-notices."
  private val LOCK: Any = ClassLoader.getPlatformClassLoader()

  /**
   * The warning for a checker-driven default, or null when it already went out (or no module uses
   * the checker). The caller logs the text.
   */
  fun checkersWarning(modules: Collection<String>): String? {
    if (modules.isEmpty()) return null
    synchronized(LOCK) {
      if (System.getProperty(PREFIX + "warned-checkers") != null) return null
      System.setProperty(PREFIX + "warned-checkers", "true")
    }
    return "kosabi: " +
        modules.sorted().joinToString(", ") +
        " compile with -Xreturn-value-checker: unknownReturnValueStatus defaults to mustUse " +
        "(override with -Dkosabi.unknownReturnValueStatus)."
  }

  /**
   * The info for a default the abi-gen jar does not support, or null when this jar was already
   * told. One line per jar path: modules on another compiler probe their own jars. When the probe
   * failed unexpectedly (not a jar that simply predates the option or the value), the line carries
   * that failure, so a falling-back build is diagnosable.
   */
  fun oldJarInfo(jar: File, value: String): String? {
    synchronized(LOCK) {
      if (System.getProperty(PREFIX + "jar:" + jar.absolutePath) != null) return null
      System.setProperty(PREFIX + "jar:" + jar.absolutePath, "true")
    }
    var text =
        "kosabi: " +
            jar.absolutePath +
            " does not support unknownReturnValueStatus=" +
            value +
            ": passing no option instead."
    probeError(jar.absolutePath)?.let { text += " Probe error: $it." }
    return text
  }

  /**
   * The warning for an abi-gen jar that lacks [option], or null when this jar was already named for
   * it in this build. It carries the probe's unexpected failure, if any.
   */
  fun lacksOptionWarning(jar: File, option: String, error: String?): String? {
    synchronized(LOCK) {
      val key = PREFIX + "lacks:" + option + ":" + jar.absolutePath
      if (System.getProperty(key) != null) return null
      System.setProperty(key, "true")
    }
    var text =
        "kosabi: " +
            jar.absolutePath +
            " lacks abi-gen's $option option (with shapes): passing no option instead."
    if (error != null) text += " Probe error: $error."
    return text
  }

  /**
   * The notice, once per build and jar, that [jar]'s `unreadableDeclarations` predates the rules
   * version `kosabi-unreadable-v2`; [passed] when the build set the property, so the option goes
   * in.
   */
  fun predatesUnreadableRules(jar: File, passed: Boolean): String? {
    synchronized(LOCK) {
      val key = PREFIX + "rules:" + passed + ":" + jar.absolutePath
      if (System.getProperty(key) != null) return null
      System.setProperty(key, "true")
    }
    val head =
        "kosabi: " +
            jar.absolutePath +
            "'s unreadableDeclarations option predates kosabi-unreadable-v2, so it can refuse a" +
            " call resolved to the very declaration its entry lists: "
    return head +
        if (passed) {
          "passing the option, as kosabi.unreadableDeclarations=true asks."
        } else {
          "passing no option instead (kosabi.unreadableDeclarations=true passes it)."
        }
  }

  /**
   * Records an unexpected probe failure for [oldJarInfo] to carry; first record wins. The probe
   * re-records its memoized failure on every call, so a reused daemon's build still carries it.
   */
  internal fun recordProbeError(jar: String, error: String) {
    synchronized(LOCK) {
      if (System.getProperty(PREFIX + "probe-error:" + jar) == null) {
        System.setProperty(PREFIX + "probe-error:" + jar, error)
      }
    }
  }

  /** The recorded probe failure for a jar, or null when the probe answered cleanly. */
  internal fun probeError(jar: String): String? {
    return System.getProperty(PREFIX + "probe-error:" + jar)
  }

  /**
   * The warning for a missing checker-modules record (a wiped `.gradle` on a configuration-cache
   * hit, which skips the recording), or null when it already went out. The build falls back to
   * `mustUse`, the safe value. The caller logs the text.
   */
  fun missingCheckerFile(path: String): String? {
    synchronized(LOCK) {
      if (System.getProperty(PREFIX + "missing-checker-file") != null) return null
      System.setProperty(PREFIX + "missing-checker-file", "true")
    }
    return "kosabi: checker-modules file missing ($path): assuming -Xreturn-value-checker " +
        "somewhere, unknownReturnValueStatus defaults to mustUse. Reconfigure to re-record."
  }

  /**
   * The warning for a build with no writable location for the checker-modules record, or null when
   * it already went out. The build falls back to `mustUse`, the safe value. The caller logs the
   * text.
   */
  fun unrecordedCheckers(): String? {
    synchronized(LOCK) {
      if (System.getProperty(PREFIX + "unrecorded-checkers") != null) return null
      System.setProperty(PREFIX + "unrecorded-checkers", "true")
    }
    return "kosabi: neither <root>/.gradle/kosabi nor <Gradle user home>/kosabi/checker-modules " +
        "is writable: cannot record -Xreturn-value-checker modules, unknownReturnValueStatus " +
        "defaults to mustUse (override with -Dkosabi.unknownReturnValueStatus)."
  }

  /** Forgets every entry; tests call it so cases stay hermetic. Builds never call it. */
  internal fun clearForTests() {
    synchronized(LOCK) {
      for (key in System.getProperties().stringPropertyNames()) {
        if (key.startsWith(PREFIX)) System.clearProperty(key)
      }
    }
  }
}

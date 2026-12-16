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
import java.io.IOException
import java.io.UncheckedIOException
import java.nio.file.Files
import java.nio.file.Path
import java.util.regex.Pattern

/**
 * The stand-in sources of a flat ABI: every sibling source the module's compile classpath reaches
 * (KosabiAliasesTask's sources.txt), but not a file with the same package and file name as one of
 * the module's own: the two would generate the same facade class.
 */
internal object StandIns {
  private val PACKAGE = Pattern.compile("^\\s*package\\s+([\\w.`]+)", Pattern.MULTILINE)

  fun collect(
      ownKotlin: Collection<File>,
      ownJava: Collection<File>,
      aliasDirs: Collection<File>,
  ): List<String> {
    try {
      val own = HashSet<String>()
      val ownKeys = HashSet<String>()
      for (f in ownKotlin) {
        own.add(f.absolutePath)
        ownKeys.add(key(f.toPath()))
      }
      for (f in ownJava) {
        own.add(f.absolutePath)
        ownKeys.add(key(f.toPath()))
      }
      val out = LinkedHashSet<String>()
      val dirs = ArrayList(aliasDirs)
      dirs.sort()
      for (d in dirs) {
        val list = d.toPath().resolve(KosabiAliasesTask.SOURCES)
        if (!Files.isRegularFile(list)) continue
        for (l in Files.readAllLines(list)) {
          if (l.isBlank() || own.contains(l)) continue
          val f = Path.of(l)
          if (!Files.isRegularFile(f) || ownKeys.contains(key(f))) continue
          out.add(l)
        }
      }
      return ArrayList(out)
    } catch (e: IOException) {
      throw UncheckedIOException(e)
    }
  }

  /** package/Name of each Java source's top-level class (from its file name). */
  fun javaTypes(javaSources: Collection<String>): Set<String> {
    val out = HashSet<String>()
    for (s in javaSources) {
      try {
        val f = Path.of(s)
        val m = PACKAGE.matcher(Files.readString(f))
        val pkg = if (m.find()) m.group(1).replace('.', '/') + "/" else ""
        val n = f.fileName.toString()
        out.add(pkg + n.substring(0, n.length - ".java".length))
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
    }
    return out
  }

  /** package/FileName of a source: its facade (Kotlin) or top-level class (Java). */
  private fun key(f: Path): String {
    val name = f.fileName.toString()
    val text = Files.readString(f)
    val m = PACKAGE.matcher(if (text.length > 20000) text.substring(0, 20000) else text)
    val pkg = if (m.find()) m.group(1).replace("`", "").replace('.', '/') else ""
    return "$pkg/$name"
  }
}

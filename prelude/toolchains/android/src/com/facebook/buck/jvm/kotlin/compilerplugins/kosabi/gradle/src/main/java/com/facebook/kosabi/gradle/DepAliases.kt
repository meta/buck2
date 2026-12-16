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

/** Copies sibling typealias summaries into the work dir, minus names the module declares itself. */
internal object DepAliases {
  private val PACKAGE = Pattern.compile("^package\\s+([\\w.`]+)", Pattern.MULTILINE)
  private val DECL =
      Pattern.compile(
          "^(?:[\\w@().\"]+\\s+)*(?:class|interface|object|typealias)\\s+(\\w+)",
          Pattern.MULTILINE,
      )
  private val ALIAS = Pattern.compile("typealias\\s+(\\w+)")

  fun write(ownSources: Collection<File>, aliasDirs: Collection<File>, out: Path): List<String> {
    try {
      val taken = HashSet<String>()
      for (f in ownSources) {
        val text = Files.readString(f.toPath())
        val pkg = pkg(text)
        val m = DECL.matcher(text)
        while (m.find()) taken.add("$pkg.${m.group(1)}")
      }
      Files.createDirectories(out)
      val written = ArrayList<String>()
      var n = 0
      for (dir in aliasDirs.stream().sorted().toList()) {
        if (!dir.isDirectory) continue
        val files =
            Files.list(dir.toPath()).use { s ->
              s.filter { f -> f.toString().endsWith(".kt") }.sorted().toList()
            }
        for (f in files) {
          val text = Files.readString(f)
          val pkg = pkg(text)
          val sb = StringBuilder()
          var any = false
          for (line in text.split("\n", limit = Int.MAX_VALUE)) {
            val a = ALIAS.matcher(line)
            if (line.contains("typealias ") && a.find()) {
              if (!taken.add("$pkg.${a.group(1)}")) continue
              any = true
            }
            sb.append(line).append('\n')
          }
          if (!any) continue
          val dst = out.resolve(String.format(java.util.Locale.ROOT, "D%05d_%s", n++, f.fileName))
          Files.writeString(dst, sb.toString())
          written.add(dst.toString())
        }
      }
      return written
    } catch (e: IOException) {
      throw UncheckedIOException(e)
    }
  }

  private fun pkg(text: String): String {
    val m = PACKAGE.matcher(text)
    return if (m.find()) m.group(1) else ""
  }
}

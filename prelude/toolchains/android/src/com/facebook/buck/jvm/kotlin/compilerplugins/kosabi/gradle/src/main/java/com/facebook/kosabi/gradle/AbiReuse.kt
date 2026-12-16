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
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardCopyOption

/**
 * Decides whether the last ABI jar still stands, and records what it was built from.
 *
 * It stands when the [ReuseKey] is unchanged and every changed classpath entry is a sibling ABI jar
 * whose changes ([ClassDelta]) name nothing the module's sources mention outside stripped bodies. A
 * changed external jar, an unreadable jar, or a changed operator convention (which sources use
 * without naming it: `a + b`, `by lazy`, destructuring) rebuilds.
 *
 * The state file lists the key and each classpath entry with its content hash; sibling ABI jars are
 * copied next to it, so the next run can diff against what this ABI was built from.
 */
internal object AbiReuse {
  private val OPERATORS = setOf(
      "plus",
      "minus",
      "times",
      "div",
      "rem",
      "mod",
      "rangeTo",
      "rangeUntil",
      "unaryPlus",
      "unaryMinus",
      "not",
      "inc",
      "dec",
      "contains",
      "get",
      "set",
      "invoke",
      "compareTo",
      "equals",
      "iterator",
      "next",
      "hasNext",
      "getValue",
      "setValue",
      "provideDelegate",
      "plusAssign",
      "minusAssign",
      "timesAssign",
      "divAssign",
      "remAssign",
      "modAssign",
  )

  data class Entry(val path: String, val hash: String, val snapshot: String)

  data class Decision(val reuse: Boolean, val why: String)

  fun decide(
      state: Path,
      abiJar: Path,
      src: String,
      classpath: List<File>,
      p: KosabiWorkAction.Params,
  ): Decision {
    if (!Files.exists(abiJar)) return Decision(false, "no ABI jar")
    val lines = read(state)
    if (lines == null || lines.isEmpty() || lines[0] != "src $src") {
      return Decision(false, if (lines == null) "no state" else "sources or settings changed")
    }
    val before = ArrayList<Entry>()
    for (l in lines.subList(1, lines.size)) {
      val f = l.split(" ", limit = 4)
      if (f.size != 4 || f[0] != "cp") return Decision(false, "bad state")
      before.add(Entry(f[3], f[1], f[2]))
    }
    if (before.size != classpath.size) return Decision(false, "classpath changed")
    val changed = HashSet<String>()
    val projectJars = ArrayList<Path>()
    for (f in classpath) {
      if (isSiblingAbi(f)) projectJars.add(f.toPath())
    }
    var changedJars = 0
    for (i in classpath.indices) {
      val f = classpath[i]
      val e = before[i]
      if (e.path != f.absolutePath) return Decision(false, "classpath changed")
      if (e.hash == ReuseKey.contentHash(f)) continue
      changedJars++
      if (e.snapshot == "-") return Decision(false, "changed: ${f.name}")
      val names =
          ClassDelta.names(state.resolveSibling(e.snapshot), f.toPath(), projectJars)
              ?: return Decision(false, "unreadable: $f")
      changed.addAll(names)
    }
    for (n in changed) {
      if (n.startsWith(ClassDelta.REBUILD)) return Decision(false, n.substring(1))
      if (OPERATORS.contains(n)) return Decision(false, "operator changed: $n")
    }
    val ids = ReuseKey.identifiers(p)
    for (n in changed) {
      if (ids.contains(n)) return Decision(false, "uses changed name: $n")
    }
    return Decision(true, "$changedJars jars changed, ${changed.size} names, none used")
  }

  /** A sibling's Kosabi ABI jar: the only classpath entries the delta reads. */
  fun isSiblingAbi(f: File): Boolean {
    val p = f.toPath()
    return f.isFile &&
        p.fileName.toString() == "abi.jar" &&
        p.parent != null &&
        p.parent.fileName.toString() == "kosabi"
  }

  fun record(state: Path, src: String, classpath: List<File>) {
    val snaps = state.resolveSibling(state.fileName.toString() + ".cp")
    KosabiWorkAction.deleteRecursively(snaps)
    try {
      Files.createDirectories(snaps)
      val sb = StringBuilder("src ").append(src).append('\n')
      for (i in classpath.indices) {
        val f = classpath[i]
        var snapshot = "-"
        if (isSiblingAbi(f)) {
          val copy = snaps.resolve("$i.jar")
          Files.copy(
              f.toPath(),
              copy,
              StandardCopyOption.REPLACE_EXISTING,
              StandardCopyOption.COPY_ATTRIBUTES,
          )
          snapshot = state.parent.relativize(copy).toString()
        }
        sb.append("cp ")
            .append(ReuseKey.contentHash(f))
            .append(' ')
            .append(snapshot)
            .append(' ')
            .append(f.absolutePath)
            .append('\n')
      }
      Files.writeString(state, sb.toString(), StandardCharsets.UTF_8)
    } catch (e: IOException) {
      throw UncheckedIOException(e)
    }
  }

  private fun read(f: Path): List<String>? {
    try {
      return if (Files.exists(f)) Files.readAllLines(f, StandardCharsets.UTF_8) else null
    } catch (e: IOException) {
      throw UncheckedIOException(e)
    }
  }
}

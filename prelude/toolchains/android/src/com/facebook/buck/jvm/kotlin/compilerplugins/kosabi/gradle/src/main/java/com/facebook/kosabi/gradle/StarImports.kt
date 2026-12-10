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
import java.util.TreeSet
import java.util.jar.JarFile
import java.util.regex.Pattern

/**
 * Names, for the flat Kosabi passes, the sibling classes a source reaches through a star import.
 *
 * A flat ABI sees no sibling outputs. For `import org.example.*` and a use of `Foo`, stubsgen
 * cannot tell whether `Foo` lives in `org.example` or in the file's own package, so it stubs it in
 * the wrong one or not at all, and the ABI carries `error/NonExistentClass`. Each module lists its
 * top-level classes ([KosabiAliasesTask.CLASSIFIERS]); a consumer file gets `import
 * org.example.Foo` for each such name it mentions, on the line of the star import (line numbers,
 * which kept inline bodies carry, stay put). Only the Kosabi passes read the rewritten copy; the
 * compile reads the original.
 *
 * A name is added only when the explicit import resolves exactly as the star import did: the file
 * neither imports the name explicitly nor finds it in its own package (both outrank star imports),
 * and exactly one of the file's star-imported packages, sibling or classpath, has it.
 */
internal object StarImports {
  private val PACKAGE = Pattern.compile("^package\\s+([\\w.`]+)", Pattern.MULTILINE)
  private val IMPORT =
      Pattern.compile(
          "^import\\s+([\\w.`]+?)(\\.\\*)?(?:\\s+as\\s+(\\w+))?\\s*;?[ \\t]*(?://.*)?$",
          Pattern.MULTILINE,
      )
  internal val KOTLIN_DECL =
      Pattern.compile(
          "^((?:@[\\w.]+(?:\\([^)\\n]*\\))?\\s+|(?:public|internal|private|protected|expect|" +
              "actual|abstract|open|final|sealed|data|enum|annotation|value|inline|fun|" +
              "external|inner)\\s+)*)" +
              "(?:class|interface|object|typealias)\\s+(\\w+)",
          Pattern.MULTILINE,
      )
  internal val JAVA_DECL =
      Pattern.compile(
          "^((?:@[\\w.]+(?:\\([^)\\n]*\\))?\\s+|(?:public|abstract|final|sealed|" +
              "non-sealed|strictfp)\\s+)*)" +
              "(?:class|interface|enum|record|@interface)\\s+(\\w+)",
          Pattern.MULTILINE,
      )
  private val IDENT = Pattern.compile("\\b[A-Za-z_][\\w]*\\b")

  /** Top-level classes a Kotlin source declares that other files can import: `pkg\tName` lines. */
  fun kotlinClassifiers(text: String): List<String> = kotlinClassifiers(text, mask(text))

  internal fun kotlinClassifiers(text: String, masked: String): List<String> {
    val out = ArrayList<String>()
    val pkg = pkg(text)
    val m = KOTLIN_DECL.matcher(masked)
    while (m.find()) {
      if (!m.group(1).contains("private")) out.add("$pkg\t${m.group(2)}")
    }
    return out
  }

  /** Public top-level types of a Java source, as [kotlinClassifiers]. */
  fun javaClassifiers(text: String): List<String> {
    val out = ArrayList<String>()
    val pkg = pkg(text)
    val m = JAVA_DECL.matcher(mask(text))
    while (m.find()) {
      if (m.group(1).contains("public")) out.add("$pkg\t${m.group(2)}")
    }
    return out
  }

  /**
   * Returns the source paths for the Kosabi passes: a rewritten copy under [out] for each file that
   * gains imports, the original otherwise.
   */
  fun rewrite(
      own: Collection<File>,
      indexDirs: Collection<File>,
      classpath: Collection<File>,
      out: Path,
  ): MutableList<String> {
    try {
      val siblings = HashMap<String, MutableSet<String>>()
      for (dir in indexDirs) {
        val f = dir.toPath().resolve(KosabiAliasesTask.CLASSIFIERS)
        if (!Files.isRegularFile(f)) continue
        for (l in Files.readAllLines(f)) {
          val t = l.indexOf('\t')
          if (t > 0) {
            siblings.getOrPut(l.substring(0, t)) { HashSet() }.add(l.substring(t + 1))
          }
        }
      }
      val result = ArrayList<String>()
      if (siblings.isEmpty()) {
        for (f in own) result.add(f.absolutePath)
        return result
      }
      val mine = HashMap<String, MutableSet<String>>()
      val texts = HashMap<File, String>()
      val maskedTexts = HashMap<File, String>()
      for (f in own) {
        val text = Files.readString(f.toPath())
        val masked = mask(text)
        texts[f] = text
        maskedTexts[f] = masked
        for (l in kotlinClassifiers(text, masked)) {
          val t = l.indexOf('\t')
          mine.getOrPut(l.substring(0, t)) { HashSet() }.add(l.substring(t + 1))
        }
      }
      var cp: ClasspathIndex? = null
      val cpProvider = { cp ?: ClasspathIndex(classpath).also { cp = it } }
      var n = 0
      for (f in own) {
        val text = texts[f]!!
        val masked = maskedTexts[f]!!
        val rewritten = rewriteOne(text, siblings, mine, cpProvider, masked)
        if (rewritten == null) {
          result.add(f.absolutePath)
          continue
        }
        val dest = out.resolve(String.format(java.util.Locale.ROOT, "S%04d", n++)).resolve(f.name)
        Files.createDirectories(dest.parent)
        Files.writeString(dest, rewritten)
        result.add(dest.toString())
      }
      return result
    } catch (e: IOException) {
      throw UncheckedIOException(e)
    }
  }

  /** The text with the added imports, or null when nothing is added. */
  fun rewriteOne(
      text: String,
      siblings: Map<String, Set<String>>,
      mine: Map<String, Set<String>>,
      cp: ClasspathIndex,
  ): String? = rewriteOne(text, siblings, mine, { cp }, mask(text))

  internal fun rewriteOne(
      text: String,
      siblings: Map<String, Set<String>>,
      mine: Map<String, Set<String>>,
      cpProvider: () -> ClasspathIndex,
      masked: String,
  ): String? {
    if (!masked.contains(".*")) return null
    val pkg = pkg(text)
    val explicit = HashSet<String>()
    val stars = ArrayList<String>()
    val starLineEnds = ArrayList<IntArray>()
    val im = IMPORT.matcher(masked)
    while (im.find()) {
      val path = im.group(1).replace("`", "")
      if (im.group(2) != null) {
        stars.add(path)
        starLineEnds.add(intArrayOf(im.end(2)))
      } else {
        explicit.add(
            if (im.group(3) != null) im.group(3) else path.substring(path.lastIndexOf('.') + 1),
        )
      }
    }
    if (stars.isEmpty() || stars.none { siblings.containsKey(it) }) return null
    val used = HashSet<String>()
    val id = IDENT.matcher(masked)
    while (id.find()) used.add(id.group())
    var cp: ClasspathIndex? = null
    val add = HashMap<Int, MutableSet<String>>()
    for (name in used) {
      if (explicit.contains(name)) continue
      var provider = -1
      var siblingProviders = 0
      for (i in stars.indices) {
        if (has(siblings, stars[i], name)) {
          siblingProviders++
          provider = i
          if (siblingProviders > 1) break
        }
      }
      if (siblingProviders != 1) continue
      if (has(mine, stars[provider], name)) continue
      if (has(siblings, pkg, name) || has(mine, pkg, name)) continue
      val index = cp ?: cpProvider().also { cp = it }
      if (index.has(pkg, name)) continue
      var otherProvider = false
      for (i in stars.indices) {
        if (i == provider) continue
        val s = stars[i]
        if (has(mine, s, name) || index.has(s, name)) {
          otherProvider = true
          break
        }
      }
      if (!otherProvider) {
        add.getOrPut(provider) { TreeSet() }.add(stars[provider] + "." + name)
      }
    }
    if (add.isEmpty()) return null
    val sb = StringBuilder(text)
    val order = ArrayList(add.keys)
    order.sortWith { a, b -> starLineEnds[b][0].compareTo(starLineEnds[a][0]) }
    for (i in order) {
      val ins = StringBuilder()
      for (fq in add[i]!!) ins.append("; import ").append(fq)
      sb.insert(starLineEnds[i][0], ins)
    }
    return sb.toString()
  }

  private fun has(index: Map<String, Set<String>>, pkg: String, name: String): Boolean {
    val s = index[pkg]
    return s != null && s.contains(name)
  }

  internal fun pkg(text: String): String {
    val m = PACKAGE.matcher(text)
    return if (m.find()) m.group(1).replace("`", "") else ""
  }

  /** Blanks comments and string literals (same length), so scans see code only. */
  internal fun mask(text: String): String {
    val out = text.toCharArray()
    var i = 0
    val n = text.length
    while (i < n) {
      var j: Int
      if (text.startsWith("//", i)) {
        j = text.indexOf('\n', i)
        if (j < 0) j = n
      } else if (text.startsWith("/*", i)) {
        j = text.indexOf("*/", i + 2)
        j = if (j < 0) n else j + 2
      } else if (text.startsWith("\"\"\"", i)) {
        j = text.indexOf("\"\"\"", i + 3)
        j = if (j < 0) n else j + 3
      } else if (text[i] == '"' || text[i] == '\'') {
        val q = text[i]
        j = i + 1
        while (j < n && text[j] != q && text[j] != '\n') j += if (text[j] == '\\') 2 else 1
        j = Math.min(j + 1, n)
      } else {
        i++
        continue
      }
      for (k in i until j) if (out[k] != '\n') out[k] = ' '
      i = j
    }
    return String(out)
  }

  /** Which classpath packages hold a top-level class of a given name (jar entries, JDK modules). */
  internal open class ClasspathIndex(classpath: Collection<File>) {
    /** Jar entry sets, per path, size and modification time, for the daemon's lifetime. */
    private companion object {
      private val JARS = java.util.concurrent.ConcurrentHashMap<String, Set<String>>()
    }

    private val entries = HashSet<String>()

    init {
      for (f in classpath) {
        if (f.isFile && f.name.endsWith(".jar")) {
          val key = "${f.absolutePath}:${f.length()}:${f.lastModified()}"
          entries.addAll(JARS.computeIfAbsent(key) { jarClasses(f) })
        } else if (f.isDirectory) {
          try {
            Files.walk(f.toPath()).use { s ->
              s.filter { p ->
                    p.toString().endsWith(".class") && !p.fileName.toString().contains("\$")
                  }
                  .forEach { p ->
                    val r = f.toPath().relativize(p).toString().replace(File.separatorChar, '/')
                    entries.add(r.substring(0, r.length - 6))
                  }
            }
          } catch (e: IOException) {
            // An unreadable directory provides nothing.
          }
        }
      }
    }

    private fun jarClasses(f: File): Set<String> {
      val out = HashSet<String>()
      try {
        JarFile(f).use { j ->
          j.stream().forEach { e ->
            val n = e.name
            if (n.endsWith(".class") && !n.contains("\$")) out.add(n.substring(0, n.length - 6))
          }
        }
      } catch (e: IOException) {
        // An unreadable jar provides nothing; the stubs fall back to their default package.
      }
      return out
    }

    open fun has(pkg: String, name: String): Boolean {
      val key = (if (pkg.isEmpty()) "" else pkg.replace('.', '/') + "/") + name
      // The JDK's own packages (java.*, javax.*, jdk.*, org.w3c.*, ...) come from its modules.
      return entries.contains(key) ||
          (isPlatformPackage(pkg) &&
              ClassLoader.getPlatformClassLoader().getResource("$key.class") != null)
    }
  }

  internal fun isPlatformPackage(pkg: String): Boolean =
      pkg.startsWith("java.") ||
          pkg.startsWith("javax.") ||
          pkg.startsWith("jdk.") ||
          pkg.startsWith("org.w3c.") ||
          pkg.startsWith("org.xml.") ||
          pkg.startsWith("org.ietf.") ||
          pkg.startsWith("org.omg.") ||
          pkg.startsWith("org.jcp.") ||
          pkg.startsWith("com.sun.") ||
          pkg.startsWith("sun.") ||
          pkg == "netscape.javascript" ||
          pkg.startsWith("netscape.javascript.")
}

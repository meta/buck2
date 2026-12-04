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
import java.util.Collections
import java.util.HexFormat
import java.util.TreeSet
import java.util.concurrent.ConcurrentHashMap
import java.util.zip.ZipFile
import kotlin.metadata.jvm.KotlinClassMetadata
import kotlin.metadata.jvm.Metadata as makeMetadata
import org.gradle.api.file.ConfigurableFileCollection
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.ListProperty
import org.gradle.api.provider.ValueSource
import org.gradle.api.provider.ValueSourceParameters

/**
 * Checks a `kosabi.abiClasspathSubstitutions` jar against the sources of the project it replaces,
 * before that project compiles.
 *
 * An ABI that reads the jar sees only the jar's declarations. A top-level class, interface, object
 * or typealias that the project's sources declare and the jar lacks is an unresolved type in every
 * ABI whose sources use it. Such a module reads the project's own output instead (it waits for that
 * compile); the modules that do not use those declarations keep the jar.
 *
 * The check is over-approximate where that only costs waiting: a module uses a declaration when its
 * sources hold the declaration's simple name as a word. It covers top-level classifiers only; the
 * README lists what it does not see.
 */
internal object Substitutions {
  private val KT_PACKAGE = Regex("""^package\s+([\w.`]+)""")

  // A top-level declaration starts in column 0; nested ones are indented.
  // An annotation argument list may hold strings and one level of nested parentheses.
  private const val ARGS = """\((?:[^()"]|"(?:[^"\\]|\\.)*"|\((?:[^()"]|"(?:[^"\\]|\\.)*")*\))*\)"""
  private val KT_DECL = Regex(
      """^((?:(?:public|internal|private|protected|abstract|open|final|sealed|data|enum|""" +
          """annotation|inner|value|inline|fun|expect|actual|external|@[\w.:]+(?:""" +
          ARGS +
          """)?)\s+)*)(class|interface|object|typealias)\s+`?(\w+)`?""",
  )
  private val EXPECT = Regex("""\bexpect\b""")
  private val JAVA_PACKAGE = Regex("""^package\s+([\w.]+)\s*;""")
  private val JAVA_DECL = Regex(
      """^(?:(?:public|final|abstract|sealed|non-sealed|strictfp|@[\w.]+(?:""" +
          ARGS +
          """)?)\s+)*(class|interface|enum|record|@interface)\s+(\w+)""",
  )

  /** Per source file: the SHA-256 of its content and its declarations. */
  private val DECLARED = ConcurrentHashMap<String, Pair<String, List<String>>>()

  /**
   * The top-level classifiers one Kotlin or Java source declares, as `a.b.C`. An `expect`
   * declaration declares nothing on the JVM: its `actual` does.
   */
  fun declared(file: File): List<String> {
    val name = file.name
    val kotlin = name.endsWith(".kt")
    if (!kotlin && !name.endsWith(".java")) return emptyList()
    val bytes = read(file)
    val md = SignatureHash.sha256()
    md.update(bytes)
    val stamp = HexFormat.of().formatHex(md.digest())
    val cached = DECLARED[file.absolutePath]
    if (cached != null && cached.first == stamp) return cached.second
    val out = ArrayList<String>()
    var pkg = ""
    // Decoded with replacement: a source that is not UTF-8 must not fail the configuration.
    for (line in String(bytes, StandardCharsets.UTF_8).lines()) {
      if (kotlin) {
        val p = KT_PACKAGE.find(line)
        if (p != null) {
          pkg = p.groupValues[1].replace("`", "")
          continue
        }
        val d = KT_DECL.find(line) ?: continue
        if (EXPECT.containsMatchIn(d.groupValues[1])) continue
        out.add(qualified(pkg, d.groupValues[3]))
      } else {
        val p = JAVA_PACKAGE.find(line)
        if (p != null) {
          pkg = p.groupValues[1]
          continue
        }
        val d = JAVA_DECL.find(line) ?: continue
        out.add(qualified(pkg, d.groupValues[2]))
      }
    }
    DECLARED[file.absolutePath] = Pair(stamp, out)
    return out
  }

  private fun qualified(pkg: String, name: String): String {
    return if (pkg.isEmpty()) name else "$pkg.$name"
  }

  /**
   * The classifiers of [declared] that [jar] lacks: no class file, no typealias in its metadata,
   * and no entry in its `.kotlin_builtins` (the standard library's built-in types, such as
   * `kotlin.Int`, have no class file of their own).
   */
  fun missing(declared: Set<String>, jar: File): Set<String> {
    if (declared.isEmpty()) return emptySet()
    val classes =
        ClassDelta.read(jar.toPath())
            ?: throw IllegalStateException("kosabi: cannot read the classes of $jar")
    val present = HashSet<String>()
    for ((name, info) in classes) {
      present.add(name.replace('/', '.'))
      val raw = info.metadata ?: continue
      if (raw.k != 2 && raw.k != 5) continue
      // A facade moved by @file:JvmPackageName keeps its Kotlin package in the metadata.
      val pkg = if (raw.pn.isNullOrEmpty()) packageOf(name) else raw.pn.replace('/', '.')
      for (alias in typeAliases(raw)) {
        present.add(qualified(pkg, alias))
      }
    }
    val builtins = builtins(jar)
    val out = TreeSet<String>()
    for (d in declared) {
      if (present.contains(d)) continue
      val table = builtins[packageOf(d.replace('.', '/'))]
      if (table != null && holdsString(table, d.substringAfterLast('.'))) continue
      out.add(d)
    }
    return out
  }

  /**
   * The declarations of [missing] that [sources] use: those whose simple name the sources hold as a
   * word. Sorted.
   */
  fun used(sources: Iterable<File>, missing: Collection<String>): List<String> {
    if (missing.isEmpty()) return emptyList()
    val bySimpleName = HashMap<String, MutableList<String>>()
    for (m in missing) bySimpleName.getOrPut(m.substringAfterLast('.')) { ArrayList() }.add(m)
    val pattern =
        Regex("""\b(""" + bySimpleName.keys.joinToString("|") { Regex.escape(it) } + """)\b""")
    val out = TreeSet<String>()
    for (f in sources) {
      if (!f.name.endsWith(".kt") && !f.name.endsWith(".java")) continue
      val text = String(read(f), StandardCharsets.UTF_8)
      for (m in pattern.findAll(text)) out.addAll(bySimpleName.getValue(m.value))
      if (out.size == missing.size) break
    }
    return ArrayList(out)
  }

  private fun read(f: File): ByteArray {
    try {
      return Files.readAllBytes(f.toPath())
    } catch (e: IOException) {
      throw UncheckedIOException(e)
    }
  }

  /** `a/b/C` -> `a.b`, `a/b` -> `a`. */
  private fun packageOf(internalName: String): String {
    val i = internalName.lastIndexOf('/')
    return if (i < 0) "" else internalName.substring(0, i).replace('/', '.')
  }

  private fun typeAliases(raw: KotlinDecls.Raw): List<String> {
    try {
      val md = makeMetadata(raw.k, raw.mv, raw.d1, raw.d2, raw.xs, raw.pn, raw.xi)
      val m = KotlinClassMetadata.readLenient(md)
      val pkg =
          when (m) {
            is KotlinClassMetadata.FileFacade -> m.kmPackage
            is KotlinClassMetadata.MultiFileClassPart -> m.kmPackage
            else -> return emptyList()
          }
      return pkg.typeAliases.map { it.name }
    } catch (e: RuntimeException) {
      // Unreadable metadata hides its typealiases: they count as missing, which costs waiting.
      return emptyList()
    }
  }

  /** Package (`a.b`) to the bytes of its `.kotlin_builtins` file. */
  private fun builtins(jar: File): Map<String, ByteArray> {
    val out = HashMap<String, ByteArray>()
    try {
      ZipFile(jar).use { z ->
        for (e in Collections.list(z.entries())) {
          if (!e.name.endsWith(".kotlin_builtins")) continue
          out[packageOf(e.name)] = z.getInputStream(e).use { it.readAllBytes() }
        }
      }
    } catch (e: IOException) {
      throw UncheckedIOException(e)
    }
    return out
  }

  /** The protobuf string table of a builtins file holds [s] as one string (field 1). */
  private fun holdsString(table: ByteArray, s: String): Boolean {
    val bytes = s.toByteArray(StandardCharsets.UTF_8)
    if (bytes.size > 127) return false
    val needle = ByteArray(bytes.size + 2)
    needle[0] = 0x0a
    needle[1] = bytes.size.toByte()
    System.arraycopy(bytes, 0, needle, 2, bytes.size)
    outer@ for (i in 0..table.size - needle.size) {
      for (j in needle.indices) if (table[i + j] != needle[j]) continue@outer
      return true
    }
    return false
  }

  /**
   * The classifiers a substituted project's main sources declare that its substitution jar lacks.
   */
  abstract class Missing : ValueSource<List<String>, Missing.Params> {
    interface Params : ValueSourceParameters {
      val sources: ConfigurableFileCollection
      val jar: RegularFileProperty
    }

    override fun obtain(): List<String> {
      val declared = HashSet<String>()
      for (f in parameters.sources.files) declared.addAll(declared(f))
      return ArrayList(missing(declared, parameters.jar.get().asFile))
    }
  }

  /** The paths of [Params.sources]' files, sorted. */
  abstract class SourceFiles : ValueSource<List<String>, SourceFiles.Params> {
    interface Params : ValueSourceParameters {
      val sources: ConfigurableFileCollection
    }

    override fun obtain(): List<String> {
      return parameters.sources.files.map { it.path }.sorted()
    }
  }

  /** The names of [Params.missing] that one module's sources use. */
  abstract class Used : ValueSource<List<String>, Used.Params> {
    interface Params : ValueSourceParameters {
      val sources: ConfigurableFileCollection
      val missing: ListProperty<String>
    }

    override fun obtain(): List<String> {
      return used(parameters.sources.files, parameters.missing.get())
    }
  }
}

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

import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.util.HexFormat
import java.util.Locale
import java.util.TreeSet
import java.util.regex.Pattern
import org.gradle.api.DefaultTask
import org.gradle.api.file.ConfigurableFileCollection
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.Property
import org.gradle.api.tasks.CacheableTask
import org.gradle.api.tasks.IgnoreEmptyDirectories
import org.gradle.api.tasks.Input
import org.gradle.api.tasks.InputFiles
import org.gradle.api.tasks.Internal
import org.gradle.api.tasks.Optional
import org.gradle.api.tasks.OutputDirectory
import org.gradle.api.tasks.OutputFile
import org.gradle.api.tasks.PathSensitive
import org.gradle.api.tasks.PathSensitivity
import org.gradle.api.tasks.TaskAction

/**
 * Writes this module's public top-level typealiases as Kosabi stub sources (parse-free text scan).
 *
 * A flat Kosabi ABI sees no sibling outputs, so stubsgen turns a sibling's typealias (http4k's
 * `HttpHandler = (Request) -> Response`) into a class stub and the ABI names a class that does not
 * exist. Consumers add these files to both Kosabi passes: stubsgen then sees a declared alias, and
 * abi-gen drops the files from its output because they carry the stub marker.
 */
@CacheableTask
abstract class KosabiAliasesTask : DefaultTask() {
  companion object {
    /** The marker abi-gen recognises as the first line of a stub source (StubUtils.STUB_MARKUP). */
    internal const val STUB_MARKUP = "// A stub @g" + "enerated by Kosabi"

    /** The module's top-level classes, `package\tName` per line, for consumers' star imports. */
    internal const val CLASSIFIERS = "classifiers.txt"

    /** The module's Kotlin and Java source paths, one per line, for consumers' stand-in sources. */
    internal const val SOURCES = "sources.txt"

    /**
     * The module's value classes and its typealiases to them, `package.SimpleName` per line: a flat
     * consumer has them only as stubs, and abi-gen refuses a stub of one in a signature.
     */
    internal const val VALUE_CLASSES = "value-classes.txt"

    private val VALUE_CLASS =
        Pattern.compile("(?:^|[\\s(])(?:value|inline)\\s+class\\s+(\\w+)", Pattern.MULTILINE)
    private val ALIAS_TARGET = Pattern.compile("typealias\\s+(\\w+)(?:<[^=]*>)?\\s*=\\s*([\\w.]+)")

    /** The simple names of the value classes [text] declares, nested ones included. */
    internal fun valueClasses(text: String): List<String> = valueClassLines(text).map { it.first }

    private val PRIMITIVES =
        setOf("Boolean", "Byte", "Char", "Short", "Int", "Long", "Float", "Double") +
            setOf("UByte", "UShort", "UInt", "ULong")
    private val UNDERLYING =
        Pattern.compile("^\\s*\\((?:[^:()]*\\s)?val\\s+\\w+\\s*:\\s*([\\w.]+\\??)\\s*\\)")

    /**
     * Each value class of [text] with whether its nullable form is boxed: its one-line primary
     * constructor shows a primitive or nullable underlying type. Anything else counts as unboxed.
     */
    internal fun valueClassLines(text: String): List<Pair<String, Boolean>> {
      val result = ArrayList<Pair<String, Boolean>>()
      for (line in codeOnly(text).split("\n")) {
        val code = stripComment(line)
        val m = VALUE_CLASS.matcher(code)
        while (m.find()) {
          val rest =
              code
                  .substring(m.end())
                  .replace(Regex("^\\s*(?:private|internal|public|protected)?\\s*constructor"), "")
          val u = UNDERLYING.matcher(rest)
          val type = if (u.find()) u.group(1) else ""
          result.add(
              m.group(1) to (type.endsWith("?") || type.substringAfterLast('.') in PRIMITIVES),
          )
        }
      }
      return result
    }

    /** The typealiases of [text] whose target's simple name is in [valueClasses]. */
    internal fun valueClassAliases(text: String, valueClasses: Set<String>): List<String> {
      val result = ArrayList<String>()
      for (decl in aliases(text)) {
        val m = ALIAS_TARGET.matcher(decl)
        if (m.find() && m.group(2).substringAfterLast('.') in valueClasses) result.add(m.group(1))
      }
      return result
    }

    private val PACKAGE = Pattern.compile("^package\\s+([\\w.`]+)", Pattern.MULTILINE)
    private val IMPORT = Pattern.compile("^import\\s+[^\\n]+$", Pattern.MULTILINE)
    private val ALIAS_START =
        Pattern.compile(
            "^((?:@[\\w.]+(?:\\([^)]*\\))?\\s+|public\\s+|actual\\s+)*)typealias\\s+(\\w+)",
        )

    /** Public top-level typealias declarations, each joined into one line. */
    internal fun aliases(text: String): List<String> {
      val result = ArrayList<String>()
      val lines = text.split("\n", limit = Int.MAX_VALUE)
      var i = 0
      while (i < lines.size) {
        val line = lines[i]
        if (!ALIAS_START.matcher(line).find()) {
          // top level only: no leading indent
          i++
          continue
        }
        val decl = StringBuilder(stripComment(line))
        var depth = depth(decl)
        while ((depth > 0 || endsOpen(decl)) && i + 1 < lines.size) {
          i++
          decl.append(' ').append(stripComment(lines[i]).trim())
          depth = depth(decl)
        }
        result.add(decl.toString().trim())
        i++
      }
      return result
    }

    private val NON_CODE =
        Regex("(?s)//[^\\n]*|/\\*.*?\\*/|\"\"\".*?\"\"\"|\"(?:\\\\.|[^\"\\\\\\n])*\"")

    /** [text] without comments and string literals; line breaks inside them are kept. */
    private fun codeOnly(text: String): String =
        NON_CODE.replace(text) { m -> "\n".repeat(m.value.count { it == '\n' }) }

    private fun stripComment(s: String): String {
      val c = s.indexOf("//")
      return if (c >= 0) s.substring(0, c) else s
    }

    private fun endsOpen(s: CharSequence): Boolean {
      val t = s.toString().trim()
      return t.endsWith("=") ||
          t.endsWith("->") ||
          t.endsWith(",") ||
          t.endsWith("<") ||
          t.endsWith("(")
    }

    private fun depth(s: CharSequence): Int {
      var d = 0
      for (i in 0 until s.length) {
        val c = s[i]
        if (c == '(' || c == '<' || c == '[') d++
        else if (c == ')' || c == ']') d-- else if (c == '>' && (i == 0 || s[i - 1] != '-')) d--
      }
      return d
    }
  }

  @get:InputFiles
  @get:IgnoreEmptyDirectories
  @get:PathSensitive(PathSensitivity.RELATIVE)
  abstract val sources: ConfigurableFileCollection

  /** The module's Java sources: their public top-level types go into [CLASSIFIERS]. */
  @get:InputFiles
  @get:IgnoreEmptyDirectories
  @get:PathSensitive(PathSensitivity.RELATIVE)
  abstract val javaSources: ConfigurableFileCollection

  @get:OutputDirectory abstract val outputDir: DirectoryProperty

  /** The module's public top-level functions and properties ([TopLevels]). */
  @get:OutputFile abstract val topLevels: RegularFileProperty

  /** The build's root directory: [topLevels] names sources relative to it. */
  @get:Internal abstract val rootDir: DirectoryProperty

  /**
   * Whether the build runs `kosabi.unreadableDeclarations`: without it, [topLevels] stays empty.
   */
  @get:Input abstract val listTopLevels: Property<Boolean>

  /**
   * Body-stripped Kotlin API skeletons (`f0000/<originalName>.kt`), preserving exact filenames so
   * `*Kt` facade names match the full compile. Written only when [emitSkeletons] is true.
   */
  @get:OutputDirectory abstract val skeletonsDir: DirectoryProperty

  /**
   * Top-level `(kind, package, name) -> skeleton/raw path` symbol index ([KotlinSkeletons]) for
   * lazy FIR-driven stand-in loading. Empty when [emitSkeletons] is false.
   */
  @get:OutputFile abstract val skeletonIndex: RegularFileProperty

  /** Whether to emit body-stripped skeletons and [skeletonIndex]. */
  @get:Input abstract val emitSkeletons: Property<Boolean>

  /**
   * Whether to pack stripped skeletons into a single `skeletons.pack` file inside [skeletonsDir]
   * (`@<packPath>:<offset>:<length>` entries in [skeletonIndex]) instead of writing one `.kt` file
   * per source. Defaults to true for lazy FIR stand-in loading and false for eager file stand-ins.
   */
  @get:Input @get:Optional abstract val packSkeletons: Property<Boolean>

  @TaskAction
  fun run() {
    val out = outputDir.get().asFile.toPath()
    KosabiWorkAction.deleteRecursively(out)
    Files.createDirectories(out)
    var n = 0
    val files = ArrayList(sources.files)
    files.sort()
    val java = ArrayList(javaSources.files)
    java.sort()
    val hasSkeletonOutputs = skeletonsDir.isPresent && skeletonIndex.isPresent
    val doEmitSkeletons = hasSkeletonOutputs && emitSkeletons.getOrElse(false)
    val indexOnly = packSkeletons.getOrElse(true)
    val md = if (doEmitSkeletons) SignatureHash.sha256() else null
    val indexEntries =
        if (doEmitSkeletons) HashSet<String>(files.size * 4 + java.size * 2) else null
    val classifiers = TreeSet<String>()
    val javaEntries = if (doEmitSkeletons) ArrayList<String>(java.size * 2) else null
    for (jf in java) {
      val bytes = Files.readAllBytes(jf.toPath())
      val jText = String(bytes, StandardCharsets.UTF_8)
      val cls = StarImports.javaClassifiers(jText)
      classifiers.addAll(cls)
      if (md != null && javaEntries != null) {
        md.update(jf.name.toByteArray(StandardCharsets.UTF_8))
        md.update(0.toByte())
        md.update(bytes)
        md.update(0.toByte())
        javaEntries.addAll(KotlinSkeletons.indexJava(jText, jf.absolutePath, cls))
      }
    }
    val texts = ArrayList<String>(files.size)
    for (f in files) {
      val bytes = Files.readAllBytes(f.toPath())
      val text = String(bytes, StandardCharsets.UTF_8)
      texts.add(text)
      if (doEmitSkeletons && indexOnly && md != null && indexEntries != null) {
        // Lazy FIR mode: index top-level symbols and star-import classifiers in a single pass
        // without retaining raw byte arrays or running a separate classifier regex scan.
        md.update(f.name.toByteArray(StandardCharsets.UTF_8))
        md.update(0.toByte())
        md.update(bytes)
        md.update(0.toByte())
        indexEntries.addAll(KotlinSkeletons.indexKotlinTopLevel(text, f.absolutePath, classifiers))
      } else {
        classifiers.addAll(StarImports.kotlinClassifiers(text))
      }
      val aliases = aliases(text)
      if (aliases.isEmpty()) continue
      val pkg = PACKAGE.matcher(text)
      val sb = StringBuilder(STUB_MARKUP).append('\n')
      if (pkg.find()) sb.append("package ").append(pkg.group(1)).append("\n\n")
      val imp = IMPORT.matcher(text)
      while (imp.find()) sb.append(imp.group()).append('\n')
      sb.append('\n')
      for (a in aliases) sb.append(a).append('\n')
      Files.writeString(
          out.resolve(String.format(Locale.ROOT, "A%04d_%s", n++, f.name)),
          sb.toString(),
      )
    }
    // Aliases of aliases too: grow the simple names until no alias adds one.
    val simpleNames = texts.flatMap { valueClasses(it) }.toMutableSet()
    while (simpleNames.addAll(texts.flatMap { valueClassAliases(it, simpleNames) })) {}
    val valueClassNames = TreeSet<String>()
    for (text in texts) {
      val pkg = PACKAGE.matcher(text)
      val prefix = if (pkg.find()) pkg.group(1).replace("`", "") + "." else ""
      for ((name, boxed) in valueClassLines(text)) {
        valueClassNames.add(prefix + name + if (boxed) " boxed-nullable" else "")
      }
      for (name in valueClassAliases(text, simpleNames)) valueClassNames.add(prefix + name)
    }
    Files.writeString(
        out.resolve(VALUE_CLASSES),
        valueClassNames.joinToString("\n") + (if (valueClassNames.isEmpty()) "" else "\n"),
    )
    Files.writeString(
        out.resolve(CLASSIFIERS),
        classifiers.joinToString("\n") + (if (classifiers.isEmpty()) "" else "\n"),
    )
    val paths = ArrayList<String>(files.size + java.size)
    for (f in files) paths.add(f.absolutePath)
    for (f in java) paths.add(f.absolutePath)
    Files.writeString(
        out.resolve(SOURCES),
        paths.joinToString("\n") + (if (paths.isEmpty()) "" else "\n"),
    )
    val list = topLevels.get().asFile.toPath()
    if (!listTopLevels.get()) {
      Files.writeString(list, "")
    } else {
      val skipped = TopLevels.write(files, texts, list, rootDir.get().asFile)
      if (skipped.isNotEmpty()) {
        logger.info(
            "kosabi: ${skipped.size} source(s) on another file system root than " +
                "${rootDir.get().asFile} are not in the unreadableDeclarations list, " +
                "e.g. ${skipped.first()}",
        )
      }
    }
    if (!hasSkeletonOutputs) return
    val skDir = skeletonsDir.get().asFile.toPath()
    val skIdx = skeletonIndex.get().asFile.toPath()
    KosabiWorkAction.deleteRecursively(skDir)
    Files.createDirectories(skDir)
    if (!doEmitSkeletons || md == null || indexEntries == null) {
      Files.writeString(skIdx, "")
      return
    }
    if (!indexOnly) {
      val seenNames = HashSet<String>(files.size * 2)
      for (idx in files.indices) {
        val f = files[idx]
        val text = texts[idx]
        val skFile =
            if (seenNames.add(f.name)) {
              skDir.resolve(f.name)
            } else {
              val sub = skDir.resolve(String.format(Locale.ROOT, "d%04d", idx))
              sub.resolve(f.name)
            }
        val (stripped, entries) =
            KotlinSkeletons.stripAndIndex(
                text,
                skFile.toAbsolutePath().toString(),
                f.absolutePath,
                useRawWhenUnchanged = true,
            )
        val bytes = stripped.toByteArray(StandardCharsets.UTF_8)
        if (stripped !== text) {
          val parent = skFile.parent
          if (parent != skDir) Files.createDirectories(parent)
          Files.write(skFile, bytes)
        }
        md.update(f.name.toByteArray(StandardCharsets.UTF_8))
        md.update(0.toByte())
        md.update(bytes)
        md.update(0.toByte())
        indexEntries.addAll(entries)
      }
    }
    if (javaEntries != null) {
      indexEntries.addAll(javaEntries)
    }
    val digestLine = "# sha256 " + HexFormat.of().formatHex(md.digest())
    val body =
        if (indexEntries.isEmpty()) digestLine + "\n"
        else {
          val sorted = ArrayList(indexEntries)
          sorted.sort()
          digestLine + "\n" + sorted.joinToString("\n") + "\n"
        }
    Files.writeString(skIdx, body)
  }
}

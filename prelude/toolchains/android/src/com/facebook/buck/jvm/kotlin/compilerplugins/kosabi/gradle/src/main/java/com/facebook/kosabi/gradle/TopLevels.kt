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

/**
 * The top-level functions and properties of Kotlin sources, for abi-gen's `unreadableDeclarations`.
 *
 * A flat ABI cannot read its stubbed siblings. A kept inline body whose call resolves to a
 * lower-priority declaration (stdlib `ifEmpty`) while such a sibling declares the same name in a
 * scope searched first (`org.jetbrains.kotlin.utils.ifEmpty`) differs from the full compile's body.
 * abi-gen refuses such a body when it knows the sibling's declarations: lines of `<package>
 * <fun|ext-fun|val|ext-val> <name>`, `<root>` for the root package.
 *
 * Each module lists its own declarations (`<source path>\t<entry>` per line, published as the
 * `kosabi-top-levels` variant); a consumer joins the lists of the siblings it stubs, minus its
 * stand-in sources, which its ABI compile does read. Private and internal declarations are left
 * out: the consumer cannot see them, so they shadow nothing. The scan is textual, like
 * [KosabiAliasesTask]'s: a top-level declaration starts in column 0.
 */
internal object TopLevels {
  /**
   * One top-level declaration. For a function, [required] counts its value parameters without a
   * default (a `vararg` takes none), [total] all of them, and [vararg] whether one takes any
   * number; all three are null when the parameter list could not be read. [context] counts its
   * context parameters (or receivers), null when unreadable.
   */
  data class Declaration(
      val pkg: String,
      val kind: String,
      val name: String,
      val required: Int? = null,
      val total: Int? = null,
      val vararg: Boolean? = null,
      val context: Int? = 0,
  ) {
    /** The `unreadableDeclarations` entry: `<package> <kind> <name>`, then its [shape] if known. */
    val entry: String
      get() = "$pkg $kind $name" + (shape?.let { " $it" } ?: "")

    /**
     * The entry's shape fields: `<min>-<max|*>` for a function whose parameters were read (without
     * it, abi-gen takes the entry to fit any call), and `ctx=<n>` when it has context parameters.
     * Null when there are none.
     */
    val shape: String?
      get() {
        val args =
            if ((kind == "fun" || kind == "ext-fun") && required != null) {
              "$required-" + (if (vararg == true) "*" else total.toString())
            } else {
              null
            }
        val ctx = context?.takeIf { it > 0 }?.let { "ctx=$it" }
        return listOfNotNull(args, ctx).joinToString(" ").ifEmpty { null }
      }
  }

  private const val ROOT_PACKAGE = "<root>"

  private val PACKAGE = Regex("""^package\s+([\p{L}\p{Nd}_.`]+)""")

  private val DECLARATION_MODIFIERS = setOf(
      "public",
      "internal",
      "private",
      "protected",
      "open",
      "final",
      "abstract",
      "inline",
      "suspend",
      "tailrec",
      "operator",
      "infix",
      "external",
      "actual",
      "expect",
      "const",
      "lateinit",
  )
  private val LINE_MODIFIERS = DECLARATION_MODIFIERS - setOf("open", "final", "abstract")
  private val KEYWORDS = arrayOf("fun", "val", "var")
  private val HIDDEN = Regex("""\b(private|internal|expect)\b""")

  // `@Deprecated(level = DeprecationLevel.HIDDEN)`: resolution never picks such a declaration.
  private val DEPRECATED_HIDDEN = Regex(
      """@(?:kotlin\.)?Deprecated\b[^@]*(?:\bDeprecationLevel\.HIDDEN|\blevel\s*=\s*HIDDEN)\b""",
  )
  private val ARGUMENTS_OPENER = Regex("""^(?:@[\w.:]+|context)\s*\(""")
  private val FUN_INTERFACE = Regex("""^\s+interface\b""")
  private val CONTEXT = Regex("""(?:^|\s)context\s*\(""")

  /** Lines a signature may span: a long parameter list with lambdas as defaults. */
  private const val SIGNATURE_LINES = 200

  // abi-gen takes a name it can parse as one identifier; a backticked name with spaces or
  // punctuation is not one (and is a test name in practice, never a top-level callee).
  private val NAME = Regex("""(?:`([\p{L}_][\p{L}\p{Nd}_]*)`|([\p{L}_][\p{L}\p{Nd}_]*))\s*$""")

  private fun isIdentifierChar(c: Char): Boolean = c.isLetterOrDigit() || c == '_' || c == '`'

  /** The entries one Kotlin source declares (see [Declaration.entry]), in order. */
  fun declarations(text: String): List<String> = parse(text).map { it.entry }

  /** The declarations one Kotlin source makes, in order. */
  fun parse(text: String): List<Declaration> {
    val out = ArrayList<Declaration>()
    var pkg: String? = null
    val lines = text.lines()
    val hidden = linesInsideLiterals(text)
    for (i in lines.indices) {
      val line = lines[i]
      if (line.isEmpty() || hidden.contains(i)) continue
      // A file has one package directive, before its declarations.
      if (pkg == null && line.startsWith("package")) {
        val p = PACKAGE.find(line)
        if (p != null) {
          pkg = p.groupValues[1].replace("`", "")
          continue
        }
      }
      // A column-0 declaration can only start with a keyword/modifier (lowercase), annotation
      // (`@`),
      // or a block comment (`/*`). Skip indented lines, braces, line comments, etc. before copying.
      val c0 = line[0]
      if (c0 !in 'a'..'z' && c0 != '@' && !(c0 == '/' && line.length > 1 && line[1] == '*')) {
        continue
      }
      // A comment may open the line of a column-0 declaration: `/** Doc. */ fun f()`.
      val code = withoutComments(line).let { if (c0 == '/') it.trimStart() else it }
      val d = declaration(code) ?: continue
      val modifiers = precedingModifiers(lines, hidden, i) + d.modifiers
      // Annotation arguments may hold any word: `@Suppress("internal")`.
      // An annotation's name may hold one too: `@kotlin.internal.InlineOnly`.
      if (HIDDEN.containsMatchIn(withoutArguments(modifiers))) continue
      if (DEPRECATED_HIDDEN.containsMatchIn(withoutStrings(modifiers))) continue
      val keyword = d.keyword
      val rest = d.rest
      if (keyword == "fun" && FUN_INTERFACE.containsMatchIn(rest)) continue
      // The receiver, the type parameters or the value parameters of a long signature can wrap.
      val signature = StringBuilder(rest)
      for (j in i + 1 until minOf(i + SIGNATURE_LINES, lines.size)) {
        signature.append('\n').append(lines[j])
      }
      val sig = signature.toString()
      val function = keyword == "fun"
      val head = nameOf(sig, function) ?: continue
      val kind =
          if (function) {
            if (head.extension) "ext-fun" else "fun"
          } else {
            if (head.extension) "ext-val" else "val"
          }
      val parameters = if (function) Signatures.parameters(sig, head.stop) else null
      out.add(
          Declaration(
              pkg ?: ROOT_PACKAGE,
              kind,
              head.name,
              parameters?.count { !it.vararg && !it.default },
              parameters?.size,
              parameters?.any { it.vararg },
              contextParameters(withoutStrings(modifiers)),
          ),
      )
    }
    return out
  }

  private class Opening(val modifiers: String, val keyword: String, val rest: String)

  /**
   * The declaration that [code] opens in column 0: its modifiers, `fun`, `val` or `var`, the rest.
   */
  private fun declaration(code: String): Opening? {
    var i = 0
    while (i < code.length) {
      for (k in KEYWORDS) {
        if (startsWord(code, i, k))
            return Opening(code.substring(0, i), k, code.substring(i + k.length))
      }
      val end = modifierEnd(code, i, DECLARATION_MODIFIERS)
      if (end < 0 || end == code.length || !code[end].isWhitespace()) return null
      i = end
      while (i < code.length && code[i].isWhitespace()) i++
    }
    return null
  }

  /** Whether [l] holds modifiers alone (`internal`, `@JvmName("f")`, `context(c: C)`). */
  private fun isModifierLine(l: String): Boolean {
    var i = 0
    while (i < l.length) {
      val end = modifierEnd(l, i, LINE_MODIFIERS)
      if (end < 0 || (end < l.length && !l[end].isWhitespace())) return false
      i = end
      while (i < l.length && l[i].isWhitespace()) i++
    }
    return l.isNotEmpty()
  }

  /**
   * The index past the modifier at [i]: one of [keywords], `context(...)`, or an annotation with or
   * without arguments. Arguments may nest and follow a space. -1 if no modifier starts there or its
   * arguments do not close.
   */
  private fun modifierEnd(s: String, i: Int, keywords: Set<String>): Int {
    var j = i
    if (s[i] == '@') {
      j++
      while (j < s.length && (isWordChar(s[j]) || s[j] == '.' || s[j] == ':')) j++
      if (j == i + 1) return -1
    } else {
      while (j < s.length && isWordChar(s[j])) j++
      val word = s.substring(i, j)
      if (word != "context") return if (word in keywords) j else -1
    }
    var k = j
    while (k < s.length && s[k].isWhitespace()) k++
    if (k < s.length && s[k] == '(') return argumentsEnd(s, k)
    return if (s[i] == '@') j else -1
  }

  /** The index past the `)` that closes the argument list opening at `s[from] == '('`, else -1. */
  private fun argumentsEnd(s: String, from: Int): Int {
    var depth = 0
    var j = from
    while (j < s.length) {
      val next = Signatures.skipLiteral(s, j)
      if (next < 0) return -1
      if (next != j) {
        j = next
        continue
      }
      if (s[j] == '(') depth++
      if (s[j] == ')' && --depth == 0) return j + 1
      j++
    }
    return -1
  }

  /** [s] without its annotations and `context(...)` argument lists, whose words modify nothing. */
  private fun withoutArguments(s: String): String {
    val out = StringBuilder()
    var i = 0
    while (i < s.length) {
      val starts = i == 0 || !isWordChar(s[i - 1])
      if (starts && (s[i] == '@' || startsWord(s, i, "context"))) {
        val end = modifierEnd(s, i, emptySet())
        if (end < 0 && s[i] == '@') return out.toString()
        if (end > 0) {
          out.append(' ')
          i = end
          continue
        }
      }
      out.append(s[i])
      i++
    }
    return out.toString()
  }

  private fun isWordChar(c: Char): Boolean = c.isLetterOrDigit() || c == '_'

  private fun startsWord(s: String, i: Int, word: String): Boolean =
      s.startsWith(word, i) && (i + word.length == s.length || !isWordChar(s[i + word.length]))

  /** The context parameters among a declaration's [modifiers]; null when unreadable. */
  private fun contextParameters(modifiers: String): Int? {
    val m = CONTEXT.find(modifiers) ?: return 0
    return Signatures.parameters(modifiers, m.range.last)?.size
  }

  /**
   * The modifier lines right above line [at], joined without their comments: whole-line modifiers,
   * and annotations or `context(...)` lists whose arguments span lines. Blank lines may separate
   * them.
   */
  private fun precedingModifiers(lines: List<String>, hidden: Set<Int>, at: Int): String {
    var start = at
    var j = at - 1
    // While inside a multi-line argument list: its closing minus opening parentheses so far.
    var open = 0
    while (j >= 0 && !hidden.contains(j)) {
      val l = withoutComments(lines[j]).trimEnd()
      if (open == 0) {
        if (l.isEmpty()) {
          j--
          continue
        }
        if (isModifierLine(l)) {
          start = j
          j--
          continue
        }
        val b = parenBalance(l)
        if (b >= 0) break
        open = -b
        j--
        continue
      }
      open -= parenBalance(l)
      if (open <= 0) {
        // The list counts only when an annotation or `context` opens it.
        if (open < 0 || !ARGUMENTS_OPENER.containsMatchIn(l)) break
        start = j
      }
      j--
    }
    return lines.subList(start, at).joinToString(" ") { withoutComments(it).trim() + " " }
  }

  /** [s] with each comment replaced by a space. */
  private fun withoutComments(s: String): String {
    if (s.indexOf('/') < 0) return s
    val out = StringBuilder(s.length)
    var i = 0
    while (i < s.length) {
      val next = Signatures.skipLiteral(s, i)
      if (next < 0) return out.append(s, i, s.length).toString()
      if (next == i) {
        out.append(s[i])
        i++
        continue
      }
      // A comment separates tokens: `public/*c*/fun`.
      if (s.startsWith("//", i) || s.startsWith("/*", i)) out.append(' ')
      else out.append(s, i, next)
      i = next
    }
    return out.toString()
  }

  /** [s] with its string literals and comments emptied; backticked names stay. */
  private fun withoutStrings(s: String): String {
    val out = StringBuilder()
    var i = 0
    while (i < s.length) {
      val next = Signatures.skipLiteral(s, i)
      if (next < 0) break
      if (next != i) {
        out.append(if (s[i] == '`') s.substring(i, next) else "\"\"")
        i = next
        continue
      }
      out.append(s[i])
      i++
    }
    return out.toString()
  }

  /** Opening minus closing parentheses of one line, outside its string literals. */
  private fun parenBalance(line: String): Int {
    var b = 0
    var i = 0
    while (i < line.length) {
      val next = Signatures.skipLiteral(line, i)
      if (next < 0) return b
      if (next != i) {
        i = next
        continue
      }
      if (line[i] == '(') b++
      if (line[i] == ')') b--
      i++
    }
    return b
  }

  /** The indices of the lines that start inside a block comment or a string literal. */
  private fun linesInsideLiterals(text: String): Set<Int> {
    if (!text.contains("/*") && !text.contains("\"\"\"") && !text.contains("\${")) {
      return emptySet()
    }
    val out = HashSet<Int>()
    var line = 0
    var i = 0
    while (i < text.length) {
      val next = Signatures.skipLiteral(text, i)
      // An unterminated literal hides nothing: the scan stays textual.
      if (next < 0) break
      if (next == i) {
        if (text[i] == '\n') line++
        i++
        continue
      }
      for (k in i until next) {
        if (text[k] == '\n') out.add(++line)
      }
      i = next
    }
    return out
  }

  private class Head(val name: String, val extension: Boolean, val stop: Int)

  private fun nameOf(s: String, function: Boolean): Head? {
    var i = 0
    while (i < s.length && s[i].isWhitespace()) i++
    var depth = 0
    var stop = -1
    var seenIdentifier = false
    while (i < s.length) {
      val c = s[i]
      if (depth == 0) {
        if (function && c == '(' && seenIdentifier && previousIsIdentifier(s, i)) {
          stop = i
          break
        }
        if (c == '@') {
          // An annotation on the receiver type: `fun @Ann (() -> Unit).f()`.
          i = annotationEnd(s, i)
          continue
        }
        if (
            !function &&
                (c == ':' ||
                    c == '=' ||
                    c == '{' ||
                    c == ';' ||
                    (seenIdentifier && startsKeyword(s, i)))
        ) {
          stop = i
          break
        }
      }
      when (c) {
        '(',
        '<',
        '[' -> depth++
        ')',
        ']' -> depth--
        '>' -> if (i == 0 || s[i - 1] != '-') depth--
      }
      if (depth < 0) return null
      if (isIdentifierChar(c)) seenIdentifier = true
      i++
    }
    if (stop < 0) {
      if (function || depth != 0) return null
      stop = s.length
    }
    val head = s.substring(0, stop).trimEnd()
    val m = NAME.find(head) ?: return null
    val name = m.groupValues[1].ifEmpty { m.groupValues[2] }
    val before = head.substring(0, m.range.first).trimEnd()
    // Type parameters alone (`<T>`) are no receiver; a receiver ends in the dot before the name.
    return Head(name, before.endsWith("."), stop)
  }

  /** The index past the annotation `@Name` or `@Name(...)` that starts at `s[i] == '@'`. */
  private fun annotationEnd(s: String, i: Int): Int {
    var j = i + 1
    while (j < s.length && (isIdentifierChar(s[j]) || s[j] == '.' || s[j] == ':')) j++
    if (j < s.length && s[j] == '(') {
      var depth = 0
      while (j < s.length) {
        val next = Signatures.skipLiteral(s, j)
        if (next < 0) return s.length
        if (next != j) {
          j = next
          continue
        }
        if (s[j] == '(') depth++
        if (s[j] == ')' && --depth == 0) return j + 1
        j++
      }
    }
    return j
  }

  private fun previousIsIdentifier(s: String, i: Int): Boolean {
    var j = i - 1
    while (j >= 0 && s[j].isWhitespace()) j--
    return j >= 0 && isIdentifierChar(s[j])
  }

  /** `by`, `get` or `set` as a word at [i]: a property's delegate or accessor starts there. */
  private fun startsKeyword(s: String, i: Int): Boolean {
    if (i > 0 && !s[i - 1].isWhitespace()) return false
    for (k in arrayOf("by", "get", "set")) {
      if (!s.startsWith(k, i)) continue
      val end = i + k.length
      if (end == s.length || !isIdentifierChar(s[end])) return true
    }
    return false
  }

  /**
   * A source's path in the lists: relative to the build's [root], with symbolic links resolved, so
   * a stand-in list that names a file through a link still matches, and a list restored from the
   * build cache of another checkout still names this checkout's files.
   */
  fun key(root: File, source: File): String =
      real(root.toPath()).relativize(real(source.toPath())).toString()

  private fun real(p: Path): Path =
      try {
        p.toRealPath()
      } catch (e: IOException) {
        p.toAbsolutePath().normalize()
      }

  /**
   * Writes the list of [sources] to [file]: `<path key>\t<entry>` lines, sorted, one per
   * declaration (two overloads with the same entry are two lines; a source named twice counts
   * once). Returns the sources left out because they have no path from the [root] (another file
   * system root, such as another Windows drive): no stand-in can name them either.
   */
  fun write(
      sources: Collection<File>,
      file: Path,
      root: File,
      relativize: (Path, Path) -> Path = { r, p -> r.relativize(p) },
  ): List<File> = write(sources, texts = null, file = file, root = root, relativize = relativize)

  /** Overload taking pre-read [texts] aligned 1:1 with [sources] to avoid double disk reads. */
  fun write(
      sources: Collection<File>,
      texts: List<String>?,
      file: Path,
      root: File,
      relativize: (Path, Path) -> Path = { r, p -> r.relativize(p) },
  ): List<File> {
    val lines = ArrayList<String>()
    val seen = HashSet<String>()
    val skipped = ArrayList<File>()
    val r = real(root.toPath())
    val realDirs = HashMap<File, Path>()
    var idx = 0
    for (f in sources) {
      val text = texts?.get(idx)
      idx++
      if (!f.name.endsWith(".kt")) continue
      val p = f.toPath()
      val parent = f.parentFile
      val resolved =
          if (parent != null && Files.exists(p) && !Files.isSymbolicLink(p)) {
            realDirs.getOrPut(parent) { real(parent.toPath()) }.resolve(f.name)
          } else {
            real(p)
          }
      val key =
          try {
            relativize(r, resolved).toString()
          } catch (e: IllegalArgumentException) {
            skipped.add(f)
            continue
          }
      if (!seen.add(key)) continue
      val body = text ?: Files.readString(f.toPath())
      for (d in declarations(body)) lines.add(key + "\t" + d)
    }
    lines.sort()
    Files.writeString(file, lines.joinToString("\n") + (if (lines.isEmpty()) "" else "\n"))
    return skipped
  }

  /**
   * The [key]s of the [lists] that the stand-in sources [standIns] make readable. A stand-in inside
   * the [root] counts only for its own key: a trailing part of its path can be another module's
   * file. One outside counts for its own key if a list names it, else for the file under the root
   * that the longest trailing part of its path names, if a list names that file, so a copy of a
   * sibling's file in another tree (a declarations-only headers tree, `<dir>/<path from the root>`)
   * counts for that file alone, and a copy of an unlisted file counts for none.
   */
  fun readable(root: File, standIns: Collection<File>, lists: Collection<File>): Set<String> {
    val listed = HashSet<String>()
    for (f in lists) {
      if (!f.isFile) continue
      Files.newBufferedReader(f.toPath()).use { reader ->
        while (true) {
          val l = reader.readLine() ?: break
          val tab = l.indexOf('\t')
          if (tab >= 0) listed.add(l.substring(0, tab))
        }
      }
    }
    if (listed.isEmpty() || standIns.isEmpty()) return emptySet()
    val r = real(root.toPath())
    val rPrefix = r.toString() + File.separator
    val out = HashSet<String>()
    for (f in standIns) {
      if (!f.name.endsWith(".kt")) continue
      val raw = f.path
      if (raw.startsWith(rPrefix) && !raw.contains("/..") && !raw.contains("/.")) {
        val rel = raw.substring(rPrefix.length)
        if (rel in listed) {
          out.add(rel)
          if (out.size == listed.size) break
          continue
        }
      }
      val p = real(f.toPath())
      if (p.startsWith(r)) {
        val rel = r.relativize(p).toString()
        if (rel in listed) {
          out.add(rel)
          if (out.size == listed.size) break
        }
      } else {
        // Its own key first: a sibling source linked from outside the root is listed as `../...`.
        val own = r.relativize(p).toString()
        if (own in listed) {
          out.add(own)
          if (out.size == listed.size) break
          continue
        }
        // Then the longest trailing part that names a file under the root: the file it copies.
        // An unlisted one (another module's file with the same tail) makes nothing readable.
        for (i in 0 until p.nameCount) {
          val tail = p.subpath(i, p.nameCount).toString()
          if (tail in listed) {
            out.add(tail)
            break
          }
          if (Files.exists(r.resolve(tail))) break
        }
        if (out.size == listed.size) break
      }
    }
    return out
  }

  /**
   * The paths under the [root] whose existence [readable] may test for the [standIns]: for each one
   * outside the root, the root joined with each trailing part of its path.
   */
  fun probes(root: File, standIns: Collection<File>): List<File> {
    val r = real(root.toPath())
    val out = ArrayList<File>()
    for (f in standIns) {
      val p = real(f.toPath())
      if (p.startsWith(r)) continue
      for (i in 0 until p.nameCount) out.add(
          r.resolve(p.subpath(i, p.nameCount).toString()).toFile(),
      )
    }
    return out
  }

  /**
   * The `unreadableDeclarations` entries of a flat ABI: those of the [lists] of the siblings it
   * stubs, except the ones of files in [readable] (see [readable]). Sorted, one line per
   * declaration: abi-gen counts each line as one, so a file whose list is read twice counts once.
   */
  fun unreadable(lists: Collection<File>, readable: Set<String>): List<String> {
    // Per source key, each entry with the number of declarations behind it.
    val byFile = HashMap<String, HashMap<String, Int>>()
    try {
      for (f in lists) {
        if (!f.isFile) continue
        val local = HashMap<String, HashMap<String, Int>>()
        for (l in Files.readAllLines(f.toPath())) {
          val tab = l.indexOf('\t')
          if (tab < 0 || readable.contains(l.substring(0, tab))) continue
          local
              .getOrPut(l.substring(0, tab)) { HashMap() }
              .merge(l.substring(tab + 1), 1, Int::plus)
        }
        for ((key, entries) in local) {
          val counts = byFile.getOrPut(key) { HashMap() }
          for ((entry, n) in entries) counts.merge(entry, n, ::maxOf)
        }
      }
    } catch (e: IOException) {
      throw UncheckedIOException(e)
    }
    val out = ArrayList<String>()
    for (entries in byFile.values) for ((entry, n) in entries) repeat(n) { out.add(entry) }
    out.sort()
    return out
  }
}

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

import java.util.ArrayDeque

/**
 * Produces body-stripped Kotlin API skeletons and a `(kind, package, name) -> file` symbol index in
 * a single linear, parse-free pass over each source file.
 *
 * Non-inline block bodies (`fun ... { ... }`, `init { ... }`, secondary `constructor(...) { ... }`,
 * `set(...) { ... }`, and explicit-typed `get() { ... }`) are replaced with minimal placeholders
 * padded with the exact number of newlines removed, so PSI/RAW_FIR work drops sharply while line
 * numbers for kept inline bodies and diagnostics stay unchanged. Inline bodies, `contract` bodies,
 * `const val` initializers, and declarations without written return types stay intact.
 */
internal object KotlinSkeletons {

  private enum class TokKind {
    IDENT,
    SYMBOL,
    LITERAL,
  }

  private class Tok(val kind: TokKind, val text: String, val start: Int, val end: Int) {
    fun slice(source: String): String =
        if (text.isNotEmpty()) text else source.substring(start, end)
  }

  private enum class BraceScope {
    CLASS_BODY,
    OTHER,
  }

  private val MODIFIER_KEYWORDS = setOf(
      "public",
      "private",
      "protected",
      "internal",
      "expect",
      "actual",
      "final",
      "open",
      "abstract",
      "sealed",
      "const",
      "external",
      "override",
      "lateinit",
      "tailrec",
      "vararg",
      "suspend",
      "inner",
      "enum",
      "annotation",
      "companion",
      "inline",
      "value",
      "infix",
      "operator",
      "data",
      "noinline",
      "crossinline",
      "reified",
      "out",
      "in",
  )

  private val DECL_START_KEYWORDS =
      (MODIFIER_KEYWORDS - setOf("in", "out", "reified", "noinline", "crossinline", "vararg")) +
          setOf(
              "fun",
              "val",
              "var",
              "class",
              "interface",
              "object",
              "typealias",
              "constructor",
              "init",
          )

  /** Strips non-ABI block bodies from Kotlin [source], preserving exact line numbers. */
  fun strip(source: String): String = stripTokens(source, tokenize(source))

  /**
   * Strips non-ABI block bodies and extracts top-level symbol index entries in a single tokenize
   * pass. When [strip] leaves [source] unchanged (`stripped === source`), [skeletonPath] is skipped
   * in favor of [rawPath] if [useRawWhenUnchanged] is true.
   */
  fun stripAndIndex(
      source: String,
      skeletonPath: String,
      rawPath: String,
      useRawWhenUnchanged: Boolean = false,
  ): Pair<String, List<String>> {
    val toks = tokenize(source)
    val stripped = stripTokens(source, toks)
    val effectiveSkeletonPath =
        if (useRawWhenUnchanged && stripped === source) rawPath else skeletonPath
    return stripped to indexKotlinTokens(source, toks, effectiveSkeletonPath, rawPath)
  }

  /**
   * Single-pass variant for packed skeleton archives: when [strip] modifies [source],
   * [skeletonPathForStripped] is called with the stripped text to record it (for example, appending
   * to `skeletons.pack` and returning `@<packPath>:<offset>:<length>`); unchanged files point
   * directly at [rawPath].
   */
  fun stripAndIndex(
      source: String,
      rawPath: String,
      skeletonPathForStripped: (String) -> String,
  ): Pair<String, List<String>> {
    val toks = tokenize(source)
    val stripped = stripTokens(source, toks)
    val effectiveSkeletonPath =
        if (stripped === source) rawPath else skeletonPathForStripped(stripped)
    return stripped to indexKotlinTokens(source, toks, effectiveSkeletonPath, rawPath)
  }

  /**
   * Indexes top-level Kotlin declarations without stripping or tokenizing inside `{ ... }` bodies,
   * pointing every entry at [rawPath]. Produces the exact same symbol set as [stripAndIndex] while
   * skipping ~95% of file characters in a tight raw-char loop so `KosabiAliasesTask` adds near-zero
   * CPU/GC overhead at `t = 0`.
   */
  fun indexKotlinTopLevel(
      source: String,
      rawPath: String,
      classifiersOut: MutableCollection<String>? = null,
  ): List<String> {
    val toks = tokenize(source, skipBraceBodies = true)
    return indexKotlinTokens(source, toks, rawPath, rawPath, classifiersOut)
  }

  private fun stripTokens(source: String, toks: List<Tok>): String {
    if (toks.isEmpty()) return source

    val replacements = ArrayList<Triple<Int, Int, String>>()
    val scopeStack = ArrayDeque<BraceScope>()
    val modifiers = HashSet<String>()
    var inHeader = false
    var afterEqualsOrBy = false
    var lastPropertyInline = false
    var lastPropertyTyped = false

    fun atDeclLevel(): Boolean =
        !afterEqualsOrBy && (scopeStack.isEmpty() || scopeStack.peek() == BraceScope.CLASS_BODY)

    var i = 0
    while (i < toks.size) {
      val t = toks[i]

      if (t.kind == TokKind.SYMBOL && t.text == "}") {
        if (scopeStack.isNotEmpty()) scopeStack.pop()
        modifiers.clear()
        inHeader = false
        afterEqualsOrBy = false
        i++
        continue
      }

      if (t.kind == TokKind.SYMBOL && t.text == ";") {
        modifiers.clear()
        inHeader = false
        afterEqualsOrBy = false
        i++
        continue
      }

      if (t.kind == TokKind.SYMBOL && t.text == "{") {
        val nextScope = if (inHeader) BraceScope.CLASS_BODY else BraceScope.OTHER
        if (nextScope == BraceScope.OTHER) {
          // Skip arbitrary code/lambda block body wholesale.
          val close = findMatchingBrace(toks, i)
          if (close > i) {
            i = close + 1
            continue
          }
        }
        scopeStack.push(nextScope)
        modifiers.clear()
        inHeader = false
        afterEqualsOrBy = false
        i++
        continue
      }

      if (!atDeclLevel()) {
        // Inside an expression (e.g. `val x = expr` or `fun f() = expr`): return to declaration
        // level on a newline followed by a declaration starter or property accessor.
        if (afterEqualsOrBy) {
          if (t.kind == TokKind.SYMBOL && (t.text == "(" || t.text == "[")) {
            val close = findMatchingDelim(toks, i, t.text, if (t.text == "(") ")" else "]")
            i = if (close > i) close + 1 else i + 1
            continue
          }
          if (i > 0 && hasNewlineBetween(source, toks[i - 1].end, t.start)) {
            if (isDeclBoundaryOnNewLine(toks, i)) {
              afterEqualsOrBy = false
              modifiers.clear()
              continue
            }
          }
        }
        i++
        continue
      }

      // Skip annotations at declaration level (`@Foo`, `@file:JvmName("X")`, `@get:OptIn(...)`).
      if (t.kind == TokKind.SYMBOL && t.text == "@") {
        i = skipAnnotation(toks, i)
        continue
      }

      // Skip `package ...` and `import ...` directives.
      if (
          scopeStack.isEmpty() &&
              t.kind == TokKind.IDENT &&
              (t.text == "package" || t.text == "import")
      ) {
        i = skipToLineEnd(source, toks, i + 1)
        modifiers.clear()
        continue
      }

      // Skip Kotlin context receivers / context parameters: `context(...)`.
      if (
          t.kind == TokKind.IDENT &&
              t.text == "context" &&
              i + 1 < toks.size &&
              toks[i + 1].text == "("
      ) {
        val close = findMatchingDelim(toks, i + 1, "(", ")")
        i = if (close > i) close + 1 else i + 1
        continue
      }

      // Accumulate modifiers.
      if (t.kind == TokKind.IDENT && t.text in MODIFIER_KEYWORDS) {
        // `fun interface` uses `fun` as a modifier; handled under `fun` below.
        modifiers.add(t.text)
        i++
        continue
      }

      // Class / interface / object declaration header: its `{` opens CLASS_BODY.
      if (
          t.kind == TokKind.IDENT &&
              (t.text == "class" || t.text == "interface" || t.text == "object")
      ) {
        inHeader = true
        modifiers.clear()
        i++
        // Skip header tokens (name, <typeParams>, primary constructor `(...)`, `: supertypes`,
        // `where ...`) until `{`, `;`, or a new declaration on a following line.
        i = skipClassHeaderToBody(source, toks, i)
        continue
      }

      if (t.kind == TokKind.IDENT && t.text == "typealias") {
        modifiers.clear()
        afterEqualsOrBy = true
        i++
        continue
      }

      // `init { ... }` block inside a class body.
      if (
          t.kind == TokKind.IDENT && t.text == "init" && scopeStack.peek() == BraceScope.CLASS_BODY
      ) {
        modifiers.clear()
        if (i + 1 < toks.size && toks[i + 1].text == "{") {
          val open = i + 1
          val close = findMatchingBrace(toks, open)
          if (close > open) {
            replacements.add(
                Triple(
                    toks[open].start,
                    toks[close].end,
                    padNewlines("{}", source, toks[open].start, toks[close].end),
                ),
            )
            i = close + 1
            continue
          }
        }
        i++
        continue
      }

      // Secondary `constructor(...) [: this/super(...)] { ... }` inside a class body.
      if (
          t.kind == TokKind.IDENT &&
              t.text == "constructor" &&
              scopeStack.peek() == BraceScope.CLASS_BODY
      ) {
        modifiers.clear()
        var j = i + 1
        if (j < toks.size && toks[j].text == "(") {
          val closeParen = findMatchingDelim(toks, j, "(", ")")
          j = if (closeParen > j) closeParen + 1 else j + 1
        }
        if (j < toks.size && toks[j].text == ":") {
          j++
          // `: this(...)` or `: super(...)`
          if (j < toks.size && (toks[j].text == "this" || toks[j].text == "super")) {
            j++
            if (j < toks.size && toks[j].text == "(") {
              val closeDel = findMatchingDelim(toks, j, "(", ")")
              j = if (closeDel > j) closeDel + 1 else j + 1
            }
          }
        }
        if (j < toks.size && toks[j].text == "{") {
          val close = findMatchingBrace(toks, j)
          if (close > j) {
            replacements.add(
                Triple(
                    toks[j].start,
                    toks[close].end,
                    padNewlines("{}", source, toks[j].start, toks[close].end),
                ),
            )
            i = close + 1
            continue
          }
        }
        i = j
        continue
      }

      // `fun` declaration (or `fun interface`).
      if (t.kind == TokKind.IDENT && t.text == "fun") {
        if (i + 1 < toks.size && toks[i + 1].text == "interface") {
          inHeader = true
          modifiers.clear()
          i = skipClassHeaderToBody(source, toks, i + 2)
          continue
        }
        val isInline = "inline" in modifiers
        modifiers.clear()
        val endOrBody = scanFunctionHeader(source, toks, i + 1)
        if (endOrBody < toks.size && toks[endOrBody].text == "{") {
          val close = findMatchingBrace(toks, endOrBody)
          if (close > endOrBody) {
            if (
                !isInline && !containsContractCall(source, toks[endOrBody].start, toks[close].end)
            ) {
              replacements.add(
                  Triple(
                      toks[endOrBody].start,
                      toks[close].end,
                      padNewlines(
                          "{ throw Throwable() }",
                          source,
                          toks[endOrBody].start,
                          toks[close].end,
                      ),
                  ),
              )
            }
            i = close + 1
            continue
          }
        } else if (endOrBody < toks.size && toks[endOrBody].text == "=") {
          afterEqualsOrBy = true
          i = endOrBody + 1
          continue
        }
        i = endOrBody
        continue
      }

      // `val` / `var` declaration.
      if (t.kind == TokKind.IDENT && (t.text == "val" || t.text == "var")) {
        lastPropertyInline = "inline" in modifiers
        modifiers.clear()
        val (hasExplicitType, nextIdx) = scanPropertyHeader(source, toks, i + 1)
        lastPropertyTyped = hasExplicitType
        if (nextIdx < toks.size && (toks[nextIdx].text == "=" || toks[nextIdx].text == "by")) {
          afterEqualsOrBy = true
          i = nextIdx + 1
          continue
        }
        i = nextIdx
        continue
      }

      // Property `get()` / `set(...)` accessor.
      if (
          t.kind == TokKind.IDENT &&
              (t.text == "get" || t.text == "set") &&
              i + 1 < toks.size &&
              toks[i + 1].text == "("
      ) {
        val isSetter = t.text == "set"
        val isInline = lastPropertyInline || "inline" in modifiers
        modifiers.clear()
        val closeParen = findMatchingDelim(toks, i + 1, "(", ")")
        var j = if (closeParen > i + 1) closeParen + 1 else i + 2
        var getterExplicitType = lastPropertyTyped
        if (!isSetter && j < toks.size && toks[j].text == ":") {
          getterExplicitType = true
          j = skipTypeExpression(source, toks, j + 1)
        }
        if (j < toks.size && toks[j].text == "{") {
          val close = findMatchingBrace(toks, j)
          if (close > j) {
            val canStrip =
                !isInline &&
                    (isSetter || getterExplicitType) &&
                    !containsContractCall(source, toks[j].start, toks[close].end)
            if (canStrip) {
              val body = if (isSetter) "{}" else "{ throw Throwable() }"
              replacements.add(
                  Triple(
                      toks[j].start,
                      toks[close].end,
                      padNewlines(body, source, toks[j].start, toks[close].end),
                  ),
              )
            }
            i = close + 1
            continue
          }
        } else if (j < toks.size && toks[j].text == "=") {
          afterEqualsOrBy = true
          i = j + 1
          continue
        }
        i = j
        continue
      }

      // Enum entry inside an enum class body may have `ENTRY(args) { ... }`.
      if (scopeStack.peek() == BraceScope.CLASS_BODY && t.kind == TokKind.IDENT) {
        modifiers.clear()
        var j = i + 1
        if (j < toks.size && toks[j].text == "(") {
          val closeParen = findMatchingDelim(toks, j, "(", ")")
          j = if (closeParen > j) closeParen + 1 else j + 1
        }
        if (j < toks.size && toks[j].text == "{") {
          inHeader = true
          i = j
          continue
        }
        i++
        continue
      }

      modifiers.clear()
      i++
    }

    if (replacements.isEmpty()) return source
    val out = StringBuilder(source.length)
    var cursor = 0
    for ((start, end, replacement) in replacements) {
      if (start < cursor) continue
      out.append(source, cursor, start)
      out.append(replacement)
      cursor = end
    }
    out.append(source, cursor, source.length)
    return out.toString()
  }

  /**
   * Top-level non-expect symbol entries of a Kotlin file:
   * - `C\t<pkg>\t<SimpleName>\t<skeletonPath>\t<rawPath>` (non-private
   *   class/interface/object/typealias)
   * - `F\t<pkg>\t<name>\t<skeletonPath>\t<rawPath>` (non-private top-level function)
   * - `P\t<pkg>\t<name>\t<skeletonPath>\t<rawPath>` (non-private top-level property)
   * - `c\t<pkg>\t<SimpleName>` (private top-level classifier name, for symbolNamesProvider only)
   * - `f\t<pkg>\t<name>` (private top-level callable name, for symbolNamesProvider only)
   */
  fun indexKotlin(source: String, skeletonPath: String, rawPath: String): List<String> =
      indexKotlinTokens(source, tokenize(source), skeletonPath, rawPath)

  private fun indexKotlinTokens(
      source: String,
      toks: List<Tok>,
      skeletonPath: String,
      rawPath: String,
      classifiersOut: MutableCollection<String>? = null,
  ): List<String> {
    if (toks.isEmpty()) return emptyList()

    var pkg = ""
    val out = LinkedHashSet<String>()
    val modifiers = HashSet<String>()
    var afterEqualsOrBy = false
    var i = 0

    while (i < toks.size) {
      val t = toks[i]

      if (t.kind == TokKind.SYMBOL && t.text == "{") {
        val close = findMatchingBrace(toks, i)
        i = if (close > i) close + 1 else i + 1
        modifiers.clear()
        afterEqualsOrBy = false
        continue
      }

      if (t.kind == TokKind.SYMBOL && (t.text == "(" || t.text == "[")) {
        val close = findMatchingDelim(toks, i, t.text, if (t.text == "(") ")" else "]")
        i = if (close > i) close + 1 else i + 1
        continue
      }

      if (t.kind == TokKind.SYMBOL && t.text == ";") {
        modifiers.clear()
        afterEqualsOrBy = false
        i++
        continue
      }

      if (afterEqualsOrBy) {
        if (
            i > 0 &&
                hasNewlineBetween(source, toks[i - 1].end, t.start) &&
                isDeclBoundaryOnNewLine(toks, i)
        ) {
          afterEqualsOrBy = false
          modifiers.clear()
          continue
        }
        i++
        continue
      }

      if (t.kind == TokKind.SYMBOL && t.text == "@") {
        i = skipAnnotation(toks, i)
        continue
      }

      if (t.kind == TokKind.IDENT && t.text == "package") {
        val sb = StringBuilder()
        var j = i + 1
        while (j < toks.size && !hasNewlineBetween(source, toks[j - 1].end, toks[j].start)) {
          val tok = toks[j]
          if (tok.text == ";") {
            j++
            break
          }
          sb.append(unbacktick(tok.slice(source)))
          j++
        }
        pkg = sb.toString()
        modifiers.clear()
        i = j
        continue
      }

      if (t.kind == TokKind.IDENT && t.text == "import") {
        i = skipToLineEnd(source, toks, i + 1)
        modifiers.clear()
        continue
      }

      if (
          t.kind == TokKind.IDENT &&
              t.text == "context" &&
              i + 1 < toks.size &&
              toks[i + 1].text == "("
      ) {
        val close = findMatchingDelim(toks, i + 1, "(", ")")
        i = if (close > i) close + 1 else i + 1
        continue
      }

      if (t.kind == TokKind.IDENT && t.text in MODIFIER_KEYWORDS) {
        modifiers.add(t.text)
        i++
        continue
      }

      if (
          t.kind == TokKind.IDENT &&
              (t.text == "class" ||
                  t.text == "interface" ||
                  t.text == "object" ||
                  t.text == "typealias")
      ) {
        val isPrivate = "private" in modifiers
        val isExpect = "expect" in modifiers
        val isAlias = t.text == "typealias"
        modifiers.clear()
        if (i + 1 < toks.size && toks[i + 1].kind == TokKind.IDENT) {
          val name = unbacktick(toks[i + 1].slice(source))
          if (!isPrivate) {
            classifiersOut?.add("$pkg\t$name")
          }
          if (!isExpect) {
            if (isPrivate) {
              out.add("c\t$pkg\t$name")
            } else {
              out.add("C\t$pkg\t$name\t$skeletonPath\t$rawPath")
            }
          }
        }
        if (isAlias) {
          afterEqualsOrBy = true
          i += 2
        } else {
          i = skipClassHeaderToBody(source, toks, i + 1)
        }
        continue
      }

      if (t.kind == TokKind.IDENT && t.text == "fun") {
        if (i + 1 < toks.size && toks[i + 1].text == "interface") {
          val isPrivate = "private" in modifiers
          val isExpect = "expect" in modifiers
          modifiers.clear()
          if (i + 2 < toks.size && toks[i + 2].kind == TokKind.IDENT) {
            val name = unbacktick(toks[i + 2].slice(source))
            if (!isPrivate) {
              classifiersOut?.add("$pkg\t$name")
            }
            if (!isExpect) {
              if (isPrivate) {
                out.add("c\t$pkg\t$name")
              } else {
                out.add("C\t$pkg\t$name\t$skeletonPath\t$rawPath")
              }
            }
          }
          i = skipClassHeaderToBody(source, toks, i + 2)
          continue
        }
        val isPrivate = "private" in modifiers
        val isExpect = "expect" in modifiers
        modifiers.clear()
        val name = extractFunctionName(source, toks, i + 1)
        if (!isExpect && name != null) {
          if (isPrivate) {
            out.add("f\t$pkg\t$name")
          } else {
            out.add("F\t$pkg\t$name\t$skeletonPath\t$rawPath")
          }
        }
        val next = scanFunctionHeader(source, toks, i + 1)
        if (next < toks.size && toks[next].text == "=") {
          afterEqualsOrBy = true
          i = next + 1
        } else {
          i = next
        }
        continue
      }

      if (t.kind == TokKind.IDENT && (t.text == "val" || t.text == "var")) {
        val isPrivate = "private" in modifiers
        val isExpect = "expect" in modifiers
        modifiers.clear()
        val name = extractPropertyName(source, toks, i + 1)
        if (!isExpect && name != null) {
          if (isPrivate) {
            out.add("f\t$pkg\t$name")
          } else {
            out.add("P\t$pkg\t$name\t$skeletonPath\t$rawPath")
          }
        }
        val (_, next) = scanPropertyHeader(source, toks, i + 1)
        if (next < toks.size && (toks[next].text == "=" || toks[next].text == "by")) {
          afterEqualsOrBy = true
          i = next + 1
        } else {
          i = next
        }
        continue
      }

      modifiers.clear()
      i++
    }

    return out.toList()
  }

  private val JAVA_PACKAGE =
      java.util.regex.Pattern.compile(
          "^\\s*package\\s+([\\w.]+)\\s*;",
          java.util.regex.Pattern.MULTILINE,
      )

  /** Top-level Java type entries: `J\t<pkg>\t<SimpleName>\t<javaPath>`. */
  fun indexJava(
      source: String,
      javaPath: String,
      precomputedClassifiers: List<String>? = null,
  ): List<String> {
    val out = LinkedHashSet<String>()
    var pkg: String? = null
    for (line in precomputedClassifiers ?: StarImports.javaClassifiers(source)) {
      val tab = line.indexOf('\t')
      if (tab < 0) continue
      val p = line.substring(0, tab)
      if (pkg == null) pkg = p
      val name = line.substring(tab + 1)
      out.add("J\t$p\t$name\t$javaPath")
    }
    // JLS §7.6 guarantees every public top-level type Foo lives in Foo.java; also add the file's
    // own base name when StarImports.javaClassifiers missed it (e.g. multi-line annotations before
    // `public class` or package-private top-level types).
    val slash = maxOf(javaPath.lastIndexOf('/'), javaPath.lastIndexOf('\\'))
    val fileName = if (slash >= 0) javaPath.substring(slash + 1) else javaPath
    if (fileName.endsWith(".java")) {
      val base = fileName.removeSuffix(".java")
      if (
          base.isNotEmpty() &&
              base != "package-info" &&
              base != "module-info" &&
              (base[0].isLetter() || base[0] == '_' || base[0] == '$') &&
              base.all { it.isLetterOrDigit() || it == '_' || it == '$' }
      ) {
        val resolvedPkg =
            pkg
                ?: run {
                  val m = JAVA_PACKAGE.matcher(source)
                  if (m.find()) m.group(1) else ""
                }
        out.add("J\t$resolvedPkg\t$base\t$javaPath")
      }
    }
    return out.toList()
  }

  private fun isDeclBoundaryOnNewLine(toks: List<Tok>, i: Int): Boolean {
    val t = toks[i]
    if (t.kind == TokKind.SYMBOL && t.text == "@") return true
    if (t.kind != TokKind.IDENT) return false
    if (t.text in DECL_START_KEYWORDS) return true
    if ((t.text == "get" || t.text == "set") && i + 1 < toks.size && toks[i + 1].text == "(") {
      return true
    }
    if (t.text == "context" && i + 1 < toks.size && toks[i + 1].text == "(") return true
    return false
  }

  private fun skipAnnotation(toks: List<Tok>, start: Int): Int {
    var i = start + 1
    if (i >= toks.size) return i
    // `@[...]` multi-annotation syntax
    if (toks[i].text == "[") {
      val close = findMatchingDelim(toks, i, "[", "]")
      return if (close > i) close + 1 else i + 1
    }
    // Optional use-site target: `@file:JvmName`, `@get:Suppress(...)`
    if (toks[i].kind == TokKind.IDENT && i + 1 < toks.size && toks[i + 1].text == ":") {
      i += 2
      if (i < toks.size && toks[i].text == "[") {
        val close = findMatchingDelim(toks, i, "[", "]")
        return if (close > i) close + 1 else i + 1
      }
    }
    // Qualified annotation name: `a.b.Ann`
    while (i < toks.size && toks[i].kind == TokKind.IDENT) {
      i++
      if (i < toks.size && toks[i].text == ".") i++ else break
    }
    // Optional type arguments `<...>`
    if (i < toks.size && toks[i].text == "<") {
      val close = findMatchingAngle(toks, i)
      i = if (close > i) close + 1 else i + 1
    }
    // Optional value arguments `(...)`
    if (i < toks.size && toks[i].text == "(") {
      val close = findMatchingDelim(toks, i, "(", ")")
      i = if (close > i) close + 1 else i + 1
    }
    return i
  }

  private fun skipClassHeaderToBody(source: String, toks: List<Tok>, start: Int): Int {
    var i = start
    while (i < toks.size) {
      val t = toks[i]
      if (t.text == "{" || t.text == "}" || t.text == ";") return i
      if (t.text == "(" || t.text == "[") {
        val close = findMatchingDelim(toks, i, t.text, if (t.text == "(") ")" else "]")
        i = if (close > i) close + 1 else i + 1
        continue
      }
      if (t.text == "<") {
        val close = findMatchingAngle(toks, i)
        i = if (close > i) close + 1 else i + 1
        continue
      }
      if (i > start && hasNewlineBetween(source, toks[i - 1].end, t.start)) {
        // Stop if a bodyless class/interface/object is followed by a new declaration on a new line
        // (unless the previous token opened a continuation such as `:`, `,`, `where`, `by`, or
        // `(`).
        val prev = toks[i - 1].text
        val continues =
            prev == ":" ||
                prev == "," ||
                prev == "where" ||
                prev == "by" ||
                prev == "." ||
                prev == "class" ||
                prev == "interface" ||
                prev == "object"
        if (
            !continues &&
                isDeclBoundaryOnNewLine(toks, i) &&
                t.text != "constructor" &&
                t.text != "where"
        ) {
          return i
        }
      }
      i++
    }
    return i
  }

  /**
   * Scans from the token right after `fun` to the `{` or `=` opening the body, or to the start of
   * the next declaration if the function is bodyless (abstract / interface / external).
   */
  private fun scanFunctionHeader(source: String, toks: List<Tok>, start: Int): Int {
    var i = start
    // Optional `<typeParams>`
    if (i < toks.size && toks[i].text == "<") {
      val close = findMatchingAngle(toks, i)
      i = if (close > i) close + 1 else i + 1
    }
    // Scan receiver + name until the parameter list `(`.
    // A receiver may itself be parenthesized, e.g. `fun ((A) -> B).foo(x: Int)`, in which case
    // the closing `)` is immediately followed by `.` or `?`.
    var seenParams = false
    while (i < toks.size) {
      val t = toks[i]
      if (t.text == "(") {
        val close = findMatchingDelim(toks, i, "(", ")")
        val after = if (close > i) close + 1 else i + 1
        val isReceiverType =
            after < toks.size && (toks[after].text == "." || toks[after].text == "?")
        i = after
        if (!isReceiverType) {
          seenParams = true
          break
        }
        continue
      }
      if (t.text == "<") {
        val close = findMatchingAngle(toks, i)
        i = if (close > i) close + 1 else i + 1
        continue
      }
      if (t.text == "@") {
        i = skipAnnotation(toks, i)
        continue
      }
      if (t.text == "{" || t.text == "}" || t.text == ";" || t.text == "=") return i
      i++
    }
    if (!seenParams) return i

    // Optional `: ReturnType`
    if (i < toks.size && toks[i].text == ":") {
      i = skipTypeExpression(source, toks, i + 1)
    }
    // Optional `where T : Bound, ...`
    if (i < toks.size && toks[i].text == "where") {
      i = skipWhereClause(source, toks, i + 1)
    }
    return i
  }

  /**
   * Scans from the token right after `val`/`var`, returning `(hasExplicitType, nextIndex)` where
   * `nextIndex` points at `=`, `by`, or the next declaration/accessor.
   */
  private fun scanPropertyHeader(source: String, toks: List<Tok>, start: Int): Pair<Boolean, Int> {
    var i = start
    if (i < toks.size && toks[i].text == "<") {
      val close = findMatchingAngle(toks, i)
      i = if (close > i) close + 1 else i + 1
    }
    // Skip receiver + property name (or destructuring `(...)` though rare outside bodies).
    while (i < toks.size) {
      val t = toks[i]
      if (
          t.text == ":" ||
              t.text == "=" ||
              t.text == "by" ||
              t.text == ";" ||
              t.text == "}" ||
              t.text == "{"
      ) {
        break
      }
      if (t.text == "(") {
        val close = findMatchingDelim(toks, i, "(", ")")
        i = if (close > i) close + 1 else i + 1
        continue
      }
      if (t.text == "<") {
        val close = findMatchingAngle(toks, i)
        i = if (close > i) close + 1 else i + 1
        continue
      }
      if (t.text == "@") {
        i = skipAnnotation(toks, i)
        continue
      }
      if (i > start && hasNewlineBetween(source, toks[i - 1].end, t.start)) {
        val prev = toks[i - 1].text
        if (prev != "." && prev != "?" && prev != ">" && isDeclBoundaryOnNewLine(toks, i)) {
          return false to i
        }
      }
      i++
    }
    var hasType = false
    if (i < toks.size && toks[i].text == ":") {
      hasType = true
      i = skipTypeExpression(source, toks, i + 1)
    }
    if (i < toks.size && toks[i].text == "where") {
      i = skipWhereClause(source, toks, i + 1)
    }
    return hasType to i
  }

  private fun skipTypeExpression(source: String, toks: List<Tok>, start: Int): Int {
    var i = start
    while (i < toks.size) {
      val t = toks[i]
      if (
          t.text == "{" ||
              t.text == "=" ||
              t.text == "by" ||
              t.text == ";" ||
              t.text == "}" ||
              t.text == "where"
      ) {
        return i
      }
      if (t.text == "@") {
        // Type annotation (e.g. `@Composable () -> Unit`) vs next declaration annotation on new
        // line.
        if (i > start && hasNewlineBetween(source, toks[i - 1].end, t.start)) {
          val prev = toks[i - 1].text
          if (prev != ":" && prev != "->" && prev != "&" && prev != ".") return i
        }
        i = skipAnnotation(toks, i)
        continue
      }
      if (t.text == "(") {
        val close = findMatchingDelim(toks, i, "(", ")")
        i = if (close > i) close + 1 else i + 1
        continue
      }
      if (t.text == "<") {
        val close = findMatchingAngle(toks, i)
        i = if (close > i) close + 1 else i + 1
        continue
      }
      if (i > start && hasNewlineBetween(source, toks[i - 1].end, t.start)) {
        val prev = toks[i - 1].text
        val continues =
            prev == ":" || prev == "." || prev == "->" || prev == "&" || prev == "suspend"
        if (!continues && isDeclBoundaryOnNewLine(toks, i)) return i
      }
      i++
    }
    return i
  }

  private fun skipWhereClause(source: String, toks: List<Tok>, start: Int): Int {
    var i = start
    while (i < toks.size) {
      val t = toks[i]
      if (t.text == "{" || t.text == "=" || t.text == "by" || t.text == ";" || t.text == "}") {
        return i
      }
      if (t.text == "(") {
        val close = findMatchingDelim(toks, i, "(", ")")
        i = if (close > i) close + 1 else i + 1
        continue
      }
      if (t.text == "<") {
        val close = findMatchingAngle(toks, i)
        i = if (close > i) close + 1 else i + 1
        continue
      }
      if (t.text == "@") {
        if (i > start && hasNewlineBetween(source, toks[i - 1].end, t.start)) {
          val prev = toks[i - 1].text
          if (prev != ":" && prev != "," && prev != "->") return i
        }
        i = skipAnnotation(toks, i)
        continue
      }
      if (i > start && hasNewlineBetween(source, toks[i - 1].end, t.start)) {
        val prev = toks[i - 1].text
        val continues = prev == ":" || prev == "," || prev == "." || prev == "->" || prev == "&"
        if (!continues && isDeclBoundaryOnNewLine(toks, i)) return i
      }
      i++
    }
    return i
  }

  private fun extractFunctionName(source: String, toks: List<Tok>, start: Int): String? {
    var i = start
    if (i < toks.size && toks[i].text == "<") {
      val close = findMatchingAngle(toks, i)
      i = if (close > i) close + 1 else i + 1
    }
    var lastIdent: Tok? = null
    while (i < toks.size) {
      val t = toks[i]
      if (t.text == "(") {
        val close = findMatchingDelim(toks, i, "(", ")")
        val after = if (close > i) close + 1 else i + 1
        val isReceiverType =
            after < toks.size && (toks[after].text == "." || toks[after].text == "?")
        if (!isReceiverType) return lastIdent?.let { unbacktick(it.slice(source)) }
        i = after
        continue
      }
      if (t.text == "<") {
        val close = findMatchingAngle(toks, i)
        i = if (close > i) close + 1 else i + 1
        continue
      }
      if (t.text == "@") {
        i = skipAnnotation(toks, i)
        continue
      }
      if (t.text == "{" || t.text == "}" || t.text == ";" || t.text == "=") {
        return lastIdent?.let { unbacktick(it.slice(source)) }
      }
      if (t.kind == TokKind.IDENT) lastIdent = t
      i++
    }
    return lastIdent?.let { unbacktick(it.slice(source)) }
  }

  private fun extractPropertyName(source: String, toks: List<Tok>, start: Int): String? {
    var i = start
    if (i < toks.size && toks[i].text == "<") {
      val close = findMatchingAngle(toks, i)
      i = if (close > i) close + 1 else i + 1
    }
    var lastIdent: Tok? = null
    while (i < toks.size) {
      val t = toks[i]
      if (
          t.text == ":" ||
              t.text == "=" ||
              t.text == "by" ||
              t.text == ";" ||
              t.text == "}" ||
              t.text == "{" ||
              t.text == "where"
      ) {
        return lastIdent?.let { unbacktick(it.slice(source)) }
      }
      if (t.text == "(") {
        val close = findMatchingDelim(toks, i, "(", ")")
        i = if (close > i) close + 1 else i + 1
        continue
      }
      if (t.text == "<") {
        val close = findMatchingAngle(toks, i)
        i = if (close > i) close + 1 else i + 1
        continue
      }
      if (t.text == "@") {
        i = skipAnnotation(toks, i)
        continue
      }
      if (i > start && hasNewlineBetween(source, toks[i - 1].end, t.start)) {
        val prev = toks[i - 1].text
        if (prev != "." && prev != "?" && prev != ">" && isDeclBoundaryOnNewLine(toks, i)) {
          return lastIdent?.let { unbacktick(it.slice(source)) }
        }
      }
      if (t.kind == TokKind.IDENT) lastIdent = t
      i++
    }
    return lastIdent?.let { unbacktick(it.slice(source)) }
  }

  private fun skipToLineEnd(source: String, toks: List<Tok>, start: Int): Int {
    var i = start
    while (i < toks.size) {
      if (i > start && hasNewlineBetween(source, toks[i - 1].end, toks[i].start)) return i
      if (toks[i].text == ";") return i + 1
      i++
    }
    return i
  }

  private fun findMatchingBrace(toks: List<Tok>, open: Int): Int {
    var depth = 0
    for (j in open until toks.size) {
      when (toks[j].text) {
        "{" -> depth++
        "}" -> {
          depth--
          if (depth == 0) return j
        }
      }
    }
    return -1
  }

  private fun findMatchingDelim(
      toks: List<Tok>,
      open: Int,
      openSym: String,
      closeSym: String,
  ): Int {
    var depth = 0
    for (j in open until toks.size) {
      when (toks[j].text) {
        openSym -> depth++
        closeSym -> {
          depth--
          if (depth == 0) return j
        }
      }
    }
    return -1
  }

  private fun findMatchingAngle(toks: List<Tok>, open: Int): Int {
    var depth = 0
    for (j in open until toks.size) {
      val s = toks[j].text
      if (s == "<") {
        depth++
      } else if (s == ">") {
        depth--
        if (depth == 0) return j
      } else if (s == "{" || s == "}" || s == ";") {
        return -1
      }
    }
    return -1
  }

  private fun containsContractCall(source: String, start: Int, end: Int): Boolean {
    var idx = source.indexOf("contract", start)
    while (idx in start until end) {
      val beforeOk = idx == start || !isIdentPart(source[idx - 1])
      val afterIdx = idx + "contract".length
      val afterOk = afterIdx >= end || !isIdentPart(source[afterIdx])
      if (beforeOk && afterOk) return true
      idx = source.indexOf("contract", afterIdx)
    }
    return false
  }

  private fun padNewlines(replacement: String, source: String, start: Int, end: Int): String {
    var nl = 0
    for (k in start until end) {
      if (source[k] == '\n') nl++
    }
    if (nl == 0) return replacement
    val sb = StringBuilder(replacement.length + nl)
    sb.append(replacement)
    for (k in 0 until nl) sb.append('\n')
    return sb.toString()
  }

  private fun hasNewlineBetween(source: String, start: Int, end: Int): Boolean {
    for (k in start until end) {
      if (source[k] == '\n') return true
    }
    return false
  }

  private fun unbacktick(s: String): String =
      if (s.length >= 2 && s.startsWith('`') && s.endsWith('`')) s.substring(1, s.length - 1) else s

  private fun isIdentPart(c: Char): Boolean = c.isLetterOrDigit() || c == '_'

  private val ASCII_SYMBOLS = Array(128) { it.toChar().toString() }

  /**
   * Lexes Kotlin source into tokens, skipping comments and treating string/char literals (including
   * nested `${ ... }` string templates, multi-dollar raw strings, and nested `/* */` block
   * comments) as opaque [TokKind.LITERAL] tokens.
   */
  private fun tokenize(source: String, skipBraceBodies: Boolean = false): List<Tok> {
    val n = source.length
    val toks = ArrayList<Tok>(if (skipBraceBodies) 64 else n / 6 + 16)
    var i = 0

    fun scanNormalString(start: Int, dollarPrefix: Int): Int {
      var j = start + 1
      while (j < n) {
        val c = source[j]
        if (c == '\\') {
          j += 2
          continue
        }
        if (c == '"') return j + 1
        if (c == '$') {
          var ds = 0
          while (j + ds < n && source[j + ds] == '$') ds++
          if (ds >= dollarPrefix && j + ds < n && source[j + ds] == '{') {
            j = skipTemplateBlock(source, j + ds)
            continue
          }
          j += ds
          continue
        }
        j++
      }
      return n
    }

    fun scanRawString(start: Int, dollarPrefix: Int): Int {
      var j = start + 3
      while (j < n) {
        val c = source[j]
        if (c == '"' && j + 2 < n && source[j + 1] == '"' && source[j + 2] == '"') {
          // Kotlin closes a raw string on the LAST three consecutive quotes.
          var q = j + 3
          while (q < n && source[q] == '"') q++
          return q
        }
        if (c == '$') {
          var ds = 0
          while (j + ds < n && source[j + ds] == '$') ds++
          if (ds >= dollarPrefix && j + ds < n && source[j + ds] == '{') {
            j = skipTemplateBlock(source, j + ds)
            continue
          }
          j += ds
          continue
        }
        j++
      }
      return n
    }

    while (i < n) {
      val c = source[i]
      if (c.isWhitespace()) {
        i++
        continue
      }
      // Line comment
      if (c == '/' && i + 1 < n && source[i + 1] == '/') {
        val nl = source.indexOf('\n', i + 2)
        i = if (nl < 0) n else nl + 1
        continue
      }
      // Nested block comment
      if (c == '/' && i + 1 < n && source[i + 1] == '*') {
        i = skipBlockComment(source, i)
        continue
      }
      // Multi-dollar string prefix (Kotlin 2.1+): `$$"..."` or `$$"""..."""`
      if (c == '$') {
        var ds = 0
        while (i + ds < n && source[i + ds] == '$') ds++
        if (i + ds < n && source[i + ds] == '"') {
          val qStart = i + ds
          val end =
              if (qStart + 2 < n && source[qStart + 1] == '"' && source[qStart + 2] == '"') {
                scanRawString(qStart, ds)
              } else {
                scanNormalString(qStart, ds)
              }
          toks.add(Tok(TokKind.LITERAL, "\"\"", i, end))
          i = end
          continue
        }
      }
      // Triple-quoted raw string
      if (c == '"' && i + 2 < n && source[i + 1] == '"' && source[i + 2] == '"') {
        val end = scanRawString(i, 1)
        toks.add(Tok(TokKind.LITERAL, "\"\"\"\"\"\"", i, end))
        i = end
        continue
      }
      // Normal string literal
      if (c == '"') {
        val end = scanNormalString(i, 1)
        toks.add(Tok(TokKind.LITERAL, "\"\"", i, end))
        i = end
        continue
      }
      // Char literal
      if (c == '\'') {
        var j = i + 1
        while (j < n && source[j] != '\'') {
          j += if (source[j] == '\\') 2 else 1
        }
        val end = minOf(j + 1, n)
        toks.add(Tok(TokKind.LITERAL, "''", i, end))
        i = end
        continue
      }
      // Backtick identifier (text sliced on demand only when naming a top-level declaration)
      if (c == '`') {
        val close = source.indexOf('`', i + 1)
        val end = if (close < 0) n else close + 1
        toks.add(Tok(TokKind.IDENT, "", i, end))
        i = end
        continue
      }
      // Arrow `->` (kept as a single symbol so `>` does not close `<typeArgs>`)
      if (c == '-' && i + 1 < n && source[i + 1] == '>') {
        toks.add(Tok(TokKind.SYMBOL, "->", i, i + 2))
        i += 2
        continue
      }
      // Identifier / keyword: match keywords without allocating a String; non-keywords stay empty
      // until sliced by package/declaration name extraction.
      if (c.isLetter() || c == '_') {
        var j = i + 1
        while (j < n && isIdentPart(source[j])) j++
        toks.add(Tok(TokKind.IDENT, matchKeyword(source, i, j), i, j))
        i = j
        continue
      }
      // Number literal
      if (c.isDigit()) {
        var j = i + 1
        while (j < n && (source[j].isLetterOrDigit() || source[j] == '_')) j++
        toks.add(Tok(TokKind.LITERAL, "0", i, j))
        i = j
        continue
      }
      // Skip entire `{ ... }` blocks wholesale when only top-level declarations are indexed.
      if (skipBraceBodies && c == '{') {
        val closeEnd = skipTemplateBlock(source, i)
        toks.add(Tok(TokKind.SYMBOL, "{", i, i + 1))
        toks.add(Tok(TokKind.SYMBOL, "}", maxOf(i + 1, closeEnd - 1), closeEnd))
        i = closeEnd
        continue
      }
      // Single-char symbol
      val sym = if (c.code < 128) ASCII_SYMBOLS[c.code] else c.toString()
      toks.add(Tok(TokKind.SYMBOL, sym, i, i + 1))
      i++
    }
    return toks
  }

  private fun matchKeyword(source: String, start: Int, end: Int): String {
    val len = end - start
    if (len < 2 || len > 11) return ""
    val c0 = source[start]
    if (c0 < 'a' || c0 > 'z') return ""
    return when (len) {
      2 ->
          when (c0) {
            'b' -> if (source.regionMatches(start, "by", 0, 2)) "by" else ""
            'i' -> if (source.regionMatches(start, "in", 0, 2)) "in" else ""
            else -> ""
          }
      3 ->
          when (c0) {
            'f' -> if (source.regionMatches(start, "fun", 0, 3)) "fun" else ""
            'g' -> if (source.regionMatches(start, "get", 0, 3)) "get" else ""
            'o' -> if (source.regionMatches(start, "out", 0, 3)) "out" else ""
            's' -> if (source.regionMatches(start, "set", 0, 3)) "set" else ""
            'v' ->
                when {
                  source.regionMatches(start, "val", 0, 3) -> "val"
                  source.regionMatches(start, "var", 0, 3) -> "var"
                  else -> ""
                }
            else -> ""
          }
      4 ->
          when (c0) {
            'd' -> if (source.regionMatches(start, "data", 0, 4)) "data" else ""
            'e' -> if (source.regionMatches(start, "enum", 0, 4)) "enum" else ""
            'i' -> if (source.regionMatches(start, "init", 0, 4)) "init" else ""
            'o' -> if (source.regionMatches(start, "open", 0, 4)) "open" else ""
            't' -> if (source.regionMatches(start, "this", 0, 4)) "this" else ""
            else -> ""
          }
      5 ->
          when (c0) {
            'c' ->
                when {
                  source.regionMatches(start, "class", 0, 5) -> "class"
                  source.regionMatches(start, "const", 0, 5) -> "const"
                  else -> ""
                }
            'f' -> if (source.regionMatches(start, "final", 0, 5)) "final" else ""
            'i' ->
                when {
                  source.regionMatches(start, "infix", 0, 5) -> "infix"
                  source.regionMatches(start, "inner", 0, 5) -> "inner"
                  else -> ""
                }
            's' -> if (source.regionMatches(start, "super", 0, 5)) "super" else ""
            'v' -> if (source.regionMatches(start, "value", 0, 5)) "value" else ""
            'w' -> if (source.regionMatches(start, "where", 0, 5)) "where" else ""
            else -> ""
          }
      6 ->
          when (c0) {
            'a' -> if (source.regionMatches(start, "actual", 0, 6)) "actual" else ""
            'e' -> if (source.regionMatches(start, "expect", 0, 6)) "expect" else ""
            'i' ->
                when {
                  source.regionMatches(start, "import", 0, 6) -> "import"
                  source.regionMatches(start, "inline", 0, 6) -> "inline"
                  else -> ""
                }
            'o' -> if (source.regionMatches(start, "object", 0, 6)) "object" else ""
            'p' -> if (source.regionMatches(start, "public", 0, 6)) "public" else ""
            's' -> if (source.regionMatches(start, "sealed", 0, 6)) "sealed" else ""
            'v' -> if (source.regionMatches(start, "vararg", 0, 6)) "vararg" else ""
            else -> ""
          }
      7 ->
          when (c0) {
            'c' -> if (source.regionMatches(start, "context", 0, 7)) "context" else ""
            'p' ->
                when {
                  source.regionMatches(start, "package", 0, 7) -> "package"
                  source.regionMatches(start, "private", 0, 7) -> "private"
                  else -> ""
                }
            'r' -> if (source.regionMatches(start, "reified", 0, 7)) "reified" else ""
            's' -> if (source.regionMatches(start, "suspend", 0, 7)) "suspend" else ""
            't' -> if (source.regionMatches(start, "tailrec", 0, 7)) "tailrec" else ""
            else -> ""
          }
      8 ->
          when (c0) {
            'a' -> if (source.regionMatches(start, "abstract", 0, 8)) "abstract" else ""
            'e' -> if (source.regionMatches(start, "external", 0, 8)) "external" else ""
            'i' -> if (source.regionMatches(start, "internal", 0, 8)) "internal" else ""
            'l' -> if (source.regionMatches(start, "lateinit", 0, 8)) "lateinit" else ""
            'n' -> if (source.regionMatches(start, "noinline", 0, 8)) "noinline" else ""
            'o' ->
                when {
                  source.regionMatches(start, "operator", 0, 8) -> "operator"
                  source.regionMatches(start, "override", 0, 8) -> "override"
                  else -> ""
                }
            else -> ""
          }
      9 ->
          when (c0) {
            'c' -> if (source.regionMatches(start, "companion", 0, 9)) "companion" else ""
            'i' -> if (source.regionMatches(start, "interface", 0, 9)) "interface" else ""
            'p' -> if (source.regionMatches(start, "protected", 0, 9)) "protected" else ""
            't' -> if (source.regionMatches(start, "typealias", 0, 9)) "typealias" else ""
            else -> ""
          }
      10 -> if (c0 == 'a' && source.regionMatches(start, "annotation", 0, 10)) "annotation" else ""
      11 ->
          when (c0) {
            'c' ->
                when {
                  source.regionMatches(start, "constructor", 0, 11) -> "constructor"
                  source.regionMatches(start, "crossinline", 0, 11) -> "crossinline"
                  else -> ""
                }
            else -> ""
          }
      else -> ""
    }
  }

  private fun skipBlockComment(source: String, start: Int): Int {
    val n = source.length
    var i = start + 2
    var depth = 1
    while (i < n && depth > 0) {
      if (source[i] == '/' && i + 1 < n && source[i + 1] == '*') {
        depth++
        i += 2
      } else if (source[i] == '*' && i + 1 < n && source[i + 1] == '/') {
        depth--
        i += 2
      } else {
        i++
      }
    }
    return i
  }

  private fun skipTemplateBlock(source: String, openBrace: Int): Int {
    val n = source.length
    var i = openBrace + 1
    var depth = 1
    while (i < n && depth > 0) {
      val c = source[i]
      when {
        c == '{' -> {
          depth++
          i++
        }
        c == '}' -> {
          depth--
          i++
        }
        c == '/' && i + 1 < n && source[i + 1] == '/' -> {
          val nl = source.indexOf('\n', i + 2)
          i = if (nl < 0) n else nl + 1
        }
        c == '/' && i + 1 < n && source[i + 1] == '*' -> {
          i = skipBlockComment(source, i)
        }
        c == '$' -> {
          var ds = 0
          while (i + ds < n && source[i + ds] == '$') ds++
          if (i + ds < n && source[i + ds] == '"') {
            val qStart = i + ds
            if (qStart + 2 < n && source[qStart + 1] == '"' && source[qStart + 2] == '"') {
              var j = qStart + 3
              while (j < n) {
                if (source[j] == '"' && j + 2 < n && source[j + 1] == '"' && source[j + 2] == '"') {
                  j += 3
                  while (j < n && source[j] == '"') j++
                  break
                }
                if (source[j] == '$') {
                  var d2 = 0
                  while (j + d2 < n && source[j + d2] == '$') d2++
                  if (d2 >= ds && j + d2 < n && source[j + d2] == '{') {
                    j = skipTemplateBlock(source, j + d2)
                    continue
                  }
                  j += d2
                  continue
                }
                j++
              }
              i = j
            } else {
              var j = qStart + 1
              while (j < n) {
                if (source[j] == '\\') {
                  j += 2
                  continue
                }
                if (source[j] == '"') {
                  j++
                  break
                }
                if (source[j] == '$') {
                  var d2 = 0
                  while (j + d2 < n && source[j + d2] == '$') d2++
                  if (d2 >= ds && j + d2 < n && source[j + d2] == '{') {
                    j = skipTemplateBlock(source, j + d2)
                    continue
                  }
                  j += d2
                  continue
                }
                j++
              }
              i = j
            }
          } else {
            i += ds
          }
        }
        c == '"' && i + 2 < n && source[i + 1] == '"' && source[i + 2] == '"' -> {
          var j = i + 3
          while (j < n) {
            if (source[j] == '"' && j + 2 < n && source[j + 1] == '"' && source[j + 2] == '"') {
              j += 3
              while (j < n && source[j] == '"') j++
              break
            }
            if (source[j] == '$' && j + 1 < n && source[j + 1] == '{') {
              j = skipTemplateBlock(source, j + 1)
              continue
            }
            j++
          }
          i = j
        }
        c == '"' -> {
          var j = i + 1
          while (j < n) {
            if (source[j] == '\\') {
              j += 2
              continue
            }
            if (source[j] == '"') {
              j++
              break
            }
            if (source[j] == '$' && j + 1 < n && source[j + 1] == '{') {
              j = skipTemplateBlock(source, j + 1)
              continue
            }
            j++
          }
          i = j
        }
        c == '\'' -> {
          var j = i + 1
          while (j < n && source[j] != '\'') {
            j += if (source[j] == '\\') 2 else 1
          }
          i = minOf(j + 1, n)
        }
        c == '`' -> {
          val close = source.indexOf('`', i + 1)
          i = if (close < 0) n else close + 1
        }
        else -> i++
      }
    }
    return i
  }
}

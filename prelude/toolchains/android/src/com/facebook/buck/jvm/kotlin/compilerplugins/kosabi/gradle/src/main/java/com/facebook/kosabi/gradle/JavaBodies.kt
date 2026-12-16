/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

@file:JvmName("JavaBodies")

package com.facebook.kosabi.gradle

import java.util.ArrayDeque
import java.util.Deque
import java.util.regex.Pattern

/**
 * Strips the code from a Java source but keeps everything javac needs to write the same ABI:
 * declarations, signatures (so javac still writes the bridges consumers rely on), field
 * initializers (constants), enum constants, annotation defaults, and a constructor's explicit
 * `super(...)`/`this(...)` call. Method bodies become `{ throw null; }`, constructor bodies keep
 * their explicit call followed by `if (true) throw null;`, and initializer blocks become `{ if
 * (true) throw null; }`: blank finals stay definitely assigned and an initializer can still
 * complete normally. A field initializer that cannot be a compile-time constant (the field is not a
 * final, or interface, primitive or `String`) becomes `null`, or is dropped for a primitive that is
 * not final: only constants reach the ABI, and the expression (often an anonymous class with
 * bodies) would otherwise need every type it names. javac then attributes no bodies.
 */
private enum class Kind {
  IDENT,
  PUNCT,
  OTHER,
}

private data class Tok(val kind: Kind, val text: String, val start: Int, val end: Int)

/** Tokens of code, skipping comments, string, char and text-block literals (kept as OTHER). */
private fun tokens(source: String): List<Tok> {
  val result = ArrayList<Tok>()
  var charOffset = 0
  val sourceLength = source.length
  while (charOffset < sourceLength) {
    val currentChar = source[charOffset]
    when {
      Character.isWhitespace(currentChar) -> charOffset++
      source.startsWith("//", charOffset) -> {
        val lineEndOffset = source.indexOf('\n', charOffset)
        charOffset = if (lineEndOffset < 0) sourceLength else lineEndOffset
      }
      source.startsWith("/*", charOffset) -> {
        val commentEndOffset = source.indexOf("*/", charOffset + 2)
        charOffset = if (commentEndOffset < 0) sourceLength else commentEndOffset + 2
      }
      source.startsWith("\"\"\"", charOffset) -> {
        val closingTripleQuoteOffset = source.indexOf("\"\"\"", charOffset + 3)
        val literalEndOffset =
            if (closingTripleQuoteOffset < 0) sourceLength else closingTripleQuoteOffset + 3
        result.add(
            Tok(
                Kind.OTHER,
                source.substring(charOffset, literalEndOffset),
                charOffset,
                literalEndOffset,
            ),
        )
        charOffset = literalEndOffset
      }
      currentChar == '"' || currentChar == '\'' -> {
        var scanCharOffset = charOffset + 1
        while (scanCharOffset < sourceLength && source[scanCharOffset] != currentChar) {
          scanCharOffset += if (source[scanCharOffset] == '\\') 2 else 1
        }
        val literalEndOffset = minOf(scanCharOffset + 1, sourceLength)
        result.add(
            Tok(
                Kind.OTHER,
                source.substring(charOffset, literalEndOffset),
                charOffset,
                literalEndOffset,
            ),
        )
        charOffset = literalEndOffset
      }
      Character.isJavaIdentifierStart(currentChar) || currentChar == '@' -> {
        var tokenEndOffset = charOffset + 1
        while (
            tokenEndOffset < sourceLength && Character.isJavaIdentifierPart(source[tokenEndOffset])
        ) {
          tokenEndOffset++
        }
        result.add(
            Tok(
                Kind.IDENT,
                source.substring(charOffset, tokenEndOffset),
                charOffset,
                tokenEndOffset,
            ),
        )
        charOffset = tokenEndOffset
      }
      Character.isDigit(currentChar) -> {
        var tokenEndOffset = charOffset + 1
        while (
            tokenEndOffset < sourceLength &&
                (Character.isLetterOrDigit(source[tokenEndOffset]) ||
                    source[tokenEndOffset] == '.' ||
                    source[tokenEndOffset] == '_')
        ) {
          tokenEndOffset++
        }
        result.add(
            Tok(
                Kind.OTHER,
                source.substring(charOffset, tokenEndOffset),
                charOffset,
                tokenEndOffset,
            ),
        )
        charOffset = tokenEndOffset
      }
      else -> {
        result.add(Tok(Kind.PUNCT, currentChar.toString(), charOffset, charOffset + 1))
        charOffset++
      }
    }
  }
  return result
}

private class Frame(val isEnum: Boolean, val isInterface: Boolean, val className: String) {
  var enumConstantsDone: Boolean = !isEnum
}

private val CONSTANT_TYPES =
    setOf("byte", "short", "int", "long", "float", "double", "char", "boolean", "String")

/**
 * Whether the field declaration [from, eq) with an initializer at eq may be a compile-time
 * constant, or has a shape this pass does not rewrite (several declarators, no type).
 */
private fun keepInitializer(t: List<Tok>, from: Int, eq: Int, end: Int, top: Frame): Boolean {
  if (eq - from < 2) return true
  if (t[eq - 1].kind != Kind.IDENT) return true
  val type = t[eq - 2]
  var j = eq + 1
  var d = 0
  while (j < end) {
    val y = t[j].text
    if (y == "(" || y == "[" || y == "{") d++
    else if (y == ")" || y == "]" || y == "}") d--
    else if (d == 0 && y == "," && j + 2 < end && t[j + 2].text == "=") return true
    j++
  }
  // A generic or array type ends in `>` or `]`; `java.lang.String` ends in `String`.
  if (type.kind != Kind.IDENT || !CONSTANT_TYPES.contains(type.text)) return false
  if (top.isInterface) return true
  for (k in from until eq) if (t[k].text == "final") return true
  return false
}

/** The stripped source, or null if the source does not parse as expected (keep the original). */
internal fun strip(src: String): String? {
  val t = tokens(src)
  val out = StringBuilder(src.length)
  var copied = 0
  val classes: Deque<Frame> = ArrayDeque()
  var memberStart = 0
  var parenDepth = 0
  var eqAtDepth0 = false
  var eqIdx = -1
  var i = 0
  while (i < t.size) {
    val k = t[i]
    val x = k.text
    if (k.kind == Kind.PUNCT && (x == "(" || x == "[")) parenDepth++
    else if (k.kind == Kind.PUNCT && (x == ")" || x == "]")) parenDepth--
    if (classes.isEmpty()) {
      // Outside any class: package, imports, annotations, the type header.
      if (x == "{" && parenDepth == 0) {
        val f = header(t, memberStart, i) ?: return null
        classes.push(f)
        memberStart = i + 1
        parenDepth = 0
        eqAtDepth0 = false
      } else if (x == ";") {
        memberStart = i + 1
      }
      i++
      continue
    }
    val top = classes.peek()!!
    if (k.kind == Kind.PUNCT && x == "=" && parenDepth == 0 && !eqAtDepth0) {
      eqAtDepth0 = true
      eqIdx = i
    }
    if (x == ";" && parenDepth == 0) {
      val enumConstants = top.isEnum && !top.enumConstantsDone
      if (top.isEnum) top.enumConstantsDone = true
      if (
          eqAtDepth0 &&
              !enumConstants &&
              eqIdx > memberStart &&
              !keepInitializer(t, memberStart, eqIdx, i, top)
      ) {
        val type = t[eqIdx - 2]
        if (type.kind == Kind.IDENT && CONSTANT_TYPES.contains(type.text)) {
          // a primitive that is not final: no initializer (null is not a value of it)
          out.append(src, copied, t[eqIdx - 1].end)
        } else {
          out.append(src, copied, t[eqIdx].end).append(" null")
        }
        copied = k.start
      }
      memberStart = i + 1
      eqAtDepth0 = false
      i++
      continue
    }
    if (x == "}" && parenDepth == 0) {
      classes.pop()
      memberStart = i + 1
      eqAtDepth0 = false
      i++
      continue
    }
    if (x != "{" || parenDepth != 0) {
      i++
      continue
    }
    // A brace at the class-body level: nested type, body, initializer, or expression.
    val close = matching(t, i)
    if (close < 0) return null
    val nested = header(t, memberStart, i)
    if (nested != null) {
      classes.push(nested)
      memberStart = i + 1
      eqAtDepth0 = false
      i++
      continue
    }
    val prev = if (i > memberStart) t[i - 1].text else ""
    val enumConstant = top.isEnum && !top.enumConstantsDone
    val expression = eqAtDepth0 || enumConstant || prev == "default" || prev == ","
    if (expression) {
      // Array initializer, anonymous class, enum constant body, annotation default: keep.
      i = close + 1
      continue
    }
    val replacement: String
    if (i == memberStart || (i == memberStart + 1 && t[memberStart].text == "static")) {
      replacement = "{ if (true) throw null; }"
    } else if (prev == ")" || throwsClause(t, memberStart, i)) {
      val ctor = isConstructor(t, memberStart, i, top.className)
      val ctorCall = if (ctor) explicitCall(src, t, i + 1, close) else null
      replacement =
          if (ctorCall != null) {
            "{ $ctorCall if (true) throw null; }"
          } else if (ctor) {
            "{ if (true) throw null; }"
          } else {
            "{ throw null; }"
          }
    } else {
      return null // unknown shape: keep the original file
    }
    out.append(src, copied, k.start).append(replacement)
    copied = t[close].end
    i = close + 1
    memberStart = close + 1
    eqAtDepth0 = false
  }
  if (!classes.isEmpty()) return null
  out.append(src, copied, src.length)
  return pruneImports(out.toString())
}

private val IMPORT =
    Pattern.compile(
        "^[ \\t]*import\\s+(static\\s+)?([\\w.]+)\\s*;[ \\t]*$",
        Pattern.MULTILINE,
    )

private val IDENT = Pattern.compile("\\b[A-Za-z_$][\\w$]*\\b")

/**
 * Drops single-type and static imports whose name the stripped code no longer mentions: javac
 * resolves every import of a file it reads, and imports used only by the removed bodies would
 * otherwise need their types. Wildcard imports stay. Lines stay (blank), so positions do not move.
 */
internal fun pruneImports(text: String): String {
  val used = HashSet<String>()
  val id = IDENT.matcher(StarImports.mask(IMPORT.matcher(text).replaceAll("")))
  while (id.find()) used.add(id.group())
  val m = IMPORT.matcher(text)
  val sb = StringBuilder()
  while (m.find()) {
    val path = m.group(2)
    val name = path.substring(path.lastIndexOf('.') + 1)
    m.appendReplacement(
        sb,
        if (used.contains(name)) java.util.regex.Matcher.quoteReplacement(m.group()) else "",
    )
  }
  m.appendTail(sb)
  return sb.toString()
}

/**
 * Renames the parameters of interface methods to `p0, p1, ...`: what Kotlin sees in a Java
 * interface read from a class file compiled without `-parameters`, and so the names it gives the
 * members a class delegates to that interface (`: I by d`). For stand-in copies, which Kotlin reads
 * as sources: their bodies are stripped, so nothing refers to the old names.
 */
internal fun positionalInterfaceParameters(src: String): String {
  val t = tokens(src)
  val out = StringBuilder(src.length)
  var copied = 0
  val frames: Deque<Boolean> = ArrayDeque() // per open brace: an interface body?
  var memberStart = 0
  var eq = false
  var i = 0
  while (i < t.size) {
    val k = t[i]
    val x = k.text
    if (k.kind != Kind.PUNCT) {
      i++
      continue
    }
    if (x == "{") {
      val f = header(t, memberStart, i)
      val iface = f != null && f.isInterface && !headerIsAnnotation(t, memberStart, i)
      frames.push(iface)
      memberStart = i + 1
      eq = false
    } else if (x == "}") {
      if (!frames.isEmpty()) frames.pop()
      memberStart = i + 1
      eq = false
    } else if (x == ";") {
      memberStart = i + 1
      eq = false
    } else if (x == "=") {
      eq = true
    } else if (
        x == "(" &&
            !eq &&
            !frames.isEmpty() &&
            frames.peek() == true &&
            i > memberStart &&
            t[i - 1].kind == Kind.IDENT &&
            !t[i - 1].text.startsWith("@") &&
            i - 2 >= memberStart &&
            t[i - 2].text != "." &&
            t[i - 2].text != "new"
    ) {
      var close = -1
      var j = i
      var d = 0
      while (j < t.size) {
        val y = t[j].text
        if (y == "(") d++
        else if (y == ")" && --d == 0) {
          close = j
          break
        }
        j++
      }
      if (close < 0) return src
      var param = 0
      var segStart = i + 1
      j = i + 1
      var paren = 0
      var angle = 0
      while (j <= close) {
        val y = t[j].text
        if (j < close && (y == "(" || y == "<")) {
          if (y == "(") paren++ else angle++
        } else if (j < close && (y == ")" || y == ">")) {
          if (y == ")") paren-- else angle--
        } else if (j == close || (y == "," && paren == 0 && angle == 0)) {
          var name = j - 1
          while (name >= segStart && (t[name].text == "]" || t[name].text == "[")) name--
          if (name > segStart && t[name].kind == Kind.IDENT) {
            out.append(src, copied, t[name].start).append('p').append(param)
            copied = t[name].end
          }
          if (name >= segStart) param++
          segStart = j + 1
        }
        j++
      }
      i = close + 1
      continue
    }
    i++
  }
  out.append(src, copied, src.length)
  return out.toString()
}

private fun headerIsAnnotation(t: List<Tok>, from: Int, to: Int): Boolean {
  for (j in from until to) {
    val x = t[j].text
    if (x == "@interface") return true
    if (x == "@" && j + 1 < to && t[j + 1].text == "interface") return true
  }
  return false
}

/**
 * Writes stripped copies: args = [--positional-interface-parameters] src-root out-root file... (out
 * keeps the paths below src-root).
 */
fun main(argv: Array<String>) {
  val positional = argv.isNotEmpty() && argv[0] == "--positional-interface-parameters"
  val args = if (positional) argv.copyOfRange(1, argv.size) else argv
  val root = java.nio.file.Path.of(args[0]).toRealPath()
  val out = java.nio.file.Path.of(args[1])
  var n = 0
  var kept = 0
  for (i in 2 until args.size) {
    val f = java.nio.file.Path.of(args[i]).toRealPath()
    val text = java.nio.file.Files.readString(f)
    var s = strip(text)
    if (s == null) {
      s = text
      kept++
    }
    val r = if (positional) positionalInterfaceParameters(s) else s
    val d = out.resolve(root.relativize(f).toString())
    java.nio.file.Files.createDirectories(d.parent)
    java.nio.file.Files.writeString(d, r)
    n++
  }
  println("stripped " + (n - kept) + " kept " + kept)
}

private fun matching(t: List<Tok>, open: Int): Int {
  var d = 0
  for (j in open until t.size) {
    val x = t[j].text
    if (t[j].kind != Kind.PUNCT) continue
    if (x == "{") d++ else if (x == "}" && --d == 0) return j
  }
  return -1
}

/** A type header (`class X`, `interface X`, `enum X`, `@interface X`, `record X`) in [from, to). */
private fun header(t: List<Tok>, from: Int, to: Int): Frame? {
  for (j in from until to) {
    val x = t[j].text
    if (t[j].kind != Kind.IDENT) continue
    if (
        (x == "class" || x == "interface" || x == "enum" || x == "@interface" || x == "record") &&
            j + 1 < to &&
            t[j + 1].kind == Kind.IDENT
    ) {
      if (j > from && t[j - 1].text == ".") continue // `.class` literal
      return Frame(x == "enum", x == "interface", t[j + 1].text)
    }
    if (x == "@" && j + 1 < to && t[j + 1].text == "interface") {
      return Frame(false, true, if (j + 2 < to) t[j + 2].text else "")
    }
  }
  return null
}

private fun throwsClause(t: List<Tok>, from: Int, to: Int): Boolean {
  for (j in from until to) if (t[j].text == "throws") return true
  return false
}

/** A constructor: the identifier before the parameter list is the class name. */
private fun isConstructor(t: List<Tok>, from: Int, to: Int, className: String): Boolean {
  var j = from
  while (j + 1 < to) {
    val x = t[j].text
    if (x.startsWith("@") && x != "@interface") {
      // An annotation, possibly qualified, with or without arguments: skip the dotted name
      // and the argument list, so a qualified name ending in `Name(` is not read as the
      // member name.
      j++
      while (j + 1 < to && t[j].text == "." && t[j + 1].kind == Kind.IDENT) j += 2
      if (j < to && t[j].text == "(") {
        var d = 0
        while (j < to) {
          if (t[j].text == "(") d++ else if (t[j].text == ")" && --d == 0) break
          j++
        }
        j++
      }
      continue
    }
    if (t[j + 1].text == "(") return x == className
    j++
  }
  return false
}

/** The constructor body's leading `super(...);` or `this(...);` (with type args), or null. */
private fun explicitCall(src: String, t: List<Tok>, from: Int, close: Int): String? {
  var j = from
  if (j < close && t[j].text == "<") {
    var d = 0
    while (j < close) {
      if (t[j].text == "<") d++
      else if (t[j].text == ">" && --d == 0) {
        j++
        break
      }
      j++
    }
  }
  while (
      j + 1 < close &&
          t[j].kind == Kind.IDENT &&
          t[j + 1].text == "." &&
          t[j].text != "super" &&
          t[j].text != "this"
  ) {
    j += 2
  } // outer.super(...)
  if (j >= close) return null
  val x = t[j].text
  if (!(x == "super" || x == "this") || j + 1 >= close || t[j + 1].text != "(") return null
  var d = 0
  for (m in j + 1 until close) {
    val y = t[m].text
    if (y == "(") d++
    else if (y == ")" && --d == 0) {
      if (m + 1 < close && t[m + 1].text == ";") {
        return src.substring(t[from].start, t[m + 1].end)
      }
      return null
    }
  }
  return null
}

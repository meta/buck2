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

import java.io.IOException
import java.io.UncheckedIOException
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.security.MessageDigest
import java.security.NoSuchAlgorithmException

/**
 * A hash of a Kotlin file that ignores what a Kosabi source-only ABI does not read: the block
 * bodies of non-inline functions. Kosabi empties those bodies before resolution, so a change inside
 * one cannot change the ABI. The only thing it reads from them is whether they declare local
 * classes (lambdas, anonymous objects, callable references, local functions), which numbers the
 * local classes of a same-named kept inline body; that bit stays in the hash.
 *
 * Everything else (signatures, expression bodies, property initializers and accessors, inline
 * bodies, annotations, default values) is hashed token by token. Comments and whitespace are not.
 * Any token the lexer does not understand is hashed as is, so a wrong guess only costs a rerun.
 */
internal object SignatureHash {
  fun of(file: Path): ByteArray {
    val text: String
    try {
      text = Files.readString(file, StandardCharsets.UTF_8)
    } catch (e: IOException) {
      throw UncheckedIOException(e)
    }
    return digest(strip(tokens(text)))
  }

  fun digest(tokens: List<String>): ByteArray {
    val md = sha256()
    for (t in tokens) {
      md.update(t.toByteArray(StandardCharsets.UTF_8))
      md.update(0.toByte())
    }
    return md.digest()
  }

  fun sha256(): MessageDigest {
    try {
      return MessageDigest.getInstance("SHA-256")
    } catch (e: NoSuchAlgorithmException) {
      throw IllegalStateException(e)
    }
  }

  /**
   * Replaces the block bodies of non-inline named functions with one token that records whether
   * they had local classes. Nothing is stripped from an inline declaration onward until the block
   * that declares it closes (to the end of the file for a top-level one): an anonymous object in an
   * inline body is emitted with the body, member functions included. A file with an inline
   * declaration keeps every line end, since a kept inline body and its SMAP carry line numbers.
   */
  fun strip(input: List<String>): List<String> {
    val exactLines = input.contains("inline")
    val out = ArrayList<String>(input.size)
    var depth = 0
    var protectDepth = -1
    var i = 0
    while (i < input.size) {
      val t = input[i]
      if (t == "{") depth++
      if (t == "}") {
        depth--
        if (protectDepth >= 0 && depth < protectDepth) protectDepth = -1
      }
      if (t == "inline" && protectDepth < 0) protectDepth = depth
      val bodyStart =
          if (protectDepth < 0 && t == "fun" && isNamedFunction(input, i)) {
            blockBodyStart(input, i + 1)
          } else {
            -1
          }
      if (bodyStart < 0) {
        out.add(t)
        i++
        continue
      }
      for (k in i until bodyStart) out.add(input[k])
      val end = matchingBrace(input, bodyStart)
      if (end < 0) {
        // Unbalanced: hash the rest as is.
        for (k in bodyStart until input.size) out.add(input[k])
        break
      }
      var localClasses = false
      var lines = 0
      for (k in bodyStart + 1 until end) {
        val b = input[k]
        if (b == "\n") lines++
        localClasses =
            localClasses ||
                b == "{" ||
                b == "object" ||
                b == "::" ||
                b == "fun" ||
                b == "class" ||
                b == "interface"
      }
      out.add(
          (if (localClasses) "\u0001BODY+" else "\u0001BODY-") + (if (exactLines) lines else ""),
      )
      i = end + 1
    }
    if (exactLines) return out
    val collapsed = ArrayList<String>(out.size)
    for (t in out) {
      if (t == "\n" && !collapsed.isEmpty() && collapsed[collapsed.size - 1] == "\n") {
        continue
      }
      collapsed.add(t)
    }
    return collapsed
  }

  private fun next(input: List<String>, i: Int): String {
    return if (i + 1 < input.size) input[i + 1] else ""
  }

  /** `fun name(` or `fun T.name(` or `fun <T> name(`, not `fun interface` or `fun(`. */
  private fun isNamedFunction(input: List<String>, i: Int): Boolean {
    val n = next(input, i)
    return n != "(" && n != "interface" && !n.isEmpty()
  }

  /**
   * After `fun` or `constructor`: skips the signature (type parameters, receiver, name, value
   * parameters, return type, delegation call, `where` clause) and returns the index of the body's
   * `{`, or -1 for an expression body, no body, or anything unexpected.
   */
  private fun blockBodyStart(input: List<String>, from: Int): Int {
    var k = from
    // Up to the value parameter list.
    while (k < input.size && input[k] != "(") {
      val t = input[k]
      if (t == "<") {
        k = skipAngles(input, k)
        if (k < 0) return -1
        continue
      }
      if (t == "{" || t == "=" || t == "}" || t == ";") return -1
      k++
    }
    k = skipParens(input, k)
    if (k < 0) return -1
    // Return type, delegation call or where clause: anything up to `{`, `=` or a line end that
    // ends the declaration. Parentheses and angle brackets nest.
    while (k < input.size) {
      val t = input[k]
      if (t == "{") return k
      if (t == "=" || t == "}" || t == ";") return -1
      if (t == "(") {
        k = skipParens(input, k)
        if (k < 0) return -1
        continue
      }
      if (t == "<") {
        val a = skipAngles(input, k)
        k = if (a < 0) k + 1 else a
        continue
      }
      if (t == "\n") {
        // A declaration without a body ends at the line end unless the next line continues the
        // signature (`: Type`, `where`, `{` on its own line).
        var n = k + 1
        while (n < input.size && input[n] == "\n") n++
        if (n >= input.size) return -1
        val u = input[n]
        if (u == "{" || u == ":" || u == "where" || u == ",") {
          k = n
          continue
        }
        return -1
      }
      k++
    }
    return -1
  }

  private fun skipParens(input: List<String>, open: Int): Int {
    var depth = 0
    for (k in open until input.size) {
      val t = input[k]
      if (t == "(") depth++ else if (t == ")" && --depth == 0) return k + 1
    }
    return -1
  }

  private fun skipAngles(input: List<String>, open: Int): Int {
    var depth = 0
    for (k in open until input.size) {
      val t = input[k]
      if (t == "<") depth++
      else if (t == ">" && --depth == 0) return k + 1
      else if (t == "{" || t == "}" || t == "=" || t == ";") return -1
    }
    return -1
  }

  private fun matchingBrace(input: List<String>, open: Int): Int {
    var depth = 0
    for (k in open until input.size) {
      val t = input[k]
      if (t == "{") depth++ else if (t == "}" && --depth == 0) return k
    }
    return -1
  }

  /**
   * Kotlin tokens: identifiers and keywords, numbers, string and char literals (a string with
   * templates is one token per literal part, its template expressions tokenized, so braces stay
   * balanced), operators as single characters except `::` and `->`. Line ends are kept as "\n"
   * tokens; comments and other whitespace are dropped.
   */
  fun tokens(s: String): List<String> {
    val out = ArrayList<String>()
    Lexer(s, out).run(0, false)
    return out
  }

  private class Lexer(val s: String, val out: MutableList<String>) {
    fun emit(t: String) {
      out.add(t)
    }

    /** Lexes from [i]; in a template expression, stops after its closing brace. */
    fun run(i: Int, template: Boolean): Int {
      var depth = 0
      val n = s.length
      var k = i
      while (k < n) {
        val c = s[k]
        if (c == '\n') {
          emit("\n")
          k++
        } else if (Character.isWhitespace(c)) {
          k++
        } else if (c == '/' && k + 1 < n && s[k + 1] == '/') {
          while (k < n && s[k] != '\n') k++
        } else if (c == '/' && k + 1 < n && s[k + 1] == '*') {
          var d = 0
          while (k < n) {
            if (s.startsWith("/*", k)) {
              d++
              k += 2
            } else if (s.startsWith("*/", k)) {
              d--
              k += 2
              if (d == 0) break
            } else {
              // Line ends still count: kept inline bodies carry line numbers.
              if (s[k] == '\n') emit("\n")
              k++
            }
          }
        } else if (c == '"') {
          k = string(k)
        } else if (c == '\'') {
          var j = k + 1
          while (j < n && s[j] != '\'') j += if (s[j] == '\\') 2 else 1
          emit(s.substring(k, Math.min(j + 1, n)))
          k = j + 1
        } else if (c == '`') {
          var j = s.indexOf('`', k + 1)
          if (j < 0) j = n - 1
          emit(s.substring(k, j + 1))
          k = j + 1
        } else if (Character.isJavaIdentifierStart(c) || c == '@') {
          var j = k + 1
          while (j < n && Character.isJavaIdentifierPart(s[j])) j++
          emit(s.substring(k, j))
          k = j
        } else if (Character.isDigit(c)) {
          var j = k + 1
          while (
              j < n &&
                  (Character.isLetterOrDigit(s[j]) ||
                      s[j] == '_' ||
                      s[j] == '.' && j + 1 < n && Character.isDigit(s[j + 1]))
          ) {
            j++
          }
          emit(s.substring(k, j))
          k = j
        } else if (s.startsWith("::", k) || s.startsWith("->", k)) {
          emit(s.substring(k, k + 2))
          k += 2
        } else {
          if (template) {
            if (c == '{') depth++
            if (c == '}') {
              if (depth == 0) return k + 1
              depth--
            }
          }
          emit(c.toString())
          k++
        }
      }
      return k
    }

    /** A string literal from its opening quote; returns the index after it. */
    fun string(i: Int): Int {
      val n = s.length
      val raw = s.startsWith("\"\"\"", i)
      var j = i + (if (raw) 3 else 1)
      val part = StringBuilder(if (raw) "\"\"\"" else "\"")
      while (j < n) {
        if (raw && s.startsWith("\"\"\"", j)) {
          // Trailing quotes belong to the literal: `""""` ends with one extra quote.
          var k = j
          while (k < n && s[k] == '"') k++
          part.append(s, j, k)
          emit(part.toString())
          return k
        }
        val c = s[j]
        if (!raw && c == '"') {
          part.append('"')
          emit(part.toString())
          return j + 1
        }
        if (!raw && c == '\\' && j + 1 < n) {
          part.append(c).append(s[j + 1])
          j += 2
          continue
        }
        if (c == '$' && j + 1 < n && s[j + 1] == '{') {
          emit(part.toString())
          part.setLength(0)
          part.append("\u0002")
          emit("\${")
          j = run(j + 2, true)
          emit("}$")
          continue
        }
        part.append(c)
        j++
      }
      emit(part.toString())
      return n
    }
  }
}

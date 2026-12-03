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

/**
 * A bracket-aware reading of Kotlin parameter lists, for [TopLevels]: how many arguments a
 * declaration can take. Strings (with templates), character literals and comments are skipped, so a
 * default value may hold commas, parentheses, lambdas and strings.
 */
internal object Signatures {
  /** One value or context parameter: whether it is `vararg` and whether it has a default. */
  data class Parameter(val vararg: Boolean, val default: Boolean)

  private val VARARG = Regex("""(?:^|\s)vararg\s""")

  /**
   * The parameters of the list that opens at `s[open] == '('`, or null if the list does not close
   * or a literal in it does not end. A trailing comma adds no parameter.
   */
  fun parameters(s: String, open: Int): List<Parameter>? {
    require(s[open] == '(')
    val out = ArrayList<Parameter>()
    var depth = 0
    var angle = 0
    var start = open + 1
    var default = false
    var i = open + 1
    while (i < s.length) {
      val next = skipLiteral(s, i)
      if (next < 0) return null
      if (next != i) {
        i = next
        continue
      }
      val c = s[i]
      if (depth == 0 && angle == 0) {
        if (c == ')' || c == ',') {
          val text = s.substring(start, i)
          if (text.isNotBlank()) out.add(Parameter(isVararg(text), default))
          if (c == ')') return out
          start = i + 1
          default = false
          i++
          continue
        }
        if (c == '=' && !default && isAssignment(s, i)) default = true
      }
      when (c) {
        '(',
        '[',
        '{' -> depth++
        ')',
        ']',
        '}' -> if (--depth < 0) return null
        // Types nest in angle brackets; a default value's `<` is a comparison unless it opens
        // the type arguments of a call (`mapOf<K, V>()`).
        '<' ->
            if (!default) {
              angle++
            } else if (depth == 0) {
              val end = typeArgumentsEnd(s, i)
              if (end > 0) {
                i = end
                continue
              }
            }
        '>' -> if (!default && angle > 0 && s[i - 1] != '-') angle--
      }
      i++
    }
    return null
  }

  /**
   * The index just past the literal, comment or backticked name that starts at [i], [i] if none
   * does, -1 if a literal or comment is open. A backticked name can hold quotes: ``fun `don't`()``.
   */
  fun skipLiteral(s: String, i: Int): Int {
    if (s[i] == '`') {
      val end = backtickEnd(s, i)
      return if (end < 0) i else end
    }
    if (s.startsWith("//", i)) {
      val end = s.indexOf('\n', i)
      return if (end < 0) s.length else end
    }
    if (s.startsWith("/*", i)) {
      var depth = 0
      var j = i
      while (j < s.length) {
        if (s.startsWith("/*", j)) {
          depth++
          j += 2
        } else if (s.startsWith("*/", j)) {
          j += 2
          if (--depth == 0) return j
        } else {
          j++
        }
      }
      return -1
    }
    if (s.startsWith("\"\"\"", i)) {
      var j = i + 3
      while (j < s.length) {
        if (s.startsWith("\${", j)) {
          j = skipTemplate(s, j + 2)
          if (j < 0) return -1
          continue
        }
        if (s.startsWith("\"\"\"", j)) {
          // A raw string ends at its last quote: `""""` closes after a quote of content.
          var k = j + 3
          while (k < s.length && s[k] == '"') k++
          return k
        }
        j++
      }
      return -1
    }
    val quote = s[i]
    if (quote != '"' && quote != '\'') return i
    var j = i + 1
    while (j < s.length) {
      val c = s[j]
      when {
        c == '\\' -> j += 2
        c == '\n' -> return -1
        c == quote -> return j + 1
        quote == '"' && s.startsWith("\${", j) -> {
          j = skipTemplate(s, j + 2)
          if (j < 0) return -1
        }
        else -> j++
      }
    }
    return -1
  }

  /** The index past the backtick that closes the name opening at [i], -1 if its line has none. */
  private fun backtickEnd(s: String, i: Int): Int {
    var j = i + 1
    while (j < s.length && s[j] != '\n') {
      if (s[j] == '`') return j + 1
      j++
    }
    return -1
  }

  /** The index just past the `}` closing the template expression that starts at [from]. */
  private fun skipTemplate(s: String, from: Int): Int {
    var depth = 1
    var j = from
    while (j < s.length) {
      val next = skipLiteral(s, j)
      if (next < 0) return -1
      if (next != j) {
        j = next
        continue
      }
      when (s[j]) {
        '{' -> depth++
        '}' -> if (--depth == 0) return j + 1
      }
      j++
    }
    return -1
  }

  private fun isVararg(parameter: String): Boolean {
    val colon = parameter.indexOf(':')
    return VARARG.containsMatchIn(if (colon < 0) parameter else parameter.substring(0, colon))
  }

  /** `=` alone, not `==`, `!=`, `<=`, `>=` or part of `===`. */
  private fun isAssignment(s: String, i: Int): Boolean {
    if (i + 1 < s.length && s[i + 1] == '=') return false
    return i == 0 || s[i - 1] !in "!<>="
  }

  /**
   * The index past the `>` closing type arguments that open at `s[i] == '<'` in an expression, or
   * -1 when the `<` is a comparison: type arguments hold only type text, and a call, a reference or
   * a member access follows them.
   */
  private fun typeArgumentsEnd(s: String, i: Int): Int {
    var depth = 0
    var j = i
    while (j < s.length) {
      val c = s[j]
      when {
        c == '<' -> depth++
        c == '>' && s[j - 1] != '-' -> {
          if (--depth == 0) {
            var k = j + 1
            while (k < s.length && s[k] == ' ') k++
            return if (k < s.length && s[k] in "({.:") j + 1 else -1
          }
        }
        c.isLetterOrDigit() || c in " _,.?*()-@`\n\t" -> {}
        else -> return -1
      }
      j++
    }
    return -1
  }
}

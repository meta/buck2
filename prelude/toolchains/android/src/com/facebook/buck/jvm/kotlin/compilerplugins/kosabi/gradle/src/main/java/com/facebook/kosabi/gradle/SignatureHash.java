/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle;

import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.ArrayList;
import java.util.List;

/**
 * A hash of a Kotlin file that ignores what a Kosabi source-only ABI does not read: the block
 * bodies of non-inline functions. Kosabi empties those bodies before resolution, so a change inside
 * one cannot change the ABI. The only thing it reads from them is whether they declare local
 * classes (lambdas, anonymous objects, callable references, local functions), which numbers the
 * local classes of a same-named kept inline body; that bit stays in the hash.
 *
 * <p>Everything else (signatures, expression bodies, property initializers and accessors, inline
 * bodies, annotations, default values) is hashed token by token. Comments and whitespace are not.
 * Any token the lexer does not understand is hashed as is, so a wrong guess only costs a rerun.
 */
final class SignatureHash {
  private SignatureHash() {}

  static byte[] of(Path file) {
    String text;
    try {
      text = Files.readString(file, StandardCharsets.UTF_8);
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
    return digest(strip(tokens(text)));
  }

  static byte[] digest(List<String> tokens) {
    MessageDigest md = sha256();
    for (String t : tokens) {
      md.update(t.getBytes(StandardCharsets.UTF_8));
      md.update((byte) 0);
    }
    return md.digest();
  }

  static MessageDigest sha256() {
    try {
      return MessageDigest.getInstance("SHA-256");
    } catch (NoSuchAlgorithmException e) {
      throw new IllegalStateException(e);
    }
  }

  /**
   * Replaces the block bodies of non-inline named functions with one token that records whether
   * they had local classes. Nothing is stripped from an inline declaration onward until the block
   * that declares it closes (to the end of the file for a top-level one): an anonymous object in an
   * inline body is emitted with the body, member functions included. A file with an inline
   * declaration keeps every line end, since a kept inline body and its SMAP carry line numbers.
   */
  static List<String> strip(List<String> in) {
    boolean exactLines = in.contains("inline");
    List<String> out = new ArrayList<>(in.size());
    int depth = 0;
    int protectDepth = -1;
    int i = 0;
    while (i < in.size()) {
      String t = in.get(i);
      if (t.equals("{")) depth++;
      if (t.equals("}")) {
        depth--;
        if (protectDepth >= 0 && depth < protectDepth) protectDepth = -1;
      }
      if (t.equals("inline") && protectDepth < 0) protectDepth = depth;
      int bodyStart =
          protectDepth < 0 && t.equals("fun") && isNamedFunction(in, i)
              ? blockBodyStart(in, i + 1)
              : -1;
      if (bodyStart < 0) {
        out.add(t);
        i++;
        continue;
      }
      for (int k = i; k < bodyStart; k++) out.add(in.get(k));
      int end = matchingBrace(in, bodyStart);
      if (end < 0) {
        // Unbalanced: hash the rest as is.
        for (int k = bodyStart; k < in.size(); k++) out.add(in.get(k));
        break;
      }
      boolean localClasses = false;
      int lines = 0;
      for (int k = bodyStart + 1; k < end; k++) {
        String b = in.get(k);
        if (b.equals("\n")) lines++;
        localClasses |=
            b.equals("{")
                || b.equals("object")
                || b.equals("::")
                || b.equals("fun")
                || b.equals("class")
                || b.equals("interface");
      }
      out.add((localClasses ? "\u0001BODY+" : "\u0001BODY-") + (exactLines ? lines : ""));
      i = end + 1;
    }
    if (exactLines) return out;
    List<String> collapsed = new ArrayList<>(out.size());
    for (String t : out) {
      if (t.equals("\n")
          && !collapsed.isEmpty()
          && collapsed.get(collapsed.size() - 1).equals("\n")) {
        continue;
      }
      collapsed.add(t);
    }
    return collapsed;
  }

  private static String next(List<String> in, int i) {
    return i + 1 < in.size() ? in.get(i + 1) : "";
  }

  /** `fun name(` or `fun T.name(` or `fun <T> name(`, not `fun interface` or `fun(`. */
  private static boolean isNamedFunction(List<String> in, int i) {
    String n = next(in, i);
    return !n.equals("(") && !n.equals("interface") && !n.isEmpty();
  }

  /**
   * After `fun` or `constructor`: skips the signature (type parameters, receiver, name, value
   * parameters, return type, delegation call, `where` clause) and returns the index of the body's
   * `{`, or -1 for an expression body, no body, or anything unexpected.
   */
  private static int blockBodyStart(List<String> in, int from) {
    int k = from;
    // Up to the value parameter list.
    while (k < in.size() && !in.get(k).equals("(")) {
      String t = in.get(k);
      if (t.equals("<")) {
        k = skipAngles(in, k);
        if (k < 0) return -1;
        continue;
      }
      if (t.equals("{") || t.equals("=") || t.equals("}") || t.equals(";")) return -1;
      k++;
    }
    k = skipParens(in, k);
    if (k < 0) return -1;
    // Return type, delegation call or where clause: anything up to `{`, `=` or a line end that
    // ends the declaration. Parentheses and angle brackets nest.
    while (k < in.size()) {
      String t = in.get(k);
      if (t.equals("{")) return k;
      if (t.equals("=") || t.equals("}") || t.equals(";")) return -1;
      if (t.equals("(")) {
        k = skipParens(in, k);
        if (k < 0) return -1;
        continue;
      }
      if (t.equals("<")) {
        int a = skipAngles(in, k);
        k = a < 0 ? k + 1 : a;
        continue;
      }
      if (t.equals("\n")) {
        // A declaration without a body ends at the line end unless the next line continues the
        // signature (`: Type`, `where`, `{` on its own line).
        int n = k + 1;
        while (n < in.size() && in.get(n).equals("\n")) n++;
        if (n >= in.size()) return -1;
        String u = in.get(n);
        if (u.equals("{") || u.equals(":") || u.equals("where") || u.equals(",")) {
          k = n;
          continue;
        }
        return -1;
      }
      k++;
    }
    return -1;
  }

  private static int skipParens(List<String> in, int open) {
    int depth = 0;
    for (int k = open; k < in.size(); k++) {
      String t = in.get(k);
      if (t.equals("(")) depth++;
      else if (t.equals(")") && --depth == 0) return k + 1;
    }
    return -1;
  }

  private static int skipAngles(List<String> in, int open) {
    int depth = 0;
    for (int k = open; k < in.size(); k++) {
      String t = in.get(k);
      if (t.equals("<")) depth++;
      else if (t.equals(">") && --depth == 0) return k + 1;
      else if (t.equals("{") || t.equals("}") || t.equals("=") || t.equals(";")) return -1;
    }
    return -1;
  }

  private static int matchingBrace(List<String> in, int open) {
    int depth = 0;
    for (int k = open; k < in.size(); k++) {
      String t = in.get(k);
      if (t.equals("{")) depth++;
      else if (t.equals("}") && --depth == 0) return k;
    }
    return -1;
  }

  /**
   * Kotlin tokens: identifiers and keywords, numbers, string and char literals (a string with
   * templates is one token per literal part, its template expressions tokenized, so braces stay
   * balanced), operators as single characters except `::` and `->`. Line ends are kept as "\n"
   * tokens; comments and other whitespace are dropped.
   */
  static List<String> tokens(String s) {
    List<String> out = new ArrayList<>();
    new Lexer(s, out).run(0, false);
    return out;
  }

  private static final class Lexer {
    final String s;
    final List<String> out;

    Lexer(String s, List<String> out) {
      this.s = s;
      this.out = out;
    }

    void emit(String t) {
      out.add(t);
    }

    /** Lexes from {@code i}; in a template expression, stops after its closing brace. */
    int run(int i, boolean template) {
      int depth = 0;
      int n = s.length();
      while (i < n) {
        char c = s.charAt(i);
        if (c == '\n') {
          emit("\n");
          i++;
        } else if (Character.isWhitespace(c)) {
          i++;
        } else if (c == '/' && i + 1 < n && s.charAt(i + 1) == '/') {
          while (i < n && s.charAt(i) != '\n') i++;
        } else if (c == '/' && i + 1 < n && s.charAt(i + 1) == '*') {
          int d = 0;
          while (i < n) {
            if (s.startsWith("/*", i)) {
              d++;
              i += 2;
            } else if (s.startsWith("*/", i)) {
              d--;
              i += 2;
              if (d == 0) break;
            } else {
              // Line ends still count: kept inline bodies carry line numbers.
              if (s.charAt(i) == '\n') emit("\n");
              i++;
            }
          }
        } else if (c == '"') {
          i = string(i);
        } else if (c == '\'') {
          int j = i + 1;
          while (j < n && s.charAt(j) != '\'') j += s.charAt(j) == '\\' ? 2 : 1;
          emit(s.substring(i, Math.min(j + 1, n)));
          i = j + 1;
        } else if (c == '`') {
          int j = s.indexOf('`', i + 1);
          if (j < 0) j = n - 1;
          emit(s.substring(i, j + 1));
          i = j + 1;
        } else if (Character.isJavaIdentifierStart(c) || c == '@') {
          int j = i + 1;
          while (j < n && Character.isJavaIdentifierPart(s.charAt(j))) j++;
          emit(s.substring(i, j));
          i = j;
        } else if (Character.isDigit(c)) {
          int j = i + 1;
          while (j < n
              && (Character.isLetterOrDigit(s.charAt(j))
                  || s.charAt(j) == '_'
                  || s.charAt(j) == '.' && j + 1 < n && Character.isDigit(s.charAt(j + 1)))) j++;
          emit(s.substring(i, j));
          i = j;
        } else if (s.startsWith("::", i) || s.startsWith("->", i)) {
          emit(s.substring(i, i + 2));
          i += 2;
        } else {
          if (template) {
            if (c == '{') depth++;
            if (c == '}') {
              if (depth == 0) return i + 1;
              depth--;
            }
          }
          emit(String.valueOf(c));
          i++;
        }
      }
      return i;
    }

    /** A string literal from its opening quote; returns the index after it. */
    int string(int i) {
      int n = s.length();
      boolean raw = s.startsWith("\"\"\"", i);
      int j = i + (raw ? 3 : 1);
      StringBuilder part = new StringBuilder(raw ? "\"\"\"" : "\"");
      while (j < n) {
        if (raw && s.startsWith("\"\"\"", j)) {
          // Trailing quotes belong to the literal: `""""` ends with one extra quote.
          int k = j;
          while (k < n && s.charAt(k) == '"') k++;
          part.append(s, j, k);
          emit(part.toString());
          return k;
        }
        char c = s.charAt(j);
        if (!raw && c == '"') {
          part.append('"');
          emit(part.toString());
          return j + 1;
        }
        if (!raw && c == '\\' && j + 1 < n) {
          part.append(c).append(s.charAt(j + 1));
          j += 2;
          continue;
        }
        if (c == '$' && j + 1 < n && s.charAt(j + 1) == '{') {
          emit(part.toString());
          part.setLength(0);
          part.append("\u0002");
          emit("${");
          j = run(j + 2, true);
          emit("}$");
          continue;
        }
        part.append(c);
        j++;
      }
      emit(part.toString());
      return n;
    }
  }
}

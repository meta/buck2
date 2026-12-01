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

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Deque;
import java.util.List;

/**
 * Strips the code from a Java source but keeps everything javac needs to write the same ABI:
 * declarations, signatures (so javac still writes the bridges consumers rely on), field
 * initializers (constants), enum constants, annotation defaults, and a constructor's explicit
 * {@code super(...)}/{@code this(...)} call. Method bodies become {@code { throw null; }},
 * constructor bodies keep their explicit call followed by {@code if (true) throw null;}, and
 * initializer blocks become {@code { if (true) throw null; }}: blank finals stay definitely
 * assigned and an initializer can still complete normally. A field initializer that cannot be a
 * compile-time constant (the field is not a final, or interface, primitive or {@code String})
 * becomes {@code null}, or is dropped for a primitive that is not final: only constants reach the
 * ABI, and the expression (often an anonymous class with bodies) would otherwise need every type it
 * names. javac then attributes no bodies.
 */
final class JavaBodies {
  private JavaBodies() {}

  private enum Kind {
    IDENT,
    PUNCT,
    OTHER
  }

  private record Tok(Kind kind, String text, int start, int end) {}

  /** Tokens of code, skipping comments, string, char and text-block literals (kept as OTHER). */
  static List<Tok> tokens(String s) {
    List<Tok> out = new ArrayList<>();
    int i = 0;
    int n = s.length();
    while (i < n) {
      char c = s.charAt(i);
      if (Character.isWhitespace(c)) {
        i++;
      } else if (s.startsWith("//", i)) {
        int j = s.indexOf('\n', i);
        i = j < 0 ? n : j;
      } else if (s.startsWith("/*", i)) {
        int j = s.indexOf("*/", i + 2);
        i = j < 0 ? n : j + 2;
      } else if (s.startsWith("\"\"\"", i)) {
        int j = s.indexOf("\"\"\"", i + 3);
        int e = j < 0 ? n : j + 3;
        out.add(new Tok(Kind.OTHER, s.substring(i, e), i, e));
        i = e;
      } else if (c == '"' || c == '\'') {
        int j = i + 1;
        while (j < n && s.charAt(j) != c) j += s.charAt(j) == '\\' ? 2 : 1;
        int e = Math.min(j + 1, n);
        out.add(new Tok(Kind.OTHER, s.substring(i, e), i, e));
        i = e;
      } else if (Character.isJavaIdentifierStart(c) || c == '@') {
        int j = i + 1;
        while (j < n && Character.isJavaIdentifierPart(s.charAt(j))) j++;
        out.add(new Tok(Kind.IDENT, s.substring(i, j), i, j));
        i = j;
      } else if (Character.isDigit(c)) {
        int j = i + 1;
        while (j < n
            && (Character.isLetterOrDigit(s.charAt(j)) || s.charAt(j) == '.' || s.charAt(j) == '_'))
          j++;
        out.add(new Tok(Kind.OTHER, s.substring(i, j), i, j));
        i = j;
      } else {
        out.add(new Tok(Kind.PUNCT, String.valueOf(c), i, i + 1));
        i++;
      }
    }
    return out;
  }

  private static final class Frame {
    final boolean isEnum;
    final boolean isInterface;
    final String className;
    boolean enumConstantsDone;

    Frame(boolean isEnum, boolean isInterface, String className) {
      this.isEnum = isEnum;
      this.isInterface = isInterface;
      this.className = className;
      this.enumConstantsDone = !isEnum;
    }
  }

  private static final java.util.Set<String> CONSTANT_TYPES =
      java.util.Set.of(
          "byte", "short", "int", "long", "float", "double", "char", "boolean", "String");

  /**
   * Whether the field declaration [from, eq) with an initializer at eq may be a compile-time
   * constant, or has a shape this pass does not rewrite (several declarators, no type).
   */
  private static boolean keepInitializer(List<Tok> t, int from, int eq, int end, Frame top) {
    if (eq - from < 2) return true;
    if (t.get(eq - 1).kind() != Kind.IDENT) return true;
    Tok type = t.get(eq - 2);
    for (int j = eq + 1, d = 0; j < end; j++) {
      String y = t.get(j).text();
      if (y.equals("(") || y.equals("[") || y.equals("{")) d++;
      else if (y.equals(")") || y.equals("]") || y.equals("}")) d--;
      else if (d == 0 && y.equals(",") && j + 2 < end && t.get(j + 2).text().equals("="))
        return true;
    }
    // A generic or array type ends in `>` or `]`; `java.lang.String` ends in `String`.
    if (type.kind() != Kind.IDENT || !CONSTANT_TYPES.contains(type.text())) return false;
    if (top.isInterface) return true;
    for (int j = from; j < eq; j++) if (t.get(j).text().equals("final")) return true;
    return false;
  }

  /** The stripped source, or null if the source does not parse as expected (keep the original). */
  static String strip(String src) {
    List<Tok> t = tokens(src);
    StringBuilder out = new StringBuilder(src.length());
    int copied = 0;
    Deque<Frame> classes = new ArrayDeque<>();
    int memberStart = 0;
    int parenDepth = 0;
    boolean eqAtDepth0 = false;
    int eqIdx = -1;
    for (int i = 0; i < t.size(); i++) {
      Tok k = t.get(i);
      String x = k.text();
      if (k.kind() == Kind.PUNCT && (x.equals("(") || x.equals("["))) parenDepth++;
      else if (k.kind() == Kind.PUNCT && (x.equals(")") || x.equals("]"))) parenDepth--;
      if (classes.isEmpty()) {
        // Outside any class: package, imports, annotations, the type header.
        if (x.equals("{") && parenDepth == 0) {
          Frame f = header(t, memberStart, i);
          if (f == null) return null;
          classes.push(f);
          memberStart = i + 1;
          parenDepth = 0;
          eqAtDepth0 = false;
        } else if (x.equals(";")) {
          memberStart = i + 1;
        }
        continue;
      }
      Frame top = classes.peek();
      if (k.kind() == Kind.PUNCT && x.equals("=") && parenDepth == 0 && !eqAtDepth0) {
        eqAtDepth0 = true;
        eqIdx = i;
      }
      if (x.equals(";") && parenDepth == 0) {
        boolean enumConstants = top.isEnum && !top.enumConstantsDone;
        if (top.isEnum) top.enumConstantsDone = true;
        if (eqAtDepth0
            && !enumConstants
            && eqIdx > memberStart
            && !keepInitializer(t, memberStart, eqIdx, i, top)) {
          Tok type = t.get(eqIdx - 2);
          if (type.kind() == Kind.IDENT && CONSTANT_TYPES.contains(type.text())) {
            // a primitive that is not final: no initializer (null is not a value of it)
            out.append(src, copied, t.get(eqIdx - 1).end());
          } else {
            out.append(src, copied, t.get(eqIdx).end()).append(" null");
          }
          copied = k.start();
        }
        memberStart = i + 1;
        eqAtDepth0 = false;
        continue;
      }
      if (x.equals("}") && parenDepth == 0) {
        classes.pop();
        memberStart = i + 1;
        eqAtDepth0 = false;
        continue;
      }
      if (!x.equals("{") || parenDepth != 0) continue;
      // A brace at the class-body level: nested type, body, initializer, or expression.
      int close = matching(t, i);
      if (close < 0) return null;
      Frame nested = header(t, memberStart, i);
      if (nested != null) {
        classes.push(nested);
        memberStart = i + 1;
        eqAtDepth0 = false;
        continue;
      }
      String prev = i > memberStart ? t.get(i - 1).text() : "";
      boolean enumConstant = top.isEnum && !top.enumConstantsDone;
      boolean expression = eqAtDepth0 || enumConstant || prev.equals("default") || prev.equals(",");
      if (expression) {
        // Array initializer, anonymous class, enum constant body, annotation default: keep.
        i = close;
        continue;
      }
      String replacement;
      if (i == memberStart
          || (i == memberStart + 1 && t.get(memberStart).text().equals("static"))) {
        replacement = "{ if (true) throw null; }";
      } else if (prev.equals(")") || throwsClause(t, memberStart, i)) {
        boolean ctor = isConstructor(t, memberStart, i, top.className);
        String ctorCall = ctor ? explicitCall(src, t, i + 1, close) : null;
        replacement =
            ctorCall != null
                ? "{ " + ctorCall + " if (true) throw null; }"
                : ctor ? "{ if (true) throw null; }" : "{ throw null; }";
      } else {
        return null; // unknown shape: keep the original file
      }
      out.append(src, copied, k.start()).append(replacement);
      copied = t.get(close).end();
      i = close;
      memberStart = close + 1;
      eqAtDepth0 = false;
    }
    if (!classes.isEmpty()) return null;
    out.append(src, copied, src.length());
    return pruneImports(out.toString());
  }

  private static final java.util.regex.Pattern IMPORT =
      java.util.regex.Pattern.compile(
          "^[ \\t]*import\\s+(static\\s+)?([\\w.]+)\\s*;[ \\t]*$",
          java.util.regex.Pattern.MULTILINE);

  /**
   * Drops single-type and static imports whose name the stripped code no longer mentions: javac
   * resolves every import of a file it reads, and imports used only by the removed bodies would
   * otherwise need their types. Wildcard imports stay. Lines stay (blank), so positions do not
   * move.
   */
  static String pruneImports(String text) {
    java.util.Set<String> used = new java.util.HashSet<>();
    java.util.regex.Matcher id =
        java.util.regex.Pattern.compile("\\b[A-Za-z_$][\\w$]*\\b")
            .matcher(StarImports.mask(IMPORT.matcher(text).replaceAll("")));
    while (id.find()) used.add(id.group());
    java.util.regex.Matcher m = IMPORT.matcher(text);
    StringBuilder sb = new StringBuilder();
    while (m.find()) {
      String path = m.group(2);
      String name = path.substring(path.lastIndexOf('.') + 1);
      m.appendReplacement(
          sb, used.contains(name) ? java.util.regex.Matcher.quoteReplacement(m.group()) : "");
    }
    m.appendTail(sb);
    return sb.toString();
  }

  /**
   * Renames the parameters of interface methods to {@code p0, p1, ...}: what Kotlin sees in a Java
   * interface read from a class file compiled without {@code -parameters}, and so the names it
   * gives the members a class delegates to that interface ({@code : I by d}). For stand-in copies,
   * which Kotlin reads as sources: their bodies are stripped, so nothing refers to the old names.
   */
  static String positionalInterfaceParameters(String src) {
    List<Tok> t = tokens(src);
    StringBuilder out = new StringBuilder(src.length());
    int copied = 0;
    Deque<Boolean> frames = new ArrayDeque<>(); // per open brace: an interface body?
    int memberStart = 0;
    boolean eq = false;
    for (int i = 0; i < t.size(); i++) {
      Tok k = t.get(i);
      String x = k.text();
      if (k.kind() != Kind.PUNCT) continue;
      if (x.equals("{")) {
        Frame f = header(t, memberStart, i);
        boolean iface = f != null && f.isInterface && !headerIsAnnotation(t, memberStart, i);
        frames.push(iface);
        memberStart = i + 1;
        eq = false;
      } else if (x.equals("}")) {
        if (!frames.isEmpty()) frames.pop();
        memberStart = i + 1;
        eq = false;
      } else if (x.equals(";")) {
        memberStart = i + 1;
        eq = false;
      } else if (x.equals("=")) {
        eq = true;
      } else if (x.equals("(")
          && !eq
          && !frames.isEmpty()
          && frames.peek()
          && i > memberStart
          && t.get(i - 1).kind() == Kind.IDENT
          && !t.get(i - 1).text().startsWith("@")
          && i - 2 >= memberStart
          && !t.get(i - 2).text().equals(".")
          && !t.get(i - 2).text().equals("new")) {
        int close = -1;
        for (int j = i, d = 0; j < t.size(); j++) {
          String y = t.get(j).text();
          if (y.equals("(")) d++;
          else if (y.equals(")") && --d == 0) {
            close = j;
            break;
          }
        }
        if (close < 0) return src;
        int param = 0;
        int segStart = i + 1;
        for (int j = i + 1, paren = 0, angle = 0; j <= close; j++) {
          String y = t.get(j).text();
          if (j < close && (y.equals("(") || y.equals("<"))) {
            if (y.equals("(")) paren++;
            else angle++;
          } else if (j < close && (y.equals(")") || y.equals(">"))) {
            if (y.equals(")")) paren--;
            else angle--;
          } else if (j == close || (y.equals(",") && paren == 0 && angle == 0)) {
            int name = j - 1;
            while (name >= segStart
                && (t.get(name).text().equals("]") || t.get(name).text().equals("["))) name--;
            if (name > segStart && t.get(name).kind() == Kind.IDENT) {
              out.append(src, copied, t.get(name).start()).append('p').append(param);
              copied = t.get(name).end();
            }
            if (name >= segStart) param++;
            segStart = j + 1;
          }
        }
        i = close;
      }
    }
    out.append(src, copied, src.length());
    return out.toString();
  }

  private static boolean headerIsAnnotation(List<Tok> t, int from, int to) {
    for (int j = from; j < to; j++) {
      String x = t.get(j).text();
      if (x.equals("@interface")) return true;
      if (x.equals("@") && j + 1 < to && t.get(j + 1).text().equals("interface")) return true;
    }
    return false;
  }

  /**
   * Writes stripped copies: args = [--positional-interface-parameters] src-root out-root file...
   * (out keeps the paths below src-root).
   */
  public static void main(String[] argv) throws java.io.IOException {
    boolean positional = argv.length > 0 && argv[0].equals("--positional-interface-parameters");
    String[] args = positional ? java.util.Arrays.copyOfRange(argv, 1, argv.length) : argv;
    java.nio.file.Path root = java.nio.file.Path.of(args[0]).toRealPath();
    java.nio.file.Path out = java.nio.file.Path.of(args[1]);
    int n = 0, kept = 0;
    for (int i = 2; i < args.length; i++) {
      java.nio.file.Path f = java.nio.file.Path.of(args[i]).toRealPath();
      String text = java.nio.file.Files.readString(f);
      String s = strip(text);
      if (s == null) {
        s = text;
        kept++;
      }
      if (positional) s = positionalInterfaceParameters(s);
      java.nio.file.Path d = out.resolve(root.relativize(f).toString());
      java.nio.file.Files.createDirectories(d.getParent());
      java.nio.file.Files.writeString(d, s);
      n++;
    }
    System.out.println("stripped " + (n - kept) + " kept " + kept);
  }

  private static int matching(List<Tok> t, int open) {
    int d = 0;
    for (int j = open; j < t.size(); j++) {
      String x = t.get(j).text();
      if (t.get(j).kind() != Kind.PUNCT) continue;
      if (x.equals("{")) d++;
      else if (x.equals("}") && --d == 0) return j;
    }
    return -1;
  }

  /**
   * A type header (`class X`, `interface X`, `enum X`, `@interface X`, `record X`) in [from, to).
   */
  private static Frame header(List<Tok> t, int from, int to) {
    for (int j = from; j < to; j++) {
      String x = t.get(j).text();
      if (t.get(j).kind() != Kind.IDENT) continue;
      if ((x.equals("class")
              || x.equals("interface")
              || x.equals("enum")
              || x.equals("@interface")
              || x.equals("record"))
          && j + 1 < to
          && t.get(j + 1).kind() == Kind.IDENT) {
        if (j > from && t.get(j - 1).text().equals(".")) continue; // `.class` literal
        return new Frame(x.equals("enum"), x.equals("interface"), t.get(j + 1).text());
      }
      if (x.equals("@") && j + 1 < to && t.get(j + 1).text().equals("interface")) {
        return new Frame(false, true, j + 2 < to ? t.get(j + 2).text() : "");
      }
    }
    return null;
  }

  private static boolean throwsClause(List<Tok> t, int from, int to) {
    for (int j = from; j < to; j++) if (t.get(j).text().equals("throws")) return true;
    return false;
  }

  /** A constructor: the identifier before the parameter list is the class name. */
  private static boolean isConstructor(List<Tok> t, int from, int to, String className) {
    for (int j = from; j + 1 < to; j++) {
      String x = t.get(j).text();
      if (x.startsWith("@") && t.get(j + 1).text().equals("(")) {
        int d = 0; // an annotation's arguments
        for (j = j + 1; j < to; j++) {
          if (t.get(j).text().equals("(")) d++;
          else if (t.get(j).text().equals(")") && --d == 0) break;
        }
        continue;
      }
      if (t.get(j + 1).text().equals("(")) return x.equals(className);
    }
    return false;
  }

  /** The constructor body's leading `super(...);` or `this(...);` (with type args), or null. */
  private static String explicitCall(String src, List<Tok> t, int from, int close) {
    int j = from;
    if (j < close && t.get(j).text().equals("<")) {
      int d = 0;
      for (; j < close; j++) {
        if (t.get(j).text().equals("<")) d++;
        else if (t.get(j).text().equals(">") && --d == 0) {
          j++;
          break;
        }
      }
    }
    while (j + 1 < close
        && t.get(j).kind() == Kind.IDENT
        && t.get(j + 1).text().equals(".")
        && !t.get(j).text().equals("super")
        && !t.get(j).text().equals("this")) j += 2; // outer.super(...)
    if (j >= close) return null;
    String x = t.get(j).text();
    if (!(x.equals("super") || x.equals("this"))
        || j + 1 >= close
        || !t.get(j + 1).text().equals("(")) return null;
    int d = 0;
    for (int m = j + 1; m < close; m++) {
      String y = t.get(m).text();
      if (y.equals("(")) d++;
      else if (y.equals(")") && --d == 0) {
        if (m + 1 < close && t.get(m + 1).text().equals(";")) {
          return src.substring(t.get(from).start(), t.get(m + 1).end());
        }
        return null;
      }
    }
    return null;
  }
}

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

import java.io.File;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collection;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeSet;
import java.util.jar.JarFile;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * Names, for the flat Kosabi passes, the sibling classes a source reaches through a star import.
 *
 * <p>A flat ABI sees no sibling outputs. For {@code import org.example.*} and a use of {@code Foo},
 * stubsgen cannot tell whether {@code Foo} lives in {@code org.example} or in the file's own
 * package, so it stubs it in the wrong one or not at all, and the ABI carries {@code
 * error/NonExistentClass}. Each module lists its top-level classes ({@link
 * KosabiAliasesTask#CLASSIFIERS}); a consumer file gets {@code import org.example.Foo} for each
 * such name it mentions, on the line of the star import (line numbers, which kept inline bodies
 * carry, stay put). Only the Kosabi passes read the rewritten copy; the compile reads the original.
 *
 * <p>A name is added only when the explicit import resolves exactly as the star import did: the
 * file neither imports the name explicitly nor finds it in its own package (both outrank star
 * imports), and exactly one of the file's star-imported packages, sibling or classpath, has it.
 */
final class StarImports {
  private static final Pattern PACKAGE =
      Pattern.compile("^package\\s+([\\w.`]+)", Pattern.MULTILINE);
  private static final Pattern IMPORT =
      Pattern.compile(
          "^import\\s+([\\w.`]+?)(\\.\\*)?(?:\\s+as\\s+(\\w+))?\\s*;?[ \\t]*(?://.*)?$",
          Pattern.MULTILINE);
  static final Pattern KOTLIN_DECL =
      Pattern.compile(
          "^((?:@[\\w.]+(?:\\([^)\\n"
              + "]*\\))?\\s+|(?:public|internal|private|protected|expect|actual|abstract|open|"
              + "final|sealed|data|enum|annotation|value|inline|fun|external|inner)\\s+)*)"
              + "(?:class|interface|object|typealias)\\s+(\\w+)",
          Pattern.MULTILINE);
  static final Pattern JAVA_DECL =
      Pattern.compile(
          "^((?:@[\\w.]+(?:\\([^)\\n"
              + "]*\\))?\\s+|(?:public|abstract|final|sealed|non-sealed|strictfp)\\s+)*)"
              + "(?:class|interface|enum|record|@interface)\\s+(\\w+)",
          Pattern.MULTILINE);
  private static final Pattern IDENT = Pattern.compile("\\b[A-Za-z_][\\w]*\\b");

  private StarImports() {}

  /** Top-level classes a Kotlin source declares that other files can import: `pkg\tName` lines. */
  static List<String> kotlinClassifiers(String text) {
    List<String> out = new ArrayList<>();
    String pkg = pkg(text);
    Matcher m = KOTLIN_DECL.matcher(mask(text));
    while (m.find()) {
      if (!m.group(1).contains("private")) out.add(pkg + "\t" + m.group(2));
    }
    return out;
  }

  /** Public top-level types of a Java source, as {@link #kotlinClassifiers}. */
  static List<String> javaClassifiers(String text) {
    List<String> out = new ArrayList<>();
    String pkg = pkg(text);
    Matcher m = JAVA_DECL.matcher(mask(text));
    while (m.find()) {
      if (m.group(1).contains("public")) out.add(pkg + "\t" + m.group(2));
    }
    return out;
  }

  /**
   * Returns the source paths for the Kosabi passes: a rewritten copy under {@code out} for each
   * file that gains imports, the original otherwise.
   */
  static List<String> rewrite(
      Collection<File> own, Collection<File> indexDirs, Collection<File> classpath, Path out) {
    try {
      Map<String, Set<String>> siblings = new HashMap<>();
      for (File dir : indexDirs) {
        Path f = dir.toPath().resolve(KosabiAliasesTask.CLASSIFIERS);
        if (!Files.isRegularFile(f)) continue;
        for (String l : Files.readAllLines(f)) {
          int t = l.indexOf('\t');
          if (t > 0)
            siblings
                .computeIfAbsent(l.substring(0, t), k -> new HashSet<>())
                .add(l.substring(t + 1));
        }
      }
      List<String> result = new ArrayList<>();
      if (siblings.isEmpty()) {
        for (File f : own) result.add(f.getAbsolutePath());
        return result;
      }
      Map<String, Set<String>> mine = new HashMap<>();
      Map<File, String> texts = new HashMap<>();
      for (File f : own) {
        String text = Files.readString(f.toPath());
        texts.put(f, text);
        for (String l : kotlinClassifiers(text)) {
          int t = l.indexOf('\t');
          mine.computeIfAbsent(l.substring(0, t), k -> new HashSet<>()).add(l.substring(t + 1));
        }
      }
      ClasspathIndex cp = new ClasspathIndex(classpath);
      int n = 0;
      for (File f : own) {
        String text = texts.get(f);
        String rewritten = rewriteOne(text, siblings, mine, cp);
        if (rewritten == null) {
          result.add(f.getAbsolutePath());
          continue;
        }
        Path dest =
            out.resolve(String.format(java.util.Locale.ROOT, "S%04d", n++)).resolve(f.getName());
        Files.createDirectories(dest.getParent());
        Files.writeString(dest, rewritten);
        result.add(dest.toString());
      }
      return result;
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }

  /** The text with the added imports, or null when nothing is added. */
  static String rewriteOne(
      String text,
      Map<String, Set<String>> siblings,
      Map<String, Set<String>> mine,
      ClasspathIndex cp) {
    String masked = mask(text);
    String pkg = pkg(text);
    Set<String> explicit = new HashSet<>();
    List<String> stars = new ArrayList<>();
    List<int[]> starLineEnds = new ArrayList<>();
    Matcher im = IMPORT.matcher(masked);
    while (im.find()) {
      String path = im.group(1).replace("`", "");
      if (im.group(2) != null) {
        stars.add(path);
        starLineEnds.add(new int[] {im.end(2)});
      } else {
        explicit.add(im.group(3) != null ? im.group(3) : path.substring(path.lastIndexOf('.') + 1));
      }
    }
    if (stars.isEmpty()) return null;
    Set<String> used = new HashSet<>();
    Matcher id = IDENT.matcher(masked);
    while (id.find()) used.add(id.group());
    Map<Integer, Set<String>> add = new HashMap<>();
    for (String name : new TreeSet<>(used)) {
      if (explicit.contains(name)) continue;
      if (has(siblings, pkg, name) || has(mine, pkg, name) || cp.has(pkg, name)) continue;
      int provider = -1;
      int providers = 0;
      boolean fromSibling = false;
      for (int i = 0; i < stars.size(); i++) {
        String s = stars.get(i);
        boolean sib = has(siblings, s, name);
        if (sib || has(mine, s, name) || cp.has(s, name)) {
          providers++;
          provider = i;
          fromSibling = sib && !has(mine, s, name);
        }
      }
      if (providers == 1 && fromSibling) {
        add.computeIfAbsent(provider, k -> new LinkedHashSet<>())
            .add(stars.get(provider) + "." + name);
      }
    }
    if (add.isEmpty()) return null;
    StringBuilder sb = new StringBuilder(text);
    List<Integer> order = new ArrayList<>(add.keySet());
    order.sort((a, b) -> Integer.compare(starLineEnds.get(b)[0], starLineEnds.get(a)[0]));
    for (int i : order) {
      StringBuilder ins = new StringBuilder();
      for (String fq : add.get(i)) ins.append("; import ").append(fq);
      sb.insert(starLineEnds.get(i)[0], ins);
    }
    return sb.toString();
  }

  private static boolean has(Map<String, Set<String>> index, String pkg, String name) {
    Set<String> s = index.get(pkg);
    return s != null && s.contains(name);
  }

  static String pkg(String text) {
    Matcher m = PACKAGE.matcher(text);
    return m.find() ? m.group(1).replace("`", "") : "";
  }

  /** Blanks comments and string literals (same length), so scans see code only. */
  static String mask(String text) {
    char[] out = text.toCharArray();
    int i = 0;
    int n = text.length();
    while (i < n) {
      int j;
      if (text.startsWith("//", i)) {
        j = text.indexOf('\n', i);
        if (j < 0) j = n;
      } else if (text.startsWith("/*", i)) {
        j = text.indexOf("*/", i + 2);
        j = j < 0 ? n : j + 2;
      } else if (text.startsWith("\"\"\"", i)) {
        j = text.indexOf("\"\"\"", i + 3);
        j = j < 0 ? n : j + 3;
      } else if (text.charAt(i) == '"' || text.charAt(i) == '\'') {
        char q = text.charAt(i);
        j = i + 1;
        while (j < n && text.charAt(j) != q && text.charAt(j) != '\n')
          j += text.charAt(j) == '\\' ? 2 : 1;
        j = Math.min(j + 1, n);
      } else {
        i++;
        continue;
      }
      for (int k = i; k < j; k++) if (out[k] != '\n') out[k] = ' ';
      i = j;
    }
    return new String(out);
  }

  /** Which classpath packages hold a top-level class of a given name (jar entries, JDK modules). */
  static final class ClasspathIndex {
    /** Jar entry sets, per path, size and modification time, for the daemon's lifetime. */
    private static final Map<String, Set<String>> JARS =
        new java.util.concurrent.ConcurrentHashMap<>();

    private final Set<String> entries = new HashSet<>();

    ClasspathIndex(Collection<File> classpath) {
      for (File f : classpath) {
        if (f.isFile() && f.getName().endsWith(".jar")) {
          String key = f.getAbsolutePath() + ":" + f.length() + ":" + f.lastModified();
          entries.addAll(JARS.computeIfAbsent(key, k -> jarClasses(f)));
        } else if (f.isDirectory()) {
          try (var s = Files.walk(f.toPath())) {
            s.filter(
                    p ->
                        p.toString().endsWith(".class")
                            && !p.getFileName().toString().contains("$"))
                .forEach(
                    p -> {
                      String r =
                          f.toPath().relativize(p).toString().replace(File.separatorChar, '/');
                      entries.add(r.substring(0, r.length() - 6));
                    });
          } catch (IOException e) {
            // An unreadable directory provides nothing.
          }
        }
      }
    }

    private static Set<String> jarClasses(File f) {
      Set<String> out = new HashSet<>();
      try (JarFile j = new JarFile(f)) {
        j.stream()
            .forEach(
                e -> {
                  String n = e.getName();
                  if (n.endsWith(".class") && !n.contains("$"))
                    out.add(n.substring(0, n.length() - 6));
                });
      } catch (IOException e) {
        // An unreadable jar provides nothing; the stubs fall back to their default package.
      }
      return out;
    }

    boolean has(String pkg, String name) {
      String key = (pkg.isEmpty() ? "" : pkg.replace('.', '/') + "/") + name;
      // The JDK's own packages (java.*, javax.*, jdk.*, org.w3c.*, ...) come from its modules.
      return entries.contains(key)
          || ClassLoader.getPlatformClassLoader().getResource(key + ".class") != null;
    }
  }
}

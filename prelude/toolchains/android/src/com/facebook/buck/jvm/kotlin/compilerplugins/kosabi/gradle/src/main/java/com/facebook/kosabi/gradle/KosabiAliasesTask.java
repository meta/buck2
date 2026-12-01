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
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Set;
import java.util.TreeSet;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import org.gradle.api.DefaultTask;
import org.gradle.api.file.ConfigurableFileCollection;
import org.gradle.api.file.DirectoryProperty;
import org.gradle.api.tasks.CacheableTask;
import org.gradle.api.tasks.IgnoreEmptyDirectories;
import org.gradle.api.tasks.InputFiles;
import org.gradle.api.tasks.OutputDirectory;
import org.gradle.api.tasks.PathSensitive;
import org.gradle.api.tasks.PathSensitivity;
import org.gradle.api.tasks.TaskAction;

/**
 * Writes this module's public top-level typealiases as Kosabi stub sources (parse-free text scan).
 *
 * <p>A flat Kosabi ABI sees no sibling outputs, so stubsgen turns a sibling's typealias (http4k's
 * {@code HttpHandler = (Request) -> Response}) into a class stub and the ABI names a class that
 * does not exist. Consumers add these files to both Kosabi passes: stubsgen then sees a declared
 * alias, and abi-gen drops the files from its output because they carry the stub marker.
 */
@CacheableTask
public abstract class KosabiAliasesTask extends DefaultTask {
  /** The marker abi-gen recognises as the first line of a stub source (StubUtils.STUB_MARKUP). */
  static final String STUB_MARKUP = "// A stub @g" + "enerated by Kosabi";

  /** The module's top-level classes, `package\tName` per line, for consumers' star imports. */
  static final String CLASSIFIERS = "classifiers.txt";

  /** The module's Kotlin and Java source paths, one per line, for consumers' stand-in sources. */
  static final String SOURCES = "sources.txt";

  private static final Pattern PACKAGE =
      Pattern.compile("^package\\s+([\\w.`]+)", Pattern.MULTILINE);
  private static final Pattern IMPORT = Pattern.compile("^import\\s+[^\\n]+$", Pattern.MULTILINE);
  private static final Pattern ALIAS_START =
      Pattern.compile(
          "^((?:@[\\w.]+(?:\\([^)]*\\))?\\s+|public\\s+|actual\\s+)*)typealias\\s+(\\w+)");

  @InputFiles
  @IgnoreEmptyDirectories
  @PathSensitive(PathSensitivity.RELATIVE)
  public abstract ConfigurableFileCollection getSources();

  /** The module's Java sources: their public top-level types go into {@link #CLASSIFIERS}. */
  @InputFiles
  @IgnoreEmptyDirectories
  @PathSensitive(PathSensitivity.RELATIVE)
  public abstract ConfigurableFileCollection getJavaSources();

  @OutputDirectory
  public abstract DirectoryProperty getOutputDir();

  @TaskAction
  public void run() throws IOException {
    Path out = getOutputDir().get().getAsFile().toPath();
    KosabiWorkAction.deleteRecursively(out);
    Files.createDirectories(out);
    int n = 0;
    List<File> files = new ArrayList<>(getSources().getFiles());
    files.sort(null);
    Set<String> classifiers = new TreeSet<>();
    for (File f : getJavaSources().getFiles()) {
      classifiers.addAll(StarImports.javaClassifiers(Files.readString(f.toPath())));
    }
    for (File f : files) {
      String text = Files.readString(f.toPath());
      classifiers.addAll(StarImports.kotlinClassifiers(text));
      List<String> aliases = aliases(text);
      if (aliases.isEmpty()) continue;
      Matcher pkg = PACKAGE.matcher(text);
      StringBuilder sb = new StringBuilder(STUB_MARKUP).append('\n');
      if (pkg.find()) sb.append("package ").append(pkg.group(1)).append("\n\n");
      Matcher imp = IMPORT.matcher(text);
      while (imp.find()) sb.append(imp.group()).append('\n');
      sb.append('\n');
      for (String a : aliases) sb.append(a).append('\n');
      Files.writeString(
          out.resolve(String.format(java.util.Locale.ROOT, "A%04d_%s", n++, f.getName())),
          sb.toString());
    }
    Files.writeString(
        out.resolve(CLASSIFIERS),
        String.join("\n", classifiers) + (classifiers.isEmpty() ? "" : "\n"));
    List<String> paths = new ArrayList<>();
    for (File f : files) paths.add(f.getAbsolutePath());
    List<File> java = new ArrayList<>(getJavaSources().getFiles());
    java.sort(null);
    for (File f : java) paths.add(f.getAbsolutePath());
    Files.writeString(
        out.resolve(SOURCES), String.join("\n", paths) + (paths.isEmpty() ? "" : "\n"));
  }

  /** Public top-level typealias declarations, each joined into one line. */
  static List<String> aliases(String text) {
    List<String> result = new ArrayList<>();
    String[] lines = text.split("\n", -1);
    for (int i = 0; i < lines.length; i++) {
      String line = lines[i];
      if (!ALIAS_START.matcher(line).find()) continue; // top level only: no leading indent
      StringBuilder decl = new StringBuilder(stripComment(line));
      int depth = depth(decl);
      while ((depth > 0 || endsOpen(decl)) && i + 1 < lines.length) {
        decl.append(' ').append(stripComment(lines[++i]).strip());
        depth = depth(decl);
      }
      result.add(decl.toString().strip());
    }
    return result;
  }

  private static String stripComment(String s) {
    int c = s.indexOf("//");
    return c >= 0 ? s.substring(0, c) : s;
  }

  private static boolean endsOpen(CharSequence s) {
    String t = s.toString().strip();
    return t.endsWith("=")
        || t.endsWith("->")
        || t.endsWith(",")
        || t.endsWith("<")
        || t.endsWith("(");
  }

  private static int depth(CharSequence s) {
    int d = 0;
    for (int i = 0; i < s.length(); i++) {
      char c = s.charAt(i);
      if (c == '(' || c == '<' || c == '[') d++;
      else if (c == ')' || c == ']') d--;
      else if (c == '>' && (i == 0 || s.charAt(i - 1) != '-')) d--;
    }
    return d;
  }
}

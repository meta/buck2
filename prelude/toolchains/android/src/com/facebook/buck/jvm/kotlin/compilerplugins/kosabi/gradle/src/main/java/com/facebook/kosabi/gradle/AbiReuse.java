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
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.util.ArrayList;
import java.util.HashSet;
import java.util.List;
import java.util.Set;

/**
 * Decides whether the last ABI jar still stands, and records what it was built from.
 *
 * <p>It stands when the {@link ReuseKey} is unchanged and every changed classpath entry is a
 * sibling ABI jar whose changes ({@link ClassDelta}) name nothing the module's sources mention
 * outside stripped bodies. A changed external jar, an unreadable jar, or a changed operator
 * convention (which sources use without naming it: {@code a + b}, {@code by lazy}, destructuring)
 * rebuilds.
 *
 * <p>The state file lists the key and each classpath entry with its content hash; sibling ABI jars
 * are copied next to it, so the next run can diff against what this ABI was built from.
 */
final class AbiReuse {
  private AbiReuse() {}

  private static final Set<String> OPERATORS =
      Set.of(
          "plus",
          "minus",
          "times",
          "div",
          "rem",
          "mod",
          "rangeTo",
          "rangeUntil",
          "unaryPlus",
          "unaryMinus",
          "not",
          "inc",
          "dec",
          "contains",
          "get",
          "set",
          "invoke",
          "compareTo",
          "equals",
          "iterator",
          "next",
          "hasNext",
          "getValue",
          "setValue",
          "provideDelegate",
          "plusAssign",
          "minusAssign",
          "timesAssign",
          "divAssign",
          "remAssign",
          "modAssign");

  record Entry(String path, String hash, String snapshot) {}

  record Decision(boolean reuse, String why) {}

  static Decision decide(
      Path state, Path abiJar, String src, List<File> classpath, KosabiWorkAction.Params p) {
    if (!Files.exists(abiJar)) return new Decision(false, "no ABI jar");
    List<String> lines = read(state);
    if (lines == null || lines.isEmpty() || !lines.get(0).equals("src " + src)) {
      return new Decision(false, lines == null ? "no state" : "sources or settings changed");
    }
    List<Entry> before = new ArrayList<>();
    for (String l : lines.subList(1, lines.size())) {
      String[] f = l.split(" ", 4);
      if (f.length != 4 || !f[0].equals("cp")) return new Decision(false, "bad state");
      before.add(new Entry(f[3], f[1], f[2]));
    }
    if (before.size() != classpath.size()) return new Decision(false, "classpath changed");
    Set<String> changed = new HashSet<>();
    List<Path> projectJars = new ArrayList<>();
    for (File f : classpath) {
      if (isSiblingAbi(f)) projectJars.add(f.toPath());
    }
    int changedJars = 0;
    for (int i = 0; i < classpath.size(); i++) {
      File f = classpath.get(i);
      Entry e = before.get(i);
      if (!e.path().equals(f.getAbsolutePath())) return new Decision(false, "classpath changed");
      if (e.hash().equals(ReuseKey.contentHash(f))) continue;
      changedJars++;
      if (e.snapshot().equals("-")) return new Decision(false, "changed: " + f.getName());
      Set<String> names =
          ClassDelta.names(state.resolveSibling(e.snapshot()), f.toPath(), projectJars);
      if (names == null) return new Decision(false, "unreadable: " + f);
      changed.addAll(names);
    }
    for (String n : changed) {
      if (n.startsWith(ClassDelta.REBUILD)) return new Decision(false, n.substring(1));
      if (OPERATORS.contains(n)) return new Decision(false, "operator changed: " + n);
    }
    Set<String> ids = ReuseKey.identifiers(p);
    for (String n : changed) {
      if (ids.contains(n)) return new Decision(false, "uses changed name: " + n);
    }
    return new Decision(
        true, changedJars + " jars changed, " + changed.size() + " names, none used");
  }

  /** A sibling's Kosabi ABI jar: the only classpath entries the delta reads. */
  static boolean isSiblingAbi(File f) {
    Path p = f.toPath();
    return f.isFile()
        && p.getFileName().toString().equals("abi.jar")
        && p.getParent() != null
        && p.getParent().getFileName().toString().equals("kosabi");
  }

  static void record(Path state, String src, List<File> classpath) {
    Path snaps = state.resolveSibling(state.getFileName() + ".cp");
    KosabiWorkAction.deleteRecursively(snaps);
    try {
      Files.createDirectories(snaps);
      StringBuilder sb = new StringBuilder("src ").append(src).append('\n');
      for (int i = 0; i < classpath.size(); i++) {
        File f = classpath.get(i);
        String snapshot = "-";
        if (isSiblingAbi(f)) {
          Path copy = snaps.resolve(i + ".jar");
          Files.copy(
              f.toPath(),
              copy,
              StandardCopyOption.REPLACE_EXISTING,
              StandardCopyOption.COPY_ATTRIBUTES);
          snapshot = state.getParent().relativize(copy).toString();
        }
        sb.append("cp ")
            .append(ReuseKey.contentHash(f))
            .append(' ')
            .append(snapshot)
            .append(' ')
            .append(f.getAbsolutePath())
            .append('\n');
      }
      Files.writeString(state, sb.toString(), StandardCharsets.UTF_8);
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }

  private static List<String> read(Path f) {
    try {
      return Files.exists(f) ? Files.readAllLines(f, StandardCharsets.UTF_8) : null;
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }
}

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
import java.util.HashSet;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Set;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * The stand-in sources of a flat ABI: every sibling source the module's compile classpath reaches
 * (KosabiAliasesTask's sources.txt), but not a file with the same package and file name as one of
 * the module's own: the two would generate the same facade class.
 */
final class StandIns {
  private static final Pattern PACKAGE =
      Pattern.compile("^\\s*package\\s+([\\w.`]+)", Pattern.MULTILINE);

  private StandIns() {}

  static List<String> collect(
      Collection<File> ownKotlin, Collection<File> ownJava, Collection<File> aliasDirs) {
    try {
      Set<String> own = new HashSet<>();
      Set<String> ownKeys = new HashSet<>();
      for (File f : ownKotlin) {
        own.add(f.getAbsolutePath());
        ownKeys.add(key(f.toPath()));
      }
      for (File f : ownJava) {
        own.add(f.getAbsolutePath());
        ownKeys.add(key(f.toPath()));
      }
      Set<String> out = new LinkedHashSet<>();
      List<File> dirs = new ArrayList<>(aliasDirs);
      dirs.sort(null);
      for (File d : dirs) {
        Path list = d.toPath().resolve(KosabiAliasesTask.SOURCES);
        if (!Files.isRegularFile(list)) continue;
        for (String l : Files.readAllLines(list)) {
          if (l.isBlank() || own.contains(l)) continue;
          Path f = Path.of(l);
          if (!Files.isRegularFile(f) || ownKeys.contains(key(f))) continue;
          out.add(l);
        }
      }
      return new ArrayList<>(out);
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }

  /** package/Name of each Java source's top-level class (from its file name). */
  static Set<String> javaTypes(Collection<String> javaSources) {
    Set<String> out = new HashSet<>();
    for (String s : javaSources) {
      try {
        Path f = Path.of(s);
        Matcher m = PACKAGE.matcher(Files.readString(f));
        String pkg = m.find() ? m.group(1).replace('.', '/') + "/" : "";
        String n = f.getFileName().toString();
        out.add(pkg + n.substring(0, n.length() - ".java".length()));
      } catch (IOException e) {
        throw new UncheckedIOException(e);
      }
    }
    return out;
  }

  /** package/FileName of a source: its facade (Kotlin) or top-level class (Java). */
  private static String key(Path f) throws IOException {
    String name = f.getFileName().toString();
    String text = Files.readString(f);
    Matcher m = PACKAGE.matcher(text.length() > 20000 ? text.substring(0, 20000) : text);
    String pkg = m.find() ? m.group(1).replace("`", "").replace('.', '/') : "";
    return pkg + "/" + name;
  }
}

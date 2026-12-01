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
import java.util.List;
import java.util.Set;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import java.util.stream.Stream;

/** Copies sibling typealias summaries into the work dir, minus names the module declares itself. */
final class DepAliases {
  private static final Pattern PACKAGE =
      Pattern.compile("^package\\s+([\\w.`]+)", Pattern.MULTILINE);
  private static final Pattern DECL =
      Pattern.compile(
          "^(?:[\\w@().\"]+\\s+)*(?:class|interface|object|typealias)\\s+(\\w+)",
          Pattern.MULTILINE);
  private static final Pattern ALIAS = Pattern.compile("typealias\\s+(\\w+)");

  private DepAliases() {}

  static List<String> write(Collection<File> ownSources, Collection<File> aliasDirs, Path out) {
    try {
      Set<String> taken = new HashSet<>();
      for (File f : ownSources) {
        String text = Files.readString(f.toPath());
        String pkg = pkg(text);
        Matcher m = DECL.matcher(text);
        while (m.find()) taken.add(pkg + "." + m.group(1));
      }
      Files.createDirectories(out);
      List<String> written = new ArrayList<>();
      int n = 0;
      for (File dir : aliasDirs.stream().sorted().toList()) {
        if (!dir.isDirectory()) continue;
        List<Path> files;
        try (Stream<Path> s = Files.list(dir.toPath())) {
          files = s.filter(f -> f.toString().endsWith(".kt")).sorted().toList();
        }
        for (Path f : files) {
          String text = Files.readString(f);
          String pkg = pkg(text);
          StringBuilder sb = new StringBuilder();
          boolean any = false;
          for (String line : text.split("\n", -1)) {
            Matcher a = ALIAS.matcher(line);
            if (line.contains("typealias ") && a.find()) {
              if (!taken.add(pkg + "." + a.group(1))) continue;
              any = true;
            }
            sb.append(line).append('\n');
          }
          if (!any) continue;
          Path dst =
              out.resolve(String.format(java.util.Locale.ROOT, "D%05d_%s", n++, f.getFileName()));
          Files.writeString(dst, sb.toString());
          written.add(dst.toString());
        }
      }
      return written;
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }

  private static String pkg(String text) {
    Matcher m = PACKAGE.matcher(text);
    return m.find() ? m.group(1) : "";
  }
}

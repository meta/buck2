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

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;

import java.io.File;
import java.util.List;
import java.util.Map;
import java.util.Set;
import org.junit.jupiter.api.Test;

class StarImportsTest {
  private static final StarImports.ClasspathIndex NO_CLASSPATH =
      new StarImports.ClasspathIndex(List.<File>of());

  @Test
  void namesTheSiblingClassAStarImportProvides() {
    String src =
        "package a.consumer\n\nimport b.symbols.*\nimport b.other.Explicit\n\n"
            + "fun f(s: FirClassSymbol<*>, e: Explicit): Unused2 = TODO()\n";
    String out =
        StarImports.rewriteOne(
            src,
            Map.of("b.symbols", Set.of("FirClassSymbol", "Unused", "Explicit")),
            Map.of(),
            NO_CLASSPATH);
    assertEquals(
        "package a.consumer\n\n"
            + "import b.symbols.*; import b.symbols.FirClassSymbol\n"
            + "import b.other.Explicit\n\n"
            + "fun f(s: FirClassSymbol<*>, e: Explicit): Unused2 = TODO()\n",
        out);
  }

  @Test
  void leavesNamesTheOwnPackageOrTwoStarImportsProvide() {
    String src = "package a\n\nimport b.*\nimport c.*\n\nfun f(x: Local, y: Twice, z: Once) {}\n";
    Map<String, Set<String>> siblings =
        Map.of("b", Set.of("Local", "Twice", "Once"), "c", Set.of("Twice"), "a", Set.of("Local"));
    String out = StarImports.rewriteOne(src, siblings, Map.of(), NO_CLASSPATH);
    assertEquals(
        "package a\n\n"
            + "import b.*; import b.Once\n"
            + "import c.*\n\n"
            + "fun f(x: Local, y: Twice, z: Once) {}\n",
        out);
  }

  @Test
  void ignoresCommentsStringsAndClasspathProvidedNames() {
    String src =
        "package a\n\n"
            + "import b.*\n"
            + "import java.util.*\n\n"
            + "// Foo\n"
            + "val s = \"Foo\"\n"
            + "fun f(l: List<Int>) {}\n";
    assertNull(
        StarImports.rewriteOne(src, Map.of("b", Set.of("Foo", "List")), Map.of(), NO_CLASSPATH));
  }

  @Test
  void listsTopLevelClassifiers() {
    String kt =
        "package p\n\n"
            + "@JvmInline\n"
            + "value class V(val x: Int)\n"
            + "private class Hidden\n"
            + "internal sealed interface S\n"
            + "data object O\n"
            + "class Outer {\n"
            + "    class Nested\n"
            + "}\n"
            + "typealias A = Int\n"
            + "/* class InComment */\n";
    assertEquals(
        List.of("p\tV", "p\tS", "p\tO", "p\tOuter", "p\tA"), StarImports.kotlinClassifiers(kt));
    String java =
        "package q;\n\n"
            + "public final class J {}\n"
            + "class PackagePrivate {}\n"
            + "public @interface Ann {}\n";
    assertEquals(List.of("q\tJ", "q\tAnn"), StarImports.javaClassifiers(java));
  }
}

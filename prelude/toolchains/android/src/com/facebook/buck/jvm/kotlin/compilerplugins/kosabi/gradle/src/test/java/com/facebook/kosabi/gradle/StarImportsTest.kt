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

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Test

class StarImportsTest {
  companion object {
    private val NO_CLASSPATH = StarImports.ClasspathIndex(emptyList())
  }

  @Test
  fun namesTheSiblingClassAStarImportProvides() {
    val src =
        "package a.consumer\n\nimport b.symbols.*\nimport b.other.Explicit\n\n" +
            "fun f(s: FirClassSymbol<*>, e: Explicit): Unused2 = TODO()\n"
    val out =
        StarImports.rewriteOne(
            src,
            mapOf("b.symbols" to setOf("FirClassSymbol", "Unused", "Explicit")),
            emptyMap(),
            NO_CLASSPATH,
        )
    assertEquals(
        "package a.consumer\n\n" +
            "import b.symbols.*; import b.symbols.FirClassSymbol\n" +
            "import b.other.Explicit\n\n" +
            "fun f(s: FirClassSymbol<*>, e: Explicit): Unused2 = TODO()\n",
        out,
    )
  }

  @Test
  fun leavesNamesTheOwnPackageOrTwoStarImportsProvide() {
    val src = "package a\n\nimport b.*\nimport c.*\n\nfun f(x: Local, y: Twice, z: Once) {}\n"
    val siblings =
        mapOf("b" to setOf("Local", "Twice", "Once"), "c" to setOf("Twice"), "a" to setOf("Local"))
    val out = StarImports.rewriteOne(src, siblings, emptyMap(), NO_CLASSPATH)
    assertEquals(
        "package a\n\n" +
            "import b.*; import b.Once\n" +
            "import c.*\n\n" +
            "fun f(x: Local, y: Twice, z: Once) {}\n",
        out,
    )
  }

  @Test
  fun ignoresCommentsStringsAndClasspathProvidedNames() {
    val src =
        "package a\n\n" +
            "import b.*\n" +
            "import java.util.*\n\n" +
            "// Foo\n" +
            "val s = \"Foo\"\n" +
            "fun f(l: List<Int>) {}\n"
    assertNull(
        StarImports.rewriteOne(src, mapOf("b" to setOf("Foo", "List")), emptyMap(), NO_CLASSPATH),
    )
  }

  @Test
  fun listsTopLevelClassifiers() {
    val kt =
        "package p\n\n" +
            "@JvmInline\n" +
            "value class V(val x: Int)\n" +
            "private class Hidden\n" +
            "internal sealed interface S\n" +
            "data object O\n" +
            "class Outer {\n" +
            "    class Nested\n" +
            "}\n" +
            "typealias A = Int\n" +
            "/* class InComment */\n"
    assertEquals(
        listOf("p\tV", "p\tS", "p\tO", "p\tOuter", "p\tA"),
        StarImports.kotlinClassifiers(kt),
    )
    val java =
        "package q;\n\n" +
            "public final class J {}\n" +
            "class PackagePrivate {}\n" +
            "public @interface Ann {}\n"
    assertEquals(listOf("q\tJ", "q\tAnn"), StarImports.javaClassifiers(java))
  }
}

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

import java.nio.file.Files
import java.nio.file.Path
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir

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
  fun skipsClasspathLookupsForIdentifiersNotInAnyStarImportedSiblingPackage() {
    val lookedUp = ArrayList<Pair<String, String>>()
    val countingCp =
        object : StarImports.ClasspathIndex(emptyList()) {
          override fun has(pkg: String, name: String): Boolean {
            lookedUp.add(pkg to name)
            return super.has(pkg, name)
          }
        }
    val src =
        "package a.consumer\n\nimport b.symbols.*\nimport java.util.*\n\n" +
            "fun f(s: FirClassSymbol<*>, other: Unused2): Int = 0\n"
    val out =
        StarImports.rewriteOne(
            src,
            mapOf("b.symbols" to setOf("FirClassSymbol")),
            emptyMap(),
            countingCp,
        )
    assertEquals(
        "package a.consumer\n\n" +
            "import b.symbols.*; import b.symbols.FirClassSymbol\n" +
            "import java.util.*\n\n" +
            "fun f(s: FirClassSymbol<*>, other: Unused2): Int = 0\n",
        out,
    )
    // Only the sibling-matched identifier should ever hit the classpath index.
    assertEquals(
        setOf("FirClassSymbol"),
        lookedUp.map { it.second }.toSet(),
        "unexpected classpath lookups: $lookedUp",
    )
  }

  @Test
  fun platformPackageFilterScopesPlatformClassLoaderLookupsToJdkPrefixes() {
    assertTrue(StarImports.isPlatformPackage("java.util"))
    assertTrue(StarImports.isPlatformPackage("javax.xml.parsers"))
    assertTrue(StarImports.isPlatformPackage("org.w3c.dom"))
    assertTrue(StarImports.isPlatformPackage("org.xml.sax"))
    assertTrue(StarImports.isPlatformPackage("org.ietf.jgss"))
    assertTrue(StarImports.isPlatformPackage("org.omg.CORBA"))
    assertTrue(StarImports.isPlatformPackage("jdk.jfr"))
    assertFalse(StarImports.isPlatformPackage(""))
    assertFalse(StarImports.isPlatformPackage("org.jetbrains.kotlin.fir"))
    assertFalse(StarImports.isPlatformPackage("com.facebook.kosabi"))
    assertFalse(StarImports.isPlatformPackage("java_fake.util"))
    assertTrue(NO_CLASSPATH.has("java.util", "List"))
    assertFalse(NO_CLASSPATH.has("org.jetbrains.kotlin.fir", "FirElement"))
  }

  @Test
  fun rewriteUsesSingleMaskedPassAndRespectsOwnModuleShadowing(@TempDir tmpDir: Path) {
    val idx = Files.createDirectories(tmpDir.resolve("idx"))
    Files.writeString(
        idx.resolve(KosabiAliasesTask.CLASSIFIERS),
        "b.symbols\tFirClassSymbol\nb.symbols\tLocalShadow\n",
    )
    val f1 = tmpDir.resolve("A.kt")
    Files.writeString(
        f1,
        "package a.consumer\n\nimport b.symbols.*\n\nfun f(x: FirClassSymbol, y: LocalShadow) {}\n",
    )
    val f2 = tmpDir.resolve("B.kt")
    Files.writeString(f2, "package a.consumer\n\nclass LocalShadow\n")
    val outDir = tmpDir.resolve("out")
    val paths =
        StarImports.rewrite(
            listOf(f1.toFile(), f2.toFile()),
            listOf(idx.toFile()),
            emptyList(),
            outDir,
        )
    assertEquals(2, paths.size)
    // A.kt gains FirClassSymbol (not LocalShadow, declared in B.kt of own package); B.kt stays
    // original.
    assertEquals(f2.toAbsolutePath().toString(), paths[1])
    val rewritten = Files.readString(Path.of(paths[0]))
    assertEquals(
        "package a.consumer\n\nimport b.symbols.*; import b.symbols.FirClassSymbol\n\n" +
            "fun f(x: FirClassSymbol, y: LocalShadow) {}\n",
        rewritten,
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

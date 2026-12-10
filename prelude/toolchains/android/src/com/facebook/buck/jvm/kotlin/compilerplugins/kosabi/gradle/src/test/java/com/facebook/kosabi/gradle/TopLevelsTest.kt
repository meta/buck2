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
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Test

class TopLevelsTest {
  @Test
  fun listsPublicTopLevelFunctionsAndPropertiesByKind() {
    val src =
        """
        |package org.jetbrains.kotlin.utils
        |
        |import kotlin.collections.List
        |
        |inline fun <T, C : Collection<T>> C.ifEmpty(body: () -> C): C = if (isEmpty()) body() else this
        |fun plain(x: Int): Int = x
        |public suspend fun waitFor() {}
        |@JvmName("other") @Suppress("A", "B(") fun annotated() = Unit
        |fun (() -> Unit).invokeTwice() {}
        |fun String?.orBlank(): String = this ?: ""
        |fun <K, V> Map<K, V>.firstKey(): K = keys.first()
        |fun
        |    wrapped(): Int = 1
        |val answer: Int = 42
        |const val NAME = "n"
        |var counter = 0
        |val <T> List<T>.lastIndexOrNone: Int get() = size - 1
        |val String.twice get() = this + this
        |val lazyOne by lazy { 1 }
        |lateinit var late: String
        |fun `quoted`(): Int = 1
        |fun `a test name`() {}
        |@Suppress("internal") fun suppressed() {}
        """
            .trimMargin()
    assertEquals(
        listOf(
            "org.jetbrains.kotlin.utils ext-fun ifEmpty 1-1",
            "org.jetbrains.kotlin.utils fun plain 1-1",
            "org.jetbrains.kotlin.utils fun waitFor 0-0",
            "org.jetbrains.kotlin.utils fun annotated 0-0",
            "org.jetbrains.kotlin.utils ext-fun invokeTwice 0-0",
            "org.jetbrains.kotlin.utils ext-fun orBlank 0-0",
            "org.jetbrains.kotlin.utils ext-fun firstKey 0-0",
            "org.jetbrains.kotlin.utils fun wrapped 0-0",
            "org.jetbrains.kotlin.utils val answer",
            "org.jetbrains.kotlin.utils val NAME",
            "org.jetbrains.kotlin.utils val counter",
            "org.jetbrains.kotlin.utils ext-val lastIndexOrNone",
            "org.jetbrains.kotlin.utils ext-val twice",
            "org.jetbrains.kotlin.utils val lazyOne",
            "org.jetbrains.kotlin.utils val late",
            "org.jetbrains.kotlin.utils fun quoted 0-0",
            "org.jetbrains.kotlin.utils fun suppressed 0-0",
        ),
        TopLevels.declarations(src),
    )
  }

  @Test
  fun leavesOutWhatAConsumerCannotSeeOrCall() {
    val src =
        """
        |package p
        |
        |private fun hidden() {}
        |internal fun moduleOnly() {}
        |@PublishedApi internal fun published() {}
        |internal val moduleVal = 1
        |expect fun platform()
        |fun interface Callback { fun call() }
        |class Holder {
        |  fun member() {}
        |  val memberVal = 1
        |}
        |object O {
        |    fun inObject() {}
        |}
        |/**
        | * fun inKdoc()
        | */
        |// fun commented()
        |typealias Alias = Int
        """
            .trimMargin()
    assertEquals(emptyList<String>(), TopLevels.declarations(src))
  }

  @Test
  fun onlyTheFirstPackageDirectiveCounts() {
    assertEquals(
        listOf("a fun f 0-0", "a val t", "a fun g 0-0"),
        TopLevels.declarations("package a\nfun f() {}\nval t = 1\npackage b\nfun g() {}\n"),
    )
  }

  @Test
  fun aFileWithoutAPackageDeclaresInTheRootPackage() {
    assertEquals(
        listOf("<root> fun main 0-0", "<root> ext-val size2"),
        TopLevels.declarations("fun main() {}\nval List<Int>.size2: Int get() = size * 2\n"),
    )
  }

  @Test
  fun theUnreadableListJoinsTheStubbedSiblingsMinusTheStandIns() {
    val dir = Files.createTempDirectory("top-levels")
    val a = dir.resolve("a.kt")
    val b = dir.resolve("b.kt")
    val c = dir.resolve("c.kt")
    Files.writeString(a, "package p\n\nfun <C : Collection<*>> C.ifEmpty(f: () -> C): C = f()\n")
    Files.writeString(b, "package p\n\nfun ifEmpty(): Int = 0\nval answer = 42\n")
    Files.writeString(c, "package q\n\nfun ifEmpty(): Int = 0\n")
    val list1 = dir.resolve("1.txt")
    val list2 = dir.resolve("2.txt")
    TopLevels.write(listOf(a.toFile(), b.toFile()), list1, dir.toFile())
    TopLevels.write(listOf(c.toFile(), dir.resolve("J.java").toFile()), list2, dir.toFile())
    assertEquals("b.kt\tp fun ifEmpty 0-0", Files.readAllLines(list1)[1])
    assertEquals(
        listOf("p ext-fun ifEmpty 1-1", "p fun ifEmpty 0-0", "p val answer", "q fun ifEmpty 0-0"),
        TopLevels.unreadable(listOf(list1.toFile(), list2.toFile()), emptySet()),
    )
    // A stand-in's declarations are readable; the same name elsewhere still counts.
    assertEquals(
        listOf("p ext-fun ifEmpty 1-1", "q fun ifEmpty 0-0"),
        TopLevels.unreadable(
            listOf(list1.toFile(), list2.toFile(), dir.resolve("missing.txt").toFile()),
            setOf(TopLevels.key(dir.toFile(), dir.resolve("sub/../b.kt").toFile())),
        ),
    )
  }

  @Test
  fun readsWhatTheLineScanUsedToMiss() {
    val src =
        """
        |package café.ü
        |
        |context(c: Scope) fun inScope() {}
        |fun @Marker (() -> Unit).annotatedReceiver() {}
        |val get = 1
        |fun wrapsFar(
        |    a: Int,
        |    b: Int,
        |    c: Int,
        |    d: Int,
        |): Int = a
        """
            .trimMargin()
    assertEquals(
        listOf(
            "café.ü fun inScope 0-0 ctx=1",
            "café.ü ext-fun annotatedReceiver 0-0",
            "café.ü val get",
            "café.ü fun wrapsFar 4-4",
        ),
        TopLevels.declarations(src),
    )
  }

  @Test
  fun skipsCommentsStringsAndModifiersOnTheirOwnLine() {
    val src =
        "package p\n\n" +
            "/*\nfun inComment() {}\n*/\n" +
            "val text = \"\"\"\nfun inRawString() {}\n\"\"\"\n" +
            "internal\nfun moduleOnly() {}\n" +
            "@PublishedApi\ninternal\nfun published() {}\n" +
            "@JvmName(\"x\")\nfun visible() {}\n"
    assertEquals(
        listOf("p val text", "p fun visible 0-0"),
        TopLevels.declarations(src),
    )
  }

  private fun shapes(src: String): List<String?> =
      TopLevels.parse("package p\n\n$src\n").map { it.name + " " + it.shape }

  @Test
  fun countsTheArgumentsAFunctionCanTake() {
    assertEquals(
        listOf(
            "none 0-0",
            "two 2-2",
            "defaults 1-3",
            "trailing 1-1",
            "vararg 1-*",
            "lambda 1-2",
            "ext 0-1",
        ),
        shapes(
            """
            |fun none() {}
            |fun two(a: Int, b: Map<String, List<Int>>) {}
            |fun defaults(a: Int, b: String = "x, (y", c: Pair<Int, Int> = Pair(1, 2)) {}
            |fun trailing(a: Int,) {}
            |fun vararg(first: Int, vararg rest: String) {}
            |inline fun lambda(a: Int, f: (Int, Int) -> Int = { x, y -> x + y }) {}
            |fun String.ext(n: Int = length) {}
            """
                .trimMargin(),
        ),
    )
  }

  @Test
  fun readsMultiLineSignaturesAndTrickyDefaults() {
    assertEquals(
        listOf("multi 2-5", "comparison 0-2", "typeArgs 0-1", "template 0-1", "commented 1-1"),
        shapes(
            """
            |fun multi(
            |    a: Int,
            |    b: String = ${'"'}${'$'}{listOf(1, 2).joinToString(", ")})${'"'},
            |    c: () -> Unit = {
            |        println("}, )")
            |    },
            |    @Suppress("a, b") d: Int,
            |    e: Char = ',',
            |) {}
            |fun comparison(a: Boolean = 1 < 2, b: Boolean = 3 > 4) {}
            |fun typeArgs(m: Map<String, Int> = mapOf<String, Int>("a" to 1)) {}
            |fun template(s: String = "${'$'}{"a, b"}") {}
            |fun commented(a: Int /* , b: Int */) {}
            """
                .trimMargin(),
        ),
    )
  }

  @Test
  fun countsContextParameters() {
    assertEquals(
        listOf(
            "inline 0-0 ctx=2",
            "above 1-1 ctx=1",
            "receiver 0-0 ctx=1",
            "plain 0-0",
            "prop ctx=1",
        ),
        shapes(
            """
            |context(a: A, b: B<C, D>) fun inline() {}
            |context(scope: Scope)
            |@JvmName("x")
            |fun above(n: Int) {}
            |context(Scope) fun receiver() {}
            |fun plain() {}
            |context(s: Scope) val prop: Int get() = 1
            """
                .trimMargin(),
        ),
    )
  }

  @Test
  fun entriesCarryTheShapeAbiGenMatches() {
    assertEquals(
        listOf(
            "p fun f 1-*",
            "p fun build 1-1",
            "p fun buildErrorExpression 2-3",
            "p val v ctx=1",
            "p fun broken",
        ),
        TopLevels.declarations(
            "package p\n" +
                "fun f(a: Int, vararg b: Int, c: Int = 0) {}\n" +
                "inline fun build(init: Builder.() -> Unit): E = Builder().apply(init).build()\n" +
                "fun buildErrorExpression(source: S?, diagnostic: D, element: F? = null): E = E()\n" +
                "context(c: C) val v: Int get() = 1\n" +
                "fun broken(a: String = \"open\n",
        ),
    )
  }

  @Test
  fun aStandInCopyOrLinkCountsForTheFileItCopies() {
    val dir = Files.createTempDirectory("top-levels-copy")
    val root = Files.createDirectories(dir.resolve("root"))
    val a = Files.createDirectories(root.resolve("core/util/src/p")).resolve("a.kt")
    val b = root.resolve("core/util/src/p/b.kt")
    Files.writeString(a, "package p\n\nfun ifEmpty(): Int = 0\n")
    Files.writeString(b, "package p\n\nfun other(): Int = 0\n")
    val list = dir.resolve("1.txt")
    TopLevels.write(listOf(a.toFile(), b.toFile()), list, root.toFile())
    val lists = listOf(list.toFile())
    // A declarations-only copy in a headers tree: `<dir>/<path from the root>`.
    val copy = Files.createDirectories(dir.resolve("headers/core/util/src/p")).resolve("a.kt")
    Files.writeString(copy, "package p\n\nfun ifEmpty(): Int = TODO()\n")
    assertEquals(
        listOf("p fun other 0-0"),
        TopLevels.unreadable(
            lists,
            TopLevels.readable(root.toFile(), listOf(copy.toFile()), lists),
        ),
    )
    // The same file through a link.
    val link = Files.createSymbolicLink(dir.resolve("link"), root)
    assertEquals(
        listOf("p fun other 0-0"),
        TopLevels.unreadable(
            lists,
            TopLevels.readable(
                root.toFile(),
                listOf(link.resolve("core/util/src/p/a.kt").toFile()),
                lists,
            ),
        ),
    )
    // Another file of the same name elsewhere does not count.
    val elsewhere = Files.createDirectories(dir.resolve("other/q")).resolve("a.kt")
    Files.writeString(elsewhere, "package q\n")
    assertEquals(
        listOf("p fun ifEmpty 0-0", "p fun other 0-0"),
        TopLevels.unreadable(
            lists,
            TopLevels.readable(root.toFile(), listOf(elsewhere.toFile()), lists),
        ),
    )
  }

  @Test
  fun aStandInInsideTheRootCountsOnlyForItsOwnFile() {
    val dir = Files.createTempDirectory("top-levels-nested")
    val root = Files.createDirectories(dir.resolve("root"))
    // `util/...` is a trailing part of `compiler/util/...`, but a different module's file.
    val util = Files.createDirectories(root.resolve("util/src/p")).resolve("a.kt")
    val nested = Files.createDirectories(root.resolve("compiler/util/src/p")).resolve("a.kt")
    Files.writeString(util, "package p\n\nfun ifEmpty(): Int = 0\n")
    Files.writeString(nested, "package p\n\nfun other(): Int = 0\n")
    val list1 = dir.resolve("1.txt")
    val list2 = dir.resolve("2.txt")
    TopLevels.write(listOf(util.toFile()), list1, root.toFile())
    TopLevels.write(listOf(nested.toFile()), list2, root.toFile())
    assertEquals(
        listOf("p fun ifEmpty 0-0"),
        TopLevels.unreadable(
            listOf(list1.toFile(), list2.toFile()),
            TopLevels.readable(
                root.toFile(),
                listOf(nested.toFile()),
                listOf(list1.toFile(), list2.toFile()),
            ),
        ),
    )
  }

  @Test
  fun aStandInOutsideTheRootCountsOnlyForItsLongestListedSuffix() {
    val dir = Files.createTempDirectory("top-levels-outside")
    val root = Files.createDirectories(dir.resolve("root"))
    val util = Files.createDirectories(root.resolve("util/src/p")).resolve("a.kt")
    val nested = Files.createDirectories(root.resolve("compiler/util/src/p")).resolve("a.kt")
    Files.writeString(util, "package p\n\nfun ifEmpty(): Int = 0\n")
    Files.writeString(nested, "package p\n\nfun other(): Int = 0\n")
    val lists = listOf(dir.resolve("1.txt"), dir.resolve("2.txt"))
    TopLevels.write(listOf(util.toFile()), lists[0], root.toFile())
    TopLevels.write(listOf(nested.toFile()), lists[1], root.toFile())
    // A headers-tree copy of `compiler/util/src/p/a.kt`; `util/src/p/a.kt` is also a suffix.
    val copy = Files.createDirectories(dir.resolve("headers/compiler/util/src/p")).resolve("a.kt")
    Files.writeString(copy, "package p\n\nfun other(): Int = TODO()\n")
    val files = lists.map { it.toFile() }
    assertEquals(
        listOf("p fun ifEmpty 0-0"),
        TopLevels.unreadable(
            files,
            TopLevels.readable(root.toFile(), listOf(copy.toFile()), files),
        ),
    )
  }

  @Test
  fun aStandInOutsideTheRootThatCopiesAnUnlistedFileCountsForNone() {
    val dir = Files.createTempDirectory("top-levels-unlisted")
    val root = Files.createDirectories(dir.resolve("root"))
    val listed = Files.createDirectories(root.resolve("util/src/p")).resolve("a.kt")
    Files.writeString(listed, "package p\n\nfun ifEmpty(): Int = 0\n")
    val unlisted = Files.createDirectories(root.resolve("compiler/util/src/p")).resolve("a.kt")
    Files.writeString(unlisted, "package p\n\nfun other(): Int = 0\n")
    val copy = Files.createDirectories(dir.resolve("h/compiler/util/src/p")).resolve("a.kt")
    Files.copy(unlisted, copy)
    val list = dir.resolve("1.txt")
    TopLevels.write(listOf(listed.toFile()), list, root.toFile())
    val lists = listOf(list.toFile())
    assertEquals(
        listOf("p fun ifEmpty 0-0"),
        TopLevels.unreadable(
            lists,
            TopLevels.readable(root.toFile(), listOf(copy.toFile()), lists),
        ),
    )
  }

  @Test
  fun aStandInOutsideTheRootWhoseTailTwoListedModulesShareCountsForNone() {
    val dir = Files.createTempDirectory("top-levels-shared-tail")
    val root = Files.createDirectories(dir.resolve("root"))
    val x = Files.createDirectories(root.resolve("x/util/src/p")).resolve("a.kt")
    Files.writeString(x, "package p\n\nfun ifEmpty(): Int = 0\n")
    val y = Files.createDirectories(root.resolve("y/util/src/p")).resolve("a.kt")
    Files.writeString(y, "package p\n\nfun orEmpty(): Int = 0\n")
    val standIn = Files.createDirectories(dir.resolve("h/util/src/p")).resolve("a.kt")
    Files.copy(x, standIn)
    val list = dir.resolve("1.txt")
    TopLevels.write(listOf(x.toFile(), y.toFile()), list, root.toFile())
    val lists = listOf(list.toFile())
    assertEquals(
        listOf("p fun ifEmpty 0-0", "p fun orEmpty 0-0"),
        TopLevels.unreadable(
            lists,
            TopLevels.readable(root.toFile(), listOf(standIn.toFile()), lists),
        ),
    )
  }

  @Test
  fun theProbesOfAStandInOutsideTheRootAreTheRootJoinedWithEachTailOfItsPath() {
    val dir = Files.createTempDirectory("top-levels-probes").toRealPath()
    val root = Files.createDirectories(dir.resolve("root"))
    val inside = Files.createDirectories(root.resolve("util/src/p")).resolve("a.kt")
    val outside = Files.createDirectories(dir.resolve("h/util/src/p")).resolve("a.kt")
    Files.writeString(inside, "")
    Files.writeString(outside, "")
    val probes = TopLevels.probes(root.toFile(), listOf(inside.toFile(), outside.toFile()))
    assertEquals(outside.nameCount, probes.size)
    assertEquals(root.resolve("h/util/src/p/a.kt").toFile(), probes[probes.size - 5])
    assertEquals(root.resolve("util/src/p/a.kt").toFile(), probes[probes.size - 4])
    assertEquals(root.resolve("a.kt").toFile(), probes.last())
  }

  @Test
  fun annotationAndContextArgumentsMayNestHoldCharsAndFollowASpace() {
    val src =
        """
        |package p
        |
        |@Ann(f(g(1))) fun nested() {}
        |context(f: ((Int) -> Unit)) fun lambdaContext() {}
        |@Ann(')') fun charArgument() {}
        |@Suppress ("x") fun spaced() {}
        |@Ann(f(g(h("internal")))) fun deepString() {}
        |@Ann(')', "internal") fun charThenString() {}
        |@Ann(f(g(1))) internal fun hiddenNested() {}
        |@Ann (')') private fun hiddenSpaced() {}
        |"""
            .trimMargin()
    assertEquals(
        listOf(
            "p fun nested 0-0",
            "p fun lambdaContext 0-0 ctx=1",
            "p fun charArgument 0-0",
            "p fun spaced 0-0",
            "p fun deepString 0-0",
            "p fun charThenString 0-0",
        ),
        TopLevels.declarations(src),
    )
  }

  @Test
  fun ownLineAnnotationAndContextArgumentsMayNestHoldCharsAndFollowASpace() {
    val src =
        """
        |package p
        |
        |@Ann(f(g(1)))
        |context(f: ((Int) -> Unit))
        |fun ownLine() {}
        |
        |@Suppress ("x")
        |@Ann(f(g(1))) internal
        |fun hidden() {}
        |
        |@Ann(
        |    ')', "internal",
        |)
        |fun multiLineChar() {}
        |
        |@Ann (
        |    f(g(h(1))),
        |)
        |context(
        |    f: ((Int) -> Unit),
        |)
        |fun multiLineNested() {}
        |"""
            .trimMargin()
    assertEquals(
        listOf(
            "p fun ownLine 0-0 ctx=1",
            "p fun multiLineChar 0-0",
            "p fun multiLineNested 0-0 ctx=1",
        ),
        TopLevels.declarations(src),
    )
  }

  @Test
  fun aStandInOutsideTheRootCountsForASiblingSourceLinkedFromThere() {
    val dir = Files.createTempDirectory("top-levels-linked")
    val root = Files.createDirectories(dir.resolve("root"))
    val ext = Files.createDirectories(dir.resolve("ext")).resolve("a.kt")
    Files.writeString(ext, "package p\n\nfun ifEmpty(): Int = 0\n")
    val link = Files.createDirectories(root.resolve("util/src/p")).resolve("a.kt")
    Files.createSymbolicLink(link, ext)
    val list = dir.resolve("1.txt")
    TopLevels.write(listOf(link.toFile()), list, root.toFile())
    val lists = listOf(list.toFile())
    assertEquals(
        emptyList<String>(),
        TopLevels.unreadable(lists, TopLevels.readable(root.toFile(), listOf(ext.toFile()), lists)),
    )
  }

  @Test
  fun eachDeclarationIsOneLine() {
    val dir = Files.createTempDirectory("top-levels-once")
    val a = dir.resolve("a.kt")
    val b = dir.resolve("b.kt")
    // Two overloads with the same entry are two declarations.
    Files.writeString(a, "package p\n\nfun f(x: Int) {}\nfun f(x: String) {}\nfun g() {}\n")
    Files.writeString(b, "package p\n\nfun g() {}\n")
    val list = dir.resolve("1.txt")
    TopLevels.write(listOf(a.toFile(), b.toFile(), a.toFile()), list, dir.toFile())
    assertEquals(4, Files.readAllLines(list).size)
    val copy = dir.resolve("copy.txt")
    Files.copy(list, copy)
    // The same list read twice (the same declarations) counts once; `g` of another file is another.
    assertEquals(
        listOf("p fun f 1-1", "p fun f 1-1", "p fun g 0-0", "p fun g 0-0"),
        TopLevels.unreadable(listOf(list.toFile(), copy.toFile()), emptySet()),
    )
  }

  @Test
  fun hiddenDeprecationsAndMultiLineAnnotations() {
    val src =
        """
        |package p
        |
        |@Deprecated("gone", level = DeprecationLevel.HIDDEN) fun oneLine() {}
        |@Deprecated(
        |    "gone, (really)",
        |    level = DeprecationLevel.HIDDEN,
        |)
        |fun multiLine() {}
        |@kotlin.Deprecated("warn only")
        |fun warned() {}
        |@Deprecated("Will become DeprecationLevel.HIDDEN; level = HIDDEN") fun soon() {}
        |@Suppress(
        |    "UNUSED",
        |)
        |internal fun suppressedInternal() {}
        |val x = listOf(
        |    1,
        |)
        |fun afterCall() {}
        |context(
        |    a: A,
        |    b: B,
        |)
        |fun wideContext() {}
        """
            .trimMargin()
    assertEquals(
        listOf(
            "p fun warned 0-0",
            "p fun soon 0-0",
            "p val x",
            "p fun afterCall 0-0",
            "p fun wideContext 0-0 ctx=2",
        ),
        TopLevels.declarations(src),
    )
  }

  @Test
  fun aSourceWithoutAPathFromTheRootIsLeftOut() {
    val dir = Files.createTempDirectory("top-levels-roots")
    val here = dir.resolve("here.kt")
    val there = dir.resolve("there.kt")
    Files.writeString(here, "package p\n\nfun f(): Int = 0\n")
    Files.writeString(there, "package p\n\nfun g(): Int = 0\n")
    val list = dir.resolve("1.txt")
    // `Path.relativize` throws for a path on another root (another Windows drive).
    val skipped =
        TopLevels.write(listOf(here.toFile(), there.toFile()), list, dir.toFile()) { r, p ->
          if (p.fileName.toString() == "there.kt") throw IllegalArgumentException("other root")
          r.relativize(p)
        }
    assertEquals(listOf(there.toFile()), skipped)
    assertEquals(listOf("here.kt\tp fun f 0-0"), Files.readAllLines(list))
  }

  @Test
  fun anUnreadableParameterListHasNoShape() {
    assertEquals(listOf("broken null"), shapes("fun broken(a: String = \"open"))
  }

  // After [lines], a raw string and a block comment whose text looks like declarations, then one.
  private fun declarationsAfter(vararg lines: String): List<String> =
      TopLevels.declarations(
          (listOf("package p", "") +
                  lines +
                  listOf(
                      "val s = \"\"\"",
                      "fun inRawString() {}",
                      "\"\"\"",
                      "/*",
                      "fun inComment() {}",
                      "*/",
                      "fun after() {}",
                  ))
              .joinToString("\n"),
      )

  @Test
  fun aQuoteInABacktickedNameOpensNoCharLiteral() {
    assertEquals(
        listOf("p fun takesQuoted 1-1", "p val s", "p fun after 0-0"),
        declarationsAfter("fun `doesn't throw`() {}", "fun takesQuoted(`it's`: Int) {}"),
    )
  }

  @Test
  fun escapedAndDoubleQuoteCharLiterals() {
    assertEquals(
        listOf("p val q", "p val d", "p val s", "p fun after 0-0"),
        declarationsAfter("val q = '\\''", "val d = '\"'"),
    )
  }

  @Test
  fun aQuoteInARawString() {
    assertEquals(
        listOf("p val r", "p val s", "p fun after 0-0"),
        declarationsAfter("val r = \"\"\"it's\"\"\""),
    )
  }

  @Test
  fun nestedBlockComments() {
    assertEquals(
        listOf("p val s", "p fun after 0-0"),
        declarationsAfter("/* outer /* inner */", "fun stillInComment() {}", "*/"),
    )
  }

  @Test
  fun aCharLiteralInAStringTemplate() {
    assertEquals(
        listOf("p val t", "p val s", "p fun after 0-0"),
        declarationsAfter("val t = \"\${'\$'}\""),
    )
  }

  @Test
  fun aModifierWordInAnAnnotationNameHidesNothing() {
    val src =
        """
        |package p
        |
        |@kotlin.internal.InlineOnly public inline fun <T> T.ifEmpty(body: () -> T): T = this
        |@com.foo.internal.Api
        |fun api() {}
        |@kotlin.internal.InlineOnly internal fun stillInternal() {}
        """
            .trimMargin()
    assertEquals(listOf("p ext-fun ifEmpty 1-1", "p fun api 0-0"), TopLevels.declarations(src))
  }

  @Test
  fun commentsAndBlankLinesAmongModifiers() {
    val src =
        """
        |package p
        |
        |internal // note
        |fun a() {}
        |@Suppress("x") // public, not internal
        |fun shown() {}
        |internal
        |// note
        |fun b() {}
        |internal /* note */
        |fun c() {}
        |internal
        |
        |fun d() {}
        """
            .trimMargin()
    assertEquals(listOf("p fun shown 0-0"), TopLevels.declarations(src))
  }

  @Test
  fun aCommentOnTheDeclarationLineHidesNothing() {
    val src =
        """
        |package p
        |
        |/** Doc. */ fun documented() {}
        |public /* c */ fun commented() {}
        |public/*c*/fun glued() {}
        |/* note */ internal fun stillInternal() {}
        |    /** Doc. */ fun indented() {}
        """
            .trimMargin()
    assertEquals(
        listOf("p fun documented 0-0", "p fun commented 0-0", "p fun glued 0-0"),
        TopLevels.declarations(src),
    )
  }

  @Test
  fun contextInAnAnnotationStringIsNoContextList() {
    assertEquals(
        listOf("p fun foo 0-0"),
        TopLevels.declarations(
            "package p\n\n@Deprecated(\"Call it in a context (scope) instead\") fun foo() {}\n",
        ),
    )
  }

  @Test
  fun valueClassLinesIgnoresCommentsAndStringsAndHandlesConstructorPrefix() {
    val src =
        """
        |package p
        |// value class InLineComment(val x: Int)
        |/*
        |value class InBlockComment(val x: Int)
        |*/
        |val s1 = "value class InString(val x: Int) \"escaped\""
        |val s2 = ${"\"\"\""}
        |value class InRawString(val x: Int)
        |${"\"\"\""}
        |@JvmInline
        |value class BoxedPrim private constructor(val x: Int)
        |@JvmInline
        |value class UnboxedRef(val s: String)
        |@JvmInline
        |value class BoxedNull(val s: String?)
        """
            .trimMargin()
    assertEquals(
        listOf("BoxedPrim" to true, "UnboxedRef" to false, "BoxedNull" to true),
        KosabiAliasesTask.valueClassLines(src),
    )
    assertEquals(
        listOf("Alias1"),
        KosabiAliasesTask.valueClassAliases(
            "typealias Alias1 = BoxedPrim\ntypealias Other = String\n",
            setOf("BoxedPrim"),
        ),
    )
  }

  @Test
  fun templateExpressionSpanningNewlinesHidesInnerLines() {
    val src = "package p\nval s = \"x \${\nfun hiddenInsideTemplate() {}\n}\"\nfun visible() {}\n"
    assertEquals(
        listOf("p val s", "p fun visible 0-0"),
        TopLevels.declarations(src),
    )
  }
}

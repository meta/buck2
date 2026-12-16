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
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class KotlinSkeletonsTest {

  @Test
  fun stripsNonInlineBlockBodiesAndPreservesLineNumbers() {
    val src =
        """
        package demo

        import java.util.HashMap

        class Foo(val a: Int) {
          init {
            println("init line 1")
            println("init line 2")
          }

          constructor() : this(0) {
            println("secondary ctor")
          }

          fun heavy(x: Int): String {
            val map = HashMap<Int, String>()
            map[x] = "hello ${'$'}{x + 1}"
            return map[x]!!
          }

          inline fun keptInline(block: () -> Int): Int {
            return block() + a
          }
        }
        """
            .trimIndent()

    val stripped = KotlinSkeletons.strip(src)
    assertEquals(src.count { it == '\n' }, stripped.count { it == '\n' })
    assertFalse(stripped.contains("init line 1"))
    assertFalse(stripped.contains("secondary ctor"))
    assertFalse(stripped.contains("HashMap<Int, String>()"))
    assertTrue(stripped.contains("fun heavy(x: Int): String { throw Throwable() }"))
    assertTrue(stripped.contains("return block() + a"))
    // The inline function stays on the exact same line number as in the original source.
    assertEquals(
        src.lines().indexOfFirst { it.contains("inline fun keptInline") },
        stripped.lines().indexOfFirst { it.contains("inline fun keptInline") },
    )
  }

  @Test
  fun keepsImplicitTypesConstValContractsAndInlineAccessors() {
    val src =
        """
        package demo

        const val MAGIC = 42
        val implicitProp = listOf(1, 2, 3)
        fun implicitFun(x: Int) = x.toString()

        fun withContract(x: Any?): Boolean {
          contract { returns(true) implies (x != null) }
          return x != null
        }

        class Props {
          var typed: Int = 1
            get() {
              val tmp = field + 1
              return tmp
            }
            set(value) {
              field = value * 2
            }

          inline val inlineProp: Int
            get() {
              return 99
            }

          val untypedGetter
            get() = implicitProp
        }
        """
            .trimIndent()

    val stripped = KotlinSkeletons.strip(src)
    assertEquals(src.count { it == '\n' }, stripped.count { it == '\n' })
    assertTrue(stripped.contains("const val MAGIC = 42"))
    assertTrue(stripped.contains("val implicitProp = listOf(1, 2, 3)"))
    assertTrue(stripped.contains("fun implicitFun(x: Int) = x.toString()"))
    assertTrue(stripped.contains("contract { returns(true) implies (x != null) }"))
    assertFalse(stripped.contains("val tmp = field + 1"))
    assertFalse(stripped.contains("field = value * 2"))
    assertTrue(stripped.contains("return 99"))
    assertTrue(stripped.contains("get() = implicitProp"))
  }

  @Test
  fun handlesNestedCommentsRawStringsTemplatesAndEnumEntries() {
    val src =
        """
        package demo

        /* outer /* nested { fun fake() {} } */ still comment */
        enum class Kind(val tag: String) {
          A("a") {
            override fun describe(): String {
              val raw = ${'"'}${'"'}${'"'}hello ${'$'}{if (true) "}" else "{"} world${'"'}${'"'}${'"'}
              return raw
            }
          },
          B("b");

          abstract fun describe(): String

          fun ((Int) -> String).extWithFnReceiver(n: Int): String {
            return this(n)
          }
        }
        """
            .trimIndent()

    val stripped = KotlinSkeletons.strip(src)
    assertEquals(src.count { it == '\n' }, stripped.count { it == '\n' })
    assertFalse(stripped.contains("val raw ="))
    assertFalse(stripped.contains("return this(n)"))
    assertTrue(stripped.contains("abstract fun describe(): String"))
    assertTrue(stripped.contains("override fun describe(): String { throw Throwable() }"))
    assertTrue(
        stripped.contains(
            "fun ((Int) -> String).extWithFnReceiver(n: Int): String { throw Throwable() }",
        ),
    )
  }

  @Test
  fun indexesPublicAndInternalTopLevelSymbolsExcludingPrivateAndExpect() {
    val src =
        """
        package org.example.demo

        class PublicClass {
          class NestedShouldNotBeTopLevel
          fun memberShouldNotBeTopLevel() {}
        }

        internal value class InternalVal(val x: Int)
        private class PrivateHidden
        expect class ExpectHidden
        fun interface SamApi { fun run() }
        typealias MyAlias = PublicClass

        fun topFun(a: Int): Int = a
        fun <T> List<T>.extFun(): T = first()
        fun ((Int) -> String).fnRecExt(): String = this(0)
        val topVal = 1
        val String.extVal: Int get() = length
        private fun privateFun() {}
        expect fun expectFun()
        """
            .trimIndent()

    val entries = KotlinSkeletons.indexKotlin(src, "/sk/Demo.kt", "/raw/Demo.kt")
    assertEquals(
        listOf(
            "C\torg.example.demo\tPublicClass\t/sk/Demo.kt\t/raw/Demo.kt",
            "C\torg.example.demo\tInternalVal\t/sk/Demo.kt\t/raw/Demo.kt",
            "c\torg.example.demo\tPrivateHidden",
            "C\torg.example.demo\tSamApi\t/sk/Demo.kt\t/raw/Demo.kt",
            "C\torg.example.demo\tMyAlias\t/sk/Demo.kt\t/raw/Demo.kt",
            "F\torg.example.demo\ttopFun\t/sk/Demo.kt\t/raw/Demo.kt",
            "F\torg.example.demo\textFun\t/sk/Demo.kt\t/raw/Demo.kt",
            "F\torg.example.demo\tfnRecExt\t/sk/Demo.kt\t/raw/Demo.kt",
            "P\torg.example.demo\ttopVal\t/sk/Demo.kt\t/raw/Demo.kt",
            "P\torg.example.demo\textVal\t/sk/Demo.kt\t/raw/Demo.kt",
            "f\torg.example.demo\tprivateFun",
        ),
        entries,
    )
    val (stripped, combinedEntries) =
        KotlinSkeletons.stripAndIndex(src, "/sk/Demo.kt", "/raw/Demo.kt")
    assertEquals(KotlinSkeletons.strip(src), stripped)
    assertEquals(entries, combinedEntries)
  }

  @Test
  fun indexJavaIncludesBaseNameFallbackForMultiLineAnnotatedClasses() {
    val src =
        """
        package org.jetbrains.kotlin.psi;
        @SuppressWarnings({
            "unchecked",
            "rawtypes"
        })
        public class KtProperty extends KtDeclaration {}
        """
            .trimIndent()
    val entries = KotlinSkeletons.indexJava(src, "/src/KtProperty.java")
    assertEquals(
        listOf("J\torg.jetbrains.kotlin.psi\tKtProperty\t/src/KtProperty.java"),
        entries,
    )
  }

  @Test
  fun stripAndIndexUsesRawPathWhenSourceIsUnchanged() {
    val src = "package p\ninterface Marker\n"
    val (stripped, entries) =
        KotlinSkeletons.stripAndIndex(
            src,
            "/sk/Marker.kt",
            "/raw/Marker.kt",
            useRawWhenUnchanged = true,
        )
    assertTrue(stripped === src)
    assertEquals(listOf("C\tp\tMarker\t/raw/Marker.kt\t/raw/Marker.kt"), entries)
  }

  @Test
  fun selectJavaStandInsForJavacFollowsTransitiveJavaImports() {
    val dir = java.nio.file.Files.createTempDirectory("javac_standin_select")
    val proto =
        dir.resolve("ProtoBuf.java").toFile().apply {
          writeText("package dep.meta;\nimport dep.rt.MessageLite;\npublic class ProtoBuf {}\n")
        }
    val msg =
        dir.resolve("MessageLite.java").toFile().apply {
          writeText("package dep.rt;\npublic interface MessageLite {}\n")
        }
    val unused =
        dir.resolve("Unused.java").toFile().apply {
          writeText("package dep.meta;\npublic class Unused {}\n")
        }
    val own =
        dir.resolve("JvmProtoBuf.java").toFile().apply {
          writeText("package app;\npublic class JvmProtoBuf { dep.meta.ProtoBuf p; }\n")
        }
    val map = mapOf(
        ("dep.meta" to "ProtoBuf") to proto.absolutePath,
        ("dep.rt" to "MessageLite") to msg.absolutePath,
        ("dep.meta" to "Unused") to unused.absolutePath,
    )
    val selected = KosabiWorkAction.selectJavaStandInsForJavac(listOf(own), map)
    assertEquals(listOf(msg.absolutePath, proto.absolutePath).sorted(), selected)
  }
}

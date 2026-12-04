/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.java.jardiffer

import com.facebook.buck.jvm.java.JarDiffer
import com.facebook.buck.jvm.java.JarDiffer.Verdict
import com.facebook.buck.jvm.java.JarDifferMain
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.PrintStream
import java.nio.file.Files
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream
import kotlin.metadata.KmClass
import kotlin.metadata.KmClassifier
import kotlin.metadata.KmFunction
import kotlin.metadata.KmType
import kotlin.metadata.KmValueParameter
import kotlin.metadata.isData
import kotlin.metadata.jvm.JvmMetadataVersion
import kotlin.metadata.jvm.KotlinClassMetadata
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.objectweb.asm.ClassWriter
import org.objectweb.asm.Label
import org.objectweb.asm.Opcodes

class JarDifferTest {

  private val dir: File = Files.createTempDirectory("jar-differ").toFile()

  /** One generated class, `test/A`; each test changes one thing. */
  private data class Spec(
      val methods: List<String> = listOf("a", "b"),
      val returned: Int = 1,
      val lineBase: Int = 10,
      val descriptor: String = "()I",
      val access: Int = Opcodes.ACC_PUBLIC,
      val constant: Int = 7,
      val annotated: Boolean = false,
      val parameterName: String? = null,
      val dataClass: Boolean = false,
      val unusedMetadataString: Boolean = false,
      val undecodableMetadata: String? = null,
      val methodParameter: String? = null,
      val entriesReversed: Boolean = false,
  )

  private fun classBytes(spec: Spec): ByteArray {
    val writer = ClassWriter(ClassWriter.COMPUTE_FRAMES or ClassWriter.COMPUTE_MAXS)
    writer.visit(Opcodes.V1_8, Opcodes.ACC_PUBLIC, "test/A", null, "java/lang/Object", null)
    writer.visitSource("A.kt", null)
    if (spec.annotated) {
      writer.visitAnnotation("Ltest/Marker;", true).visitEnd()
    }
    spec.parameterName?.let {
      writeKotlinMetadata(writer, it, spec.dataClass, spec.unusedMetadataString)
    }
    spec.undecodableMetadata?.let {
      val annotation = writer.visitAnnotation("Lkotlin/Metadata;", true)
      annotation.visit("k", 1)
      annotation.visit("mv", intArrayOf(2, 1, 0))
      annotation.visitArray("d1").apply { visit(null, it) }.visitEnd()
      annotation.visitArray("d2").visitEnd()
      annotation.visitEnd()
    }
    writer
        .visitField(
            Opcodes.ACC_PUBLIC or Opcodes.ACC_STATIC or Opcodes.ACC_FINAL,
            "CONSTANT",
            "I",
            null,
            spec.constant,
        )
        .visitEnd()
    for ((index, name) in spec.methods.withIndex()) {
      val method = writer.visitMethod(spec.access, name, spec.descriptor, null, null)
      spec.methodParameter?.let { method.visitParameter(it, 0) }
      method.visitCode()
      val start = Label()
      method.visitLabel(start)
      method.visitLineNumber(spec.lineBase + index, start)
      method.visitLdcInsn(spec.returned + 1000)
      method.visitInsn(Opcodes.IRETURN)
      method.visitMaxs(0, 0)
      method.visitEnd()
    }
    writer.visitEnd()
    return writer.toByteArray()
  }

  private fun writeKotlinMetadata(
      writer: ClassWriter,
      parameterName: String,
      dataClass: Boolean,
      unusedString: Boolean,
  ) {
    val int = KmType().apply { classifier = KmClassifier.Class("kotlin/Int") }
    val km =
        KmClass().apply {
          name = "test/A"
          isData = dataClass
          functions +=
              KmFunction("a").apply {
                returnType = int
                valueParameters += KmValueParameter(parameterName).apply { type = int }
              }
        }
    val metadata =
        KotlinClassMetadata.Class(km, JvmMetadataVersion.LATEST_STABLE_SUPPORTED, 0).write()
    val annotation = writer.visitAnnotation("Lkotlin/Metadata;", true)
    annotation.visit("k", metadata.kind)
    annotation.visit("mv", metadata.metadataVersion)
    annotation.visitArray("d1").apply { metadata.data1.forEach { visit(null, it) } }.visitEnd()
    annotation
        .visitArray("d2")
        .apply {
          metadata.data2.forEach { visit(null, it) }
          if (unusedString) {
            visit(null, "unused")
          }
        }
        .visitEnd()
    annotation.visit("xi", metadata.extraInt)
    annotation.visitEnd()
  }

  private fun jar(name: String, spec: Spec): File {
    val file = File(dir, "$name.jar")
    val entries = listOf(
        "META-INF/MANIFEST.MF" to "Manifest-Version: 1.0\n".toByteArray(),
        "test/A.class" to classBytes(spec),
    )
    ZipOutputStream(file.outputStream()).use { zip ->
      for ((entry, bytes) in if (spec.entriesReversed) entries.reversed() else entries) {
        zip.putNextEntry(ZipEntry(entry).apply { time = 0 })
        zip.write(bytes)
        zip.closeEntry()
      }
    }
    return file
  }

  private fun compare(left: Spec, right: Spec, equivalence: Boolean = true): JarDiffer.Result =
      JarDiffer(jar("left", left).toPath(), jar("right", right).toPath())
          .setEquivalenceMode(equivalence)
          .compare()

  @Test
  fun theSameJarIsIdentical() {
    val file = jar("same", Spec()).toPath()

    val result = JarDiffer(file, file).setEquivalenceMode(true).compare()

    assertEquals(Verdict.IDENTICAL, result.verdict)
    assertTrue(result.diff.isEmpty())
  }

  @Test
  fun byDefaultReorderedMembersAreADifference() {
    val result = compare(
        Spec(methods = listOf("a", "b")),
        Spec(methods = listOf("b", "a")),
        equivalence = false,
    )

    assertEquals(Verdict.DIFFERENT, result.verdict)
    assertTrue(result.diff.isNotEmpty())
  }

  @Test
  fun memberOrderConstantPoolOrderAndLineNumbersAreEquivalent() {
    val result =
        compare(Spec(methods = listOf("a", "b")), Spec(methods = listOf("b", "a"), lineBase = 40))

    assertEquals(Verdict.EQUIVALENT, result.verdict)
    assertTrue(result.diff.isEmpty())
  }

  @Test
  fun jarEntryOrderIsEquivalent() {
    val result = compare(Spec(), Spec(entriesReversed = true))

    assertEquals(Verdict.EQUIVALENT, result.verdict)
  }

  @Test
  fun aChangedDescriptorIsDifferent() {
    val result = compare(Spec(), Spec(descriptor = "(I)I"))

    assertEquals(Verdict.DIFFERENT, result.verdict)
    val diff = result.diff.joinToString("\n")
    assertTrue(diff, diff.contains("-  public a()I") && diff.contains("+  public a(I)I"))
  }

  @Test
  fun aChangedAccessFlagIsDifferent() {
    val result = compare(Spec(), Spec(access = Opcodes.ACC_PUBLIC or Opcodes.ACC_FINAL))

    assertEquals(Verdict.DIFFERENT, result.verdict)
    val diff = result.diff.joinToString("\n")
    assertTrue(diff, diff.contains("+  public final a()I"))
  }

  @Test
  fun changedCodeIsDifferent() {
    val result = compare(Spec(returned = 1), Spec(returned = 2))

    assertEquals(Verdict.DIFFERENT, result.verdict)
    val diff = result.diff.joinToString("\n")
    assertTrue(diff, diff.contains("-    LDC 1001") && diff.contains("+    LDC 1002"))
  }

  @Test
  fun aChangedConstantValueIsDifferent() {
    val result = compare(Spec(constant = 7), Spec(constant = 8))

    assertEquals(Verdict.DIFFERENT, result.verdict)
    val diff = result.diff.joinToString("\n")
    assertTrue(diff, diff.contains("CONSTANT = 7") && diff.contains("CONSTANT = 8"))
  }

  @Test
  fun anAddedRuntimeAnnotationIsDifferent() {
    val result = compare(Spec(), Spec(annotated = true))

    assertEquals(Verdict.DIFFERENT, result.verdict)
    val diff = result.diff.joinToString("\n")
    assertTrue(diff, diff.contains("+  @Ltest/Marker;()"))
  }

  @Test
  fun theSameKotlinMetadataIsEquivalentAndAChangedDeclarationShowsAsADeclaration() {
    val same = compare(Spec(parameterName = "x"), Spec(parameterName = "x", lineBase = 40))
    val renamed = compare(Spec(parameterName = "x"), Spec(parameterName = "y"))

    assertEquals(Verdict.EQUIVALENT, same.verdict)
    assertEquals(Verdict.DIFFERENT, renamed.verdict)
    val diff = renamed.diff.joinToString("\n")
    assertTrue(
        diff,
        diff.contains("-  fun a(x: kotlin/Int): kotlin/Int") &&
            diff.contains("+  fun a(y: kotlin/Int): kotlin/Int"),
    )
  }

  @Test
  fun aChangedMethodParameterNameIsDifferent() {
    val result = compare(
        Spec(descriptor = "(I)I", methodParameter = "x"),
        Spec(descriptor = "(I)I", methodParameter = "y"),
    )

    assertEquals(Verdict.DIFFERENT, result.verdict)
    assertTrue(
        result.diff.joinToString("\n"),
        result.diff.any {
          it.startsWith("-") && it.contains("// parameter") && it.endsWith(" x")
        } &&
            result.diff.any {
              it.startsWith("+") && it.contains("// parameter") && it.endsWith(" y")
            },
    )
  }

  @Test
  fun aKotlinMetadataChangeTheDeclarationLinesDoNotPrintIsDifferent() {
    val result = compare(Spec(parameterName = "x"), Spec(parameterName = "x", dataClass = true))

    assertEquals(Verdict.DIFFERENT, result.verdict)
    assertTrue(
        result.diff.joinToString("\n"),
        result.diff.any { it.startsWith("-kotlin metadata: ") } &&
            result.diff.any { it.startsWith("+kotlin metadata: ") },
    )
  }

  @Test
  fun anUnusedStringInTheKotlinMetadataStringTableIsEquivalent() {
    val result =
        compare(Spec(parameterName = "x"), Spec(parameterName = "x", unusedMetadataString = true))

    assertEquals(Verdict.EQUIVALENT, result.verdict)
  }

  @Test
  fun undecodableKotlinMetadataIsComparedAsRawValues() {
    val same =
        compare(Spec(undecodableMetadata = "a"), Spec(undecodableMetadata = "a", lineBase = 40))
    val changed = compare(Spec(undecodableMetadata = "a"), Spec(undecodableMetadata = "b"))

    assertEquals(Verdict.EQUIVALENT, same.verdict)
    assertEquals(Verdict.DIFFERENT, changed.verdict)
    val diff = changed.diff.joinToString("\n")
    assertTrue(diff, diff.contains("-kotlin metadata (cannot decode"))
  }

  @Test
  fun aMissingClassIsDifferent() {
    val left = jar("left", Spec())
    val right = File(dir, "empty.jar")
    ZipOutputStream(right.outputStream()).use { it.putNextEntry(ZipEntry("META-INF/")) }

    val result = JarDiffer(left.toPath(), right.toPath()).setEquivalenceMode(true).compare()

    assertEquals(Verdict.DIFFERENT, result.verdict)
    val diff = result.diff.joinToString("\n")
    assertTrue(diff, diff.contains("-test/A.class:"))
  }

  @Test
  fun theCommandLineExitsWithTheWorstVerdict() {
    val identical = jar("identical", Spec())
    val left = jar("left", Spec(methods = listOf("a", "b")))
    val reordered = jar("reordered", Spec(methods = listOf("b", "a")))
    val changed = jar("changed", Spec(returned = 2))
    val pairs = File(dir, "pairs.txt")
    pairs.writeText("same $identical $identical\nreordered $left $reordered\n")

    assertEquals(0, run(identical.path, identical.path))
    assertEquals(1, run(left.path, reordered.path))
    assertEquals(2, run(left.path, changed.path))
    assertEquals(2, run("--exact", left.path, reordered.path))
    assertEquals(1, run("--pairs", pairs.path))
    assertEquals(3, run(left.path))
  }

  @Test
  fun theCommandLineReportsEveryPairAndFailsOnOneItCannotCompare() {
    val identical = jar("identical", Spec())
    val empty = File(dir, "empty.txt").apply { writeText("") }
    val pairs = File(dir, "pairs.txt")
    pairs.writeText("missing ${File(dir, "absent.jar")} $identical\nsame $identical $identical\n")
    val out = ByteArrayOutputStream()

    val status =
        JarDifferMain.run(
            arrayOf("--pairs", pairs.path),
            PrintStream(out),
            PrintStream(ByteArrayOutputStream()),
        )

    assertEquals(3, status)
    assertTrue(
        out.toString(),
        out.toString().contains("missing\tERROR") && out.toString().contains("same\tIDENTICAL"),
    )
    assertEquals(3, run("--pairs", empty.path))
  }

  private fun run(vararg args: String): Int {
    val sink = PrintStream(ByteArrayOutputStream())
    return JarDifferMain.run(arrayOf(*args), sink, sink)
  }
}

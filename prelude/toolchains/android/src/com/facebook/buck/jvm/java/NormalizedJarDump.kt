/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.java

import java.io.PrintWriter
import java.io.StringWriter
import java.nio.file.Path
import java.security.MessageDigest
import java.util.jar.JarFile
import org.objectweb.asm.ClassReader
import org.objectweb.asm.tree.ClassNode
import org.objectweb.asm.util.Textifier
import org.objectweb.asm.util.TraceClassVisitor

/**
 * A text dump of a jar in which two jars that no consumer can tell apart read the same.
 *
 * Entries are sorted by name, and so are the fields, methods and inner-class entries of each class.
 * Debug attributes (`LineNumberTable`, `LocalVariableTable`, `LocalVariableTypeTable`,
 * `SourceFile`, `SourceDebugExtension`) and stack map frames are left out, and constants are
 * printed resolved, so constant-pool order does not show. Kotlin metadata is printed declaration by
 * declaration (see [KotlinMetadataDeclarations]). Everything else that a class file carries is
 * printed, except that attributes ASM does not know (javac and kotlinc emit none) are compared by
 * name only, and directory entries and zip metadata such as timestamps are ignored.
 */
object NormalizedJarDump {

  @JvmStatic
  fun dump(jar: Path): List<String> {
    val lines = ArrayList<String>()
    JarFile(jar.toFile()).use { file ->
      val entries = file.entries().asSequence().filterNot { it.isDirectory }.sortedBy { it.name }
      for (entry in entries.toList()) {
        val bytes = file.getInputStream(entry).use { it.readBytes() }
        lines += "${entry.name}:"
        lines +=
            if (entry.name.endsWith(".class")) dumpClass(bytes)
            else listOf("sha256 " + sha256(bytes))
        lines += ""
      }
    }
    return lines
  }

  private fun dumpClass(bytes: ByteArray): List<String> {
    val node = ClassNode()
    ClassReader(bytes).accept(node, ClassReader.SKIP_DEBUG or ClassReader.SKIP_FRAMES)
    // SKIP_DEBUG also drops MethodParameters, which reflection and javac read.
    val parameters = ClassNode()
    ClassReader(bytes).accept(parameters, ClassReader.SKIP_CODE)
    val parametersByMethod = parameters.methods.associate { it.name + it.desc to it.parameters }
    for (method in node.methods) {
      method.parameters = parametersByMethod[method.name + method.desc]
    }
    val metadata = node.visibleAnnotations?.firstOrNull { it.desc == KOTLIN_METADATA }
    if (metadata != null) {
      node.visibleAnnotations.remove(metadata)
    }
    val fields = node.fields.sortedWith(compareBy({ it.name }, { it.desc }))
    val methods = node.methods.sortedWith(compareBy({ it.name }, { it.desc }))
    node.fields = ArrayList()
    node.methods = ArrayList()
    node.innerClasses.sortBy { it.name }

    val lines = ArrayList<String>()
    lines += text { node.accept(TraceClassVisitor(null, Textifier(), it)) }
    if (metadata != null) {
      lines += KotlinMetadataDeclarations.render(metadata)
    }
    for (field in fields) {
      lines += member { field.accept(it) }
    }
    for (method in methods) {
      lines += member { method.accept(it) }
    }
    return lines
  }

  private fun member(accept: (TraceClassVisitor) -> Unit): List<String> {
    val printer = Textifier()
    accept(TraceClassVisitor(null, printer, null))
    return text { printer.print(it) }
  }

  private fun text(print: (PrintWriter) -> Unit): List<String> {
    val out = StringWriter()
    PrintWriter(out).use(print)
    return out.toString().lines().dropLastWhile { it.isEmpty() }
  }

  internal fun sha256(bytes: ByteArray): String =
      MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }

  private const val KOTLIN_METADATA = "Lkotlin/Metadata;"
}

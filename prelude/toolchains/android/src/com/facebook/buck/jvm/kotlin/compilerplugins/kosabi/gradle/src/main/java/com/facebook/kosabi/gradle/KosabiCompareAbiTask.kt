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

import java.io.ByteArrayOutputStream
import java.io.File
import java.io.IOException
import java.io.UncheckedIOException
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.util.Collections
import java.util.zip.ZipEntry
import java.util.zip.ZipFile
import java.util.zip.ZipOutputStream
import javax.inject.Inject
import org.gradle.api.DefaultTask
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.tasks.Classpath
import org.gradle.api.tasks.InputDirectory
import org.gradle.api.tasks.InputFile
import org.gradle.api.tasks.Optional
import org.gradle.api.tasks.OutputFile
import org.gradle.api.tasks.PathSensitive
import org.gradle.api.tasks.PathSensitivity
import org.gradle.api.tasks.TaskAction
import org.gradle.process.ExecOperations
import org.gradle.process.ExecResult

/** Kosabi phase D: CompareABI verdict for this module (report only, never fails the build). */
abstract class KosabiCompareAbiTask : DefaultTask() {
  @get:Classpath abstract val sourceOnlyAbi: RegularFileProperty

  @get:Classpath abstract val classJar: RegularFileProperty

  @get:InputFile
  @get:PathSensitive(PathSensitivity.NONE)
  abstract val compareAbiJar: RegularFileProperty

  /** jvm-abi-gen's class ABI of the Kotlin classes (kosabi.classAbi); unset: the class jar. */
  @get:Optional
  @get:InputDirectory
  @get:PathSensitive(PathSensitivity.RELATIVE)
  abstract val classAbiDir: DirectoryProperty

  /** The Java classes of a mixed module, which jvm-abi-gen does not see; compared whole. */
  @get:Optional
  @get:InputDirectory
  @get:PathSensitive(PathSensitivity.RELATIVE)
  abstract val javaClassesDir: DirectoryProperty

  @get:OutputFile abstract val report: RegularFileProperty

  @Inject protected abstract fun getExec(): ExecOperations

  @TaskAction
  fun run() {
    // Compare only what is ABI: class files and Kotlin module metadata. Gradle's jar also holds
    // directory entries, a manifest and resources, which a Kosabi ABI jar never contains.
    // Local and anonymous classes of non-inline bodies are not ABI (see NonAbiLocalClasses): the
    // class jar has them, a source-only ABI does not need them. Dropped from both sides.
    val tmp = temporaryDir
    val nonAbi = NonAbiLocalClasses.of(classes(classJar.get().asFile))
    val javaClasses = HashSet<String>()
    val javaDir = javaClassesDir.asFile.orNull
    if (javaDir != null && javaDir.isDirectory) {
      try {
        Files.walk(javaDir.toPath()).use { s ->
          s.filter { f -> f.toString().endsWith(".class") }
              .forEach { f ->
                val r = javaDir.toPath().relativize(f).toString().replace(File.separatorChar, '/')
                javaClasses.add(r.substring(0, r.length - ".class".length))
              }
        }
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
    }
    val abi = filter(
        sourceOnlyAbi.get().asFile,
        File(tmp, "source-only-abi.jar"),
        nonAbi,
        javaClasses,
    )
    val control =
        if (classAbiDir.isPresent) {
          classAbiJar(
              classAbiDir.get().asFile,
              javaClassesDir.asFile.orNull,
              classJar.get().asFile,
              File(tmp, "jvm-abi-gen.jar"),
          )
        } else {
          classJar.get().asFile
        }
    val cls = filter(control, File(tmp, "class-abi.jar"), nonAbi, javaClasses)
    val out = ByteArrayOutputStream()
    val r: ExecResult =
        getExec().javaexec { s ->
          s.classpath(compareAbiJar)
          s.mainClass.set("com.facebook.kotlin.compilerplugins.testkit.compareAbi.CompareAbiMain")
          s.args(abi.absolutePath, cls.absolutePath)
          s.standardOutput = out
          s.errorOutput = out
          s.isIgnoreExitValue = true
        }
    val verdict =
        when (r.exitValue) {
          0 -> "MATCH"
          1 -> "MISMATCH"
          else -> "TOOLING_ERROR"
        }
    try {
      Files.writeString(
          report.get().asFile.toPath(),
          "verdict=$verdict\nexit=${r.exitValue}\n" + out.toString(StandardCharsets.UTF_8),
      )
    } catch (e: IOException) {
      throw UncheckedIOException(e)
    }
  }

  companion object {
    /**
     * jvm-abi-gen's output plus the module's Java classes and the class jar's Kotlin module files:
     * the class ABI Buck compares a source-only ABI with.
     */
    private fun classAbiJar(abiDir: File, javaDir: File?, classJar: File, out: File): File {
      // Only the module's own classes: jvm-abi-gen can also write classes it did not compile
      // (seen with sibling ABIs from stand-in builds on the classpath).
      val own = HashSet<String>()
      try {
        ZipFile(classJar).use { z ->
          for (e in Collections.list(z.entries())) own.add(e.name)
        }
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
      try {
        ZipOutputStream(Files.newOutputStream(out.toPath())).use { zos ->
          val seen = HashSet<String>()
          for (root in listOf(abiDir, javaDir)) {
            if (root == null || !root.isDirectory) continue
            Files.walk(root.toPath()).use { s ->
              for (f in s.filter { Files.isRegularFile(it) }.sorted().toList()) {
                val name = root.toPath().relativize(f).toString().replace(File.separatorChar, '/')
                if (name.endsWith(".class") && !own.contains(name)) continue
                if (!seen.add(name)) continue
                zos.putNextEntry(ZipEntry(name))
                zos.write(Files.readAllBytes(f))
                zos.closeEntry()
              }
            }
          }
          ZipFile(classJar).use { z ->
            for (e in Collections.list(z.entries())) {
              val n = e.name
              if (n.startsWith("META-INF/") && n.endsWith(".kotlin_module") && seen.add(n)) {
                zos.putNextEntry(ZipEntry(n))
                z.getInputStream(e).transferTo(zos)
                zos.closeEntry()
              }
            }
          }
        }
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
      return out
    }

    private fun classes(jar: File): Map<String, ByteArray> {
      val out = HashMap<String, ByteArray>()
      try {
        ZipFile(jar).use { z ->
          for (e in Collections.list(z.entries())) {
            if (e.name.endsWith(".class")) {
              out[e.name.substring(0, e.name.length - ".class".length)] =
                  z.getInputStream(e).readAllBytes()
            }
          }
        }
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
      return out
    }

    /**
     * As above; the classes in [javaNames] (the module's Java classes) as [JavaAbiView] sees them.
     */
    private fun filter(input: File, out: File, drop: Set<String>, javaNames: Set<String>): File {
      try {
        ZipFile(input).use { z ->
          ZipOutputStream(Files.newOutputStream(out.toPath())).use { zos ->
            val entries = Collections.list(z.entries())
            entries.sortWith { a, b -> a.name.compareTo(b.name) }
            for (e in entries) {
              val n = e.name
              if (
                  e.isDirectory ||
                      !(n.endsWith(".class") ||
                          (n.startsWith("META-INF/") && n.endsWith(".kotlin_module")))
              ) {
                continue
              }
              if (
                  n.endsWith(".class") && drop.contains(n.substring(0, n.length - ".class".length))
              ) {
                continue
              }
              zos.putNextEntry(ZipEntry(n))
              if (
                  n.endsWith(".class") &&
                      javaNames.contains(n.substring(0, n.length - ".class".length))
              ) {
                zos.write(JavaAbiView.of(z.getInputStream(e).readAllBytes()))
              } else {
                z.getInputStream(e).transferTo(zos)
              }
              zos.closeEntry()
            }
          }
        }
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
      return out
    }
  }
}

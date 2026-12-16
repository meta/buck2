/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.kotlin.ksp.runner

import com.google.devtools.ksp.processing.Dependencies
import com.google.devtools.ksp.processing.Resolver
import com.google.devtools.ksp.processing.SymbolProcessor
import com.google.devtools.ksp.processing.SymbolProcessorEnvironment
import com.google.devtools.ksp.processing.SymbolProcessorProvider
import com.google.devtools.ksp.symbol.KSAnnotated
import java.io.File
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.util.zip.ZipEntry
import java.util.zip.ZipFile
import java.util.zip.ZipOutputStream
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class Ksp2RunnerTest {

  @get:Rule val tempFolder = TemporaryFolder()

  @Test
  fun splitsAtFirstEquals() {
    assertEquals("key" to "value", Ksp2Runner.parseApOption("key=value"))
    assertEquals("key" to "a=b=c", Ksp2Runner.parseApOption("key=a=b=c"))
    assertEquals("key" to "", Ksp2Runner.parseApOption("key="))
  }

  @Test
  fun rejectsOptionWithoutKey() {
    assertThrows(IllegalArgumentException::class.java) { Ksp2Runner.parseApOption("novalue") }
    assertThrows(IllegalArgumentException::class.java) { Ksp2Runner.parseApOption("=value") }
  }

  @Test
  fun parsesValueOptionsAndBooleanFlags() {
    val parsed =
        Ksp2Runner.parseArgs(
            arrayOf(
                "--module_name",
                "com.example.mod",
                "--is_source_only_abi",
                "--language_version",
                "2.4",
                "--no_jdk",
                "--executes_remotely",
            ),
        )
    assertEquals("com.example.mod", parsed.require("module_name"))
    assertEquals("2.4", parsed.require("language_version"))
    assertTrue(parsed.hasFlag("is_source_only_abi"))
    assertTrue(parsed.hasFlag("no_jdk"))
    assertTrue(parsed.hasFlag("executes_remotely"))
  }

  @Test
  fun filtersKosabiAndroidStubFiles() {
    assertTrue(Ksp2Runner.isIgnoredKosabiStub("a/b/kosabi_stub.android.Foo.kt"))
    assertTrue(Ksp2Runner.isIgnoredKosabiStub("kosabi_stub.android.Bar.kt"))
    assertFalse(Ksp2Runner.isIgnoredKosabiStub("a/b/Normal.kt"))
    assertFalse(Ksp2Runner.isIgnoredKosabiStub("a/b/kosabi_stub.android.Foo.java"))
  }

  @Test
  fun doesNotLoadKotlincCompiler() {
    assertThrows(ClassNotFoundException::class.java) {
      Ksp2Runner::class.java.classLoader.loadClass("org.jetbrains.kotlin.cli.jvm.K2JVMCompiler")
    }
  }

  @Test
  fun executesRealKsp2ProcessorWithSourceOnlyAbiOptionsAndDepFile() {
    val root = tempFolder.newFolder("run")
    val srcFile =
        File(root, "Sample.kt").apply {
          writeText("package com.example\nclass Sample\n")
        }
    val stubFile =
        File(root, "kosabi_stub.android.Ignored.kt").apply {
          writeText("package com.example\nclass IgnoredStub\n")
        }
    val processorJar = buildTestProcessorJar(File(root, "processor.jar"), withShortcut = false)
    val sourcesFile =
        File(root, "sources.txt").apply {
          writeText("${srcFile.absolutePath}\n${stubFile.absolutePath}\n")
        }
    val classpathFile = File(root, "classpath.txt").apply { writeText("") }
    val processorClasspathFile =
        File(root, "proc_cp.txt").apply {
          writeText("${processorJar.absolutePath}\n")
        }
    val processorNamesFile =
        File(root, "proc_names.txt").apply {
          writeText("KSP:com.facebook.metagen.processor.kspmetagen.MetagenKspProcessorProvider\n")
        }
    val apOptionsFile =
        File(root, "ap_options.txt").apply {
          writeText("custom.opt=from_ap\nkeep.opt=keep_val\n")
        }
    val kspOptionsFile =
        File(root, "ksp_options.txt").apply {
          writeText("custom.opt=from_ksp\n")
        }
    val generatedZip = File(root, "out/generated.src.zip")
    val classesOut = File(root, "out/classes_and_resources")
    val kspDepFile = File(root, "out/ksp_dep_file.txt")
    val workDir = File(root, "work").apply { mkdirs() }

    val rc =
        Ksp2Runner.execute(
            arrayOf(
                "--module_name",
                "com.example.test",
                "--jvm_target",
                "1.8",
                "--language_version",
                "2.4",
                "--sources",
                sourcesFile.absolutePath,
                "--classpath",
                classpathFile.absolutePath,
                "--processor_classpath",
                processorClasspathFile.absolutePath,
                "--processor_names",
                processorNamesFile.absolutePath,
                "--ap_options",
                apOptionsFile.absolutePath,
                "--ksp_options",
                kspOptionsFile.absolutePath,
                "--is_source_only_abi",
                "--ksp_dep_file",
                kspDepFile.absolutePath,
                "--generated_sources_zip",
                generatedZip.absolutePath,
                "--classes_and_resources_output",
                classesOut.absolutePath,
            ),
            workDir,
        )

    assertEquals(0, rc)
    assertTrue("generated.src.zip should exist", generatedZip.isFile)
    assertTrue("ksp_dep_file should exist", kspDepFile.isFile)

    val zipEntries = readZipEntries(generatedZip)
    assertTrue("should contain Generated.kt", "com/example/Generated.kt" in zipEntries)
    assertTrue("should contain GeneratedJava.java", "com/example/GeneratedJava.java" in zipEntries)
    assertFalse(
        "Dummy.java placeholder must be stripped",
        "com/facebook/Dummy.java" in zipEntries,
    )
    val generatedKt = zipEntries.getValue("com/example/Generated.kt")
    assertTrue("should see generating_abi=true: $generatedKt", "generating_abi=true" in generatedKt)
    assertTrue(
        "ksp_options must override ap_options: $generatedKt",
        "custom.opt=from_ksp" in generatedKt,
    )
    assertTrue("should preserve ap_options: $generatedKt", "keep.opt=keep_val" in generatedKt)
    assertTrue("should see Sample.kt: $generatedKt", "files=Sample.kt" in generatedKt)
    assertFalse(
        "should ignore kosabi_stub.android.*.kt: $generatedKt",
        "IgnoredStub" in generatedKt,
    )

    val resourceFile = File(classesOut, "META-INF/example.ultm")
    assertTrue("resource output should exist", resourceFile.isFile)
    assertEquals("ultm-payload", resourceFile.readText(StandardCharsets.UTF_8))
  }

  @Test
  fun fullModeWritesGeneratedSourcesDirMatchingZip() {
    val root = tempFolder.newFolder("full")
    val srcFile =
        File(root, "Sample.kt").apply {
          writeText("package com.example\nclass Sample\n")
        }
    val processorJar = buildTestProcessorJar(File(root, "processor.jar"), withShortcut = false)
    fun listFile(name: String, vararg lines: String): File =
        File(root, name).apply { writeText(lines.joinToString("") { "$it\n" }) }
    val generatedZip = File(root, "out/generated.src.zip")
    val generatedDir = File(root, "out/generated_sources")
    val workDir = File(root, "work").apply { mkdirs() }

    val rc =
        Ksp2Runner.execute(
            arrayOf(
                "--module_name",
                "com.example.test",
                "--language_version",
                "2.4",
                "--sources",
                listFile("sources.txt", srcFile.absolutePath).absolutePath,
                "--classpath",
                listFile("classpath.txt").absolutePath,
                "--processor_classpath",
                listFile("proc_cp.txt", processorJar.absolutePath).absolutePath,
                "--processor_names",
                listFile(
                    "proc_names.txt",
                    "KSP:com.facebook.metagen.processor.kspmetagen.MetagenKspProcessorProvider",
                )
                    .absolutePath,
                "--ap_options",
                listFile("ap_options.txt", "keep.opt=keep_val").absolutePath,
                "--generated_sources_zip",
                generatedZip.absolutePath,
                "--generated_sources_dir",
                generatedDir.absolutePath,
                "--classes_and_resources_output",
                File(root, "out/classes_and_resources").absolutePath,
                "--no_jdk",
            ),
            workDir,
        )

    assertEquals(0, rc)
    val dirEntries =
        generatedDir
            .walkTopDown()
            .filter { it.isFile }
            .associate {
              it.relativeTo(generatedDir).invariantSeparatorsPath to
                  it.readText(StandardCharsets.UTF_8)
            }
    assertEquals(readZipEntries(generatedZip), dirEntries)
    assertEquals(
        setOf("com/example/Generated.kt", "com/example/GeneratedJava.java"),
        dirEntries.keys,
    )
    val generatedKt = dirEntries.getValue("com/example/Generated.kt")
    assertTrue(
        "full mode must not set generating_abi: $generatedKt",
        "generating_abi=null" in generatedKt,
    )
    assertTrue("should preserve ap_options: $generatedKt", "keep.opt=keep_val" in generatedKt)
  }

  @Test
  fun skipsKsp2WhenInertShortcutAnswersOnRemoteExecution() {
    val root = tempFolder.newFolder("shortcut")
    val srcFile = File(root, "Empty.kt").apply { writeText("package com.example\n") }
    val processorJar =
        buildTestProcessorJar(File(root, "shortcut-processor.jar"), withShortcut = true)
    val sourcesFile = File(root, "sources.txt").apply { writeText("${srcFile.absolutePath}\n") }
    val classpathFile = File(root, "classpath.txt").apply { writeText("") }
    val processorClasspathFile =
        File(root, "proc_cp.txt").apply {
          writeText("${processorJar.absolutePath}\n")
        }
    val generatedZip = File(root, "out/generated.src.zip")
    val classesOut = File(root, "out/classes_and_resources")
    val kspDepFile = File(root, "out/ksp_dep_file.txt")
    val workDir = File(root, "work").apply { mkdirs() }

    val rc =
        Ksp2Runner.execute(
            arrayOf(
                "--module_name",
                "com.example.shortcut",
                "--language_version",
                "2.4",
                "--sources",
                sourcesFile.absolutePath,
                "--classpath",
                classpathFile.absolutePath,
                "--processor_classpath",
                processorClasspathFile.absolutePath,
                "--ksp_dep_file",
                kspDepFile.absolutePath,
                "--executes_remotely",
                "--generated_sources_zip",
                generatedZip.absolutePath,
                "--classes_and_resources_output",
                classesOut.absolutePath,
            ),
            workDir,
        )

    assertEquals(0, rc)
    val zipEntries = readZipEntries(generatedZip)
    assertEquals(
        mapOf("com/example/ShortcutGen.kt" to "package com.example\nclass ShortcutGen\n"),
        zipEntries,
    )
    assertEquals(
        "shortcut-res",
        File(classesOut, "META-INF/shortcut.ultm").readText(StandardCharsets.UTF_8),
    )
    assertEquals(
        "jar:file:///fake.jar!/com/example/Used.class\n",
        kspDepFile.readText(StandardCharsets.UTF_8),
    )
  }

  @Test
  fun disablesIdeContextPropagationBeforeKsp2Execution() {
    // Class initialization of Ksp2Runner sets ide.propagate.context=false immediately.
    assertEquals("false", System.getProperty("ide.propagate.context"))

    val root = tempFolder.newFolder("ide_ctx")
    val srcFile = File(root, "Sample.kt").apply { writeText("package com.example\nclass Sample\n") }
    val processorJar = buildTestProcessorJar(File(root, "processor.jar"), withShortcut = false)
    val sourcesFile = File(root, "sources.txt").apply { writeText("${srcFile.absolutePath}\n") }
    val classpathFile = File(root, "classpath.txt").apply { writeText("") }
    val processorClasspathFile =
        File(root, "proc_cp.txt").apply { writeText("${processorJar.absolutePath}\n") }
    val generatedZip = File(root, "out/generated.src.zip")
    val classesOut = File(root, "out/classes_and_resources")
    val workDir = File(root, "work").apply { mkdirs() }

    System.clearProperty("ide.propagate.context")
    try {
      val rc =
          Ksp2Runner.execute(
              arrayOf(
                  "--module_name",
                  "com.example.idectx",
                  "--language_version",
                  "2.4",
                  "--sources",
                  sourcesFile.absolutePath,
                  "--classpath",
                  classpathFile.absolutePath,
                  "--processor_classpath",
                  processorClasspathFile.absolutePath,
                  "--generated_sources_zip",
                  generatedZip.absolutePath,
                  "--classes_and_resources_output",
                  classesOut.absolutePath,
              ),
              workDir,
          )
      assertEquals(0, rc)
      assertEquals("false", System.getProperty("ide.propagate.context"))
      val generatedKt = readZipEntries(generatedZip).getValue("com/example/Generated.kt")
      assertTrue(
          "ide.propagate.context must be false during KSP2 execution: $generatedKt",
          "ide.propagate.context=false" in generatedKt,
      )
    } finally {
      System.setProperty("ide.propagate.context", "false")
    }
  }

  @Test
  fun forwardsKspOptionsSkipModeToInertShortcut() {
    val root = tempFolder.newFolder("shortcut_opt")
    val srcFile = File(root, "Empty.kt").apply { writeText("package com.example\n") }
    val processorJar =
        buildOptionGatedShortcutProcessorJar(File(root, "opt-shortcut-processor.jar"))
    val sourcesFile = File(root, "sources.txt").apply { writeText("${srcFile.absolutePath}\n") }
    val classpathFile = File(root, "classpath.txt").apply { writeText("") }
    val processorClasspathFile =
        File(root, "proc_cp.txt").apply { writeText("${processorJar.absolutePath}\n") }
    val kspOptionsFile =
        File(root, "ksp_options.txt").apply { writeText("com.facebook.metagen.native=skip\n") }
    val generatedZip = File(root, "out/generated.src.zip")
    val classesOut = File(root, "out/classes_and_resources")
    val kspDepFile = File(root, "out/ksp_dep_file.txt")
    val workDir = File(root, "work").apply { mkdirs() }

    val rc =
        Ksp2Runner.execute(
            arrayOf(
                "--module_name",
                "com.example.metagen.skip",
                "--language_version",
                "2.4",
                "--sources",
                sourcesFile.absolutePath,
                "--classpath",
                classpathFile.absolutePath,
                "--processor_classpath",
                processorClasspathFile.absolutePath,
                "--ksp_options",
                kspOptionsFile.absolutePath,
                "--is_source_only_abi",
                "--ksp_dep_file",
                kspDepFile.absolutePath,
                "--executes_remotely",
                "--generated_sources_zip",
                generatedZip.absolutePath,
                "--classes_and_resources_output",
                classesOut.absolutePath,
            ),
            workDir,
        )

    assertEquals(0, rc)
    val zipEntries = readZipEntries(generatedZip)
    assertEquals(
        mapOf("com/example/SkipOptGen.kt" to "package com.example\nclass SkipOptGen\n"),
        zipEntries,
    )
  }

  @Test
  fun failsWhenRequestedProcessorsYieldNoProviders() {
    val root = tempFolder.newFolder("missing_providers")
    val srcFile = File(root, "Sample.kt").apply { writeText("package com.example\nclass Sample\n") }
    val emptyJar = File(root, "empty-processor.jar")
    ZipOutputStream(Files.newOutputStream(emptyJar.toPath())).use {}
    val sourcesFile = File(root, "sources.txt").apply { writeText("${srcFile.absolutePath}\n") }
    val classpathFile = File(root, "classpath.txt").apply { writeText("") }
    val processorClasspathFile =
        File(root, "proc_cp.txt").apply { writeText("${emptyJar.absolutePath}\n") }
    val processorNamesFile =
        File(root, "proc_names.txt").apply {
          writeText("KSP:com.example.MissingProcessorProvider\n")
        }
    val emptyNamesFile = File(root, "empty_names.txt").apply { writeText("") }

    for ((label, namesFile) in
        listOf("with_names" to processorNamesFile, "classpath_only" to emptyNamesFile)) {
      val generatedZip = File(root, "out_$label/generated.src.zip")
      val generatedDir = File(root, "out_$label/generated_sources")
      val classesOut = File(root, "out_$label/classes_and_resources")
      val workDir = File(root, "work_$label").apply { mkdirs() }

      val rc =
          Ksp2Runner.execute(
              arrayOf(
                  "--module_name",
                  "com.example.missing.$label",
                  "--language_version",
                  "2.4",
                  "--sources",
                  sourcesFile.absolutePath,
                  "--classpath",
                  classpathFile.absolutePath,
                  "--processor_classpath",
                  processorClasspathFile.absolutePath,
                  "--processor_names",
                  namesFile.absolutePath,
                  "--generated_sources_zip",
                  generatedZip.absolutePath,
                  "--generated_sources_dir",
                  generatedDir.absolutePath,
                  "--classes_and_resources_output",
                  classesOut.absolutePath,
                  "--no_jdk",
              ),
              workDir,
          )

      assertEquals("$label should exit non-zero when 0 providers are discovered", 1, rc)
      assertFalse("$label must not write empty generated.src.zip", generatedZip.exists())
      assertFalse("$label must not write empty generated_sources dir", generatedDir.exists())
    }
  }

  private fun buildOptionGatedShortcutProcessorJar(dest: File): File {
    val providerClass = FailingIfInvokedProvider::class.java
    val classesToInclude =
        listOf(FailingIfInvokedProvider::class.java, OptionGatedSkipShortcut::class.java)

    ZipOutputStream(Files.newOutputStream(dest.toPath())).use { zos ->
      zos.putNextEntry(ZipEntry("META-INF/services/${SymbolProcessorProvider::class.java.name}"))
      zos.write("${providerClass.name}\n".toByteArray(StandardCharsets.UTF_8))
      zos.closeEntry()

      zos.putNextEntry(ZipEntry("META-INF/kotlincd/ksp-inert-shortcut"))
      zos.write(
          "provider=${providerClass.name}\nshortcut=${OptionGatedSkipShortcut::class.java.name}\nmode=skip\n"
              .toByteArray(StandardCharsets.UTF_8),
      )
      zos.closeEntry()

      for (clazz in classesToInclude) {
        val resourcePath = clazz.name.replace('.', '/') + ".class"
        val bytes =
            requireNotNull(clazz.classLoader.getResourceAsStream(resourcePath)) {
                  "missing class bytes for $resourcePath"
                }
                .use { it.readBytes() }
        zos.putNextEntry(ZipEntry(resourcePath))
        zos.write(bytes)
        zos.closeEntry()
      }
    }
    return dest
  }

  private fun buildTestProcessorJar(dest: File, withShortcut: Boolean): File {
    val providerClass =
        if (withShortcut) FailingIfInvokedProvider::class.java
        else SampleKspProcessorProvider::class.java
    val classesToInclude =
        if (withShortcut) {
          listOf(FailingIfInvokedProvider::class.java, SampleInertShortcut::class.java)
        } else {
          listOf(SampleKspProcessorProvider::class.java, SampleKspProcessor::class.java)
        }

    ZipOutputStream(Files.newOutputStream(dest.toPath())).use { zos ->
      zos.putNextEntry(ZipEntry("META-INF/services/${SymbolProcessorProvider::class.java.name}"))
      zos.write("${providerClass.name}\n".toByteArray(StandardCharsets.UTF_8))
      zos.closeEntry()

      if (withShortcut) {
        zos.putNextEntry(ZipEntry("META-INF/kotlincd/ksp-inert-shortcut"))
        zos.write(
            "provider=${providerClass.name}\nshortcut=${SampleInertShortcut::class.java.name}\nmode=skip\n"
                .toByteArray(StandardCharsets.UTF_8),
        )
        zos.closeEntry()
      }

      for (clazz in classesToInclude) {
        val resourcePath = clazz.name.replace('.', '/') + ".class"
        val bytes =
            requireNotNull(clazz.classLoader.getResourceAsStream(resourcePath)) {
                  "missing class bytes for $resourcePath"
                }
                .use { it.readBytes() }
        zos.putNextEntry(ZipEntry(resourcePath))
        zos.write(bytes)
        zos.closeEntry()
      }
    }
    return dest
  }

  private fun readZipEntries(zipFile: File): Map<String, String> =
      ZipFile(zipFile).use { zip ->
        zip.entries().asSequence().associate { entry ->
          entry.name to zip.getInputStream(entry).readBytes().toString(StandardCharsets.UTF_8)
        }
      }
}

class SampleKspProcessorProvider : SymbolProcessorProvider {
  override fun create(environment: SymbolProcessorEnvironment): SymbolProcessor =
      SampleKspProcessor(environment)
}

class SampleKspProcessor(private val environment: SymbolProcessorEnvironment) : SymbolProcessor {
  private var invoked = false

  override fun process(resolver: Resolver): List<KSAnnotated> {
    if (invoked) return emptyList()
    invoked = true
    val files = resolver.getAllFiles().map { it.fileName }.sorted().joinToString(",")
    val opts = environment.options
    environment.codeGenerator
        .createNewFile(Dependencies(false), "com.example", "Generated", "kt")
        .use { out ->
          out.write(
              """
              package com.example
              // generating_abi=${opts["com.facebook.buck.kotlin.generating_abi"]}
              // custom.opt=${opts["custom.opt"]}
              // keep.opt=${opts["keep.opt"]}
              // ide.propagate.context=${System.getProperty("ide.propagate.context")}
              // files=$files
              class Generated
              """
                  .trimIndent()
                  .toByteArray(StandardCharsets.UTF_8),
          )
        }
    environment.codeGenerator
        .createNewFile(Dependencies(false), "com.example", "GeneratedJava", "java")
        .use { out ->
          out.write(
              "package com.example;\npublic class GeneratedJava {}\n"
                  .toByteArray(StandardCharsets.UTF_8),
          )
        }
    environment.codeGenerator
        .createNewFile(Dependencies(false), "com.facebook", "Dummy", "java")
        .use { out ->
          out.write("package com.facebook;\nclass Dummy {}\n".toByteArray(StandardCharsets.UTF_8))
        }
    environment.codeGenerator
        .createNewFileByPath(Dependencies(false), "META-INF/example", "ultm")
        .use { out ->
          out.write("ultm-payload".toByteArray(StandardCharsets.UTF_8))
        }
    return emptyList()
  }
}

class FailingIfInvokedProvider : SymbolProcessorProvider {
  override fun create(environment: SymbolProcessorEnvironment): SymbolProcessor {
    error("KSP2 should have been skipped by KspInertShortcut")
  }
}

object SampleInertShortcut {
  @JvmStatic
  fun inertOutputs(sources: List<String>, options: Map<String, String>): Map<String, Any> = mapOf(
      "outputs" to
          mapOf(
              "ksp-kotlin-sources:com/example/ShortcutGen.kt" to
                  "package com.example\nclass ShortcutGen\n".toByteArray(StandardCharsets.UTF_8),
              "META-INF/shortcut.ultm" to "shortcut-res".toByteArray(StandardCharsets.UTF_8),
          ),
      "depFile" to "jar:file:///fake.jar!/com/example/Used.class\n",
  )
}

object OptionGatedSkipShortcut {
  @JvmStatic
  fun inertOutputs(sources: List<String>, options: Map<String, String>): Map<String, Any> {
    if (options["com.facebook.metagen.native"] != "skip") {
      return mapOf("declined" to "option not set to skip")
    }
    return mapOf(
        "outputs" to
            mapOf(
                "ksp-kotlin-sources:com/example/SkipOptGen.kt" to
                    "package com.example\nclass SkipOptGen\n".toByteArray(StandardCharsets.UTF_8),
            ),
    )
  }
}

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
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.zip.ZipEntry
import java.util.zip.ZipFile
import java.util.zip.ZipOutputStream
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class SplitKsp2AbiRunnerTest {
  @get:Rule val temp = TemporaryFolder()

  @Test
  fun consumesStubgenClassesAndKeepsExemptSourcesWithDeterministicOutputs() {
    val first = Fixture(temp.newFolder("first run"))
    val second = Fixture(temp.newFolder("second run"), reversed = true)
    for (fixture in listOf(first, second)) {
      assertEquals(0, execute(fixture.args(fixture.stubgen()), fixture.work))
      assertTrue(fixture.report.isFile)
      assertEquals(
          "jar:file:///fixture.jar!/fixture/Uses.class\njar:file:///fixture.jar!/fixture/Exempt.class\n",
          fixture.report.readText(),
      )
      assertEquals("abi=true", File(fixture.classes, "META-INF/split.txt").readText())
      ZipFile(fixture.zip).use { zip ->
        assertEquals(
            listOf("fixture/A.kt", "fixture/Z.java"),
            zip.entries().toList().map { it.name },
        )
        assertEquals(
            "// stub=true; exemptStub=false; sources=Uses.kt,Exempt.kt\n",
            zip.getInputStream(zip.getEntry("fixture/A.kt")).bufferedReader().use { it.readText() },
        )
      }
      assertFalse(
          File(fixture.classes, "com/facebook/buck/jvm/kotlin/ksp/runner/SplitAbiStubFixture.class")
              .exists(),
      )
    }
    assertArrayEquals(first.zip.readBytes(), second.zip.readBytes())
    assertArrayEquals(first.report.readBytes(), second.report.readBytes())
    assertEquals(outputTree(first.classes), outputTree(second.classes))
    first.assertStubgenArgfile()
    second.assertStubgenArgfile()
  }

  @Test
  fun shortcutMatchesLegacyZipResourcesAndClassUsage() {
    val legacy = Fixture(temp.newFolder("legacy"), shortcut = true)
    val split = Fixture(temp.newFolder("split"), shortcut = true)
    assertEquals(0, Ksp2Runner.execute(legacy.args(null), legacy.work))
    assertEquals(0, execute(split.args(split.stubgen()), split.work))
    assertArrayEquals(legacy.zip.readBytes(), split.zip.readBytes())
    assertArrayEquals(legacy.report.readBytes(), split.report.readBytes())
    val resource = "META-INF/shortcut.ultm"
    assertEquals("shortcut-res", File(split.classes, resource).readText())
    assertEquals("jar:file:///fake.jar!/com/example/Used.class\n", split.report.readText())
  }

  @Test
  fun rejectsWrongCompilerLanguageAndMissingInputsBeforeWritingOutputs() {
    val fixture = Fixture(temp.newFolder("bad inputs"), shortcut = true)
    val valid = fixture.args(fixture.stubgen())
    for ((name, value) in
        listOf(
            "--kotlinc_version" to "2.4.21",
            "--language_version" to "2.4",
            "--stubgen_executable" to File(fixture.work, "missing").path,
            "--sources" to File(fixture.work, "missing-sources").path,
        )) {
      val bad = valid.copyOf()
      bad[bad.indexOf(name) + 1] = value
      assertEquals(name, 1, execute(bad, fixture.work))
      assertFalse(fixture.zip.exists())
      assertFalse(fixture.classes.exists())
      assertFalse(fixture.report.exists())
    }
    assertEquals(1, execute(fixture.args(null), fixture.work))
    fixture.exempt.writeText("not a ZIP")
    assertEquals(1, execute(valid, fixture.work))
    assertFalse(fixture.zip.exists())
  }

  @Test
  fun refusesUndeclaredProvidersAndPropagatesStubgenFailure() {
    val mixed = Fixture(temp.newFolder("mixed providers"), shortcut = true, extraProvider = true)
    assertEquals(1, execute(mixed.args(mixed.stubgen()), mixed.work))
    assertFalse(mixed.zip.exists())
    assertFalse(mixed.classes.exists())

    val corrupt = Fixture(temp.newFolder("corrupt input"), shortcut = true)
    assertEquals(7, execute(corrupt.args(corrupt.stubgen(exitCode = 7)), corrupt.work))
    assertFalse(corrupt.zip.exists())
    assertFalse(corrupt.classes.exists())
  }

  @Test
  fun rejectsMixedLooseKotlinAndSourcesJarBeforeLaunchingStubgen() {
    val fixture = Fixture(temp.newFolder("legacy source jar"))
    fixture.useLegacySourcesJar()
    assertEquals(1, execute(fixture.args(fixture.stubgen(exitCode = 7)), fixture.work))
    assertFalse(File(fixture.work, "stubgen.args").exists())
    assertFalse(fixture.zip.exists())
  }

  @Test
  fun rejectsProcessorClasspathOptionOverridesBeforeLaunchingStubgen() {
    for (flag in listOf("--ap_options", "--ksp_options")) {
      val fixture = Fixture(temp.newFolder())
      val args = fixture.args(fixture.stubgen(exitCode = 7)) + fixture.option(flag, "cp=wrong.jar")
      assertEquals(flag, 1, execute(args, fixture.work))
      assertFalse(File(fixture.work, "stubgen.args").exists())
      assertFalse(fixture.zip.exists())
    }
  }

  @Test
  fun forkedRunnerExitsAndPrintsStackTraceOnProcessorLinkageError() {
    val fixture = Fixture(temp.newFolder("forked failure"))
    val jar = System.getenv("SPLIT_KSP2_ABI_RUNNER_JAR")
    assumeTrue(jar != null && File(jar).isFile)
    val log = File(fixture.root, "fork.log")
    val scratch = File(fixture.root, "fork tmp").apply { mkdir() }
    val java = File(System.getProperty("java.home"), "bin/java")
    val runner = ProcessBuilder(
        listOf(java.path, "-Djava.io.tmpdir=${scratch.path}", "-jar", checkNotNull(jar)) +
            fixture.args(fixture.stubgen()) +
            fixture.option("--ap_options", "fixture.fail=true"),
    )
        .redirectErrorStream(true)
        .redirectOutput(log)
        .start()
    try {
      assertTrue("runner hung: ${log.readText()}", runner.waitFor(20, TimeUnit.SECONDS))
      assertEquals(1, runner.exitValue())
      val output = log.readText()
      assertTrue(output, output.contains("java.lang.LinkageError: fixture linkage failure"))
      assertTrue(output, output.contains("at ${SplitProbeProcessor::class.java.name}.process("))
      assertTrue(scratch.listFiles().orEmpty().none { it.name.startsWith("split-ksp2-abi") })
    } finally {
      if (runner.isAlive) {
        runner.destroyForcibly()
        runner.waitFor(5, TimeUnit.SECONDS)
      }
    }
  }

  private fun outputTree(root: File): Map<String, List<Byte>> =
      root
          .walkTopDown()
          .filter { it.isFile }
          .associate {
            it.relativeTo(root).invariantSeparatorsPath to it.readBytes().toList()
          }

  private fun execute(args: Array<String>, work: File): Int = SplitKsp2AbiRunner.execute(args, work)

  private class Fixture(
      val root: File,
      reversed: Boolean = false,
      shortcut: Boolean = false,
      extraProvider: Boolean = false,
  ) {
    val zip = File(root, "out/generated.src.zip")
    val classes = File(root, "out/classes_and_resources")
    val report = File(root, "out/class-usage.txt")
    val work = File(root, "work dir").apply { mkdir() }
    private val provider =
        if (shortcut) FailingIfInvokedProvider::class.java else SplitProbeProvider::class.java
    val normal = File(root, "1 normal.src.zip")
    val exempt = File(root, "2 exempt.no_stubgen.src.zip")
    private val sourceList = listFile(
        "sources",
        if (reversed) listOf(exempt.path, normal.path) else listOf(normal.path, exempt.path),
    )
    private val cp = listFile("classpath", emptyList())
    private val names = listFile("processor-names", listOf("KSP:${provider.name}"))
    private val processorCp = listFile("processor-cp", listOf(File(root, "processors.jar").path))

    init {
      writeZip(
          normal,
          mapOf(
              "Uses.kt" to
                  "import com.facebook.buck.jvm.kotlin.ksp.runner.SplitAbiStubFixture\nclass Uses(val value: SplitAbiStubFixture)\n"
                      .toByteArray(),
          ),
      )
      writeZip(
          exempt,
          mapOf(
              "Exempt.kt" to
                  "import foreign.ExemptStub\nclass Exempt(val value: ExemptStub)\n".toByteArray(),
          ),
      )
      val implementations =
          if (shortcut) listOf(provider, SampleInertShortcut::class.java)
          else listOf(provider, SplitProbeProcessor::class.java)
      val types =
          if (extraProvider)
              implementations +
                  listOf(SplitProbeProvider::class.java, SplitProbeProcessor::class.java)
          else implementations
      val entries =
          types
              .associate { type ->
                val name = type.name.replace('.', '/') + ".class"
                name to
                    checkNotNull(type.classLoader.getResourceAsStream(name)).use { it.readBytes() }
              }
              .toMutableMap()
      val services =
          if (extraProvider) "${provider.name}\n${SplitProbeProvider::class.java.name}\n"
          else "${provider.name}\n"
      entries["META-INF/services/${SymbolProcessorProvider::class.java.name}"] =
          services.toByteArray()
      if (shortcut) {
        entries["META-INF/kotlincd/ksp-inert-shortcut"] =
            "provider=${provider.name}\nshortcut=${SampleInertShortcut::class.java.name}\nmode=skip\n"
                .toByteArray()
      }
      writeZip(File(root, "processors.jar"), entries)
    }

    fun stubgen(exitCode: Int = 0): String {
      assumeTrue(File("/bin/sh").canExecute())
      val kind = SplitAbiStubFixture::class.java
      val classPath = kind.name.replace('.', '/') + ".class"
      val classBytes =
          checkNotNull(kind.classLoader.getResourceAsStream(classPath)).use { it.readBytes() }
      val fixtureClass = File(root, "stub-fixture.class").apply { writeBytes(classBytes) }
      return File(root, "stubgen fixture")
          .apply {
            val script =
                if (exitCode != 0) "exit $exitCode"
                else
                    """
            set -eu
            test "${'$'}#" -eq 1
            case "${'$'}1" in @*) ;; *) exit 42;; esac
            test -f "${'$'}{1#@}"
            dir=${'$'}(dirname "${'$'}{1#@}")/stub_classes
            mkdir -p "${'$'}dir/${classPath.substringBeforeLast('/')}"
            cp '${fixtureClass.path}' "${'$'}dir/$classPath"
        """
                        .trimIndent()
            writeText("#!/bin/sh\n$script\n")
            check(setExecutable(true))
          }
          .path
    }

    fun assertStubgenArgfile() {
      assertEquals(
          listOf(
              "\"--sources\"",
              "\"${sourceList.readLines().sorted().joinToString(",")}\"",
              "\"--classpath\"",
              "\"\"",
              "\"--classes-out\"",
              "\"${File(work, "stub_classes").path}\"",
          ),
          File(work, "stubgen.args").readLines(),
      )
    }

    fun option(flag: String, value: String): List<String> =
        listOf(flag, listFile(flag.removePrefix("--"), listOf(value)).path)

    fun useLegacySourcesJar() {
      val loose = File(root, "Loose.kt").apply { writeText("class Loose\n") }
      val archive = File(root, "legacy-sources.jar")
      writeZip(archive, mapOf("Legacy.kt" to "class Legacy\n".toByteArray()))
      sourceList.writeText("${loose.path}\n${archive.path}\n")
    }

    fun args(stubgen: String?): Array<String> = buildList {
      addAll(
          listOf(
              "--module_name",
              "fixture",
              "--language_version",
              "2.5",
              "--kotlinc_version",
              "2.5.0",
          ),
      )
      addAll(listOf("--sources", sourceList.path, "--classpath", cp.path))
      addAll(listOf("--processor_names", names.path, "--processor_classpath", processorCp.path))
      addAll(
          listOf(
              "--generated_sources_zip",
              zip.path,
              "--classes_and_resources_output",
              classes.path,
              "--ksp_dep_file",
              report.path,
          ),
      )
      addAll(listOf("--is_source_only_abi", "--executes_remotely"))
      if (stubgen != null) addAll(listOf("--stubgen_executable", stubgen))
    }
        .toTypedArray()

    private fun listFile(name: String, lines: List<String>): File =
        File(root, name).apply {
          writeText(lines.joinToString("\n", postfix = if (lines.isEmpty()) "" else "\n"))
        }

    private fun writeZip(file: File, entries: Map<String, ByteArray>) {
      ZipOutputStream(file.outputStream()).use { zip ->
        for ((name, data) in entries) {
          zip.putNextEntry(ZipEntry(name))
          zip.write(data)
          zip.closeEntry()
        }
      }
    }
  }
}

class SplitProbeProvider : SymbolProcessorProvider {
  override fun create(environment: SymbolProcessorEnvironment): SymbolProcessor =
      SplitProbeProcessor(environment)
}

class SplitProbeProcessor(private val environment: SymbolProcessorEnvironment) : SymbolProcessor {
  private var generated = false

  override fun process(resolver: Resolver): List<KSAnnotated> {
    if (generated) return emptyList()
    generated = true
    if (environment.options["fixture.fail"] == "true") {
      Thread { CountDownLatch(1).await() }
          .apply {
            isDaemon = false
            start()
          }
      throw LinkageError("fixture linkage failure")
    }
    val stub =
        resolver.getClassDeclarationByName(
            resolver.getKSNameFromString(
                "com.facebook.buck.jvm.kotlin.ksp.runner.SplitAbiStubFixture",
            ),
        ) != null
    val exemptStub =
        resolver.getClassDeclarationByName(resolver.getKSNameFromString("foreign.ExemptStub")) !=
            null
    val sources = resolver.getAllFiles().map { it.fileName }.toList()
    File(environment.options.getValue("fileAccessHistoryReportFile"))
        .writeText(
            sources.joinToString("\n", postfix = "\n") {
              "jar:file:///fixture.jar!/fixture/${it.removeSuffix(".kt")}.class"
            },
        )
    val gen = environment.codeGenerator
    gen.createNewFile(Dependencies.ALL_FILES, "fixture", "Z", "java").use {
      it.write("package fixture; class Z {}\n".toByteArray())
    }
    gen.createNewFile(Dependencies.ALL_FILES, "fixture", "A", "kt").use {
      it.write(
          "// stub=$stub; exemptStub=$exemptStub; sources=${sources.joinToString(",")}\n"
              .toByteArray(),
      )
    }
    gen.createNewFileByPath(Dependencies.ALL_FILES, "META-INF/split", "txt").use {
      it.write(
          "abi=${environment.options["com.facebook.buck.kotlin.generating_abi"]}".toByteArray(),
      )
    }
    return emptyList()
  }
}

class SplitAbiStubFixture

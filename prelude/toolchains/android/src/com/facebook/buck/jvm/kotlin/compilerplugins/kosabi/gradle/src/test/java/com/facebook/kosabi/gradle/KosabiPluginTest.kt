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

import java.io.File
import java.nio.file.Files
import java.nio.file.Path
import java.util.concurrent.atomic.AtomicReference
import org.gradle.api.GradleException
import org.gradle.api.JavaVersion
import org.gradle.api.Project
import org.gradle.api.attributes.LibraryElements
import org.gradle.testfixtures.ProjectBuilder
import org.jetbrains.kotlin.gradle.dsl.KotlinJvmProjectExtension
import org.jetbrains.kotlin.gradle.dsl.KotlinVersion
import org.jetbrains.kotlin.gradle.tasks.KotlinJvmCompile
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotEquals
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.assertThrows
import org.junit.jupiter.api.io.TempDir

class KosabiPluginTest {
  @TempDir lateinit var tmpDir: Path

  /** A project with one Kotlin source, KGP and the Kosabi plugin; consume left unset when null. */
  private fun wireProject(consume: Boolean?): Project {
    val src = tmpDir.resolve("src/main/kotlin/foo")
    Files.createDirectories(src)
    Files.writeString(src.resolve("Foo.kt"), "package foo\nfun f(): Int = 1\n")
    val p = ProjectBuilder.builder().withProjectDir(tmpDir.toFile()).build()
    p.pluginManager.apply("org.jetbrains.kotlin.jvm")
    p.pluginManager.apply(KosabiPlugin::class.java)
    if (consume != null) {
      p.extensions.getByType(KosabiExtension::class.java).consume.set(consume)
    }
    return p
  }

  /** The compileClasspath's requested library elements, read during evaluation. */
  private fun requestedElements(p: Project): String? {
    val requested = AtomicReference<String>()
    // Runs after KosabiPlugin's own afterEvaluate action (registration order).
    p.afterEvaluate {
      val e =
          it.configurations
              .getByName("compileClasspath")
              .attributes
              .getAttribute(LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE)
      requested.set(e?.name)
    }
    (p as org.gradle.api.internal.project.ProjectInternal).evaluate()
    return requested.get()
  }

  @Test
  fun compilerVersionFollowsKgpByDefault() {
    assertEquals("2.4.21", KosabiPlugin.compilerVersion("2.4.21", null))
    assertEquals("2.4.21", KosabiPlugin.compilerVersion("2.4.21", "  "))
  }

  @Test
  fun compilerVersionOverrideWins() {
    assertEquals("2.4.21", KosabiPlugin.compilerVersion("2.5.20-dev", "2.4.21"))
    assertEquals("2.4.21", KosabiPlugin.compilerVersion("2.5.20-dev", " 2.4.21 "))
  }

  @Test
  fun compilerArgsPassesModuleNameVerbatim() {
    // A moduleName with a colon (JetBrains: "org.jetbrains.kotlin:semantics.api"): the
    // compiler writes the .kotlin_module file name sanitized itself, while metadata d2
    // records the name verbatim. Sanitizing here would change the ABI's d2 (and the
    // classes regenerated from kept inline bodies) away from stock.
    val p = ProjectBuilder.builder().build()
    p.pluginManager.apply("org.jetbrains.kotlin.jvm")
    val kotlin = p.extensions.getByType(KotlinJvmProjectExtension::class.java)
    kotlin.compilerOptions.moduleName.set("org.example:foo")
    val args = KosabiPlugin.compilerArgs(kotlin.compilerOptions)
    val i = args.indexOf("-module-name")
    assertEquals("org.example:foo", args[i + 1])
  }

  @Test
  fun siblingsWithoutModesEntryOrInClassModeHaveNoKosabiAbi() {
    // No modes file at all: no sibling has an ABI.
    assertFalse(KosabiPlugin.hasKosabiAbi(null, ":lib"))
    val modes = java.util.Properties()
    // Absent from the modes file (e.g. a multiplatform module): no ABI.
    assertFalse(KosabiPlugin.hasKosabiAbi(modes, ":stdlib"))
    modes.setProperty("cls", "class")
    modes.setProperty("ws", "  class  ")
    assertFalse(KosabiPlugin.hasKosabiAbi(modes, ":cls"))
    assertFalse(KosabiPlugin.hasKosabiAbi(modes, ":ws"))
  }

  @Test
  fun siblingsWithAnyOtherModeHaveAKosabiAbi() {
    val modes = java.util.Properties()
    modes.setProperty("a", "flat")
    modes.setProperty("b", "flat:x,y")
    modes.setProperty("c", "flatsi")
    modes.setProperty("d", "standin")
    modes.setProperty("e", "chained")
    modes.setProperty("f", "wave")
    modes.setProperty("g", "wave3")
    modes.setProperty("h", "header")
    for (m in arrayOf("a", "b", "c", "d", "e", "f", "g", "h")) {
      assertTrue(KosabiPlugin.hasKosabiAbi(modes, ":$m"), m)
    }
  }

  @Test
  fun consumeFalseLeavesCompileClasspathOffKosabiAbiButStillRegistersAbiTasks() {
    val p = wireProject(false)
    // Not wired to the ABI variant: the consumer resolves the real class jars.
    assertNotEquals(KosabiPlugin.KOSABI_ABI, requestedElements(p))
    // The ABI tasks still run and publish.
    assertNotNull(p.tasks.findByName("kosabiAbi"))
    assertNotNull(p.tasks.findByName("kosabiAliases"))
  }

  @Test
  fun consumeDefaultsToTrueAndWiresKosabiAbi() {
    val p = wireProject(null)
    assertEquals(KosabiPlugin.KOSABI_ABI, requestedElements(p))
    assertNotNull(p.tasks.findByName("kosabiAbi"))
  }

  @Test
  fun aModuleThatFollowsKgpHasNoOwnCompilerVersion() {
    assertNull(KosabiPlugin.ownCompilerVersion("2.4.21", "2.4.21"))
    assertNull(KosabiPlugin.ownCompilerVersion("2.4.21", " 2.4.21 "))
    assertNull(KosabiPlugin.ownCompilerVersion("2.4.21", null))
    assertNull(KosabiPlugin.ownCompilerVersion("2.4.21", "  "))
  }

  @Test
  fun aModuleOnAnotherCompilerHasItsOwnVersion() {
    assertEquals("2.4.20", KosabiPlugin.ownCompilerVersion("2.5.20-dev", "2.4.20"))
    assertEquals("2.4.20", KosabiPlugin.ownCompilerVersion("2.5.20-dev", " 2.4.20 "))
  }

  @Test
  fun theLongestMatchingPluginDirsPrefixWins() {
    val spec = "2=/a, 2.4=/b ,2.4.20=/c"
    assertEquals("/c", KosabiPlugin.mappedPluginDir(spec, "2.4.20"))
    assertEquals("/b", KosabiPlugin.mappedPluginDir(spec, "2.4.21"))
    assertEquals("/a", KosabiPlugin.mappedPluginDir(spec, "2.5.0"))
    // No entry matches: the caller falls back to the compiler-line directory.
    assertNull(KosabiPlugin.mappedPluginDir("2.4=/b", "2.5.0"))
    assertNull(KosabiPlugin.mappedPluginDir(null, "2.4.20"))
    assertNull(KosabiPlugin.mappedPluginDir("", "2.4.20"))
  }

  @Test
  fun aPluginDirsPrefixMatchesWholeVersionComponents() {
    // "2.1" is the 2.1 line, never the 2.10 one.
    assertNull(KosabiPlugin.mappedPluginDir("2.1=/a", "2.10.0"))
    assertNull(KosabiPlugin.mappedPluginDir("2.4.2=/a", "2.4.21"))
    assertEquals("/a", KosabiPlugin.mappedPluginDir("2.1=/a", "2.1.21"))
    assertEquals("/a", KosabiPlugin.mappedPluginDir("2.1=/a", "2.1"))
    assertEquals("/a", KosabiPlugin.mappedPluginDir("2.4.20=/a", "2.4.20-RC2"))
  }

  @Test
  fun aModulesOwnCompilerVersionOutranksTheBuildsOwnAndItsOverride() {
    assertEquals("2.4.20", KosabiPlugin.abiCompilerVersion("2.4.20", "2.5.20-dev", "2.5.20"))
    assertEquals("2.5.20", KosabiPlugin.abiCompilerVersion(null, "2.5.20-dev", "2.5.20"))
    assertEquals("2.4.21", KosabiPlugin.abiCompilerVersion(null, "2.4.21", null))
  }

  @Test
  fun aMalformedPluginDirsEntryFails() {
    for (spec in arrayOf("2.4", "2.4=", "=/b", "2.4=/b,2.5")) {
      assertThrows(GradleException::class.java, { KosabiPlugin.mappedPluginDir(spec, "2.4.20") })
    }
  }

  @Test
  fun aCompilerLineIsTheFirstTwoVersionComponents() {
    assertEquals("2.4", KosabiPlugin.compilerLine("2.4.20"))
    assertEquals("2.4", KosabiPlugin.compilerLine("2.4.20-RC2"))
    assertEquals("2.4", KosabiPlugin.compilerLine("2.4-Beta1"))
    assertEquals("2.4", KosabiPlugin.compilerLine("2.4"))
    assertEquals("2", KosabiPlugin.compilerLine("2"))
  }

  @Test
  fun dashDOptionsReachTasksAsInputsWithDocumentedDefaults() {
    val p = compilerVersionProject(null, listOf("2.4"))
    val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(abi)
    assertEquals("true", abi!!.draftOption.get())
    assertEquals("no-compatibility", abi.standInJvmDefault.get())
    assertEquals("", abi.standInJvmDefaultPaths.get())
    assertEquals("true", abi.lazyStandIns.get())
    // Not header mode: the header-mode type stays fixed.
    assertEquals("", abi.headerModeType.get())
  }

  @Test
  fun dashDOptionsHonorOverrides() {
    System.setProperty("kosabi.draftOption", "false")
    System.setProperty("kosabi.standInJvmDefault", "disable")
    System.setProperty("kosabi.standInJvmDefaultPaths", "/tmp/si.txt")
    System.setProperty("kosabi.lazyStandIns", "false")
    System.setProperty("kosabi.headerModeType", "any")
    try {
      val p = compilerVersionProject(null, listOf("2.4"))
      val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
      assertNotNull(abi)
      assertEquals("false", abi!!.draftOption.get())
      assertEquals("disable", abi.standInJvmDefault.get())
      assertEquals("/tmp/si.txt", abi.standInJvmDefaultPaths.get())
      assertEquals("false", abi.lazyStandIns.get())
      // Not header mode: the override is ignored there.
      assertEquals("", abi.headerModeType.get())
    } finally {
      System.clearProperty("kosabi.draftOption")
      System.clearProperty("kosabi.standInJvmDefault")
      System.clearProperty("kosabi.standInJvmDefaultPaths")
      System.clearProperty("kosabi.lazyStandIns")
      System.clearProperty("kosabi.headerModeType")
    }
  }

  @Test
  fun standInJvmDefaultPathsFileTracksContent() {
    // Unset: no file input.
    val plain = compilerVersionProject(null, listOf("2.4"))
    val plainAbi = plain.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(plainAbi)
    assertFalse(plainAbi!!.standInJvmDefaultPathsFile.isPresent)
    // Set: the file input points at the named file.
    val paths = tmpDir.resolve("si-paths.txt")
    Files.writeString(paths, "disable foo\n")
    System.setProperty("kosabi.standInJvmDefaultPaths", paths.toString())
    try {
      val p = compilerVersionProject(null, listOf("2.4"))
      val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
      assertNotNull(abi)
      assertTrue(abi!!.standInJvmDefaultPathsFile.isPresent)
      assertEquals(paths.toFile(), abi.standInJvmDefaultPathsFile.get().asFile)
    } finally {
      System.clearProperty("kosabi.standInJvmDefaultPaths")
    }
  }

  @Test
  fun relativeStandInJvmDefaultPathsResolvesAgainstTheRootDir() {
    // A build-wide `-D` flag names one file for every module: the root's.
    val root = tmpDir.resolve("relroot")
    val child = root.resolve("child")
    val src = child.resolve("src/main/kotlin/foo")
    Files.createDirectories(src)
    Files.writeString(src.resolve("Foo.kt"), "package foo\npublic fun f(): Int = 1\n")
    Files.writeString(root.resolve("modes.txt"), "disable foo\n")
    val jars = child.resolve("jars")
    Files.createDirectories(jars)
    Files.writeString(jars.resolve("stubsgen_k2.jar"), "")
    Files.writeString(jars.resolve("k2-jvm-abi-gen.jar"), "")
    System.setProperty("kosabi.standInJvmDefaultPaths", "modes.txt")
    try {
      val parent = ProjectBuilder.builder().withProjectDir(root.toFile()).build()
      val p =
          ProjectBuilder.builder()
              .withParent(parent)
              .withName("child")
              .withProjectDir(child.toFile())
              .build()
      p.pluginManager.apply("org.jetbrains.kotlin.jvm")
      p.pluginManager.apply(KosabiPlugin::class.java)
      p.extensions.getByType(KosabiExtension::class.java).pluginDir.set(jars.toFile())
      (p as org.gradle.api.internal.project.ProjectInternal).evaluate()
      val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
      assertNotNull(abi)
      // The abi-gen string and the file input carry the same root-resolved absolute path.
      val expected = root.resolve("modes.txt").toFile().absolutePath
      assertEquals(expected, abi!!.standInJvmDefaultPaths.get())
      assertTrue(abi.standInJvmDefaultPathsFile.isPresent)
      assertEquals(expected, abi.standInJvmDefaultPathsFile.get().asFile.absolutePath)
    } finally {
      System.clearProperty("kosabi.standInJvmDefaultPaths")
    }
  }

  @Test
  fun headerModeReadsItsHeaderModeType() {
    // Set before the project exists: providers snapshot system properties at build time.
    System.setProperty("kosabi.headerModeType", "any")
    try {
      val src = tmpDir.resolve("hdr/src/main/kotlin/foo")
      Files.createDirectories(src)
      Files.writeString(src.resolve("Foo.kt"), "package foo\nfun f(): Int = 1\n")
      val p = ProjectBuilder.builder().withProjectDir(tmpDir.resolve("hdr").toFile()).build()
      p.pluginManager.apply("org.jetbrains.kotlin.jvm")
      p.pluginManager.apply(KosabiPlugin::class.java)
      p.extensions.getByType(KosabiExtension::class.java).mode.set("header")
      (p as org.gradle.api.internal.project.ProjectInternal).evaluate()
      val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
      assertNotNull(abi)
      assertEquals("header", abi!!.mode.get())
      assertEquals("any", abi.headerModeType.get())
    } finally {
      System.clearProperty("kosabi.headerModeType")
    }
  }

  /**
   * An evaluated project whose module compiles on [moduleVersion] (unset: the build's own
   * compiler), with a plugin directory holding the default jars and a jar directory per entry of
   * [lineDirs]. The module carries the options of the Kotlin repository's Gradle-facing modules.
   */
  @OptIn(
      org.jetbrains.kotlin.gradle.ExperimentalKotlinGradlePluginApi::class,
      org.jetbrains.kotlin.buildtools.api.ExperimentalBuildToolsApi::class,
  )
  private fun compilerVersionProject(
      moduleVersion: String?,
      lineDirs: List<String>,
      properties: String = "",
      userHome: Path? = null,
  ): Project {
    Files.writeString(tmpDir.resolve("gradle.properties"), properties)
    val src = tmpDir.resolve("src/main/kotlin/foo")
    Files.createDirectories(src)
    Files.writeString(src.resolve("Foo.kt"), "package foo\npublic fun f(): Int = 1\n")
    val jars = tmpDir.resolve("jars")
    for (dir in listOf(jars) + lineDirs.map { jars.resolve(it) }) {
      Files.createDirectories(dir)
      Files.writeString(dir.resolve("stubsgen_k2.jar"), "")
      Files.writeString(dir.resolve("k2-jvm-abi-gen.jar"), "")
    }
    val builder = ProjectBuilder.builder().withProjectDir(tmpDir.toFile())
    if (userHome != null) builder.withGradleUserHomeDir(userHome.toFile())
    val p = builder.build()
    p.pluginManager.apply("org.jetbrains.kotlin.jvm")
    val kotlin = p.extensions.getByType(KotlinJvmProjectExtension::class.java)
    if (moduleVersion != null) kotlin.compilerVersion.set(moduleVersion)
    kotlin.explicitApi()
    kotlin.compilerOptions.languageVersion.set(KotlinVersion.KOTLIN_2_1)
    kotlin.compilerOptions.apiVersion.set(KotlinVersion.KOTLIN_2_1)
    kotlin.compilerOptions.freeCompilerArgs.add("-Xsam-conversions=class")
    p.pluginManager.apply(KosabiPlugin::class.java)
    p.extensions.getByType(KosabiExtension::class.java).pluginDir.set(jars.toFile())
    (p as org.gradle.api.internal.project.ProjectInternal).evaluate()
    return p
  }

  @Test
  fun aModuleOnAnotherCompilerRunsKosabiFromThatCompilerLinesJars() {
    val p = compilerVersionProject("2.4.20", listOf("2.4"))
    val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(abi)
    assertEquals(
        tmpDir.resolve("jars/2.4/stubsgen_k2.jar").toFile(),
        abi!!.stubsgenPlugin.get().asFile,
    )
    assertEquals(
        tmpDir.resolve("jars/2.4/k2-jvm-abi-gen.jar").toFile(),
        abi.abiGenPlugin.get().asFile,
    )
    // The module's own options reach that compiler unchanged.
    val args = abi.compilerArgs.get()
    assertEquals("2.1", args[args.indexOf("-language-version") + 1], "$args")
    assertEquals("2.1", args[args.indexOf("-api-version") + 1], "$args")
    assertTrue(args.contains("-Xsam-conversions=class"), "$args")
    assertTrue(args.contains("-Xexplicit-api=strict"), "$args")
  }

  /** A stand-in JDK home directory: KGP's `jdk.use` reads only the path and the given version. */
  private fun fakeJdk(name: String): java.io.File {
    val home = tmpDir.resolve(name)
    Files.createDirectories(home.resolve("bin"))
    Files.writeString(home.resolve("bin/java"), "")
    return home.toFile()
  }

  @Test
  fun abiCompilesGetTheCompileTasksToolchainJdk() {
    val p = compilerVersionProject(null, emptyList())
    val compile = p.tasks.getByName("compileKotlin") as KotlinJvmCompile
    val jdk = fakeJdk("jdk11")
    compile.kotlinJavaToolchain.jdk.use(jdk, JavaVersion.VERSION_11)
    assertEquals(jdk.absolutePath, KosabiPlugin.jdkHome(compile))
    val abi = p.tasks.getByName("kosabiAbi") as KosabiAbiTask
    assertEquals(jdk.absolutePath, abi.jdkHome.get())
    assertEquals("11", abi.jdkVersion.get())
    assertFalse(abi.compilerArgs.get().contains("-no-jdk"), "${abi.compilerArgs.get()}")
  }

  @Test
  fun abiCompilesGetNoJdkHomeUnderNoJdk() {
    val p = compilerVersionProject(null, emptyList())
    val compile = p.tasks.getByName("compileKotlin") as KotlinJvmCompile
    compile.kotlinJavaToolchain.jdk.use(fakeJdk("jdk11"), JavaVersion.VERSION_11)
    compile.compilerOptions.noJdk.set(true)
    assertEquals("", KosabiPlugin.jdkHome(compile))
    val abi = p.tasks.getByName("kosabiAbi") as KosabiAbiTask
    assertEquals("", abi.jdkHome.get())
    assertTrue(abi.compilerArgs.get().contains("-no-jdk"), "${abi.compilerArgs.get()}")
  }

  @Test
  fun abiCompilesKeepTheTasksOwnJdkHome() {
    val p = compilerVersionProject(null, emptyList())
    val compile = p.tasks.getByName("compileKotlin") as KotlinJvmCompile
    compile.kotlinJavaToolchain.jdk.use(fakeJdk("jdk11"), JavaVersion.VERSION_11)
    val own = fakeJdk("own").absolutePath
    compile.compilerOptions.freeCompilerArgs.addAll("-jdk-home", own)
    assertEquals("", KosabiPlugin.jdkHome(compile))
    val args = (p.tasks.getByName("kosabiAbi") as KosabiAbiTask).compilerArgs.get()
    assertEquals(own, args[args.indexOf("-jdk-home") + 1], "$args")
  }

  @Test
  fun aModuleOnAnotherCompilerWithoutItsJarsKeepsTheClassAbi() {
    val p = compilerVersionProject("2.4.20", emptyList())
    assertNull(p.tasks.findByName("kosabiAbi"))
  }

  @Test
  fun aPluginDirsEntryWinsOverTheCompilerLineDirectory() {
    val p = compilerVersionProject(
        "2.4.20",
        listOf("2.4", "mapped"),
        "kosabi.pluginDirs=2.4.20=" + tmpDir.resolve("jars/mapped"),
    )
    val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(abi)
    assertEquals(
        tmpDir.resolve("jars/mapped/stubsgen_k2.jar").toFile(),
        abi!!.stubsgenPlugin.get().asFile,
    )
  }

  @Test
  fun theClassAbiOfAModuleOnAnotherCompilerNeedsThatCompilersJvmAbiGen() {
    // The module's own compile loads jvm-abi-gen: the compiler-line directory must hold it.
    val thrown =
        assertThrows(Exception::class.java) {
          compilerVersionProject("2.4.20", listOf("2.4"), "kosabi.classAbi=true")
        }
    var cause: Throwable? = thrown
    val messages = StringBuilder()
    while (cause != null) {
      messages.append(cause.message).append('\n')
      cause = cause.cause
    }
    assertTrue(messages.contains("jvm-abi-gen.jar"), "$messages")
  }

  @Test
  fun aModuleOnTheBuildsOwnCompilerKeepsThePluginDirectory() {
    // The build's compiler is KGP's: the compiler-line directory is for the other modules.
    val p = compilerVersionProject(null, listOf("2.4"))
    val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(abi)
    assertEquals(tmpDir.resolve("jars/stubsgen_k2.jar").toFile(), abi!!.stubsgenPlugin.get().asFile)
  }

  @Test
  fun anAbiClasspathSubstitutionIsAProjectPathAndAJar() {
    assertEquals(
        mapOf(":kotlin-stdlib" to "/jars/kotlin-stdlib.jar", ":core:util" to "/jars/util.jar"),
        KosabiPlugin.abiSubstitutions(
            " :kotlin-stdlib=/jars/kotlin-stdlib.jar , :core:util=/jars/util.jar ",
        ),
    )
  }

  @Test
  fun noAbiClasspathSubstitutionsIsAnEmptyMap() {
    assertEquals(emptyMap<String, String>(), KosabiPlugin.abiSubstitutions(null))
    assertEquals(emptyMap<String, String>(), KosabiPlugin.abiSubstitutions("  "))
  }

  @Test
  fun aJarPathOfAnAbiClasspathSubstitutionMayHoldItsOwnSeparator() {
    assertEquals(
        mapOf(":a" to "/jars/a=1.0/a.jar"),
        KosabiPlugin.abiSubstitutions(":a=/jars/a=1.0/a.jar"),
    )
  }

  @Test
  fun aMalformedAbiClasspathSubstitutionFails() {
    val e = assertThrows<GradleException> { KosabiPlugin.abiSubstitutions(":a=/x.jar,:b") }
    assertTrue(e.message!!.contains(":b"), e.message)
    assertThrows<GradleException> { KosabiPlugin.abiSubstitutions("=/x.jar") }
    assertThrows<GradleException> { KosabiPlugin.abiSubstitutions(":a=") }
  }

  @Test
  fun anAbiClasspathSubstitutionJarIsResolvedAgainstTheRootProject() {
    val jar = Files.createFile(tmpDir.resolve("stdlib.jar")).toFile()
    assertEquals(
        jar,
        KosabiPlugin.substitutionJar(tmpDir.toFile(), ":kotlin-stdlib", "stdlib.jar"),
    )
    assertEquals(
        jar,
        KosabiPlugin.substitutionJar(
            tmpDir.resolve("sub").toFile(),
            ":kotlin-stdlib",
            jar.absolutePath,
        ),
    )
  }

  @Test
  fun anAbiClasspathSubstitutionJarThatIsNotThereFails() {
    val e =
        assertThrows<GradleException> {
          KosabiPlugin.substitutionJar(tmpDir.toFile(), ":kotlin-stdlib", "nowhere/stdlib.jar")
        }
    assertTrue(e.message!!.contains(":kotlin-stdlib"), e.message)
    assertTrue(e.message!!.contains("stdlib.jar"), e.message)
  }

  @Test
  fun anAbiClasspathSubstitutionNamingAProjectTwiceFails() {
    val e =
        assertThrows<GradleException> {
          KosabiPlugin.abiSubstitutions(":a=/x.jar,:b=/y.jar,:a=/z.jar")
        }
    assertTrue(e.message!!.contains(":a"), e.message)
  }

  @Test
  fun anAbiClasspathSubstitutionKeyIsAProjectOfTheBuild() {
    val root = ProjectBuilder.builder().withProjectDir(tmpDir.toFile()).build()
    val child = ProjectBuilder.builder().withName("p1").withParent(root).build()
    assertEquals(child, KosabiPlugin.substitutedProject(root, ":p1"))
  }

  @Test
  fun anAbiClasspathSubstitutionKeyThatNamesNoProjectFails() {
    val root = ProjectBuilder.builder().withProjectDir(tmpDir.toFile()).build()
    ProjectBuilder.builder().withName("p1").withParent(root).build()
    val e = assertThrows<GradleException> { KosabiPlugin.substitutedProject(root, ":nope") }
    assertTrue(e.message!!.contains(":nope"), e.message)
  }

  @Test
  fun anAbiClasspathSubstitutionKeyWithoutItsLeadingColonFails() {
    // ":p1" is what a component identifier carries: "p1" would match no project on any classpath.
    val root = ProjectBuilder.builder().withProjectDir(tmpDir.toFile()).build()
    ProjectBuilder.builder().withName("p1").withParent(root).build()
    val e = assertThrows<GradleException> { KosabiPlugin.substitutedProject(root, "p1") }
    assertTrue(e.message!!.contains(":p1"), e.message)
  }

  @Test
  fun aBuildSubstitutingAProjectItDoesNotHaveFailsToConfigure() {
    // Without the check the build stays green: the project the key meant keeps its place on the
    // ABI classpaths and the jar is added to all of them.
    val jar = Files.createFile(tmpDir.resolve("stdlib.jar")).toFile()
    val thrown =
        assertThrows(Exception::class.java) {
          substitutionProject("kosabi.abiClasspathSubstitutions=:nope=" + jar.absolutePath)
        }
    var cause: Throwable? = thrown
    val messages = StringBuilder()
    while (cause != null) {
      messages.append(cause.message).append('\n')
      cause = cause.cause
    }
    assertTrue(messages.contains(":nope"), "$messages")
  }

  @Test
  fun aBuildSubstitutingOneOfItsOwnProjectsConfigures() {
    val jar = Files.createFile(tmpDir.resolve("stdlib.jar")).toFile()
    val p = substitutionProject("kosabi.abiClasspathSubstitutions=:p1=" + jar.absolutePath)
    assertNotNull(p.tasks.findByName("kosabiAbi"))
  }

  /**
   * The `:p1` subproject of a two-project build carrying KGP and the Kosabi plugin, evaluated with
   * [properties] as the build's `gradle.properties`.
   */
  private fun substitutionProject(properties: String): Project {
    Files.writeString(tmpDir.resolve("gradle.properties"), properties)
    val childDir = tmpDir.resolve("p1")
    val src = childDir.resolve("src/main/kotlin/foo")
    Files.createDirectories(src)
    Files.writeString(src.resolve("Foo.kt"), "package foo\nfun f(): Int = 1\n")
    val jars = tmpDir.resolve("jars")
    Files.createDirectories(jars)
    Files.writeString(jars.resolve("stubsgen_k2.jar"), "")
    Files.writeString(jars.resolve("k2-jvm-abi-gen.jar"), "")
    val root = ProjectBuilder.builder().withProjectDir(tmpDir.toFile()).build()
    val p =
        ProjectBuilder.builder()
            .withName("p1")
            .withParent(root)
            .withProjectDir(childDir.toFile())
            .build()
    p.pluginManager.apply("org.jetbrains.kotlin.jvm")
    p.pluginManager.apply(KosabiPlugin::class.java)
    p.extensions.getByType(KosabiExtension::class.java).pluginDir.set(jars.toFile())
    (p as org.gradle.api.internal.project.ProjectInternal).evaluate()
    return p
  }

  @Test
  fun unsetPropertyDefaultsToResolvedWithoutTheChecker() {
    // No module passes the checker flag: the default is `resolved`, passed to abi-gen.
    val p = compilerVersionProject(null, listOf("2.4"))
    KosabiReturnValueStatus.recordCheckerModules(p.rootProject)
    val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(abi)
    assertEquals("resolved", abi!!.unknownReturnValueStatus.get())
    assertFalse(abi.unknownReturnValueStatusExplicit.get())
    assertEquals(
        emptyList<String>(),
        KosabiReturnValueStatus.readCheckerModules(abi.checkerModulesFile.get().asFile),
    )
  }

  @Test
  fun aCheckerFlagDefaultsTheBuildToMustUse() {
    val p = compilerVersionProject(null, listOf("2.4"))
    // Set after evaluation: the recording reads the tasks' final args, not a snapshot.
    p.extensions
        .getByType(KotlinJvmProjectExtension::class.java)
        .compilerOptions
        .freeCompilerArgs
        .add("-Xreturn-value-checker=check")
    KosabiReturnValueStatus.recordCheckerModules(p.rootProject)
    val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(abi)
    assertEquals("mustUse", abi!!.unknownReturnValueStatus.get())
    assertFalse(abi.unknownReturnValueStatusExplicit.get())
    assertEquals(
        listOf(":"),
        KosabiReturnValueStatus.readCheckerModules(abi.checkerModulesFile.get().asFile),
    )
  }

  @Test
  fun aDisabledCheckerFlagKeepsResolved() {
    val p = compilerVersionProject(null, listOf("2.4"))
    p.extensions
        .getByType(KotlinJvmProjectExtension::class.java)
        .compilerOptions
        .freeCompilerArgs
        .add("-Xreturn-value-checker=disable")
    KosabiReturnValueStatus.recordCheckerModules(p.rootProject)
    val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(abi)
    assertEquals("resolved", abi!!.unknownReturnValueStatus.get())
    assertEquals(
        emptyList<String>(),
        KosabiReturnValueStatus.readCheckerModules(abi.checkerModulesFile.get().asFile),
    )
  }

  @Test
  fun missingCheckerFileFallsBackToMustUse() {
    // No recording ran (a wiped `.gradle` on a configuration-cache hit): the default is
    // `mustUse`, never silently `resolved`.
    val p = compilerVersionProject(null, listOf("2.4"))
    val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(abi)
    assertEquals("mustUse", abi!!.unknownReturnValueStatus.get())
    assertFalse(abi.unknownReturnValueStatusExplicit.get())
  }

  @Test
  fun anUnwritableRootRecordsUnderTheGradleUserHome() {
    // A file where `.gradle` should be: no `.gradle/kosabi` can exist, whoever runs the test.
    Files.writeString(tmpDir.resolve(".gradle"), "")
    val home = tmpDir.resolve("home")
    val p = compilerVersionProject(null, listOf("2.4"), userHome = home)
    KosabiReturnValueStatus.recordCheckerModules(p.rootProject)
    val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(abi)
    val record = abi!!.checkerModulesFile.get().asFile
    assertEquals(home.resolve("kosabi/checker-modules").toFile(), record.parentFile)
    assertEquals(emptyList<String>(), KosabiReturnValueStatus.readCheckerModules(record))
    assertEquals("resolved", abi.unknownReturnValueStatus.get())
    p.extensions
        .getByType(KotlinJvmProjectExtension::class.java)
        .compilerOptions
        .freeCompilerArgs
        .add("-Xreturn-value-checker=check")
    KosabiReturnValueStatus.recordCheckerModules(p.rootProject)
    assertEquals(listOf(":"), KosabiReturnValueStatus.readCheckerModules(record))
    assertEquals("mustUse", abi.unknownReturnValueStatus.get())
  }

  @Test
  fun noWritableRecordLocationDefaultsToMustUse() {
    Files.writeString(tmpDir.resolve(".gradle"), "")
    val home = tmpDir.resolve("home")
    Files.createDirectories(home)
    Files.writeString(home.resolve("kosabi"), "")
    val p = compilerVersionProject(null, listOf("2.4"), userHome = home)
    // Nothing to write and nothing thrown: the build goes on with the safe value.
    KosabiReturnValueStatus.recordCheckerModules(p.rootProject)
    val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(abi)
    // Unset, not a path with no file: input validation would reject the latter.
    assertFalse(abi!!.checkerModulesFile.isPresent)
    assertEquals("mustUse", abi.unknownReturnValueStatus.get())
    assertFalse(abi.unknownReturnValueStatusExplicit.get())
  }

  @Test
  fun aRecordThatCannotBeWrittenDefaultsToMustUse() {
    // A non-empty directory where the record should be: the directory takes new files, but
    // nothing replaces the record.
    Files.createDirectories(tmpDir.resolve(".gradle/kosabi/checker-modules.txt/keep"))
    val p = compilerVersionProject(null, listOf("2.4"))
    KosabiReturnValueStatus.recordCheckerModules(p.rootProject)
    val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(abi)
    assertNull(KosabiReturnValueStatus.readCheckerModules(abi!!.checkerModulesFile.get().asFile))
    assertEquals("mustUse", abi.unknownReturnValueStatus.get())
  }

  @Test
  fun theOverrideWinsOverCheckerDetection() {
    System.setProperty("kosabi.unknownReturnValueStatus", "resolved")
    try {
      val p = compilerVersionProject(null, listOf("2.4"))
      p.extensions
          .getByType(KotlinJvmProjectExtension::class.java)
          .compilerOptions
          .freeCompilerArgs
          .add("-Xreturn-value-checker=full")
      val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
      assertNotNull(abi)
      assertEquals("resolved", abi!!.unknownReturnValueStatus.get())
      assertTrue(abi.unknownReturnValueStatusExplicit.get())
      // The record is neither read nor fingerprinted under an explicit value.
      assertFalse(abi.checkerModulesFile.isPresent)
    } finally {
      System.clearProperty("kosabi.unknownReturnValueStatus")
    }
  }

  @Test
  fun abiValidationModeReachesTasksAndRejectsUnknownValues() {
    val plain = compilerVersionProject(null, listOf("2.4"))
    val plainAbi = plain.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(plainAbi)
    assertEquals("", plainAbi!!.abiValidationMode.get())

    for (mode in listOf("off", "warn", "error")) {
      System.setProperty("kosabi.abiValidationMode", mode)
      try {
        val p = compilerVersionProject(null, listOf("2.4"))
        val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
        assertNotNull(abi)
        assertEquals(mode, abi!!.abiValidationMode.get())
      } finally {
        System.clearProperty("kosabi.abiValidationMode")
      }
    }

    // Header mode runs no abi-gen: the input stays fixed even when the property is set.
    System.setProperty("kosabi.abiValidationMode", "error")
    try {
      val src = tmpDir.resolve("hdr-val/src/main/kotlin/foo")
      Files.createDirectories(src)
      Files.writeString(src.resolve("Foo.kt"), "package foo\nfun f(): Int = 1\n")
      val p = ProjectBuilder.builder().withProjectDir(tmpDir.resolve("hdr-val").toFile()).build()
      p.pluginManager.apply("org.jetbrains.kotlin.jvm")
      p.pluginManager.apply(KosabiPlugin::class.java)
      p.extensions.getByType(KosabiExtension::class.java).mode.set("header")
      (p as org.gradle.api.internal.project.ProjectInternal).evaluate()
      val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
      assertNotNull(abi)
      assertEquals("", abi!!.abiValidationMode.get())
    } finally {
      System.clearProperty("kosabi.abiValidationMode")
    }

    System.setProperty("kosabi.abiValidationMode", "fail")
    try {
      val p = compilerVersionProject(null, listOf("2.4"))
      val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
      assertNotNull(abi)
      val err = assertThrows<RuntimeException> { abi!!.abiValidationMode.get() }
      val cause = err.cause as? GradleException
      assertNotNull(cause, err.toString())
      assertTrue(cause!!.message!!.contains("kosabi.abiValidationMode"), cause.message)
    } finally {
      System.clearProperty("kosabi.abiValidationMode")
    }
  }

  @Test
  fun recordingTwiceOverwrites() {
    val p = compilerVersionProject(null, listOf("2.4"))
    KosabiReturnValueStatus.recordCheckerModules(p.rootProject)
    p.extensions
        .getByType(KotlinJvmProjectExtension::class.java)
        .compilerOptions
        .freeCompilerArgs
        .add("-Xreturn-value-checker=check")
    KosabiReturnValueStatus.recordCheckerModules(p.rootProject)
    val dir = p.rootProject.projectDir.resolve(".gradle/kosabi")
    assertEquals(
        listOf(":"),
        KosabiReturnValueStatus.readCheckerModules(File(dir, "checker-modules.txt")),
    )
    assertTrue(dir.listFiles { it.extension == "tmp" }!!.isEmpty())
  }

  @Test
  fun aCheckerFlagInOneModuleDrivesTheDefaultInItsSiblings() {
    val root = tmpDir.resolve("multi")
    for (s in listOf("b", "c", "d", "e", "f")) {
      val src = root.resolve("$s/src/main/kotlin/foo")
      Files.createDirectories(src)
      Files.writeString(src.resolve("Foo.kt"), "package foo\nfun f(): Int = 1\n")
    }
    val parent = ProjectBuilder.builder().withProjectDir(root.toFile()).build()
    val children = HashMap<String, Project>()
    // All children exist before any plugin applies, as in a real build (the project set is
    // fixed at settings time): the first `apply` hooks every module, late siblings included.
    for (s in listOf("b", "c", "d", "e", "f")) {
      children[s] =
          ProjectBuilder.builder()
              .withParent(parent)
              .withName(s)
              .withProjectDir(root.resolve(s).toFile())
              .build()
    }
    // `:d` never applies the Kosabi plugin, and `:e` disables it: both still compile, so
    // their flags still count. `:f` applies nothing at all.
    for (s in listOf("b", "c", "e")) {
      val c = children[s]!!
      c.pluginManager.apply("org.jetbrains.kotlin.jvm")
      c.pluginManager.apply(KosabiPlugin::class.java)
    }
    children["d"]!!.pluginManager.apply("org.jetbrains.kotlin.jvm")
    children["e"]!!.extensions.getByType(KosabiExtension::class.java).enabled.set(false)
    for (s in listOf("c", "d", "e")) {
      children[s]!!
          .extensions
          .getByType(KotlinJvmProjectExtension::class.java)
          .compilerOptions
          .freeCompilerArgs
          .add("-Xreturn-value-checker=check")
    }
    (parent as org.gradle.api.internal.project.ProjectInternal).evaluate()
    for (s in listOf("b", "c", "d", "e", "f")) {
      (children[s]!! as org.gradle.api.internal.project.ProjectInternal).evaluate()
    }
    KosabiReturnValueStatus.recordCheckerModules(parent)
    // No ABI task where Kosabi is absent or disabled, but every ABI task sees every flag.
    // The Java-only module is skipped without touching its loader.
    assertNull(children["d"]!!.tasks.findByName("kosabiAbi"))
    assertNull(children["e"]!!.tasks.findByName("kosabiAbi"))
    assertNull(children["f"]!!.tasks.findByName("kosabiAbi"))
    val file = parent.projectDir.resolve(KosabiReturnValueStatus.CHECKER_MODULES_PATH)
    assertEquals(listOf(":c", ":d", ":e"), KosabiReturnValueStatus.readCheckerModules(file))
    for (s in listOf("b", "c")) {
      val abi = children[s]!!.tasks.findByName("kosabiAbi") as KosabiAbiTask?
      assertNotNull(abi, s)
      assertEquals("mustUse", abi!!.unknownReturnValueStatus.get(), s)
    }
  }

  @Test
  fun evaluationOrderDoesNotAffectDetection() {
    // Include order a, b: `:a` (Kotlin only) evaluates before `:b` applies Kosabi. The
    // recording covers every module uniformly, so order never matters.
    val root = tmpDir.resolve("latehook")
    for (s in listOf("a", "b")) {
      val src = root.resolve("$s/src/main/kotlin/foo")
      Files.createDirectories(src)
      Files.writeString(src.resolve("Foo.kt"), "package foo\nfun f(): Int = 1\n")
    }
    val parent = ProjectBuilder.builder().withProjectDir(root.toFile()).build()
    val a =
        ProjectBuilder.builder()
            .withParent(parent)
            .withName("a")
            .withProjectDir(root.resolve("a").toFile())
            .build()
    a.pluginManager.apply("org.jetbrains.kotlin.jvm")
    a.extensions
        .getByType(KotlinJvmProjectExtension::class.java)
        .compilerOptions
        .freeCompilerArgs
        .add("-Xreturn-value-checker=check")
    (parent as org.gradle.api.internal.project.ProjectInternal).evaluate()
    (a as org.gradle.api.internal.project.ProjectInternal).evaluate()
    val b =
        ProjectBuilder.builder()
            .withParent(parent)
            .withName("b")
            .withProjectDir(root.resolve("b").toFile())
            .build()
    b.pluginManager.apply("org.jetbrains.kotlin.jvm")
    b.pluginManager.apply(KosabiPlugin::class.java)
    (b as org.gradle.api.internal.project.ProjectInternal).evaluate()
    KosabiReturnValueStatus.recordCheckerModules(parent)
    val abi = b.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(abi)
    assertEquals("mustUse", abi!!.unknownReturnValueStatus.get())
    assertEquals(
        listOf(":a"),
        KosabiReturnValueStatus.readCheckerModules(abi.checkerModulesFile.get().asFile),
    )
  }

  @Test
  fun aCheckerFlagOnTheTestCompilationFlipsTheBuildDefault() {
    val p = compilerVersionProject(null, listOf("2.4"))
    p.tasks
        .named("compileTestKotlin", KotlinJvmCompile::class.java)
        .get()
        .compilerOptions
        .freeCompilerArgs
        .add("-Xreturn-value-checker=check")
    KosabiReturnValueStatus.recordCheckerModules(p.rootProject)
    val abi = p.tasks.findByName("kosabiAbi") as KosabiAbiTask?
    assertNotNull(abi)
    assertEquals("mustUse", abi!!.unknownReturnValueStatus.get())
    assertEquals(
        listOf(":"),
        KosabiReturnValueStatus.readCheckerModules(abi.checkerModulesFile.get().asFile),
    )
  }

  @Test
  fun theUnreadableDeclarationsCheckIsOnByDefault() {
    val p = substitutionProject("")
    val abi = p.tasks.getByName("kosabiAbi") as KosabiAbiTask
    assertTrue(abi.unreadableDeclarations.get())
    assertFalse(abi.unreadableDeclarationsExplicit.get())
  }

  @Test
  fun theUnreadableDeclarationsCheckCanBeTurnedOff() {
    val p = substitutionProject("kosabi.unreadableDeclarations=false\n")
    val abi = p.tasks.getByName("kosabiAbi") as KosabiAbiTask
    assertFalse(abi.unreadableDeclarations.get())
    assertTrue(abi.topLevels.isEmpty)
    // Nothing reads the declarations lists, so no module writes one.
    val aliases = p.tasks.getByName("kosabiAliases") as KosabiAliasesTask
    assertFalse(aliases.listTopLevels.get())
    val src = p.projectDir.resolve("src/main/kotlin/F.kt")
    src.parentFile.mkdirs()
    src.writeText("package p\n\nfun f(): Int = 0\n")
    aliases.sources.from(src)
    aliases.run()
    assertEquals("", aliases.topLevels.get().asFile.readText())
  }

  @Test
  fun everyModuleListsItsValueClassesAndTheTypealiasesToThem() {
    val p = substitutionProject("kosabi.unreadableDeclarations=false\n")
    val aliases = p.tasks.getByName("kosabiAliases") as KosabiAliasesTask
    val src = p.projectDir.resolve("src/main/kotlin/V.kt")
    src.parentFile.mkdirs()
    src.writeText(
        "package p\n\n" +
            "// writes to out/*\n" +
            "@JvmInline value class Foo(val x: Long)\n\n" +
            "class Outer {\n  @JvmInline value class Inner(val s: String) // a value class\n}\n\n" +
            "typealias FooAlias2 = FooAlias\n" +
            "typealias FooAlias = Foo\n" +
            "typealias Name = String\n" +
            "class Plain(val value: Int)\n" +
            "/** Unlike the inline class Color, Plain boxes. */\n" +
            "val doc = \"value class Fake(val x: Int)\"\n" +
            "@JvmInline value class Ref private constructor(private val s: String)\n",
    )
    aliases.sources.from(src)
    aliases.run()
    assertEquals(
        "p.Foo boxed-nullable\np.FooAlias\np.FooAlias2\np.Inner\np.Ref\n",
        aliases.outputDir.get().asFile.resolve(KosabiAliasesTask.VALUE_CLASSES).readText(),
    )
  }

  @Test
  fun theUnreadableDeclarationsCheckReadsTheStubbedSiblingsLists() {
    val p = substitutionProject("kosabi.unreadableDeclarations=true\n")
    val abi = p.tasks.getByName("kosabiAbi") as KosabiAbiTask
    assertTrue(abi.unreadableDeclarations.get())
    // Every module publishes its own list for its consumers.
    val aliases = p.tasks.getByName("kosabiAliases") as KosabiAliasesTask
    assertEquals("top-levels.txt", aliases.topLevels.get().asFile.name)
    assertNotNull(
        p.configurations.getByName("apiElements").outgoing.variants.findByName("kosabiTopLevels"),
    )
  }

  @Test
  fun skeletonsAndSymbolIndexAreEmittedOnlyWhenRequested() {
    val off = substitutionProject("kosabi.unreadableDeclarations=false\n")
    val aliasesOff = off.tasks.getByName("kosabiAliases") as KosabiAliasesTask
    assertFalse(aliasesOff.emitSkeletons.get())
    val srcOff = off.projectDir.resolve("src/main/kotlin/Off.kt")
    srcOff.parentFile.mkdirs()
    srcOff.writeText("package p\nclass Off { fun m(): Int { return 1 } }\n")
    aliasesOff.sources.from(srcOff)
    aliasesOff.run()
    assertEquals("", aliasesOff.skeletonIndex.get().asFile.readText())

    val on =
        substitutionProject("kosabi.unreadableDeclarations=false\nkosabi.standInSelection=lazy\n")
    val aliasesOn = on.tasks.getByName("kosabiAliases") as KosabiAliasesTask
    assertTrue(aliasesOn.emitSkeletons.get())
    assertNotNull(
        on.configurations.getByName("apiElements").outgoing.variants.findByName("kosabiSkeletons"),
    )
    val srcOn = on.projectDir.resolve("src/main/kotlin/Collections.kt")
    srcOn.parentFile.mkdirs()
    srcOn.writeText(
        "package p\nclass Box { fun heavy(): Int { val x = 1; return x } }\nfun helper(): Int = 1\n",
    )
    aliasesOn.sources.from(srcOn)
    aliasesOn.run()
    val indexLines = aliasesOn.skeletonIndex.get().asFile.readLines()
    assertTrue(indexLines.first().startsWith("# sha256 "))
    val boxLine = indexLines.single { it.startsWith("C\tp\tBox\t") }
    assertTrue(indexLines.any { it.startsWith("F\tp\thelper\t") })
    val cols = boxLine.split('\t')
    assertEquals(srcOn.absolutePath, cols[3])
    assertEquals(srcOn.absolutePath, cols[4])
    assertEquals(emptyList<String>(), aliasesOn.skeletonsDir.get().asFile.list()?.toList())

    val unpacked =
        substitutionProject("kosabi.unreadableDeclarations=false\nkosabi.skeletonStandIns=true\n")
    val aliasesUnpacked = unpacked.tasks.getByName("kosabiAliases") as KosabiAliasesTask
    assertTrue(aliasesUnpacked.emitSkeletons.get())
    assertFalse(aliasesUnpacked.packSkeletons.get())
    val srcUnpacked = unpacked.projectDir.resolve("src/main/kotlin/Collections.kt")
    srcUnpacked.parentFile.mkdirs()
    srcUnpacked.writeText("package p\nclass Box { fun heavy(): Int { val x = 1; return x } }\n")
    aliasesUnpacked.sources.from(srcUnpacked)
    aliasesUnpacked.run()
    val unpackedLine =
        aliasesUnpacked.skeletonIndex.get().asFile.readLines().single {
          it.startsWith("C\tp\tBox\t")
        }
    val skFile = java.io.File(unpackedLine.split('\t')[3])
    assertEquals("Collections.kt", skFile.name)
    val unpackedText = skFile.readText()
    assertFalse(unpackedText.contains("val x = 1"))
    assertTrue(unpackedText.contains("{ throw Throwable() }"))
  }

  @Test
  fun aChainedAbiReadsEverySiblingAndGetsNoUnreadableDeclarations() {
    val p = substitutionProject("kosabi.unreadableDeclarations=true\nkosabi.mode=chained\n")
    val abi = p.tasks.getByName("kosabiAbi") as KosabiAbiTask
    assertFalse(abi.unreadableDeclarations.get())
  }

  @Test
  fun aWaveDraftGetsNoUnreadableDeclarations() {
    val p = substitutionProject("kosabi.unreadableDeclarations=true\nkosabi.mode=wave\n")
    val draft = p.tasks.getByName("kosabiDraft1") as KosabiAbiTask
    assertFalse(draft.unreadableDeclarations.get())
  }

  /**
   * `:cons` (mode [consumerMode]) depending on `:lib` (flat), `:cls` (class) and `:loose` (flat),
   * with the check on; every module carries KGP and the Kosabi plugin.
   */
  private fun siblingsBuild(consumerMode: String): Project {
    Files.writeString(tmpDir.resolve("gradle.properties"), "kosabi.unreadableDeclarations=true\n")
    Files.writeString(
        tmpDir.resolve("kosabi-modes.properties"),
        "lib=flat\ncls=class\nloose=flat\ncons=$consumerMode\n",
    )
    val jars = tmpDir.resolve("jars")
    Files.createDirectories(jars)
    Files.writeString(jars.resolve("stubsgen_k2.jar"), "")
    Files.writeString(jars.resolve("k2-jvm-abi-gen.jar"), "")
    val root = ProjectBuilder.builder().withProjectDir(tmpDir.toFile()).build()
    val projects =
        listOf("lib", "cls", "loose", "cons").map { name ->
          val dir = tmpDir.resolve(name)
          val src = dir.resolve("src/main/kotlin/$name")
          Files.createDirectories(src)
          Files.writeString(src.resolve("F.kt"), "package $name\nfun f(): Int = 1\n")
          val p =
              ProjectBuilder.builder()
                  .withName(name)
                  .withParent(root)
                  .withProjectDir(dir.toFile())
                  .build()
          p.pluginManager.apply("org.jetbrains.kotlin.jvm")
          p.pluginManager.apply(KosabiPlugin::class.java)
          p.extensions.getByType(KosabiExtension::class.java).pluginDir.set(jars.toFile())
          p
        }
    val cons = projects.last()
    for (dep in listOf(":lib", ":cls", ":loose")) {
      cons.dependencies.add("implementation", cons.dependencies.project(mapOf("path" to dep)))
    }
    for (p in projects) (p as org.gradle.api.internal.project.ProjectInternal).evaluate()
    return cons
  }

  /** The projects whose top-level lists the consumer's ABI reads. */
  private fun listOwners(cons: Project): List<String> {
    val abi = cons.tasks.getByName("kosabiAbi") as KosabiAbiTask
    return abi.topLevels.files.map { it.parentFile.parentFile.parentFile.name }.sorted()
  }

  @Test
  fun aFlatAbiReadsTheListsOfTheSiblingsItStubs() {
    // `:cls` keeps its class jar on the ABI classpath: the ABI compile reads it.
    assertEquals(listOf("lib", "loose"), listOwners(siblingsBuild("flat")))
  }

  @Test
  fun aSiblingTheModeNamesIsReadAndListsNothing() {
    assertEquals(listOf("loose"), listOwners(siblingsBuild("flat:lib")))
  }

  @Test
  fun readSkeletonIndexesMergesSiblingIndexesAndMapsRawPaths() {
    val idx1 = tmpDir.resolve("idx1.txt")
    val idx2 = tmpDir.resolve("idx2.txt")
    Files.writeString(
        idx1,
        listOf(
            "C\tdep.a\tWidget\t/sk/f0000/Widget.kt\t/raw/Widget.kt",
            "F\tdep.a\tmakeWidget\t/sk/f0000/Widget.kt\t/raw/Widget.kt",
            "J\tdep.a\tJavaHelper\t/raw/JavaHelper.java",
        )
            .joinToString("\n") + "\n",
    )
    Files.writeString(
        idx2,
        listOf(
            "P\tdep.b\tCONST_X\t/sk/f0001/Consts.kt\t/raw/Consts.kt",
            "C\tdep.a\tWidget\t/sk/f0000/Widget.kt\t/raw/Widget.kt",
        )
            .joinToString("\n") + "\n",
    )
    val merged =
        KosabiWorkAction.readSkeletonIndexes(setOf(idx1.toFile(), idx2.toFile(), tmpDir.toFile()))
    assertEquals(4, merged.lines.size)
    assertEquals("/sk/f0000/Widget.kt", merged.rawToSkeleton["/raw/Widget.kt"])
    assertEquals("/sk/f0001/Consts.kt", merged.rawToSkeleton["/raw/Consts.kt"])
    assertEquals(
        setOf("/raw/Widget.kt", "/raw/Consts.kt", "/raw/JavaHelper.java"),
        merged.rawPaths,
    )
    assertEquals(listOf("/raw/JavaHelper.java"), merged.javaPaths)
  }

  @Test
  fun lazySelectionWiresDepSkeletonsAndSupersedesStaticStandInList() {
    val p = substitutionProject("kosabi.standInSelection=lazy\nkosabi.mode=flatsi\n")
    val abi = p.tasks.getByName("kosabiAbi") as KosabiAbiTask
    assertEquals("lazy", abi.standInSelection.get())
    assertFalse(abi.skeletonStandIns.get())
    assertFalse(abi.standInList.isPresent)
  }

  @Test
  fun skeletonStandInsWiresSkeletonFlagAndKeepsStaticStandInList() {
    val p = substitutionProject("kosabi.skeletonStandIns=true\nkosabi.mode=flatsi\n")
    val abi = p.tasks.getByName("kosabiAbi") as KosabiAbiTask
    assertEquals("", abi.standInSelection.get())
    assertTrue(abi.skeletonStandIns.get())
    assertTrue(abi.standInList.isPresent)
  }
}

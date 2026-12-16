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
import org.gradle.api.GradleException
import org.gradle.api.Project
import org.gradle.api.attributes.LibraryElements
import org.gradle.api.internal.project.ProjectInternal
import org.gradle.testfixtures.ProjectBuilder
import org.jetbrains.kotlin.gradle.dsl.KotlinMultiplatformExtension
import org.junit.jupiter.api.AfterEach
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.BeforeEach
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.assertThrows
import org.junit.jupiter.api.io.TempDir

class KosabiMultiplatformTest {
  @TempDir lateinit var tmpDir: Path

  /** Jars carry the marker unless a test says otherwise; [probed] lists the probed jars. */
  private val probed = ArrayList<String>()

  @BeforeEach
  fun markedJars() {
    KosabiKmpAbi.probeForTests = { jar ->
      probed.add(jar.name)
      null
    }
  }

  @AfterEach
  fun realProbe() {
    KosabiKmpAbi.probeForTests = null
  }

  /** `:lib`, a multiplatform module with a JVM target, under a root whose modes file is [modes]. */
  private fun multiplatformLib(
      modes: String?,
      extra: Boolean = false,
      jvmSources: Boolean = true,
      extra2: Boolean = false,
  ): Project {
    val root = tmpDir.resolve("root")
    val common = root.resolve("lib/src/commonMain/kotlin/foo")
    val jvm = root.resolve("lib/src/jvmMain/kotlin/foo")
    Files.createDirectories(common)
    Files.createDirectories(jvm)
    Files.writeString(common.resolve("Common.kt"), "package foo\nexpect fun tag(): String\n")
    if (jvmSources) {
      Files.writeString(jvm.resolve("Jvm.kt"), "package foo\nactual fun tag(): String = \"j\"\n")
    }
    if (modes != null) Files.writeString(root.resolve("kosabi-modes.properties"), modes)
    val parent = ProjectBuilder.builder().withProjectDir(root.toFile()).build()
    val lib =
        ProjectBuilder.builder()
            .withName("lib")
            .withParent(parent)
            .withProjectDir(root.resolve("lib").toFile())
            .build()
    // No repositories here: keep the Kotlin plugin from adding the stdlib to the graph.
    lib.extensions.extraProperties.set("kotlin.stdlib.default.dependency", "false")
    lib.pluginManager.apply("org.jetbrains.kotlin.multiplatform")
    val jvmTarget = lib.extensions.getByType(KotlinMultiplatformExtension::class.java).jvm()
    if (extra) {
      val src = root.resolve("lib/src/jvmExtra/kotlin/foo")
      Files.createDirectories(src)
      Files.writeString(src.resolve("Extra.kt"), "package foo\nfun extra(): String = tag()\n")
      val e =
          jvmTarget.compilations.create("extra") {
            it.associateWith(jvmTarget.compilations.getByName("main"))
          }
      if (extra2) {
        jvmTarget.compilations.create("extra2") {
          it.associateWith(jvmTarget.compilations.getByName("main"))
          it.associateWith(e)
        }
      }
    }
    lib.pluginManager.apply(KosabiPlugin::class.java)
    (lib as ProjectInternal).evaluate()
    return lib
  }

  private fun requested(p: Project, configuration: String): String? {
    return p.configurations
        .getByName(configuration)
        .attributes
        .getAttribute(LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE)
        ?.name
  }

  @Test
  fun anUnlistedMultiplatformModuleKeepsTheStockBuild() {
    val lib = multiplatformLib(null)
    assertNull(lib.tasks.findByName("kosabiJvmAbi"))
    assertNull(requested(lib, "jvmCompileClasspath"))
    val variants = lib.configurations.getByName("jvmApiElements").outgoing.variants.names
    assertFalse(variants.contains("kosabiAbi"), variants.toString())
  }

  @Test
  fun aListedMultiplatformModulePublishesItsJvmTargetsAbi() {
    val lib = multiplatformLib("lib=abidep\n")
    val abi = lib.tasks.getByName("kosabiJvmAbi") as KosabiAbiTask
    assertEquals(KosabiPlugin.KOSABI_ABI, requested(lib, "jvmCompileClasspath"))
    val variants = lib.configurations.getByName("jvmApiElements").outgoing.variants.names
    assertTrue(
        variants.containsAll(
            listOf("kosabiAbi", "kosabiAbiJar", "kosabiAliases", "kosabiTopLevels"),
        ),
        variants.toString(),
    )
    val args = abi.compilerArgs.get()
    assertTrue(args.contains("-Xmulti-platform"), args.toString())
    assertTrue(
        args.any { it.startsWith("-Xfragments=") && it.contains("commonMain") },
        args.toString(),
    )
    assertTrue(args.contains("-Xfragment-refines=jvmMain:commonMain"), args.toString())
    val common = lib.file("src/commonMain/kotlin/foo/Common.kt").absolutePath
    assertTrue(
        abi.fragmentSources.get().contains("commonMain:$common"),
        abi.fragmentSources.get().toString(),
    )
    assertEquals("jvmMain", abi.defaultFragment.get())
    // The ABI reads the common sources too, not only the JVM target's own source set.
    assertTrue(abi.sources.files.any { it.absolutePath == common })
    assertTrue(
        lib.layout.buildDirectory.file("kosabi/jvm/abi.jar").get().asFile ==
            abi.abiJar.get().asFile,
    )
  }

  @Test
  fun aFurtherCompilationReadsItsFriendsAbiNotTheirClasses() {
    val lib = multiplatformLib("lib=abidep+extra\n", extra = true)
    val abi = lib.tasks.getByName("kosabiJvmExtraAbi") as KosabiAbiTask
    val mainAbi = (lib.tasks.getByName("kosabiJvmAbi") as KosabiAbiTask).abiJar.get().asFile
    val deps = abi.taskDependencies.getDependencies(abi).map { it.name }.toSet()
    assertTrue(deps.contains("kosabiJvmAbi"), deps.toString())
    assertFalse(deps.contains("compileKotlinJvm"), deps.toString())
    assertTrue(abi.classpath.files.contains(mainAbi), abi.classpath.files.toString())
    // Each compilation lists its own top-level declarations; two units never share the file.
    val mainList =
        (lib.tasks.getByName("kosabiJvmAliases") as KosabiAliasesTask).topLevels.get().asFile
    val extraList =
        (lib.tasks.getByName("kosabiJvmExtraAliases") as KosabiAliasesTask).topLevels.get().asFile
    assertEquals(lib.layout.buildDirectory.file("kosabi/jvm/top-levels.txt").get().asFile, mainList)
    assertEquals(
        lib.layout.buildDirectory.file("kosabi/jvm-extra/top-levels.txt").get().asFile,
        extraList,
    )
    assertFalse(
        abi.classpath.files.any { it.path.contains("classes/kotlin/jvm/main") },
        abi.classpath.files.toString(),
    )
    assertTrue(abi.compilerArgs.get().contains("-Xfriend-paths=" + mainAbi.absolutePath))
    val published =
        lib.configurations
            .getByName("jvmApiElements")
            .outgoing
            .variants
            .getByName("kosabiAbiJar")
            .artifacts
            .files
            .files
    assertEquals(2, published.size, published.toString())
  }

  @Test
  fun aFurtherCompilationIsListedAfterItsFriends() {
    val e =
        assertThrows<Exception> {
          multiplatformLib("lib=abidep+extra2,extra\n", extra = true, extra2 = true)
        }
    assertTrue(
        causes(e).any { it.message?.contains("list 'extra' before 'extra2'") == true },
        e.toString(),
    )
  }

  @Test
  fun furtherCompilationsInFriendOrderGetAbis() {
    val lib = multiplatformLib("lib=abidep+extra,extra2\n", extra = true, extra2 = true)
    assertTrue(lib.tasks.findByName("kosabiJvmExtra2Abi") != null)
  }

  @Test
  fun aMultiplatformModuleTakesNoStubbingMode() {
    val e = assertThrows<Exception> { multiplatformLib("lib=standin\n") }
    assertTrue(causes(e).any { it.message?.contains("not 'standin'") == true }, e.toString())
  }

  @Test
  fun aJvmTargetWithOnlyCommonSourcesGetsAnAbi() {
    val lib = multiplatformLib("lib=abidep\n", jvmSources = false)
    assertTrue(lib.tasks.findByName("kosabiJvmAbi") != null)
  }

  @Test
  fun aKotlinJvmModuleKeepsSourcesTheCompileAddsOutOfItsAbi() {
    val root = tmpDir.resolve("jvmgen")
    Files.createDirectories(root.resolve("src/main/kotlin"))
    Files.createDirectories(root.resolve("gen"))
    Files.writeString(root.resolve("src/main/kotlin/Foo.kt"), "fun f() = 1\n")
    Files.writeString(root.resolve("gen/Gen.kt"), "fun g() = 1\n")
    val p = ProjectBuilder.builder().withProjectDir(root.toFile()).build()
    p.pluginManager.apply("org.jetbrains.kotlin.jvm")
    p.pluginManager.apply(KosabiPlugin::class.java)
    (p.tasks.getByName("compileKotlin") as org.jetbrains.kotlin.gradle.tasks.KotlinCompile).source(
        root.resolve("gen").toFile(),
    )
    (p as ProjectInternal).evaluate()
    val abi = p.tasks.getByName("kosabiAbi") as KosabiAbiTask
    assertEquals(listOf("Foo.kt"), abi.sources.files.map { it.name })
  }

  @Test
  fun aMultiplatformAbiDoesNotStubItsSiblings() {
    val p = ProjectBuilder.builder().build()
    val jvm = tmpDir.resolve("Jvm.kt").toFile()
    val params = params(p, listOf("jvmMain:${jvm.absolutePath}"))
    params.completeClasspath.set(false)
    val e =
        assertThrows<GradleException> {
          Fragments.of(params, listOf(jvm), listOf(jvm.absolutePath))
        }
    assertTrue(e.message!!.contains("cannot stub its siblings"), e.message)
  }

  @Test
  fun classModeOnlyConsumes() {
    val lib = multiplatformLib("lib=class\n")
    assertNull(lib.tasks.findByName("kosabiJvmAbi"))
    assertEquals(KosabiPlugin.KOSABI_ABI, requested(lib, "jvmCompileClasspath"))
  }

  @Test
  fun anUnknownFurtherCompilationFails() {
    val e = assertThrows<Exception> { multiplatformLib("lib=abidep+nope\n") }
    assertTrue(
        causes(e).any { it.message?.contains("no further compilation 'nope'") == true },
        e.toString(),
    )
  }

  @Test
  fun abiDepSiblingsAreReadWholeNotStubbed() {
    val modes = java.util.Properties()
    modes.setProperty("a", "abidep")
    modes.setProperty("b", "abidep:x,y")
    modes.setProperty("c", "abidep+mainJdk7,mainJdk8")
    for (m in arrayOf("a", "b", "c")) {
      assertFalse(KosabiPlugin.hasKosabiAbi(modes, ":$m"), m)
    }
    assertFalse(KosabiPlugin.isAbiDep("abidepx"))
  }

  @Test
  fun furtherCompilationsFollowAPlus() {
    assertEquals(
        Pair("abidep", listOf("mainJdk7", "mainJdk8")),
        KosabiPlugin.splitCompilations("abidep+mainJdk7, mainJdk8"),
    )
    assertEquals(Pair("flat:a", emptyList<String>()), KosabiPlugin.splitCompilations("flat:a"))
  }

  @Test
  fun aKotlinJvmModuleHasNoFurtherCompilations() {
    val root = tmpDir.resolve("jvm")
    Files.createDirectories(root.resolve("src/main/kotlin"))
    Files.writeString(root.resolve("src/main/kotlin/Foo.kt"), "fun f() = 1\n")
    val p = ProjectBuilder.builder().withProjectDir(root.toFile()).build()
    p.pluginManager.apply("org.jetbrains.kotlin.jvm")
    p.pluginManager.apply(KosabiPlugin::class.java)
    p.extensions.getByType(KosabiExtension::class.java).mode.set("flat+extra")
    val e = assertThrows<Exception> { (p as ProjectInternal).evaluate() }
    assertTrue(
        causes(e).any { it.message?.contains("only a multiplatform JVM target") == true },
        e.toString(),
    )
  }

  @Test
  fun abidepOnAJarWithoutTheMarkerFails() {
    KosabiKmpAbi.probeForTests = { jar -> "${jar.name} carries no marker" }
    val e = assertThrows<Exception> { multiplatformLib("lib=abidep\n") }
    assertTrue(
        causes(e).any {
          it.message ==
              "kosabi: :lib: mode abidep on a multiplatform module needs Kosabi with the W4 " +
                  "fixes (kosabi-kmp-abi-v1): k2-jvm-abi-gen.jar carries no marker"
        },
        e.toString(),
    )
  }

  @Test
  fun onlyAbidepProbesTheJar() {
    multiplatformLib("lib=flat\n")
    multiplatformLib(null)
    assertEquals(emptyList<String>(), probed)
    multiplatformLib("lib=abidep\n")
    assertEquals(listOf("k2-jvm-abi-gen.jar"), probed)
  }

  private fun causes(e: Throwable): Sequence<Throwable> = generateSequence(e) { it.cause }

  private fun params(p: Project, fragmentSources: List<String>): KosabiWorkAction.Params {
    val params = p.objects.newInstance(KosabiWorkAction.Params::class.java)
    params.fragmentSources.set(fragmentSources)
    params.defaultFragment.set("jvmMain")
    params.completeClasspath.set(true)
    return params
  }

  @Test
  fun aRewrittenSourceKeepsTheFragmentOfTheSourceItStandsFor() {
    val p = ProjectBuilder.builder().build()
    val common = tmpDir.resolve("Common.kt").toFile()
    val jvm = tmpDir.resolve("Jvm.kt").toFile()
    val rewritten = tmpDir.resolve("star-imports/Common.kt").toString()
    val f =
        Fragments.of(
            params(p, listOf("commonMain:${common.absolutePath}", "jvmMain:${jvm.absolutePath}")),
            listOf(common, jvm),
            listOf(rewritten, jvm.absolutePath),
        )
    assertEquals(
        listOf(
            "-Xfragment-sources=commonMain:$rewritten,jvmMain:${jvm.absolutePath},jvmMain:/gen/Alias.kt",
        ),
        f.args(listOf(rewritten, jvm.absolutePath, "/gen/Alias.kt")),
    )
  }

  @Test
  fun aFragmentSourceTheAbiDoesNotReadFails() {
    val p = ProjectBuilder.builder().build()
    val jvm = tmpDir.resolve("Jvm.kt").toFile()
    val e =
        assertThrows<GradleException> {
          Fragments.of(
              params(p, listOf("commonMain:/src/Common.kt", "jvmMain:${jvm.absolutePath}")),
              listOf(jvm),
              listOf(jvm.absolutePath),
          )
        }
    assertTrue(e.message!!.contains("/src/Common.kt"), e.message)
  }

  @Test
  fun aKotlinJvmModuleGetsNoFragmentSources() {
    val p = ProjectBuilder.builder().build()
    val f = Fragments.of(params(p, emptyList()), emptyList(), emptyList())
    assertEquals(emptyList<String>(), f.args(listOf("/a.kt")))
  }
}

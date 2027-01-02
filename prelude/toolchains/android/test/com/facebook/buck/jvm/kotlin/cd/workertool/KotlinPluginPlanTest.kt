/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.kotlin.cd.workertool

import com.facebook.buck.cd.model.java.BuildTargetValue.Type
import com.facebook.buck.core.filesystems.AbsPath
import com.facebook.buck.jvm.core.BuildTargetValue
import com.facebook.buck.jvm.kotlin.cd.analytics.StepParam
import com.facebook.buck.jvm.kotlin.kotlinc.KotlinCompilerInvocation
import com.fasterxml.jackson.databind.JsonNode
import com.fasterxml.jackson.databind.ObjectMapper
import com.fasterxml.jackson.databind.node.ObjectNode
import com.google.common.collect.ImmutableList
import java.nio.file.Files
import java.nio.file.Path
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertThrows
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class KotlinPluginPlanTest {
  @get:Rule val folder = TemporaryFolder()
  private lateinit var root: Path
  private lateinit var scratch: Path
  private lateinit var declaration: KotlinPluginPlan.Declaration
  private lateinit var inventory: KotlinPluginPlan.Inventory
  private lateinit var arguments: List<String>

  @Before
  fun setUp() {
    root = folder.newFolder("execroot").toPath().toRealPath()
    scratch = root.resolve("scratch")
    declaration =
        KotlinPluginPlan.Declaration(
            TARGET,
            RULE,
            "2.5.0",
            listOf(
                artifact("worker", "worker.jar"),
                artifact("home", "kotlin.jar"),
                artifact("dep_tracker", "tracked/tracker.jar"),
                artifact("plugin", "plugin.jar"),
                artifact("plugin", "unused.jar"),
            ),
        )
    arguments =
        listOf(
            "-d",
            scratch.resolve("classes").toString(),
            "-classpath",
            "cp.jar",
            "-Xplugin=tracked/tracker.jar",
            "-P",
            DEP_OPTION + scratch.resolve("tracking.txt"),
            "-Xplugin=plugin.jar",
            "-language-version=2.5",
            "-api-version=2.5",
            "src.kt",
        )
    inventory = newInventory()
  }

  @Test
  fun bindsOrderWithoutPromotingInactiveDeclarations() {
    val plan = bind()
    assertEquals(listOf("tracked/tracker.jar", "plugin.jar"), plan.effectivePlugins.map { it.path })
    assertEquals(listOf("unused.jar"), plan.declaredNotPassed)
    assertEquals(listOf("kotlin.jar"), plan.kotlinHome.map { it.path })
    val reversed = arguments.toMutableList().apply { java.util.Collections.swap(this, 4, 7) }
    assertNotEquals(plan.argv, bind(argv = reversed).argv)
    assertNotEquals(plan.inputGeneration, bind(argv = reversed).inputGeneration)
  }

  @Test
  fun rejectsSameBasenameAtUndeclaredPath() {
    Files.writeString(root.resolve("tracker.jar"), "x")
    rejects(argument(4, "-Xplugin=tracker.jar"))
  }

  @Test
  fun rejectsMaterializedFileWithStaleSize() {
    Files.writeString(root.resolve("plugin.jar"), "changed")
    rejects(arguments)
  }

  @Test
  fun rejectsAmbiguousOwnerAtSamePath() {
    val ambiguous =
        declaration.copy(
            artifacts =
                declaration.artifacts +
                    KotlinPluginPlan.DeclaredArtifact(
                        "plugin",
                        "plugin.jar",
                        "other//producer:plugin (cfg:fixture#1234)",
                    ),
        )
    assertThrows(IllegalArgumentException::class.java) { bind(configured = ambiguous) }
  }

  @Test fun rejectsUnknownPluginForm() = rejects(argument(7, "-Xcompiler-plugin=plugin.jar"))

  @Test
  fun rejectsUnknownPluginOption() = rejects(argument(6, "plugin:buck_deps_tracker:unmodeled=1"))

  @Test fun rejectsOrphanPluginOption() = rejects(arguments.toMutableList().apply { removeAt(4) })

  @Test
  fun rejectsUnboundGeneratedClasspath() {
    Files.writeString(root.resolve("generated.jar"), "x")
    rejects(argument(3, "cp.jar:generated.jar"))
  }

  @Test
  fun rejectsWrongCompilerSite() {
    assertThrows(IllegalArgumentException::class.java) {
      bind(step = StepParam.KOSABI_STUBGEN, kind = Type.SOURCE_ONLY_ABI)
    }
  }

  @Test
  fun rejectsMissingExplicitApiVersion() = rejects(arguments.toMutableList().apply { removeAt(9) })

  @Test fun rejectsUnboundOutputPath() = rejects(argument(6, DEP_OPTION + root.resolve("src.kt")))

  @Test
  fun rejectsWrongRequestIdentity() {
    assertThrows(IllegalArgumentException::class.java) {
      bind(configured = declaration.copy(actionName = RULE + "_other"))
    }
  }

  @Test
  fun rejectsPostCaptureSameLengthByteReplacementWithUnchangedCasMetadata() {
    Files.writeString(root.resolve("plugin.jar"), "y")
    val error = assertThrows(IllegalArgumentException::class.java) { bind() }
    assertEquals("Materialized SHA-256 differs from Buck inventory: plugin.jar", error.message)
  }

  @Test
  fun rejectsConfiguredPluginRedirectToOtherInventoriedFile() {
    val path = root.resolve("plugin.jar")
    Files.delete(path)
    Files.createSymbolicLink(path, Path.of("unused.jar"))
    val error = assertThrows(IllegalArgumentException::class.java) { bind() }
    assertEquals("Input changed backing path: plugin.jar", error.message)
  }

  @Test
  fun rejectsSourceRedirectToAnotherInventoriedLeaf() = rejectsOperandRedirect("src.kt", "other.kt")

  @Test
  fun rejectsClasspathRedirectToAnotherInventoriedLeaf() =
      rejectsOperandRedirect("cp.jar", "unused.jar")

  private fun rejectsOperandRedirect(operand: String, target: String) {
    val path = root.resolve(operand)
    Files.delete(path)
    Files.createSymbolicLink(path, Path.of(target))
    val error = assertThrows(IllegalArgumentException::class.java) { bind() }
    assertEquals("Input changed backing path: $operand", error.message)
  }

  @Test
  fun rejectsSizeMismatchBeforeCapture() {
    val buck = newBuckInputs()
    Files.writeString(root.resolve("cp.jar"), "changed")
    val error = assertThrows(IllegalArgumentException::class.java) { capture(buck) }
    assertEquals("Materialized size differs from Buck input: cp.jar", error.message)
  }

  @Test
  fun rejectsUnlistedSourceBeforeCapture() {
    val buck = newBuckInputs(omitSourceRow = true)
    val error = assertThrows(IllegalArgumentException::class.java) { capture(buck) }
    assertEquals("Path is not covered by Buck input inventory: src.kt", error.message)
  }

  @Test
  fun rejectsMissingBuckDigestBeforeCapture() {
    val error =
        assertThrows(IllegalArgumentException::class.java) {
          newBuckInputs(omitSourceDigest = true)
        }
    assertEquals("Malformed or ambiguous Buck input: src.kt", error.message)
  }

  @Test
  fun rejectsSymlinkEscapeBeforeCapture() {
    val buck = newBuckInputs()
    val outside = folder.newFile("outside.jar").toPath()
    Files.writeString(outside, "x")
    val path = root.resolve("cp.jar")
    Files.delete(path)
    Files.createSymbolicLink(path, outside)
    val error = assertThrows(IllegalArgumentException::class.java) { capture(buck) }
    assertEquals("Not a regular execroot file: cp.jar", error.message)
  }

  @Test
  fun rejectsUnrecognizedCaptureBoundary() {
    val buck = newBuckInputs()
    val mapper = ObjectMapper()
    val witness = mapper.valueToTree<ObjectNode>(capture(buck))
    witness.remove("capture_trust_boundary")
    val error =
        assertThrows(IllegalArgumentException::class.java) {
          KotlinPluginPlan.Inventory(buck, mapper.writeValueAsBytes(witness))
        }
    assertEquals("Unknown Buck inventory capture trust boundary", error.message)
  }

  @Test
  fun rejectsWrongSoleOwnerWithIdenticalBytes() {
    val differentOwner =
        declaration.copy(
            artifacts =
                declaration.artifacts.map {
                  if (it.path == "plugin.jar")
                      it.copy(producer = "other//producer:plugin (cfg:fixture#1234)")
                  else it
                },
        )
    val error =
        assertThrows(IllegalArgumentException::class.java) { bind(configured = differentOwner) }
    assertEquals("Declaration differs from trusted Buck ownership", error.message)
  }

  @Test
  fun rejectsStaleEmittedPlanForSameTarget() {
    val old = bind()
    val current = bind(inputs = newInventory("cd" + FILE_DIGEST.drop(2), "y"))
    assertEquals(old.target, current.target)
    val bytes = KotlinPluginPlan.encodePlan(old)
    KotlinPluginPlan.verifyEffectivePluginPlan(bytes, old)
    val error =
        assertThrows(IllegalArgumentException::class.java) {
          KotlinPluginPlan.verifyEffectivePluginPlan(bytes, current)
        }
    assertEquals("Stale KotlinCD plugin plan generation", error.message)
  }

  @Test
  fun rejectsReorderedEmittedArgvEvenWithCurrentGeneration() {
    val expected = bind()
    val reordered = expected.copy(argv = expected.argv.reversed())
    val error =
        assertThrows(IllegalArgumentException::class.java) {
          KotlinPluginPlan.verifyEffectivePluginPlan(
              KotlinPluginPlan.encodePlan(reordered),
              expected,
          )
        }
    assertEquals(
        "KotlinCD plan differs from the trusted ordered arguments or provenance",
        error.message,
    )
  }

  @Test
  fun rejectsTamperedInventoryDigestAndEmittedOwner() {
    val expected = bind()
    val tamperedInventory = expected.copy(inventoryDigest = "0".repeat(64))
    val inventoryError =
        assertThrows(IllegalArgumentException::class.java) {
          KotlinPluginPlan.verifyEffectivePluginPlan(
              KotlinPluginPlan.encodePlan(tamperedInventory),
              expected,
          )
        }
    assertEquals("KotlinCD plan does not bind the trusted inventory", inventoryError.message)
    val forgedOwner =
        expected.copy(
            declarations =
                expected.declarations.map {
                  if (it.input.path == "plugin.jar")
                      it.copy(producer = "other//producer:plugin (cfg:fixture#1234)")
                  else it
                },
        )
    val ownerError =
        assertThrows(IllegalArgumentException::class.java) {
          KotlinPluginPlan.verifyEffectivePluginPlan(
              KotlinPluginPlan.encodePlan(forgedOwner),
              expected,
          )
        }
    assertEquals(
        "KotlinCD plan differs from the trusted ordered arguments or provenance",
        ownerError.message,
    )
  }

  private fun newInventory(
      compilerDigest: String = FILE_DIGEST,
      compilerBytes: String = "x",
  ): KotlinPluginPlan.Inventory {
    val buck = newBuckInputs(compilerDigest, compilerBytes)
    return KotlinPluginPlan.Inventory(buck, ObjectMapper().writeValueAsBytes(capture(buck)))
  }

  private fun capture(buck: KotlinPluginPlan.BuckInputs) =
      buck.capture(declaration, invocation(), scratch, listOf("command.json", "declaration.json"))

  private fun newBuckInputs(
      compilerDigest: String = FILE_DIGEST,
      compilerBytes: String = "x",
      omitSourceRow: Boolean = false,
      omitSourceDigest: Boolean = false,
  ): KotlinPluginPlan.BuckInputs {
    val inputs = listOf(
        "command.json",
        "declaration.json",
        "worker.jar",
        "kotlin.jar",
        "tracked/tracker.jar",
        "plugin.jar",
        "unused.jar",
        "src.kt",
        "other.kt",
        "cp.jar",
    )
        .map { name ->
          val file = root.resolve(name)
          Files.createDirectories(file.parent)
          Files.writeString(file, if (name == "kotlin.jar") compilerBytes else "x")
          buildMap {
            put("path", name)
            if (name != "src.kt" || !omitSourceDigest) {
              put("digest", if (name == "kotlin.jar") compilerDigest else FILE_DIGEST)
            }
          }
        }
        .filterNot { omitSourceRow && it["path"] == "src.kt" }
    return KotlinPluginPlan.BuckInputs(
        root,
        ObjectMapper().valueToTree<JsonNode>(mapOf("version" to 1, "digests" to inputs)),
    )
  }

  private fun bind(
      configured: KotlinPluginPlan.Declaration = declaration,
      argv: List<String> = arguments,
      step: StepParam = StepParam.KOTLINC,
      kind: Type = Type.LIBRARY,
      inputs: KotlinPluginPlan.Inventory = inventory,
  ): KotlinPluginPlan.Plan =
      KotlinPluginPlan.bind(
          inputs,
          scratch,
          configured,
          invocation(argv, step, kind),
          inputs.input("command.json"),
          inputs.input("declaration.json"),
      )

  private fun invocation(
      argv: List<String> = arguments,
      step: StepParam = StepParam.KOTLINC,
      kind: Type = Type.LIBRARY,
  ) = KotlinCompilerInvocation(
      BuildTargetValue(kind, RULE),
      step,
      argv,
      ImmutableList.of(AbsPath.of(root.resolve("kotlin.jar"))),
  )

  private fun argument(index: Int, value: String) =
      arguments.toMutableList().apply { set(index, value) }

  private fun rejects(argv: List<String>) {
    assertThrows(RuntimeException::class.java) { bind(argv = argv) }
  }

  private fun artifact(role: String, path: String) =
      KotlinPluginPlan.DeclaredArtifact(role, path, "test//producer:file (cfg:fixture#1234)")

  companion object {
    private const val RULE = "test//fixture:library"
    private const val TARGET = "$RULE (cfg:fixture#1234)"
    private const val DEP_OPTION = "plugin:buck_deps_tracker:out="
    private const val FILE_DIGEST =
        "abababababababababababababababababababababababababababababababab:1"
  }
}

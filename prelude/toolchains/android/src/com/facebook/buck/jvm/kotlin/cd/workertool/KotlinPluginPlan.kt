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

import com.facebook.buck.cd.model.kotlin.BuildKotlinCommand as CommandProto
import com.facebook.buck.core.build.execution.context.IsolatedExecutionContext
import com.facebook.buck.core.filesystems.RelPath
import com.facebook.buck.jvm.cd.command.BuildMode
import com.facebook.buck.jvm.cd.command.kotlin.BuildKotlinCommand
import com.facebook.buck.jvm.kotlin.KotlinStepsBuilder
import com.facebook.buck.jvm.kotlin.KotlincStep
import com.facebook.buck.jvm.kotlin.cd.analytics.KotlinCDAnalytics
import com.facebook.buck.jvm.kotlin.cd.analytics.KotlinCDLoggingContext
import com.facebook.buck.jvm.kotlin.cd.analytics.StepParam
import com.facebook.buck.jvm.kotlin.kotlinc.KotlinCompilerInvocation
import com.facebook.buck.util.ClassLoaderCache
import com.facebook.buck.util.Console
import com.facebook.buck.util.Verbosity
import com.fasterxml.jackson.annotation.JsonProperty
import com.fasterxml.jackson.databind.JsonNode
import com.fasterxml.jackson.databind.ObjectMapper
import com.google.protobuf.util.JsonFormat
import java.nio.file.Files
import java.nio.file.Path
import java.security.MessageDigest
import java.util.Optional
import java.util.TreeMap

/** Experimental one-shot library plan. This is a projection, not an admission or parity verdict. */
object KotlinPluginPlan {
  private const val APPLICABILITY =
      "plugin:com.facebook.kotlin.compilerplugins.kosabiapplicability:"
  private const val DEP_TRACKER = "plugin:buck_deps_tracker:"
  private const val CAPTURE_TRUST_BOUNDARY = "buck_v1_untagged_digest_size_plus_sha256_post_capture"
  private val json = ObjectMapper()

  data class DeclaredArtifact(val role: String, val path: String, val producer: String)

  data class Declaration(
      val target: String,
      val actionName: String,
      val kotlinVersion: String,
      val artifacts: List<DeclaredArtifact>,
  )

  data class Input(
      val path: String,
      val materializedPath: String,
      val digest: String,
      val sha256: String,
  )

  data class FileIdentity(val digest: String, val sha256: String)

  /** This input comes from the dedicated Buck inventory action, never from a candidate plan. */
  data class TrustedInventory(
      val schema: Int,
      @get:JsonProperty("capture_trust_boundary") val captureTrustBoundary: String,
      val declaration: Declaration,
      val backingPaths: Map<String, String>,
      val files: Map<String, FileIdentity>,
  )

  data class BoundArtifact(val role: String, val producer: String, val input: Input)

  data class Argument(val kind: String, val value: String, val inputs: List<Input> = emptyList())

  data class Plan(
      val schema: Int,
      val coverage: String,
      val target: String,
      val inputGeneration: String,
      val inventoryDigest: String,
      val compilerVersion: String,
      val step: StepParam,
      val kind: String,
      val argv: List<Argument>,
      val kotlinHome: List<Input>,
      val declarations: List<BoundArtifact>,
      val effectivePlugins: List<Input>,
      val declaredNotPassed: List<String>,
  )

  @JvmStatic
  fun main(args: Array<String>) {
    require(
        args.size ==
            when (args.firstOrNull()) {
              "inventory" -> 4
              "project" -> 5
              "verify" -> 6
              else -> error("Unknown KotlinCD plugin-plan operation")
            },
    ) {
      "Wrong KotlinCD plugin-plan argument count"
    }
    val root = Path.of("").toRealPath()
    val buck = BuckInputs(
        root,
        json.readTree(
            Path.of(requireNotNull(System.getenv("KOTLIN_PLUGIN_PLAN_INPUTS"))).toFile(),
        ),
    )
    val output = Path.of(args.last())
    val scratch = Path.of(requireNotNull(System.getenv("BUCK_SCRATCH_PATH")))
    require(!scratch.isAbsolute && scratch == scratch.normalize() && scratch.nameCount > 0) {
      "Invalid Buck scratch path"
    }
    val scratchRoot = root.resolve(scratch)
    if (args[0] == "inventory") {
      val command = buck.resolve(args[1])
      val declared = buck.resolve(args[2])
      val configured = readDeclaration(json.readTree(declared.local.toFile()))
      val invocation = project(command.local, RelPath.of(scratch))
      val witness = buck.capture(configured, invocation, scratchRoot, listOf(args[1], args[2]))
      json.writeValue(output.toFile(), witness)
      return
    }

    val inventory = Inventory(buck, Files.readAllBytes(buck.resolve(args[3]).local))
    val command = inventory.input(args[1])
    val declarationInput = inventory.input(args[2])
    val configured =
        readDeclaration(json.readTree(root.resolve(declarationInput.materializedPath).toFile()))
    val invocation = project(root.resolve(command.materializedPath), RelPath.of(scratch))
    val expected =
        bind(inventory, root.resolve(scratch), configured, invocation, command, declarationInput)
    val bytes =
        if (args[0] == "verify") {
          val candidate = Files.readAllBytes(buck.resolve(args[4]).local)
          verifyEffectivePluginPlan(candidate, expected)
          candidate
        } else {
          encodePlan(expected)
        }
    Files.write(output, bytes)
  }

  private fun readDeclaration(declaration: JsonNode): Declaration = Declaration(
      declaration.required("target").asText(),
      declaration.required("actionName").asText(),
      declaration.required("kotlinVersion").asText(),
      declaration.required("artifacts").map {
        DeclaredArtifact(
            it.required("role").asText(),
            it.required("path").asText(),
            it.required("producer").asText(),
        )
      },
  )

  fun encodePlan(plan: Plan): ByteArray = json.writeValueAsBytes(plan)

  /** [expected] must come from current Buck inputs, not from [candidate]. */
  fun verifyEffectivePluginPlan(candidate: ByteArray, expected: Plan) {
    val document = json.readTree(candidate)
    require(document.path("inputGeneration").asText() == expected.inputGeneration) {
      "Stale KotlinCD plugin plan generation"
    }
    require(document.path("inventoryDigest").asText() == expected.inventoryDigest) {
      "KotlinCD plan does not bind the trusted inventory"
    }
    require(candidate.contentEquals(encodePlan(expected))) {
      "KotlinCD plan differs from the trusted ordered arguments or provenance"
    }
  }

  fun project(commandPath: Path, scratch: RelPath): KotlinCompilerInvocation {
    val proto =
        CommandProto.newBuilder()
            .also { builder ->
              Files.newBufferedReader(commandPath).use { JsonFormat.parser().merge(it, builder) }
            }
            .buildCommand
    val options = proto.baseJarCommand.resolvedJavacOptions
    val extra = proto.kotlinExtraParams
    require(
        !options.hasJavaAnnotationProcessorParams() &&
            !options.hasStandardJavacPluginParams() &&
            !extra.shouldKotlincRunIncrementally &&
            !extra.shouldUseJvmAbiGen &&
            extra.libraryKspOptionsCount == 0 &&
            extra.friendPathsCount == 0 &&
            extra.applicabilityClasspathOriginsCount == 0,
    ) {
      "Unsupported generated or incremental KotlinCD inputs"
    }
    val command = BuildKotlinCommand.fromProto(proto, Optional.of(scratch))
    require(command.buildMode == BuildMode.LIBRARY) { "Unsupported KotlinCD build mode" }
    val analytics =
        object : KotlinCDAnalytics() {
          override fun log(context: KotlinCDLoggingContext) {}
        }
    val steps = KotlinStepsBuilder(command, null, analytics)
    val step =
        steps.steps.filterIsInstance<KotlincStep>().singleOrNull()
            ?: error("Expected exactly one Kotlin compiler site")
    return ClassLoaderCache().use { loaders ->
      IsolatedExecutionContext.of(
              loaders,
              Console(Verbosity.SILENT, System.out, System.err),
              steps.ruleCellRoot,
          )
          .use {
            step.projectLibraryInvocation(it)
          }
    }
  }

  fun bind(
      inventory: Inventory,
      scratch: Path,
      configured: Declaration,
      invocation: KotlinCompilerInvocation,
      command: Input,
      declaration: Input,
  ): Plan {
    require(configured == inventory.configured) {
      "Declaration differs from trusted Buck ownership"
    }
    val bound = bindInvocation(inventory.root, scratch, configured, invocation, inventory::input)
    val identity = listOf(3, inventory.digest, command, declaration, bound)
    return Plan(
        3,
        "nonincremental_library_projection_not_for_admission",
        configured.target,
        sha256(json.writeValueAsBytes(identity)),
        inventory.digest,
        configured.kotlinVersion,
        invocation.step,
        invocation.target.type.name,
        bound.arguments,
        bound.kotlinHome,
        bound.declarations,
        bound.effectivePlugins,
        bound.declaredNotPassed,
    )
  }

  private data class BoundInvocation(
      val arguments: List<Argument>,
      val kotlinHome: List<Input>,
      val declarations: List<BoundArtifact>,
      val effectivePlugins: List<Input>,
      val declaredNotPassed: List<String>,
  )

  private fun bindInvocation(
      root: Path,
      scratch: Path,
      configured: Declaration,
      invocation: KotlinCompilerInvocation,
      resolveInput: (String) -> Input,
  ): BoundInvocation {
    require(configured.kotlinVersion == "2.5.0") { "Unsupported Kotlin toolchain version" }
    require(invocation.target.isLibraryJar && invocation.step == StepParam.KOTLINC) {
      "Unsupported Kotlin compiler phase"
    }
    require(invocation.target.fullyQualifiedName == configured.actionName) {
      "KotlinCD command does not match the configured declaration"
    }
    val declarations =
        configured.artifacts.map {
          require(it.producer.isNotEmpty()) { "Missing configured producer: ${it.path}" }
          BoundArtifact(it.role, it.producer, resolveInput(it.path))
        }
    require(declarations.map { it.input.path }.toSet().size == declarations.size) {
      "Ambiguous configured producer"
    }
    require(
        declarations.all {
          it.role in setOf("home", "worker", "applicability", "dep_tracker", "plugin")
        },
    ) {
      "Unknown artifact role"
    }
    val plugins =
        declarations
            .filter { it.role in setOf("applicability", "dep_tracker", "plugin") }
            .associateBy { it.input.path }
    val kotlinHome = invocation.kotlinHomeLibraries.map { resolveInput(it.toString()) }
    val expectedHome =
        declarations.filter { it.role == "home" }.map { it.input }.sortedBy { it.path }
    require(kotlinHome.isNotEmpty() && kotlinHome == expectedHome) {
      "Kotlin home order or identity differs from declaration"
    }
    require(declarations.count { it.role == "worker" } == 1) {
      "Expected configured KotlinCD worker artifact"
    }
    val optionOwners = plugins.values.filter { it.role != "plugin" }.groupBy { it.role }
    val effective = linkedMapOf<String, Input>()
    val optionPlugins = mutableSetOf<String>()
    val versions = mutableSetOf<String>()
    val argv = invocation.arguments.iterator()
    val arguments = buildList {
      while (argv.hasNext()) {
        val token = argv.next()
        when {
          token.startsWith("-Xplugin=") -> {
            val input = resolveInput(token.removePrefix("-Xplugin="))
            require(input.path in plugins && effective.put(input.path, input) == null) {
              "Undeclared or repeated plugin: ${input.path}"
            }
            add(Argument("legacy_plugin", "-Xplugin=", listOf(input)))
          }
          token == "-P" -> {
            val option = operand(argv)
            require('=' in option) { "Missing plugin option value" }
            val key = option.substringBefore('=')
            val value = option.substringAfter('=')
            val role = if (key.startsWith(APPLICABILITY)) "applicability" else "dep_tracker"
            val owner =
                requireNotNull(optionOwners[role]?.singleOrNull()) {
                  "No unique configured owner for plugin option: $key"
                }
            optionPlugins.add(owner.input.path)
            add(Argument("literal", "-P"))
            add(Argument("option", key, listOf(owner.input)))
            add(
                when (key) {
                  APPLICABILITY + "source-root" -> {
                    require(Path.of(value) == root) {
                      "Unbound applicability source root"
                    }
                    Argument("root", "")
                  }
                  APPLICABILITY + "source-only-abi-classpath" -> classpath(resolveInput, value)
                  APPLICABILITY + "target-label" -> {
                    require(value == invocation.target.fullyQualifiedName) {
                      "Wrong applicability target"
                    }
                    Argument("literal", value)
                  }
                  APPLICABILITY + "source-root-prefix",
                  APPLICABILITY + "jvm-default-mode" -> Argument("literal", literal(value))
                  DEP_TRACKER + "out" -> output(scratch, value)
                  else -> error("Unknown plugin option: $key")
                },
            )
          }
          token in setOf("-d", "-classpath", "-module-name", "-jvm-target") -> {
            add(Argument("literal", token))
            val value = operand(argv)
            add(
                when (token) {
                  "-d" -> output(scratch, value)
                  "-classpath" -> classpath(resolveInput, value)
                  else -> Argument("literal", literal(value))
                },
            )
          }
          token == "-language-version=2.5" || token == "-api-version=2.5" -> {
            versions.add(token)
            add(Argument("literal", token))
          }
          token in setOf("-no-stdlib", "-Xreport-output-files", "-Xjspecify-annotations=strict") ->
              add(Argument("literal", token))
          else -> {
            require(!token.startsWith('-') && (token.endsWith(".kt") || token.endsWith(".java"))) {
              "Unsupported compiler argument: $token"
            }
            add(Argument("source", "", listOf(resolveInput(token))))
          }
        }
      }
    }
    require(versions == setOf("-language-version=2.5", "-api-version=2.5")) {
      "Both Kotlin 2.5 language and API versions must be explicit"
    }
    require(effective.keys.containsAll(optionPlugins)) { "Orphan compiler plugin option" }
    return BoundInvocation(
        arguments,
        kotlinHome,
        declarations,
        effective.values.toList(),
        plugins.keys.filterNot(effective::containsKey),
    )
  }

  data class MaterializedInput(
      val path: String,
      val backing: String,
      val digest: String,
      val local: Path,
  )

  class BuckInputs(val root: Path, metadata: JsonNode) {
    private val digests: Map<String, String> =
        TreeMap<String, String>().apply {
          require(metadata.path("version").asInt() == 1 && metadata.path("digests").isArray) {
            "Unknown Buck inventory schema"
          }
          for (row in metadata.path("digests")) {
            val path = row.path("path").textValue().orEmpty()
            val digest = row.path("digest").textValue().orEmpty()
            require(
                path.isNotEmpty() &&
                    digest.matches(Regex("[0-9a-f]+:[0-9]+")) &&
                    put(path, digest) == null,
            ) {
              "Malformed or ambiguous Buck input: $path"
            }
          }
        }

    /**
     * Buck v1 does not identify the digest algorithm. Capture trusts Buck's immutable
     * materialization, checks membership, confinement and size, and then pins the observed SHA-256.
     * SHA-256 detects byte changes after capture, not pre-capture same-length replacement.
     */
    fun capture(
        configured: Declaration,
        invocation: KotlinCompilerInvocation,
        scratch: Path,
        bindingPaths: List<String>,
    ): TrustedInventory {
      val files =
          digests.keys.associateWith { path ->
            val file = resolve(path)
            require(file.backing == path) {
              "Buck inventory leaf is not a materialized file: $path"
            }
            FileIdentity(file.digest, sha256(file.local))
          }
      val backingPaths = TreeMap<String, String>()
      fun captureInput(value: String): Input {
        val file = resolve(value)
        val previous = backingPaths.putIfAbsent(file.path, file.backing)
        require(previous == null || previous == file.backing) {
          "Input changed backing path during capture: ${file.path}"
        }
        return Input(file.path, file.backing, file.digest, files.getValue(file.backing).sha256)
      }
      bindingPaths.forEach { captureInput(it) }
      bindInvocation(root, scratch, configured, invocation, ::captureInput)
      return TrustedInventory(2, CAPTURE_TRUST_BOUNDARY, configured, backingPaths, files)
    }

    fun resolve(value: String): MaterializedInput {
      val path = Path.of(value)
      require(path == path.normalize()) { "Noncanonical input path: $path" }
      val lexical = root.resolve(path)
      require(lexical.startsWith(root) && lexical != root) { "Input outside execroot: $path" }
      // Buck inventories omit links; bind the logical path and the action-listed backing file.
      val materialized = lexical.toRealPath()
      require(materialized.startsWith(root) && Files.isRegularFile(materialized)) {
        "Not a regular execroot file: $path"
      }
      val logicalPath = root.relativize(lexical).toString()
      val materializedPath = root.relativize(materialized).toString()
      val digest =
          requireNotNull(digests[materializedPath]) {
            "Path is not covered by Buck input inventory: $logicalPath"
          }
      require(Files.size(materialized) == digest.substringAfterLast(':').toLong()) {
        "Materialized size differs from Buck input: $logicalPath"
      }
      return MaterializedInput(logicalPath, materializedPath, digest, materialized)
    }
  }

  class Inventory(private val buck: BuckInputs, trustedBytes: ByteArray) {
    val root: Path
      get() = buck.root

    val digest: String = sha256(trustedBytes)
    private val witness = json.readTree(trustedBytes)
    val configured: Declaration
    private val backingPaths: JsonNode
    private val files: JsonNode
    private val verified = mutableMapOf<String, String>()

    init {
      require(witness.path("schema").asInt() == 2) { "Unknown trusted Buck inventory schema" }
      require(witness.path("capture_trust_boundary").textValue() == CAPTURE_TRUST_BOUNDARY) {
        "Unknown Buck inventory capture trust boundary"
      }
      configured = readDeclaration(witness.required("declaration"))
      backingPaths = witness.required("backingPaths")
      files = witness.required("files")
      require(backingPaths.isObject && files.isObject) { "Missing trusted file inventory" }
    }

    fun input(value: String): Input {
      val file = buck.resolve(value)
      val backing =
          requireNotNull(backingPaths.path(file.path).textValue()) {
            "Unpinned input path: ${file.path}"
          }
      require(backing == file.backing) { "Input changed backing path: ${file.path}" }
      val expected =
          requireNotNull(files.get(file.backing)) {
            "Path is not covered by the trusted SHA-256 inventory: ${file.path}"
          }
      val expectedDigest = expected.required("digest").asText()
      val expectedSha = expected.required("sha256").asText()
      require(file.digest == expectedDigest) { "Stale Buck digest for ${file.path}" }
      // Repeated operands share a hash only within this one action's immutable input tree.
      val actual = verified.getOrPut(file.backing) { sha256(file.local) }
      require(actual == expectedSha) {
        "Materialized SHA-256 differs from Buck inventory: ${file.path}"
      }
      return Input(file.path, file.backing, file.digest, expectedSha)
    }
  }

  private fun sha256(bytes: ByteArray): String =
      MessageDigest.getInstance("SHA-256").digest(bytes).toHex()

  private fun sha256(path: Path): String {
    val digest = MessageDigest.getInstance("SHA-256")
    Files.newInputStream(path).use { stream ->
      val buffer = ByteArray(64 * 1024)
      while (true) {
        val count = stream.read(buffer)
        if (count < 0) break
        digest.update(buffer, 0, count)
      }
    }
    return digest.digest().toHex()
  }

  private fun ByteArray.toHex(): String = joinToString("") { "%02x".format(it) }

  private fun classpath(resolveInput: (String) -> Input, value: String): Argument = Argument(
      "classpath",
      "",
      value.split(':').map {
        require(it.isNotEmpty()) { "Empty classpath entry" }
        resolveInput(it)
      },
  )

  private fun output(scratch: Path, value: String): Argument {
    val path = Path.of(value)
    require(
        path.isAbsolute && path == path.normalize() && path.startsWith(scratch) && path != scratch,
    ) {
      "Output is not in KotlinCD scratch: $value"
    }
    return Argument("scratch", scratch.relativize(path).toString())
  }

  private fun literal(value: String): String {
    require(value.matches(Regex("[A-Za-z0-9_.-]+")) && !value.startsWith('-')) {
      "Unsupported operand: $value"
    }
    return value
  }

  private fun operand(argv: Iterator<String>): String {
    require(argv.hasNext()) { "Missing compiler operand" }
    return argv.next()
  }
}

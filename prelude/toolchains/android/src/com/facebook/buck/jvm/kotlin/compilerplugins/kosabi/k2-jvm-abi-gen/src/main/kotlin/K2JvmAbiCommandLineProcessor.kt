/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook

import org.jetbrains.kotlin.compiler.plugin.AbstractCliOption
import org.jetbrains.kotlin.compiler.plugin.CliOption
import org.jetbrains.kotlin.compiler.plugin.CliOptionProcessingException
import org.jetbrains.kotlin.compiler.plugin.CommandLineProcessor
import org.jetbrains.kotlin.config.CompilerConfiguration

@OptIn(org.jetbrains.kotlin.compiler.plugin.ExperimentalCompilerApi::class)
@SuppressWarnings("PackageLocationMismatch")
class K2JvmAbiCommandLineProcessor : CommandLineProcessor {
  companion object {
    const val COMPILER_PLUGIN_ID: String = "com.facebook.k2.jvm.abi.gen"

    /**
     * The version of the multiplatform and stdlib ABI fixes, which the `outputDir` option's value
     * description carries for plugins to probe: a jar without it writes ABIs of multiplatform
     * modules and the stdlib that differ from the full compile's. v1: the W4 series (multiplatform
     * fragments, `expect`/`actual` in kept inline bodies, `@JvmPackageName` donors, the compiler's
     * file order, the compiler's `.kotlin_module` package parts).
     */
    const val KOSABI_KMP_ABI_VERSION = "kosabi-kmp-abi-v1"

    val OUTPUT_PATH_OPTION: CliOption = CliOption(
        "outputDir",
        "<path> ($KOSABI_KMP_ABI_VERSION)",
        "Output path for generated files. This can be either a directory or a jar file.",
        true,
    )

    val EARLY_TERMINATION_OPTION: CliOption = CliOption(
        "earlyTermination",
        "<boolean>",
        "Whether we should terminate K2JvmAbiGen early. Default is false.",
        required = false,
    )

    val ENABLE_MIXED_COMPILATION: CliOption = CliOption(
        "enableMixedCompilation",
        "<boolean>",
        "Enable to translate Java sources into ABI. Default is false.",
        false,
    )

    val DEBUG_OUTPUT_OPTION: CliOption = CliOption(
        "debugOutput",
        "<boolean>",
        "Enable debug output for K2 ABI generation. Default is false.",
        false,
    )

    const val COMPOSE_PLUGIN_PATH_FRAGMENT: String = "compose-compiler-plugin"

    val ENABLE_COMPOSE_ABI_EMULATION_OPTION: CliOption = CliOption(
        "enableComposeAbiEmulation",
        "<boolean>",
        "Enable Compose ABI emulation. Default is false.",
        false,
    )

    val AST_PACKAGE_NAMES_OPTION: CliOption = CliOption(
        "astPackageNames",
        "<boolean>",
        "Read each source file's package from its AST instead of building a PSI stub tree for " +
            "it. Default is true; false reads it through the stub tree as before.",
        false,
    )

    val ABI_VALIDATION_MODE_OPTION: CliOption = CliOption(
        "abiValidationMode",
        "off|warn|error",
        "How to report ABI content that had to be repaired because a dependency was not on " +
            "the source-only ABI classpath. `warn` reports each repair as a compiler warning, " +
            "`error` fails the compilation instead of emitting a knowingly-wrong ABI. " +
            "Default is off: fbsource builds Kotlin with `-Werror`, so `warn` also fails the " +
            "compile and has to be opted into per target.",
        false,
    )

    val SHALLOW_CLASS_USAGE_OPTION: CliOption = CliOption(
        "shallowClassUsage",
        "<boolean>",
        "Record only directly-referenced classes in dep files, recursing into supertypes " +
            "for the target's own supertype chain only. Default is false.",
        false,
    )

    val SKIP_NON_ABI_BODIES_OPTION: CliOption = CliOption(
        "skipNonAbiBodies",
        "<boolean>",
        "Skip resolving the function, accessor, constructor and init bodies that the " +
            "source-only ABI never reads. Default is true; false restores full body resolution.",
        false,
    )

    val KEPT_BODY_STUB_CHECK_OPTION: CliOption = CliOption(
        "keptBodyStubCheck",
        "<boolean>",
        "Fail the source-only ABI when a kept inline body names a class that only a Kosabi " +
            "stub provides. Default is true; false turns the check off.",
        false,
    )

    val STUB_INFERRED_TYPE_CHECK_OPTION: CliOption = CliOption(
        "stubInferredTypeCheck",
        "<boolean>",
        "Fail the source-only ABI when a non-private declaration without a written type infers " +
            "its type from an expression that reads a Kosabi stub. Default is false.",
        false,
    )

    val UNREADABLE_IMPLICIT_TYPES_OPTION: CliOption = CliOption(
        "unreadableImplicitTypes",
        "<boolean>",
        "Fail the source-only ABI when a non-private declaration without a written type infers " +
            "its type from a call that an `unreadableDeclarations` entry could shadow. Default " +
            "is false.",
        false,
    )

    val STUBBED_VALUE_CLASSES_OPTION: CliOption = CliOption(
        "stubbedValueClasses",
        "<path>",
        "A file of `<package>.<simple name>` lines, one per value class (or typealias to one) of " +
            "the modules this compile may have only as Kosabi stubs. The ABI fails with " +
            "KOSABI_STUBBED_VALUE_CLASS when a non-private declaration's JVM name or descriptor " +
            "depends on a listed class that is a stub here. Without it, nothing is checked.",
        false,
    )

    val COMPOSABLE_INLINE_BODIES_OPTION: CliOption = CliOption(
        "composableInlineBodies",
        "<boolean>",
        "Keep the bodies of inline @Composable functions, lowered by the compilation's own " +
            "Compose compiler extension (Kotlin 2.4.21 with Compose ABI emulation only). " +
            "Default is false: such bodies fail the source-only ABI.",
        false,
    )

    val SERIALIZATION_LOWERING_OPTION: CliOption = CliOption(
        "serializationLowering",
        "<boolean>",
        "Run the kotlinx.serialization plugin's IR lowering, which adds the synthetic " +
            "deserialization constructor, `write\$Self` and cached serializers that a " +
            "`@Serializable` subclass in another module calls. Default is false: the ABI has " +
            "only the declarations of the plugin's frontend.",
        false,
    )

    val PRESERVE_DECLARATION_ORDER_OPTION: CliOption = CliOption(
        "preserveDeclarationOrder",
        "<boolean>",
        "Keep the members of each class in the order kotlinc generates them. Default is true; " +
            "false sorts them as jvm-abi-gen sorts a class ABI when its own " +
            "preserveDeclarationOrder option is not set.",
        false,
    )

    val UNCOMPUTED_APPLIER_SEVERITY_OPTION: CliOption = CliOption(
        "uncomputedApplierSeverity",
        "info|warning|error",
        "Severity for KOSABI_UNCOMPUTED_APPLIER diagnostics. Default is info: the lines " +
            "stay out of build output. `error` is for diagnostic builds whose stderr is " +
            "parsed: the warning level does not surface lines through buck on success, " +
            "so the driver fails the diagnostic compile iff an applier is uncomputed. " +
            "Never pass either on real builds.",
        false,
    )

    val STAND_IN_SOURCES_OPTION: CliOption = CliOption(
        "standInSources",
        "<path>",
        "A text file listing absolute paths of Kotlin and Java source files, one per line, that " +
            "stand in for the ABI of a dependency. They are resolved with the module's sources, " +
            "and their kept inline bodies are inlined into the module's kept bodies, but nothing " +
            "from them is emitted or validated.",
        false,
    )

    val STAND_IN_INDEX_OPTION: CliOption = CliOption(
        "standInIndex",
        "<path>",
        "A tab-separated symbol index (`C|F|P|J\\tpkg\\tname\\tskeletonPath[\\trawPath]`) of " +
            "dependency API skeletons loaded lazily on FIR symbol lookup without eagerly parsing " +
            "unreferenced dependency files.",
        false,
    )

    val LAZY_STAND_INS_OPTION: CliOption = CliOption(
        "lazyStandIns",
        "true|false",
        "Experimental. Resolve the implicit types and bodies of the stand-in sources only for the " +
            "stand-in files that the module needs whole: those declaring a kept inline body the " +
            "module inlines, or a supertype of a class of the module. Other implicit types are " +
            "resolved when the module reads them.",
        false,
    )

    val STAND_IN_CLASSES_DIR_OPTION: CliOption = CliOption(
        "standInClassesDir",
        "<path>",
        "Write the ABI classes of the Kotlin stand-in sources to this directory instead of " +
            "dropping them.",
        false,
    )

    val STAND_IN_JVM_DEFAULT_OPTION: CliOption = CliOption(
        "standInJvmDefault",
        "enable|no-compatibility|disable",
        "The `-jvm-default` mode that the stand-ins' own modules are compiled with. It decides " +
            "whether the module's classes delegate inherited stand-in interface member bodies to " +
            "`DefaultImpls`. Default: the module's own `-jvm-default` mode.",
        false,
    )

    val STAND_IN_JVM_DEFAULT_PATHS_OPTION: CliOption = CliOption(
        "standInJvmDefaultPaths",
        "<path>",
        "A file of `<mode> <path prefix>` lines (mode: enable|no-compatibility|disable): stand-ins " +
            "under a prefix follow that `-jvm-default` mode, the longest prefix first; the other " +
            "stand-ins follow `standInJvmDefault`. For stand-ins from modules compiled in different " +
            "modes.",
        false,
    )

    val DRAFT_OPTION: CliOption = CliOption(
        "draft",
        "true|false",
        "Write a draft ABI that consumers can resolve signatures against, even when the module's " +
            "dependencies are missing from the classpath: unresolved types and kept bodies that " +
            "name stub-only classes are reported as warnings, unresolved types are written as " +
            "`error.NonExistentClass` (and a placeholder class of that name is written), and an " +
            "inline function whose body cannot be kept gets a throwing body. Default is false.",
        false,
    )

    val UNKNOWN_RETURN_VALUE_STATUS_OPTION: CliOption = CliOption(
        "unknownReturnValueStatus",
        "mustUse|resolved",
        "What to do with an override whose return-value status depends on a member that is not " +
            "on the source-only ABI classpath, so that a class-ABI build can write another " +
            "status. `mustUse` writes `MustUse`, never laxer than the class ABI, and reports it " +
            "only under `abiValidationMode`. `resolved` writes the status this compile resolved, " +
            "which takes the hidden member to have the default status of its module: exact where " +
            "the providing module does not enable `-Xreturn-value-checker`, possibly laxer than " +
            "the class ABI where it does. Where this compile sees that it does (a stand-in " +
            "source of the hidden class's package carries `@MustUseReturnValues` or " +
            "`@IgnorableReturnValue`, or a readable class between the override and the hidden " +
            "member has a member of its own that is `MustUse` or `ExplicitlyIgnorable`), " +
            "`resolved` writes the `mustUse` status and reports a warning (an error under " +
            "`abiValidationMode=error`, unless `draft=true`). Default is `mustUse`.",
        false,
    )

    /**
     * The version of the `unreadableDeclarations` rules, which the option's value description
     * carries for plugins to probe. v2: an entry that lists the declaration a call resolved to does
     * not refuse the body.
     */
    const val UNREADABLE_DECLARATIONS_VERSION = "kosabi-unreadable-v2"

    val UNREADABLE_DECLARATIONS_OPTION: CliOption = CliOption(
        "unreadableDeclarations",
        "<path> ($UNREADABLE_DECLARATIONS_VERSION)",
        "A file of `<package> <kind> <name> [<min>-<max|*>] [ctx=<n>]` lines (kind: " +
            "fun|ext-fun|val|ext-val; package `<root>` for the root package) naming the top-level " +
            "functions and properties of the module's dependencies that this compile cannot " +
            "read. For a function, `<min>` counts the value parameters without a default other " +
            "than a vararg and `<max>` all of them (`*` with a vararg); without them it takes any " +
            "arguments. `ctx=<n>` counts context parameters and is not checked. A kept inline " +
            "body with a call or property read that resolves to a top-level declaration while a " +
            "listed one of the same name, kind and a shape that takes the call's arguments sits " +
            "in a scope that resolution searches no later (an explicit import, the file's " +
            "package, a star import) is not kept: the full compile may resolve that call to the " +
            "listed declaration. When the call resolves to a dependency's declaration, one line " +
            "with its package, name, kind and shape (or no shape) is taken to list it and is " +
            "skipped; every line counts as a separate declaration. Without it, nothing changes.",
        false,
    )

    val INEXACT_TYPES_FILE_OPTION: CliOption = CliOption(
        "inexactTypesFile",
        "<path>",
        "Write to this file, one sorted line each, the module's declarations without a written " +
            "type (functions with an expression body and properties, any visibility) whose type " +
            "the source-only ABI may not compute exactly: the type, or the expression it is " +
            "inferred from, holds an error or names a class that this compile cannot resolve or " +
            "has only as a Kosabi stub, or the type is inferred from such a declaration. A line " +
            "is `<package> <fun|val|var> <name> <owner class or -> <source path>` (package " +
            "`<root>` for the root package), with `%` and whitespace percent-encoded in each " +
            "field. The source path is relative to the longest directory source root that " +
            "contains the file, else to the longest `inexactTypesSourceRoots` entry, else " +
            "absolute. A type written on the getter counts as written. Any earlier file is " +
            "deleted first; the file is written, empty when there is no such declaration, when " +
            "the frontend completes. When a declaration cannot be inspected, the compile fails " +
            "with `KOSABI_INEXACT_TYPES_FAILED` and writes no file.",
        false,
    )

    val INEXACT_TYPES_SOURCE_ROOTS_OPTION: CliOption = CliOption(
        "inexactTypesSourceRoots",
        "<path>",
        "A file of directories, one per line, that `inexactTypesFile` source paths are relative " +
            "to when no directory source root contains the file.",
        false,
    )

    val STUBSGEN_DIR_OPTION: CliOption = CliOption(
        "stubsgenDir",
        "<path>",
        "Experimental. Run Kosabi stubgen in this compile, on the sources it parses anyway, and " +
            "write the stub sources to this directory (stubgen's `stubsgen-dir`). The ABI reads " +
            "them after the module's sources, and the stub classes (`stubsClassDir`) after the " +
            "classpath, as when stubgen runs as its own compile. Default: off.",
        false,
    )

    val STUBS_CLASS_DIR_OPTION: CliOption = CliOption(
        "stubsClassDir",
        "<path>",
        "With `stubsgenDir`: the directory of the stub classes (stubgen's `stubs-class-dir`).",
        false,
    )

    val STUBSGEN_SKIP_JAVA_IMPORTS_OPTION: CliOption = CliOption(
        "stubsgenSkipJavaImports",
        "true|false",
        "With `stubsgenDir`: stubgen's `skip-java-imports`. Default: false.",
        false,
    )
  }

  override val pluginId: String
    get() = COMPILER_PLUGIN_ID

  override val pluginOptions: Collection<CliOption>
    get() = listOf(
        // First, so that no earlier option's failure leaves a report from an earlier compile.
        INEXACT_TYPES_FILE_OPTION,
        OUTPUT_PATH_OPTION,
        EARLY_TERMINATION_OPTION,
        ENABLE_MIXED_COMPILATION,
        DEBUG_OUTPUT_OPTION,
        ENABLE_COMPOSE_ABI_EMULATION_OPTION,
        AST_PACKAGE_NAMES_OPTION,
        ABI_VALIDATION_MODE_OPTION,
        SHALLOW_CLASS_USAGE_OPTION,
        SKIP_NON_ABI_BODIES_OPTION,
        KEPT_BODY_STUB_CHECK_OPTION,
        STUB_INFERRED_TYPE_CHECK_OPTION,
        UNREADABLE_IMPLICIT_TYPES_OPTION,
        STUBBED_VALUE_CLASSES_OPTION,
        COMPOSABLE_INLINE_BODIES_OPTION,
        SERIALIZATION_LOWERING_OPTION,
        PRESERVE_DECLARATION_ORDER_OPTION,
        UNCOMPUTED_APPLIER_SEVERITY_OPTION,
        STAND_IN_SOURCES_OPTION,
        STAND_IN_INDEX_OPTION,
        STAND_IN_CLASSES_DIR_OPTION,
        LAZY_STAND_INS_OPTION,
        STAND_IN_JVM_DEFAULT_OPTION,
        STAND_IN_JVM_DEFAULT_PATHS_OPTION,
        DRAFT_OPTION,
        UNKNOWN_RETURN_VALUE_STATUS_OPTION,
        UNREADABLE_DECLARATIONS_OPTION,
        INEXACT_TYPES_SOURCE_ROOTS_OPTION,
        STUBSGEN_DIR_OPTION,
        STUBS_CLASS_DIR_OPTION,
        STUBSGEN_SKIP_JAVA_IMPORTS_OPTION,
    )

  override fun processOption(
      option: AbstractCliOption,
      value: String,
      configuration: CompilerConfiguration,
  ) {
    when (option) {
      OUTPUT_PATH_OPTION -> configuration.put(K2JvmAbiConfigurationKeys.OUTPUT_PATH, value)
      EARLY_TERMINATION_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.EARLY_TERMINATION, value == "true")
      ENABLE_MIXED_COMPILATION ->
          configuration.put(K2JvmAbiConfigurationKeys.ENABLE_MIXED_COMPILATION, value == "true")
      DEBUG_OUTPUT_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.DEBUG_OUTPUT, value == "true")
      ENABLE_COMPOSE_ABI_EMULATION_OPTION ->
          configuration.put(
              K2JvmAbiConfigurationKeys.ENABLE_COMPOSE_ABI_EMULATION,
              value == "true",
          )
      AST_PACKAGE_NAMES_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.AST_PACKAGE_NAMES, value != "false")
      ABI_VALIDATION_MODE_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.ABI_VALIDATION_MODE, value)
      SHALLOW_CLASS_USAGE_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.SHALLOW_CLASS_USAGE, value == "true")
      SKIP_NON_ABI_BODIES_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.SKIP_NON_ABI_BODIES, value != "false")
      KEPT_BODY_STUB_CHECK_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.KEPT_BODY_STUB_CHECK, value != "false")
      STUB_INFERRED_TYPE_CHECK_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.STUB_INFERRED_TYPE_CHECK, value == "true")
      UNREADABLE_IMPLICIT_TYPES_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.UNREADABLE_IMPLICIT_TYPES, value == "true")
      STUBBED_VALUE_CLASSES_OPTION ->
          configuration.put(
              K2JvmAbiConfigurationKeys.STUBBED_VALUE_CLASSES,
              try {
                java.io.File(value).readLines().map { it.trim() }.filter { it.isNotEmpty() }.toSet()
              } catch (e: java.io.IOException) {
                throw CliOptionProcessingException("stubbedValueClasses: cannot read `$value`: $e")
              },
          )
      COMPOSABLE_INLINE_BODIES_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.COMPOSABLE_INLINE_BODIES, value == "true")
      SERIALIZATION_LOWERING_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.SERIALIZATION_LOWERING, value == "true")
      PRESERVE_DECLARATION_ORDER_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.PRESERVE_DECLARATION_ORDER, value != "false")
      UNCOMPUTED_APPLIER_SEVERITY_OPTION -> {
        val severity = value.lowercase()
        if (severity != "info" && severity != "warning" && severity != "error") {
          throw CliOptionProcessingException(
              "Unknown uncomputedApplierSeverity: $value (expected info|warning|error)",
          )
        }
        configuration.put(K2JvmAbiConfigurationKeys.UNCOMPUTED_APPLIER_SEVERITY, severity)
      }
      STAND_IN_SOURCES_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.STAND_IN_SOURCES, value)
      STAND_IN_INDEX_OPTION -> configuration.put(K2JvmAbiConfigurationKeys.STAND_IN_INDEX, value)
      LAZY_STAND_INS_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.LAZY_STAND_INS, value.toBoolean())
      STAND_IN_CLASSES_DIR_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.STAND_IN_CLASSES_DIR, value)
      STAND_IN_JVM_DEFAULT_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.STAND_IN_JVM_DEFAULT, jvmDefaultMode(value))
      STAND_IN_JVM_DEFAULT_PATHS_OPTION ->
          configuration.put(
              K2JvmAbiConfigurationKeys.STAND_IN_JVM_DEFAULT_PATHS,
              java.io
                  .File(value)
                  .readLines()
                  .map { it.trim() }
                  .filter { it.isNotEmpty() }
                  .map {
                    val parts = it.split(Regex("\\s+"), limit = 2)
                    if (parts.size != 2) {
                      throw CliOptionProcessingException(
                          "standInJvmDefaultPaths: expected `<mode> <path prefix>`, got `$it`",
                      )
                    }
                    parts[1] to jvmDefaultMode(parts[0])
                  },
          )
      DRAFT_OPTION -> configuration.put(K2JvmAbiConfigurationKeys.DRAFT, value == "true")
      UNKNOWN_RETURN_VALUE_STATUS_OPTION -> {
        if (value != "mustUse" && value != "resolved") {
          throw CliOptionProcessingException(
              "Unknown unknownReturnValueStatus: $value (expected mustUse|resolved)",
          )
        }
        configuration.put(K2JvmAbiConfigurationKeys.UNKNOWN_RETURN_VALUE_STATUS, value)
      }
      UNREADABLE_DECLARATIONS_OPTION ->
          configuration.put(
              K2JvmAbiConfigurationKeys.UNREADABLE_DECLARATIONS,
              try {
                UnreadableDeclarations.parse(java.io.File(value).readLines())
              } catch (e: IllegalArgumentException) {
                throw CliOptionProcessingException("unreadableDeclarations: ${e.message}")
              },
          )
      INEXACT_TYPES_FILE_OPTION -> {
        try {
          deleteInexactTypesReport(value)
        } catch (e: IllegalStateException) {
          throw CliOptionProcessingException(
              e.message ?: "inexactTypesFile: cannot delete `$value`",
          )
        }
        configuration.put(K2JvmAbiConfigurationKeys.INEXACT_TYPES_FILE, value)
      }
      INEXACT_TYPES_SOURCE_ROOTS_OPTION ->
          configuration.put(
              K2JvmAbiConfigurationKeys.INEXACT_TYPES_SOURCE_ROOTS,
              try {
                java.io.File(value).readLines().map { it.trim() }.filter { it.isNotEmpty() }
              } catch (e: java.io.IOException) {
                throw CliOptionProcessingException(
                    "inexactTypesSourceRoots: cannot read `$value`: $e",
                )
              },
          )
      STUBSGEN_DIR_OPTION -> configuration.put(K2JvmAbiConfigurationKeys.STUBSGEN_DIR, value)
      STUBS_CLASS_DIR_OPTION -> configuration.put(K2JvmAbiConfigurationKeys.STUBS_CLASS_DIR, value)
      STUBSGEN_SKIP_JAVA_IMPORTS_OPTION ->
          configuration.put(K2JvmAbiConfigurationKeys.STUBSGEN_SKIP_JAVA_IMPORTS, value == "true")
      else -> throw CliOptionProcessingException("Unknown option: ${option.optionName}")
    }
  }

  private fun jvmDefaultMode(value: String): Boolean =
      when (value) {
        "enable",
        "no-compatibility" -> true
        "disable" -> false
        else ->
            throw CliOptionProcessingException(
                "Unknown -jvm-default mode: $value (expected enable|no-compatibility|disable)",
            )
      }
}

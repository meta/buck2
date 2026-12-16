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

/**
 * Gradle-only command-line options for `k2-jvm-abi-gen`.
 *
 * These options exist exclusively for the Kosabi Gradle plugin (flat/stand-in/draft ABIs,
 * in-process stubgen, unreadable-declaration checks, inexact-type reporting, and return-value
 * status handling) and are **not supported in Buck2**. Buck2 builds use the Buck-first core API in
 * [K2JvmAbiCommandLineProcessor] (`com.facebook.k2.jvm.abi.gen`) and reject this plugin ID and all
 * of its options in `KotlincStep`.
 */
@OptIn(org.jetbrains.kotlin.compiler.plugin.ExperimentalCompilerApi::class)
@SuppressWarnings("PackageLocationMismatch")
class K2JvmAbiGradleCommandLineProcessor : CommandLineProcessor {
  companion object {
    const val GRADLE_COMPILER_PLUGIN_ID: String = "com.facebook.k2.jvm.abi.gen.gradle"

    const val COMPILER_PLUGIN_ID: String = GRADLE_COMPILER_PLUGIN_ID

    val STUB_INFERRED_TYPE_CHECK_OPTION: CliOption = CliOption(
        "stubInferredTypeCheck",
        "<boolean>",
        "Gradle-only (not supported in Buck2). Fail the source-only ABI when a non-private " +
            "declaration without a written type infers its type from an expression that reads a " +
            "Kosabi stub. Default is false.",
        false,
    )

    val UNREADABLE_IMPLICIT_TYPES_OPTION: CliOption = CliOption(
        "unreadableImplicitTypes",
        "<boolean>",
        "Gradle-only (not supported in Buck2). Fail the source-only ABI when a non-private " +
            "declaration without a written type infers its type from a call that an " +
            "`unreadableDeclarations` entry could shadow. Default is false.",
        false,
    )

    val STUBBED_VALUE_CLASSES_OPTION: CliOption = CliOption(
        "stubbedValueClasses",
        "<path>",
        "Gradle-only (not supported in Buck2). A file of `<package>.<simple name>` lines, one " +
            "per value class (or typealias to one) of the modules this compile may have only as " +
            "Kosabi stubs. The ABI fails with KOSABI_STUBBED_VALUE_CLASS when a non-private " +
            "declaration's JVM name or descriptor depends on a listed class that is a stub here. " +
            "Without it, nothing is checked.",
        false,
    )

    val STAND_IN_SOURCES_OPTION: CliOption = CliOption(
        "standInSources",
        "<path>",
        "Gradle-only (not supported in Buck2). A text file listing absolute paths of Kotlin and " +
            "Java source files, one per line, that stand in for the ABI of a dependency. They " +
            "are resolved with the module's sources, and their kept inline bodies are inlined " +
            "into the module's kept bodies, but nothing from them is emitted or validated.",
        false,
    )

    val STAND_IN_INDEX_OPTION: CliOption = CliOption(
        "standInIndex",
        "<path>",
        "Gradle-only (not supported in Buck2). A tab-separated symbol index " +
            "(`C|F|P|J\\tpkg\\tname\\tskeletonPath[\\trawPath]`) of dependency API skeletons " +
            "loaded lazily on FIR symbol lookup without eagerly parsing unreferenced dependency " +
            "files.",
        false,
    )

    val LAZY_STAND_INS_OPTION: CliOption = CliOption(
        "lazyStandIns",
        "true|false",
        "Gradle-only (not supported in Buck2). Experimental. Resolve the implicit types and " +
            "bodies of the stand-in sources only for the stand-in files that the module needs " +
            "whole: those declaring a kept inline body the module inlines, or a supertype of a " +
            "class of the module. Other implicit types are resolved when the module reads them.",
        false,
    )

    val STAND_IN_CLASSES_DIR_OPTION: CliOption = CliOption(
        "standInClassesDir",
        "<path>",
        "Gradle-only (not supported in Buck2). Write the ABI classes of the Kotlin stand-in " +
            "sources to this directory instead of dropping them.",
        false,
    )

    val STAND_IN_JVM_DEFAULT_OPTION: CliOption = CliOption(
        "standInJvmDefault",
        "enable|no-compatibility|disable",
        "Gradle-only (not supported in Buck2). The `-jvm-default` mode that the stand-ins' own " +
            "modules are compiled with. It decides whether the module's classes delegate " +
            "inherited stand-in interface member bodies to `DefaultImpls`. Default: the module's " +
            "own `-jvm-default` mode.",
        false,
    )

    val STAND_IN_JVM_DEFAULT_PATHS_OPTION: CliOption = CliOption(
        "standInJvmDefaultPaths",
        "<path>",
        "Gradle-only (not supported in Buck2). A file of `<mode> <path prefix>` lines (mode: " +
            "enable|no-compatibility|disable): stand-ins under a prefix follow that " +
            "`-jvm-default` mode, the longest prefix first; the other stand-ins follow " +
            "`standInJvmDefault`. For stand-ins from modules compiled in different modes.",
        false,
    )

    val DRAFT_OPTION: CliOption = CliOption(
        "draft",
        "true|false",
        "Gradle-only (not supported in Buck2). Write a draft ABI that consumers can resolve " +
            "signatures against, even when the module's dependencies are missing from the " +
            "classpath: unresolved types and kept bodies that name stub-only classes are " +
            "reported as warnings, unresolved types are written as `error.NonExistentClass` " +
            "(and a placeholder class of that name is written), and an inline function whose " +
            "body cannot be kept gets a throwing body. Default is false.",
        false,
    )

    val UNKNOWN_RETURN_VALUE_STATUS_OPTION: CliOption = CliOption(
        "unknownReturnValueStatus",
        "mustUse|resolved",
        "Gradle-only (not supported in Buck2). What to do with an override whose return-value " +
            "status depends on a member that is not on the source-only ABI classpath, so that a " +
            "class-ABI build can write another status. `mustUse` writes `MustUse`, never laxer " +
            "than the class ABI, and reports it only under `abiValidationMode`. `resolved` " +
            "writes the status this compile resolved, which takes the hidden member to have the " +
            "default status of its module: exact where the providing module does not enable " +
            "`-Xreturn-value-checker`, possibly laxer than the class ABI where it does. Where " +
            "this compile sees that it does (a stand-in source of the hidden class's package " +
            "carries `@MustUseReturnValues` or `@IgnorableReturnValue`, or a readable class " +
            "between the override and the hidden member has a member of its own that is " +
            "`MustUse` or `ExplicitlyIgnorable`), `resolved` writes `MustUse`. It reports a " +
            "warning when set explicitly or when ABI validation is enabled (an error under " +
            "`abiValidationMode=error`, unless `draft=true`). If omitted, defaults to " +
            "`resolved` at language version 2.5 and later, and `mustUse` otherwise.",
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
        "Gradle-only (not supported in Buck2). A file of `<package> <kind> <name> [<min>-<max|*>] " +
            "[ctx=<n>]` lines (kind: fun|ext-fun|val|ext-val; package `<root>` for the root " +
            "package) naming the top-level functions and properties of the module's dependencies " +
            "that this compile cannot read. For a function, `<min>` counts the value parameters " +
            "without a default other than a vararg and `<max>` all of them (`*` with a vararg); " +
            "without them it takes any arguments. `ctx=<n>` counts context parameters and is not " +
            "checked. A kept inline body with a call or property read that resolves to a " +
            "top-level declaration while a listed one of the same name, kind and a shape that " +
            "takes the call's arguments sits in a scope that resolution searches no later (an " +
            "explicit import, the file's package, a star import) is not kept: the full compile " +
            "may resolve that call to the listed declaration. When the call resolves to a " +
            "dependency's declaration, one line with its package, name, kind and shape (or no " +
            "shape) is taken to list it and is skipped; every line counts as a separate " +
            "declaration. Without it, nothing changes.",
        false,
    )

    val INEXACT_TYPES_FILE_OPTION: CliOption = CliOption(
        "inexactTypesFile",
        "<path>",
        "Gradle-only (not supported in Buck2). Write to this file, one sorted line each, the " +
            "module's declarations without a written type (functions with an expression body and " +
            "properties, any visibility) whose type the source-only ABI may not compute exactly: " +
            "the type, or the expression it is inferred from, holds an error or names a class " +
            "that this compile cannot resolve or has only as a Kosabi stub, or the type is " +
            "inferred from such a declaration. A line is `<package> <fun|val|var> <name> <owner " +
            "class or -> <source path>` (package `<root>` for the root package), with `%` and " +
            "whitespace percent-encoded in each field. The source path is relative to the " +
            "longest directory source root that contains the file, else to the longest " +
            "`inexactTypesSourceRoots` entry, else absolute. A type written on the getter counts " +
            "as written. Any earlier file is deleted first; the file is written, empty when " +
            "there is no such declaration, when the frontend completes. When a declaration " +
            "cannot be inspected, the compile fails with `KOSABI_INEXACT_TYPES_FAILED` and " +
            "writes no file.",
        false,
    )

    val INEXACT_TYPES_SOURCE_ROOTS_OPTION: CliOption = CliOption(
        "inexactTypesSourceRoots",
        "<path>",
        "Gradle-only (not supported in Buck2). A file of directories, one per line, that " +
            "`inexactTypesFile` source paths are relative to when no directory source root " +
            "contains the file.",
        false,
    )

    val STUBSGEN_DIR_OPTION: CliOption = CliOption(
        "stubsgenDir",
        "<path>",
        "Gradle-only (not supported in Buck2). Experimental. Run Kosabi stubgen in this compile, " +
            "on the sources it parses anyway, and write the stub sources to this directory " +
            "(stubgen's `stubsgen-dir`). The ABI reads them after the module's sources, and the " +
            "stub classes (`stubsClassDir`) after the classpath, as when stubgen runs as its own " +
            "compile. Default: off.",
        false,
    )

    val STUBS_CLASS_DIR_OPTION: CliOption = CliOption(
        "stubsClassDir",
        "<path>",
        "Gradle-only (not supported in Buck2). With `stubsgenDir`: the directory of the stub " +
            "classes (stubgen's `stubs-class-dir`).",
        false,
    )

    val STUBSGEN_SKIP_JAVA_IMPORTS_OPTION: CliOption = CliOption(
        "stubsgenSkipJavaImports",
        "true|false",
        "Gradle-only (not supported in Buck2). With `stubsgenDir`: stubgen's " +
            "`skip-java-imports`. Default: false.",
        false,
    )
  }

  override val pluginId: String
    get() = GRADLE_COMPILER_PLUGIN_ID

  override val pluginOptions: Collection<CliOption>
    get() = listOf(
        // First, so that no later option's failure leaves a report from an earlier compile.
        INEXACT_TYPES_FILE_OPTION,
        STUB_INFERRED_TYPE_CHECK_OPTION,
        UNREADABLE_IMPLICIT_TYPES_OPTION,
        STUBBED_VALUE_CLASSES_OPTION,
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

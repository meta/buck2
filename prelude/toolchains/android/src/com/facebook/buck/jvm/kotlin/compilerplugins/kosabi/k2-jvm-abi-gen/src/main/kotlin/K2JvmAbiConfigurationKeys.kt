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

import org.jetbrains.kotlin.config.CompilerConfigurationKey

@SuppressWarnings("PackageLocationMismatch")
object K2JvmAbiConfigurationKeys {
  val OUTPUT_PATH: CompilerConfigurationKey<String> =
      CompilerConfigurationKey.create("output path for K2 JVM ABI generation")

  val EARLY_TERMINATION: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("early termination flag for K2 JVM ABI generation")

  val ENABLE_MIXED_COMPILATION: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("enable mixed compilation for K2 JVM ABI generation")

  val DEBUG_OUTPUT: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("debug output flag for K2 JVM ABI generation")

  val ENABLE_COMPOSE_ABI_EMULATION: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("enable Compose ABI emulation for K2 JVM ABI generation")

  val COMPOSE_SHAPE_DEFAULTS: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("write each undecided composable's shape default applier")

  val AST_PACKAGE_NAMES: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("read source packages from the AST, not PSI stub trees")

  val ABI_VALIDATION_MODE: CompilerConfigurationKey<String> =
      CompilerConfigurationKey.create("ABI validation mode for K2 JVM ABI generation")

  val SHALLOW_CLASS_USAGE: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("shallow class usage for K2 JVM ABI dep files")

  val SKIP_NON_ABI_BODIES: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("skip resolving bodies the source-only ABI never reads")

  val KEPT_BODY_STUB_CHECK: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("kept inline body stub-only class check")

  val STUB_INFERRED_TYPE_CHECK: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("implicit type inferred from a Kosabi stub check")

  val UNREADABLE_IMPLICIT_TYPES: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("implicit type inferred from a shadowable call check")

  /** See [K2JvmAbiGradleCommandLineProcessor.STUBBED_VALUE_CLASSES_OPTION]. */
  val STUBBED_VALUE_CLASSES: CompilerConfigurationKey<Set<String>> =
      CompilerConfigurationKey.create("value classes of modules this compile may have as stubs")

  val COMPOSABLE_INLINE_BODIES: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create(
          "keep inline @Composable bodies, lowered by the Compose plugin",
      )

  val SERIALIZATION_LOWERING: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("run the kotlinx.serialization IR lowering")

  val PRESERVE_DECLARATION_ORDER: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("keep ABI class members in the order kotlinc generates them")

  val UNCOMPUTED_APPLIER_SEVERITY: CompilerConfigurationKey<String> =
      CompilerConfigurationKey.create("severity for uncomputed-applier diagnostics")

  val STAND_IN_SOURCES: CompilerConfigurationKey<String> =
      CompilerConfigurationKey.create("file listing the dependency sources that stand in for ABIs")

  val STAND_IN_INDEX: CompilerConfigurationKey<String> =
      CompilerConfigurationKey.create(
          "symbol index of dependency API skeletons loaded lazily on FIR lookup",
      )

  val STAND_IN_CLASSES_DIR: CompilerConfigurationKey<String> =
      CompilerConfigurationKey.create("output directory for the ABI classes of stand-in sources")

  val LAZY_STAND_INS: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("resolve stand-in bodies only when the module reaches them")

  val STAND_IN_JVM_DEFAULT: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("stand-in interfaces compiled with JVM default methods")

  /** Per stand-in path prefix: whether that module's interfaces have JVM default methods. */
  val STAND_IN_JVM_DEFAULT_PATHS: CompilerConfigurationKey<List<Pair<String, Boolean>>> =
      CompilerConfigurationKey.create("-jvm-default modes of stand-in sources by path prefix")

  /**
   * `mustUse` or `resolved`, see
   * [K2JvmAbiGradleCommandLineProcessor.UNKNOWN_RETURN_VALUE_STATUS_OPTION].
   */
  val UNKNOWN_RETURN_VALUE_STATUS: CompilerConfigurationKey<String> =
      CompilerConfigurationKey.create(
          "what to do with a return-value status that depends on an unreadable member",
      )

  val DRAFT: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create(
          "write a draft ABI instead of failing on missing dependencies",
      )

  /** See [K2JvmAbiGradleCommandLineProcessor.STUBSGEN_DIR_OPTION]. */
  val STUBSGEN_DIR: CompilerConfigurationKey<String> =
      CompilerConfigurationKey.create(
          "directory of the stub sources that the ABI compile generates",
      )

  /** See [K2JvmAbiGradleCommandLineProcessor.STUBS_CLASS_DIR_OPTION]. */
  val STUBS_CLASS_DIR: CompilerConfigurationKey<String> =
      CompilerConfigurationKey.create(
          "directory of the stub classes that the ABI compile generates",
      )

  /** See [K2JvmAbiGradleCommandLineProcessor.STUBSGEN_SKIP_JAVA_IMPORTS_OPTION]. */
  val STUBSGEN_SKIP_JAVA_IMPORTS: CompilerConfigurationKey<Boolean> =
      CompilerConfigurationKey.create("in-process stubgen reads Java declarations only")

  /** See [K2JvmAbiGradleCommandLineProcessor.UNREADABLE_DECLARATIONS_OPTION]. */
  val UNREADABLE_DECLARATIONS: CompilerConfigurationKey<UnreadableDeclarations> =
      CompilerConfigurationKey.create("top-level declarations of unreadable dependencies")

  /** See [K2JvmAbiGradleCommandLineProcessor.INEXACT_TYPES_FILE_OPTION]. */
  val INEXACT_TYPES_FILE: CompilerConfigurationKey<String> =
      CompilerConfigurationKey.create("report of declarations whose implicit type may be inexact")

  /** See [K2JvmAbiGradleCommandLineProcessor.INEXACT_TYPES_SOURCE_ROOTS_OPTION]. */
  val INEXACT_TYPES_SOURCE_ROOTS: CompilerConfigurationKey<List<String>> =
      CompilerConfigurationKey.create(
          "source roots that inexact-types report paths are relative to",
      )
}

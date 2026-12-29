/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

@file:Suppress("PackageLocationMismatch")
@file:OptIn(
    org.jetbrains.kotlin.K1Deprecation::class,
    org.jetbrains.kotlin.psi.KtImplementationDetail::class,
)

package com.facebook

import org.jetbrains.kotlin.KtPsiSourceFile
import org.jetbrains.kotlin.KtSourceFile
import org.jetbrains.kotlin.cli.common.GroupedKtSources
import org.jetbrains.kotlin.cli.jvm.compiler.VfsBasedProjectEnvironment
import org.jetbrains.kotlin.cli.jvm.compiler.prepareIncrementalCompilationContextAndLibrariesClasspath
import org.jetbrains.kotlin.cli.parseTreeKind
import org.jetbrains.kotlin.cli.pipeline.jvm.JvmFrontendPipelinePhase
import org.jetbrains.kotlin.config.CompilerConfiguration
import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.session.IncrementalCompilationContext
import org.jetbrains.kotlin.jvm.environment.JvmClasspath
import org.jetbrains.kotlin.name.Name
import org.jetbrains.kotlin.psi.KtFile
import org.jetbrains.kotlin.psi.hmppModuleName
import org.jetbrains.kotlin.syntax.PsiParseTreeKind

fun prepareLibrariesScopeAndIncrementalContextCompat(
    projectEnvironment: VfsBasedProjectEnvironment,
    configuration: CompilerConfiguration,
    ktFiles: List<KtFile>,
): Pair<JvmClasspath, IncrementalCompilationContext?> =
    prepareIncrementalCompilationContextAndLibrariesClasspath(configuration, projectEnvironment)

fun prepareJvmSessionsCompat(
    ktFiles: List<KtFile>,
    rootModuleName: String,
    friendPaths: List<String>,
    librariesScope: JvmClasspath,
    configuration: CompilerConfiguration,
    projectEnvironment: VfsBasedProjectEnvironment,
    providerAndScopeForIncrementalCompilation: IncrementalCompilationContext?,
): List<Pair<FirSession, List<KtFile>>> {
  val libraryList =
      JvmFrontendPipelinePhase.createLibraryListForJvm(rootModuleName, configuration, friendPaths)
  val sources = GroupedKtSources(
      platformSources = ktFiles.map { KtPsiSourceFile(it) },
      commonSources = emptyList(),
      sourcesByModuleName =
          ktFiles
              .filter { it.hmppModuleName != null }
              .groupBy({ it.hmppModuleName!! }, { KtPsiSourceFile(it) as KtSourceFile })
              .mapValues { it.value.toSet() },
  )
  // Kotlin 2.5.20 gives each source session the syntax component of the configured parse tree
  // kind, which must match the raw FIR builder of its sources; these sources are PSI.
  val psiConfiguration = configuration.copy().apply { parseTreeKind = PsiParseTreeKind }
  return JvmFrontendPipelinePhase.prepareJvmSessions(
          sources,
          Name.special("<$rootModuleName>"),
          psiConfiguration,
          projectEnvironment,
          librariesScope,
          libraryList,
          incrementalCompilationContext = providerAndScopeForIncrementalCompilation,
      )
      .map { (session, files) ->
        session to files.mapNotNull { (it as? KtPsiSourceFile)?.psiFile as? KtFile }
      }
}

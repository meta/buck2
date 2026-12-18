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

package com.facebook

import com.facebook.buck.jvm.kotlin.compilerplugins.common.isStub
import org.jetbrains.kotlin.backend.common.extensions.IrGenerationExtension
import org.jetbrains.kotlin.backend.common.extensions.IrPluginContext
import org.jetbrains.kotlin.com.intellij.psi.PsiElement
import org.jetbrains.kotlin.fir.declarations.FirFunction
import org.jetbrains.kotlin.ir.declarations.IrModuleFragment
import org.jetbrains.kotlin.psi.KtFile

/**
 * [compute]'s result, or null with its exception recorded in [repairLog]. An [Error] propagates and
 * fails the compilation.
 */
fun <T> composeInferenceOrNull(repairLog: AbiGenRepairLog, compute: () -> T): T? =
    try {
      compute()
    } catch (e: Exception) {
      repairLog.recordFailedRepair("Compose applier inference", e.toString())
      null
    }

/**
 * Pipeline stage for Compose ABI emulation.
 *
 * Creates the [ComposeAbiEmulationExtension] which is registered as an [IrGenerationExtension]
 * during FIR-to-IR conversion. The extension runs before the IR sanitizer so that any
 * Compose-emulated declarations are present when non-ABI content is stripped.
 */
class ComposeAbiEmulationStage : AbiGenStage {
  override val name = "ComposeAbiEmulation"

  private var targetAnnotations: Map<PsiElement, ComposableTargetAnnotation> = emptyMap()
  private var delegatedTargets: (FirFunction) -> ComposableTargetAnnotation? = { null }
  private var defaultWrapperTargets:
      (FirFunction, ComposableTargetAnnotation?) -> ComposableTargetAnnotation? =
      { _, _ ->
        null
      }

  /**
   * Infers the applier annotations the Compose backend writes. Runs on the resolved FIR, before any
   * FIR cleanup rewrites function bodies. A failure leaves the stub without them, as before, and is
   * recorded in [repairLog].
   *
   * Runs through [decideAppliers], so the applicability rule predicts exactly what is emitted here.
   * With [shapeDefaults], a composable that code off the classpath leaves undecided carries its
   * shape's default; without, it carries no applier annotation. Returns the decided annotations
   * (also kept for [createExtension]). The members the compiler generates, which [decideAppliers]
   * never sees, are decided when IR generation reaches them; what they leave undecided, and their
   * failures, are recorded in [repairLog] too. What the inference reads besides the module's own
   * sources, those members' included, is recorded in [reads].
   */
  fun inferComposableTargets(
      analysisResults: FrontendOutputCompat,
      sourceFiles: List<KtFile>,
      repairLog: AbiGenRepairLog,
      shapeDefaults: Boolean = false,
      reads: ApplierInferenceReads? = null,
  ): Map<PsiElement, ComposableTargetAnnotation> {
    val stubPaths =
        sourceFiles.filter { it.isStub() }.map { it.viewProvider.virtualFile.path }.toSet()
    // Kotlin 2.5 disables inference (ComposeInferenceCompat): nothing is recorded, so an empty
    // diagnostic there proves nothing. Documented, not fixed, here.
    if (!COMPOSE_APPLIER_INFERENCE_SUPPORTED) return emptyMap()
    val output = analysisResults.outputs.lastOrNull() ?: return emptyMap()
    val files = analysisResults.outputs.flatMap { module -> module.fir }
    targetAnnotations =
        try {
          val decided = decideAppliers(
              output.session,
              files,
              stubPaths,
              shapeDefaults = shapeDefaults,
              reads = reads,
          )
          decided.notComputed.forEach(repairLog::recordUncomputedApplier)
          val delegation = ComposableTargetInference(output.session, stubPaths, reads = reads)
          delegatedTargets = { function ->
            generatedApplier(delegation, repairLog) { delegatedMemberAnnotation(function) }
          }
          defaultWrapperTargets = { function, memberAnnotation ->
            generatedApplier(delegation, repairLog) {
              if (memberAnnotation == null) defaultWrapperAnnotation(function)
              else openDefaultWrapperAnnotation(function, memberAnnotation)
            }
          }
          decided.annotations
        } catch (e: Exception) {
          repairLog.recordFailedRepair("Compose applier inference", e.toString())
          emptyMap()
        }
    return targetAnnotations
  }

  /**
   * The applier [compute] reads from [delegation] for a generated member. What [delegation] leaves
   * undecided is recorded in [repairLog], and so is a failure, which leaves the member without one.
   */
  private fun generatedApplier(
      delegation: ComposableTargetInference,
      repairLog: AbiGenRepairLog,
      compute: ComposableTargetInference.() -> ComposableTargetAnnotation?,
  ): ComposableTargetAnnotation? {
    val result = composeInferenceOrNull(repairLog) { delegation.compute() }
    for (entry in delegation.notComputed) {
      if (entry !in repairLog.uncomputedAppliers) repairLog.recordUncomputedApplier(entry)
    }
    delegation.notComputed.clear()
    return result
  }

  /** Create the IR generation extension to be registered during FIR-to-IR conversion. */
  fun createExtension(): IrGenerationExtension {
    return ComposeAbiEmulationExtension(targetAnnotations, delegatedTargets, defaultWrapperTargets)
  }

  /**
   * The extension that runs [ComposableTypeRewriter] again after the IR sanitizer, so the restored
   * inline bodies and the constructor delegations the sanitizer synthesizes are lowered too.
   */
  fun createCallSiteExtension(): IrGenerationExtension =
      object : IrGenerationExtension {
        override fun generate(moduleFragment: IrModuleFragment, pluginContext: IrPluginContext) {
          ComposableTypeRewriter(pluginContext).transform(moduleFragment)
        }
      }
}

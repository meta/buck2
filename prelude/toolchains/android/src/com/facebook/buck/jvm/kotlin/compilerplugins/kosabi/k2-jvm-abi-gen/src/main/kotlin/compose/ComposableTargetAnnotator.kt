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

import org.jetbrains.kotlin.KtFakeSourceElementKind
import org.jetbrains.kotlin.KtPsiSourceElement
import org.jetbrains.kotlin.backend.common.extensions.IrPluginContext
import org.jetbrains.kotlin.backend.common.lower.createIrBuilder
import org.jetbrains.kotlin.com.intellij.psi.PsiElement
import org.jetbrains.kotlin.fir.backend.FirMetadataSource
import org.jetbrains.kotlin.fir.declarations.FirDeclarationOrigin
import org.jetbrains.kotlin.fir.declarations.FirFunction
import org.jetbrains.kotlin.ir.IrElement
import org.jetbrains.kotlin.ir.declarations.IrFunction
import org.jetbrains.kotlin.ir.declarations.IrModuleFragment
import org.jetbrains.kotlin.ir.expressions.IrConst
import org.jetbrains.kotlin.ir.expressions.impl.IrConstImpl
import org.jetbrains.kotlin.ir.symbols.IrClassSymbol
import org.jetbrains.kotlin.ir.symbols.UnsafeDuringIrConstructionAPI
import org.jetbrains.kotlin.ir.types.classFqName
import org.jetbrains.kotlin.ir.util.constructors
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name

/**
 * Writes the applier annotations [ComposableTargetInference] inferred onto the module's IR
 * declarations, as the Compose backend does: on the declaration and as metadata-visible, so both
 * the class file and `kotlin.Metadata` carry them.
 */
@OptIn(UnsafeDuringIrConstructionAPI::class)
internal class ComposableTargetAnnotator(
    private val pluginContext: IrPluginContext,
    private val annotations: Map<PsiElement, ComposableTargetAnnotation>,
    private val delegated: (FirFunction) -> ComposableTargetAnnotation? = { null },
    /** The wrapper's applier, from the member and the annotation written on it, if any. */
    private val defaultWrappers:
        (FirFunction, ComposableTargetAnnotation?) -> ComposableTargetAnnotation? =
        { _, _ ->
          null
        },
) {
  private val targetClass by lazy { pluginContext.referenceClass(COMPOSABLE_TARGET) }
  private val openTargetClass by lazy { pluginContext.referenceClass(COMPOSABLE_OPEN_TARGET) }
  private val inferredTargetClass by lazy {
    pluginContext.referenceClass(COMPOSABLE_INFERRED_TARGET)
  }
  // A runtime without it (before Compose 1.13) gets no constraints, as from the backend.
  private val inferredTargetConstraintsClass by lazy {
    pluginContext.referenceClass(COMPOSABLE_INFERRED_TARGET_CONSTRAINTS)
  }

  fun transform(moduleFragment: IrModuleFragment) {
    // The backend only infers when the runtime declares all three annotations.
    if (targetClass == null || openTargetClass == null || inferredTargetClass == null) return
    moduleFragment.accept(
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            if (element is IrFunction) annotate(element)
            element.acceptChildren(this, null)
          }
        },
        null,
    )
  }

  private fun annotate(function: IrFunction) {
    val fir = (function.metadata as? FirMetadataSource.Function)?.fir ?: return
    val annotation =
        if (fir.origin == FirDeclarationOrigin.Delegated) {
          delegated(fir) ?: return
        } else {
          sourceAnnotation(fir) ?: return
        }
    write(function, annotation)
  }

  private fun sourceAnnotation(fir: FirFunction): ComposableTargetAnnotation? {
    val source = fir.source as? KtPsiSourceElement ?: return null
    // A declaration the compiler generates, like a data class's `copy`, shares the PSI of what it
    // is generated from, and the backend infers none.
    if (source.kind is KtFakeSourceElementKind) return null
    return annotations[source.psi]
  }

  /**
   * Writes the applier the backend infers for [wrapper], the `ComposeDefaultImpls` wrapper of
   * [member], in place of the inferred applier [wrapper] copies from [member]: the backend infers
   * the wrapper, whose body calls [member], in the wrapper's own parameter order.
   */
  fun annotateDefaultWrapper(wrapper: IrFunction, member: IrFunction) {
    if (!COMPOSE_APPLIER_INFERENCE_SUPPORTED) return
    if (targetClass == null || openTargetClass == null || inferredTargetClass == null) return
    val fir = (member.metadata as? FirMetadataSource.Function)?.fir ?: return
    val memberAnnotation = sourceAnnotation(fir)
    if (memberAnnotation != null) {
      wrapper.annotations =
          wrapper.annotations.filterNot {
            it.type.classFqName in INFERRED_APPLIER_ANNOTATIONS
          }
    }
    write(wrapper, defaultWrappers(fir, memberAnnotation) ?: return)
  }

  private fun write(function: IrFunction, annotation: ComposableTargetAnnotation) {
    // In the order the backend writes them (`Item.toAnnotations`, `Scheme.toAnnotations`).
    val written: List<Pair<IrClassSymbol?, List<IrConst>>> =
        when (annotation) {
          is ComposableTargetAnnotation.Target ->
              listOf(targetClass to listOf(string(annotation.applier)))
          is ComposableTargetAnnotation.OpenTarget ->
              listOf(openTargetClass to listOf(int(annotation.index)))
          is ComposableTargetAnnotation.ConstrainedTarget ->
              listOfNotNull(
                  (openTargetClass to listOf(int(annotation.index))).takeIf {
                    annotation.index >= 0
                  },
              ) + annotation.appliers.map { targetClass to listOf(string(it)) }
          is ComposableTargetAnnotation.InferredTarget ->
              listOfNotNull(
                  inferredTargetClass to listOf(string(annotation.scheme)),
                  if (annotation.hasConstraints) {
                    inferredTargetConstraintsClass?.let {
                      it to listOf(string(annotation.positional), string(annotation.indexed))
                    }
                  } else {
                    null
                  },
              )
        }
    for ((annotationClass, values) in written) {
      val constructor = annotationClass?.constructors?.singleOrNull() ?: return
      val irAnnotation =
          pluginContext.irBuiltIns.createIrBuilder(function.symbol).run {
            irAnnotationCompat(constructor, emptyList()).apply {
              values.forEachIndexed { index, value -> arguments[index] = value }
            }
          }
      // A function the emulation generates, like the default wrapper, has no metadata to carry it.
      if (function.metadata == null) {
        function.annotations += irAnnotation
        continue
      }
      pluginContext.metadataDeclarationRegistrar.addMetadataVisibleAnnotationsToElement(
          function,
          irAnnotation,
      )
    }
  }

  internal fun string(value: String): IrConst =
      IrConstImpl.string(-1, -1, pluginContext.irBuiltIns.stringType, value)

  private fun int(value: Int): IrConst =
      IrConstImpl.int(-1, -1, pluginContext.irBuiltIns.intType, value)

  internal companion object {
    private val RUNTIME = FqName("androidx.compose.runtime")
    val COMPOSABLE_TARGET = ClassId(RUNTIME, Name.identifier("ComposableTarget"))
    val COMPOSABLE_OPEN_TARGET = ClassId(RUNTIME, Name.identifier("ComposableOpenTarget"))
    val COMPOSABLE_INFERRED_TARGET = ClassId(RUNTIME, Name.identifier("ComposableInferredTarget"))
    val COMPOSABLE_INFERRED_TARGET_CONSTRAINTS =
        ClassId(RUNTIME, Name.identifier("ComposableInferredTargetConstraints"))
    /**
     * The applier annotation classes the backend looks up to write what abi-gen infers: a runtime
     * that gains or loses one gives another ABI, so the class-usage report names them.
     */
    val WRITTEN_APPLIER_ANNOTATION_CLASSES = listOf(
        COMPOSABLE_TARGET,
        COMPOSABLE_OPEN_TARGET,
        COMPOSABLE_INFERRED_TARGET,
        COMPOSABLE_INFERRED_TARGET_CONSTRAINTS,
    )
    val INFERRED_APPLIER_ANNOTATIONS = setOf(
        COMPOSABLE_TARGET,
        COMPOSABLE_OPEN_TARGET,
        COMPOSABLE_INFERRED_TARGET,
        COMPOSABLE_INFERRED_TARGET_CONSTRAINTS,
    )
        .map { it.asSingleFqName() }
  }
}

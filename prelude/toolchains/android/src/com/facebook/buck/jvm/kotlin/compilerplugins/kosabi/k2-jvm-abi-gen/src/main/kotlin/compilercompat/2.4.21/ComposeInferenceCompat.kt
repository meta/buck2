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

import androidx.compose.compiler.plugins.kotlin.inference.ErrorReporter
import androidx.compose.compiler.plugins.kotlin.inference.Item
import androidx.compose.compiler.plugins.kotlin.inference.Open
import androidx.compose.compiler.plugins.kotlin.inference.Scheme
import androidx.compose.compiler.plugins.kotlin.inference.Token
import org.jetbrains.kotlin.fir.expressions.FirExpression
import org.jetbrains.kotlin.fir.expressions.FirFunctionTypeConversionExpression

/** Whether abi-gen infers the Compose applier annotations with this compiler. */
const val COMPOSE_APPLIER_INFERENCE_SUPPORTED = true

/** The expression a function-type conversion wraps. */
internal fun functionTypeConversionArgument(expression: FirExpression): FirExpression? =
    (expression as? FirFunctionTypeConversionExpression)?.expression

internal fun Scheme.serializeCompat(): String = serialize()

/**
 * The `@ComposableInferredTarget` the backend writes for [this]. This compiler writes no applier
 * constraints.
 */
internal fun Scheme.inferredTargetCompat(): ComposableTargetAnnotation.InferredTarget =
    ComposableTargetAnnotation.InferredTarget(serialize())

/**
 * The target the applier annotations [reads] of a declaration or type give, in the backend's
 * reading. This compiler takes the first of each kind ([firstWins]).
 */
@Suppress("UNUSED_PARAMETER")
internal inline fun annotationTargetCompat(
    reads: List<ApplierAnnotationRead>,
    unspecified: Item,
    firstWins: () -> Item,
): Item = firstWins()

/**
 * A `@ComposableInferredTarget` [scheme] with the `@ComposableInferredTargetConstraints` arguments
 * [positional] and [indexed] beside it. This compiler has no applier constraints: [parse] reads the
 * scheme alone.
 */
@Suppress("UNUSED_PARAMETER")
internal inline fun inferredSchemeCompat(
    scheme: String,
    positional: String?,
    indexed: String?,
    parse: (String) -> Scheme?,
): Scheme? = parse(scheme)

/**
 * The annotation the backend writes for a declaration whose scheme is only the open [target]: a
 * numbered one as `@ComposableOpenTarget`, an anonymous one as none.
 */
internal fun openTargetAnnotationCompat(target: Open): ComposableTargetAnnotation? =
    if (target.index < 0) null else ComposableTargetAnnotation.OpenTarget(target.index)

/**
 * Whether the backend writes an annotation for the target [item] of a scheme without parameters.
 */
internal fun isWrittenTargetCompat(item: Item): Boolean =
    item is Token || (item as? Open)?.let { it.index >= 0 } == true

internal fun <Node> silentErrorReporter(): ErrorReporter<Node> =
    object : ErrorReporter<Node> {
      override fun reportCallError(node: Node, expected: String, received: String) {}

      override fun reportParameterError(
          node: Node,
          index: Int,
          expected: String,
          received: String,
      ) {}

      override fun log(node: Node?, message: String) {}
    }

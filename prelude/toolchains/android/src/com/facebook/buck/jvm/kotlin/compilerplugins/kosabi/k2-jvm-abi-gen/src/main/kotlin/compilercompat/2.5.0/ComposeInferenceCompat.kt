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

import androidx.compose.compiler.plugins.kotlin.inference.Constraints
import androidx.compose.compiler.plugins.kotlin.inference.ErrorReporter
import androidx.compose.compiler.plugins.kotlin.inference.Item
import androidx.compose.compiler.plugins.kotlin.inference.Open
import androidx.compose.compiler.plugins.kotlin.inference.Scheme
import androidx.compose.compiler.plugins.kotlin.inference.Token
import org.jetbrains.kotlin.fir.expressions.FirExpression
import org.jetbrains.kotlin.fir.expressions.FirFunctionTypeConversionExpression

/**
 * Whether abi-gen infers the Compose applier annotations with this compiler. Off until the applier
 * constraints this Compose compiler reads and writes (below) are proven against the class ABIs of
 * the Compose libraries; until then abi-gen writes no applier annotations here rather than ones
 * that may differ from the library's.
 */
const val COMPOSE_APPLIER_INFERENCE_SUPPORTED = false

/** The expression a function-type conversion wraps. */
internal fun functionTypeConversionArgument(expression: FirExpression): FirExpression? =
    (expression as? FirFunctionTypeConversionExpression)?.expression

internal fun Scheme.serializeCompat(): String = serialize().scheme

/**
 * The `@ComposableInferredTarget` the backend writes for [this], with the applier constraints it
 * writes beside it as `@ComposableInferredTargetConstraints` (empty when it writes none).
 */
internal fun Scheme.inferredTargetCompat(): ComposableTargetAnnotation.InferredTarget =
    serialize().let {
      ComposableTargetAnnotation.InferredTarget(it.scheme, it.positional, it.indexed)
    }

/**
 * The target the applier annotations [reads] of a declaration or type give, as the backend reads
 * them (`List<IrAnnotation>.target`): one applier is that applier; several, from
 * `@ComposableTarget` and marker annotations alike, constrain the target, open at the
 * `@ComposableOpenTarget` index or anonymous, to those appliers.
 */
@Suppress("UNUSED_PARAMETER")
internal inline fun annotationTargetCompat(
    reads: List<ApplierAnnotationRead>,
    unspecified: Item,
    firstWins: () -> Item,
): Item {
  val appliers =
      reads
          .mapNotNull {
            when (it) {
              is ApplierAnnotationRead.Target -> it.applier
              is ApplierAnnotationRead.Marked -> it.marker
              is ApplierAnnotationRead.OpenTarget -> null
            }
          }
          .toSet()
  val explicitOpen =
      (reads.firstOrNull { it is ApplierAnnotationRead.OpenTarget }
              as ApplierAnnotationRead.OpenTarget?)
          ?.index
  return when {
    appliers.size == 1 -> Token(appliers.first())
    appliers.size > 1 -> Open(explicitOpen ?: -1, constraints = Constraints.restrictedTo(appliers))
    explicitOpen != null -> Open(explicitOpen)
    else -> unspecified
  }
}

/**
 * A `@ComposableInferredTarget` [scheme] with the `@ComposableInferredTargetConstraints` arguments
 * [positional] and [indexed] beside it. Without constraints, [parse] reads the scheme as it does on
 * older compilers; with them, the Compose compiler's own reader applies them, as the backend does
 * (null for a scheme it does not read).
 */
internal inline fun inferredSchemeCompat(
    scheme: String,
    positional: String?,
    indexed: String?,
    parse: (String) -> Scheme?,
): Scheme? =
    if (positional.isNullOrEmpty() && indexed.isNullOrEmpty()) parse(scheme)
    else deserializeSchemeWithConstraints(scheme, positional, indexed)

/**
 * The Compose compiler's `deserializeScheme`, which is internal to its module: called reflectively.
 * Fails the compilation when the Compose compiler on the classpath does not have it, rather than
 * read the constraints some other way.
 */
internal fun deserializeSchemeWithConstraints(
    scheme: String,
    positional: String?,
    indexed: String?,
): Scheme? = DESERIALIZE_SCHEME.invoke(null, scheme, positional, indexed) as Scheme?

private val DESERIALIZE_SCHEME by lazy {
  runCatching {
    Class.forName("androidx.compose.compiler.plugins.kotlin.inference.SchemeKt")
        .getMethod(
            "deserializeScheme",
            String::class.java,
            String::class.java,
            String::class.java,
        )
  }
      .getOrElse {
        throw IllegalStateException(
            "Kosabi Compose applier inference: the Compose compiler has no deserializeScheme(scheme, positional, indexed) to read applier constraints with",
            it,
        )
      }
}

/**
 * The annotations the backend writes for a declaration whose scheme is only the open [target]
 * (`Item.toAnnotations`): `@ComposableOpenTarget` for a numbered one, and one `@ComposableTarget`
 * per applier it is constrained to.
 */
internal fun openTargetAnnotationCompat(target: Open): ComposableTargetAnnotation? {
  val constraints = target.constraints
  val appliers =
      if (constraints.allowsAllTokens) emptyList() else constraints.allowedTokens.toList()
  return when {
    appliers.isNotEmpty() -> ComposableTargetAnnotation.ConstrainedTarget(target.index, appliers)
    target.index >= 0 -> ComposableTargetAnnotation.OpenTarget(target.index)
    else -> null
  }
}

/**
 * Whether the backend writes an annotation for the target [item] of a scheme without parameters.
 */
internal fun isWrittenTargetCompat(item: Item): Boolean =
    item is Token || (item is Open && openTargetAnnotationCompat(item) != null)

internal fun <Node> silentErrorReporter(): ErrorReporter<Node> =
    object : ErrorReporter<Node> {
      override fun reportCallError(node: Node, expected: Set<String>, received: Set<String>) {}

      override fun reportParameterError(
          node: Node,
          index: Int,
          expected: Set<String>,
          received: Set<String>,
      ) {}

      override fun log(node: Node?, message: String) {}
    }

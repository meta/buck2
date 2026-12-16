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

import org.jetbrains.kotlin.ir.declarations.IrFunction
import org.jetbrains.kotlin.ir.declarations.IrParameterKind
import org.jetbrains.kotlin.ir.declarations.IrSymbolOwner
import org.jetbrains.kotlin.ir.declarations.IrValueParameter
import org.jetbrains.kotlin.ir.expressions.IrExpression
import org.jetbrains.kotlin.ir.expressions.IrFunctionAccessExpression
import org.jetbrains.kotlin.ir.expressions.IrMemberAccessExpression
import org.jetbrains.kotlin.ir.symbols.IrSymbol
import org.jetbrains.kotlin.ir.symbols.UnsafeDuringIrConstructionAPI
import org.jetbrains.kotlin.ir.symbols.impl.IrFakeOverrideSymbolBase
import org.jetbrains.kotlin.ir.util.hasDefaultValue

/**
 * The pre-2.4 `IrFunction.valueParameters`: context parameters then regular parameters, without the
 * dispatch or extension receiver. `parameters` holds every kind, in the order dispatch receiver,
 * context, extension receiver, regular.
 */
val IrFunction.compatValueParameters: List<IrValueParameter>
  get() = parameters.filter {
    it.kind == IrParameterKind.Context || it.kind == IrParameterKind.Regular
  }

/** Iterates [compatValueParameters] without allocating an intermediate list. */
inline fun IrFunction.forEachCompatValueParameter(action: (IrValueParameter) -> Unit) {
  for (param in parameters) {
    if (param.kind == IrParameterKind.Context || param.kind == IrParameterKind.Regular) {
      action(param)
    }
  }
}

/** Whether any parameter in [compatValueParameters] has a default value expression. */
fun IrFunction.hasCompatDefaultValue(): Boolean {
  for (param in parameters) {
    if (
        (param.kind == IrParameterKind.Context || param.kind == IrParameterKind.Regular) &&
            param.defaultValue != null
    ) {
      return true
    }
  }
  return false
}

/**
 * [index] is a position in [compatValueParameters]; `arguments` also holds the receivers, so the
 * index is mapped through the callee's parameters.
 */
fun IrMemberAccessExpression<*>.getValueArgumentCompat(index: Int): IrExpression? =
    arguments[argumentIndexForOldValueArgument(index)]

/** [index] is a position in [compatValueParameters]. */
fun IrMemberAccessExpression<*>.putValueArgumentCompat(index: Int, valueArgument: IrExpression?) {
  arguments[argumentIndexForOldValueArgument(index)] = valueArgument
}

/** The pre-2.4 `valueArgumentsCount`: context and regular arguments, receivers excluded. */
val IrMemberAccessExpression<*>.valueArgumentsCountCompat: Int
  get() {
    val callee =
        symbol.safeOwner() as? IrFunction
            ?: error("valueArgumentsCountCompat used on a non-function access")
    var count = 0
    for (p in callee.parameters) {
      if (p.kind == IrParameterKind.Context || p.kind == IrParameterKind.Regular) count++
    }
    return count
  }

/**
 * Whether the call leaves a parameter without an argument, other than one with a default value or a
 * vararg. Codegen fails on such a call (`No argument for parameter`).
 */
fun IrFunctionAccessExpression.hasMissingArgumentCompat(): Boolean {
  val callee = symbol.safeOwner() as? IrFunction ?: return false
  if (arguments.size != callee.parameters.size) return true
  return callee.parameters.any {
    arguments[it.indexInParameters] == null && it.varargElementType == null && !it.hasDefaultValue()
  }
}

private fun IrMemberAccessExpression<*>.argumentIndexForOldValueArgument(index: Int): Int {
  val callee =
      symbol.safeOwner() as? IrFunction
          ?: error("Old value-argument index used on a non-function access")
  var seen = 0
  for (p in callee.parameters) {
    if (p.kind == IrParameterKind.Context || p.kind == IrParameterKind.Regular) {
      if (seen == index) return p.indexInParameters
      seen++
    }
  }
  throw IndexOutOfBoundsException("Index $index out of bounds for length $seen")
}

/**
 * The owner of [this], or null when it is unbound. An unbound fake override's `owner` throws, but
 * it shares its original's signature, so it resolves through the original symbol.
 */
@OptIn(UnsafeDuringIrConstructionAPI::class)
private fun IrSymbol.safeOwner(): IrSymbolOwner? {
  if (this !is IrFakeOverrideSymbolBase<*, *, *>) {
    return if (isBound) owner else null
  }
  var current: IrSymbol = this
  var seen: HashSet<IrSymbol>? = null
  while (current is IrFakeOverrideSymbolBase<*, *, *>) {
    val next = current.originalSymbol
    if (next === current) break
    if (seen == null) {
      if (next !is IrFakeOverrideSymbolBase<*, *, *>) {
        current = next
        break
      }
      seen = HashSet(4)
      seen.add(current)
    }
    if (!seen.add(next)) break
    current = next
  }
  return if (current.isBound) current.owner else null
}

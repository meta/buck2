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

import org.jetbrains.kotlin.ir.declarations.IrDeclarationParent
import org.jetbrains.kotlin.ir.declarations.IrModuleFragment
import org.jetbrains.kotlin.ir.expressions.IrBody
import org.jetbrains.kotlin.ir.symbols.IrSymbol

/**
 * Whether abi-gen keeps inline `@Composable` bodies with this compiler: no, its Compose plugin was
 * not checked against the full compile (see ComposableInlineBodies.kt).
 */
internal const val COMPOSABLE_INLINE_BODIES_SUPPORTED = false

internal const val COMPOSE_IS_STATIC_FOLLOWS_IMPLICIT_CAST = true

@Suppress("UNUSED_PARAMETER")
internal fun scratchModuleCompat(module: IrModuleFragment): IrModuleFragment =
    error("inline @Composable bodies are not supported on this compiler")

@Suppress("UNUSED_PARAMETER")
internal fun copyBodyCompat(
    body: IrBody,
    parent: IrDeclarationParent,
    referenced: Map<IrSymbol, IrSymbol>,
): IrBody = error("inline @Composable bodies are not supported on this compiler")

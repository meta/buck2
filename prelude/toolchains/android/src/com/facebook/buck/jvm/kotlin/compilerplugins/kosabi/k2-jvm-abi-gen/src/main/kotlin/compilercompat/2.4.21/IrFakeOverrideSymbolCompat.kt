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

import org.jetbrains.kotlin.ir.symbols.IrClassSymbol
import org.jetbrains.kotlin.ir.symbols.IrSymbol
import org.jetbrains.kotlin.ir.symbols.impl.IrFakeOverrideSymbolBase

/**
 * The symbol a fake-override symbol overrides, or null when [this] is not a fake-override symbol.
 */
fun IrSymbol.fakeOverrideOriginalSymbolCompat(): IrSymbol? =
    (this as? IrFakeOverrideSymbolBase<*, *, *>)?.originalSymbol

/**
 * The class a fake-override symbol belongs to, or null when [this] is not a fake-override symbol.
 */
fun IrSymbol.fakeOverrideContainingClassCompat(): IrClassSymbol? =
    (this as? IrFakeOverrideSymbolBase<*, *, *>)?.containingClassSymbol

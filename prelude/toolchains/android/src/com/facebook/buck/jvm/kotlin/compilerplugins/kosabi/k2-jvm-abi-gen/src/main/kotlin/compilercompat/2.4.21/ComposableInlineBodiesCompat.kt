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
import org.jetbrains.kotlin.ir.declarations.impl.IrModuleFragmentImpl
import org.jetbrains.kotlin.ir.expressions.IrBody
import org.jetbrains.kotlin.ir.symbols.IrClassSymbol
import org.jetbrains.kotlin.ir.symbols.IrConstructorSymbol
import org.jetbrains.kotlin.ir.symbols.IrEnumEntrySymbol
import org.jetbrains.kotlin.ir.symbols.IrFieldSymbol
import org.jetbrains.kotlin.ir.symbols.IrPropertySymbol
import org.jetbrains.kotlin.ir.symbols.IrSimpleFunctionSymbol
import org.jetbrains.kotlin.ir.symbols.IrSymbol
import org.jetbrains.kotlin.ir.symbols.IrTypeAliasSymbol
import org.jetbrains.kotlin.ir.symbols.IrTypeParameterSymbol
import org.jetbrains.kotlin.ir.symbols.IrValueParameterSymbol
import org.jetbrains.kotlin.ir.util.DeepCopyIrTreeWithSymbols
import org.jetbrains.kotlin.ir.util.DeepCopySymbolRemapper
import org.jetbrains.kotlin.ir.util.DeepCopyTypeRemapper
import org.jetbrains.kotlin.ir.util.patchDeclarationParents
import org.jetbrains.kotlin.ir.visitors.acceptVoid

/**
 * Whether abi-gen keeps inline `@Composable` bodies with this compiler when the
 * `composableInlineBodies` option asks for it (see ComposableInlineBodies.kt). Only the production
 * compiler's Compose plugin was checked against the full compile.
 */
internal const val COMPOSABLE_INLINE_BODIES_SUPPORTED = true

/**
 * Whether this compiler's Compose plugin treats an `IMPLICIT_CAST` as static when its argument is
 * static (`AbstractComposeLowering.isStatic`). Added in Compose 2.5.0.
 */
internal const val COMPOSE_IS_STATIC_FOLLOWS_IMPLICIT_CAST = false

/** An empty module fragment of [module]'s module, for scratch copies of its files. */
internal fun scratchModuleCompat(module: IrModuleFragment): IrModuleFragment =
    IrModuleFragmentImpl(module.descriptor)

/**
 * A copy of [body] for [parent]: the declarations of the body get new symbols, every symbol that
 * [referenced] maps is replaced by its value, and every other symbol stays.
 */
internal fun copyBodyCompat(
    body: IrBody,
    parent: IrDeclarationParent,
    referenced: Map<IrSymbol, IrSymbol>,
): IrBody {
  val symbolRemapper = PrefilledSymbolRemapper(referenced)
  body.acceptVoid(symbolRemapper)
  val typeRemapper = DeepCopyTypeRemapper(symbolRemapper)
  val copier = DeepCopyIrTreeWithSymbols(symbolRemapper, typeRemapper)
  typeRemapper.deepCopy = copier
  return (body.transform(copier, null) as IrBody).patchDeclarationParents(parent)
}

private class PrefilledSymbolRemapper(referenced: Map<IrSymbol, IrSymbol>) :
    DeepCopySymbolRemapper() {
  init {
    for ((from, to) in referenced) {
      when (from) {
        is IrClassSymbol -> classes[from] = to as IrClassSymbol
        is IrSimpleFunctionSymbol -> functions[from] = to as IrSimpleFunctionSymbol
        is IrConstructorSymbol -> constructors[from] = to as IrConstructorSymbol
        is IrFieldSymbol -> fields[from] = to as IrFieldSymbol
        is IrPropertySymbol -> properties[from] = to as IrPropertySymbol
        is IrEnumEntrySymbol -> enumEntries[from] = to as IrEnumEntrySymbol
        is IrTypeParameterSymbol -> typeParameters[from] = to as IrTypeParameterSymbol
        is IrValueParameterSymbol -> valueParameters[from] = to as IrValueParameterSymbol
        is IrTypeAliasSymbol -> typeAliases[from] = to as IrTypeAliasSymbol
        else -> {}
      }
    }
  }
}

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

import org.jetbrains.kotlin.descriptors.EffectiveVisibility
import org.jetbrains.kotlin.descriptors.Modality
import org.jetbrains.kotlin.descriptors.Visibility
import org.jetbrains.kotlin.fir.declarations.FirCallableDeclaration
import org.jetbrains.kotlin.fir.declarations.FirClassLikeDeclaration
import org.jetbrains.kotlin.fir.declarations.impl.FirResolvedDeclarationStatusImpl

/** Gives [this] a resolved status with the given visibility and modality, static if [isStatic]. */
fun FirClassLikeDeclaration.replaceWithResolvedStatusCompat(
    visibility: Visibility,
    modality: Modality,
    effectiveVisibility: EffectiveVisibility,
    isStatic: Boolean = false,
) {
  replaceStatus(
      FirResolvedDeclarationStatusImpl(visibility, modality, effectiveVisibility).apply {
        this.isStatic = isStatic
      },
  )
}

/** Gives [this] a resolved status with the given visibility and modality, `const` if [isConst]. */
fun FirCallableDeclaration.replaceWithResolvedStatusCompat(
    visibility: Visibility,
    modality: Modality,
    effectiveVisibility: EffectiveVisibility,
    isConst: Boolean = false,
) {
  replaceStatus(
      FirResolvedDeclarationStatusImpl(visibility, modality, effectiveVisibility).apply {
        this.isConst = isConst
      },
  )
}

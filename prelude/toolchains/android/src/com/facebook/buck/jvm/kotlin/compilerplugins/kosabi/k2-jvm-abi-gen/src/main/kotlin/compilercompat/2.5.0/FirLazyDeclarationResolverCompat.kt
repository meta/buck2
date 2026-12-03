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

import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.declarations.FirClass
import org.jetbrains.kotlin.fir.declarations.FirResolvePhase
import org.jetbrains.kotlin.fir.declarations.FirTypeParameter
import org.jetbrains.kotlin.fir.symbols.FirLazyDeclarationResolver

/**
 * Kotlin 2.5 asks a [FirLazyDeclarationResolver] to resolve the callable members of a class's
 * supertypes and the bounds of a type parameter. Kosabi resolves whole files: the class or the type
 * parameter's file here, and each supertype's file when the compiler reads it.
 */
abstract class FirLazyDeclarationResolverCompat : FirLazyDeclarationResolver() {
  override fun lazyResolveToPhaseWithCallableMembersInSupertypes(
      clazz: FirClass,
      useSiteSession: FirSession,
      toPhase: FirResolvePhase,
  ) {
    lazyResolveToPhaseWithCallableMembers(clazz, toPhase)
  }

  override fun lazyResolveBoundsToPhaseWithCallableMembersInSupertypes(
      typeParameter: FirTypeParameter,
      useSiteSession: FirSession,
      toPhase: FirResolvePhase,
  ) {
    lazyResolveToPhase(typeParameter, toPhase)
  }
}

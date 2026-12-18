/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

@file:SuppressWarnings("PackageLocationMismatch")

package com.facebook

import org.jetbrains.kotlin.fir.symbols.FirBasedSymbol
import org.jetbrains.kotlin.name.ClassId

/**
 * How an unresolvable applier reference was written: a call, a property read, or a class the
 * reduced classpath lacks where it decides whether a call resolves.
 */
enum class UnresolvedApplierReferenceKind {
  CALL,
  READ,
  TYPE,
}

/**
 * A reference the Compose applier inference could not resolve, blocking a declaration's applier
 * annotation.
 *
 * [name] is the reference as written (`WaScaffold`, or `colors` for `WdsTheme.colors`); [receiver]
 * is the qualifier's root identifier when the reference has one (`WdsTheme`); [importFqn] is the
 * class the root resolves through: its explicit file import, else the class of a local or parameter
 * root's type that the reduced classpath lacks. A [UnresolvedApplierReferenceKind.TYPE] reference
 * names that class itself, by its simple [name] and its [importFqn].
 */
data class UnresolvedApplierReference(
    val name: String,
    val kind: UnresolvedApplierReferenceKind,
    val receiver: String? = null,
    val importFqn: String? = null,
    val file: String? = null,
)

/**
 * A declaration left without the applier annotation it may need, and the unresolved references that
 * block it: references in its own body, its nested lambdas, and the in-module callees whose scheme
 * it shares.
 */
data class UncomputedApplier(
    val declaration: String,
    val reason: String,
    val references: List<UnresolvedApplierReference>,
)

/**
 * What the Compose applier inference reads besides the module's own sources, for the source-only
 * ABI's dep file: a change to any of it can change the appliers written, so abi-gen records the
 * class files that hold it.
 */
class ApplierInferenceReads {
  /**
   * The declarations whose annotations, signature or modifiers were read: callees, properties and
   * their accessors, `fun interface`s and other classes whose kind was checked, annotation classes
   * checked for `@ComposableTargetMarker`, and type aliases expanded.
   */
  val declarations: MutableSet<FirBasedSymbol<*>> = LinkedHashSet()

  /** The classes looked up and not found, or found only as stubsgen stand-ins. */
  val missingClasses: MutableSet<ClassId> = LinkedHashSet()
}

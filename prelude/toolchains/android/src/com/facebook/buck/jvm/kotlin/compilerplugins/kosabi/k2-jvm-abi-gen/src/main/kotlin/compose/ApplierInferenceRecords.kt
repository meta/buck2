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

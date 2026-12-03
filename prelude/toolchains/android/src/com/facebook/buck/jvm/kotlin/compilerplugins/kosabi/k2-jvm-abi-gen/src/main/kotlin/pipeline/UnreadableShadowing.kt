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

import org.jetbrains.kotlin.fir.FirElement
import org.jetbrains.kotlin.fir.declarations.FirFile
import org.jetbrains.kotlin.fir.declarations.FirFunction
import org.jetbrains.kotlin.fir.expressions.FirCallableReferenceAccess
import org.jetbrains.kotlin.fir.expressions.FirFunctionCall
import org.jetbrains.kotlin.fir.expressions.FirQualifiedAccessExpression
import org.jetbrains.kotlin.fir.expressions.FirResolvedQualifier
import org.jetbrains.kotlin.fir.references.FirResolvedNamedReference
import org.jetbrains.kotlin.fir.symbols.impl.FirCallableSymbol
import org.jetbrains.kotlin.fir.visitors.FirVisitorVoid
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name

/**
 * The top-level functions and properties that the module's dependencies declare but the source-only
 * ABI compile cannot read (the `unreadableDeclarations` option): per package and simple name, the
 * kinds declared.
 */
class UnreadableDeclarations(private val kinds: Map<FqName, Map<Name, Set<Kind>>>) {

  enum class Kind(val token: String, val isProperty: Boolean, val isExtension: Boolean) {
    FUNCTION("fun", isProperty = false, isExtension = false),
    EXTENSION_FUNCTION("ext-fun", isProperty = false, isExtension = true),
    PROPERTY("val", isProperty = true, isExtension = false),
    EXTENSION_PROPERTY("ext-val", isProperty = true, isExtension = true),
  }

  fun kindsOf(packageFqName: FqName, name: Name): Set<Kind> =
      kinds[packageFqName]?.get(name).orEmpty()

  companion object {
    /** The package of top-level declarations in the root package. */
    const val ROOT_PACKAGE = "<root>"

    /**
     * Lines of `<package> <kind> <name>`, kind one of `fun`, `ext-fun`, `val`, `ext-val` (a `var`
     * is a `val` here); blank lines and lines starting with `#` are skipped.
     */
    fun parse(lines: List<String>): UnreadableDeclarations {
      val kinds = HashMap<FqName, HashMap<Name, MutableSet<Kind>>>()
      for (raw in lines) {
        val line = raw.trim()
        if (line.isEmpty() || line.startsWith("#")) continue
        val parts = line.split(Regex("\\s+"))
        val kind = Kind.entries.firstOrNull { it.token == parts.getOrNull(1) }
        require(parts.size == 3 && kind != null && Name.isValidIdentifier(parts[2])) {
          "expected `<package> <fun|ext-fun|val|ext-val> <name>`, got `$line`"
        }
        val packageFqName = if (parts[0] == ROOT_PACKAGE) FqName.ROOT else FqName(parts[0])
        kinds
            .getOrPut(packageFqName) { HashMap() }
            .getOrPut(Name.identifier(parts[2])) { HashSet() } += kind
      }
      return UnreadableDeclarations(kinds)
    }
  }
}

/**
 * Finds the calls and property reads of a body whose resolution a declaration from
 * [UnreadableDeclarations] could change: the call resolved to a top-level declaration, and a
 * declaration of the same simple name and a fitting kind sits in a scope that Kotlin's resolution
 * tower searches no later than the one the call resolved in. The importing scopes in priority order
 * are the explicit imports, the file's own package, the star imports, then the default imports.
 * Members and local declarations win over all of them and are never reported.
 */
internal class UnreadableShadowing(private val declarations: UnreadableDeclarations) {

  /** The first call of [function] that [declarations] could shadow, described, or null. */
  fun shadowedCall(function: FirFunction, file: FirFile): String? {
    val scopes = FileScopes(file)
    var found: String? = null
    function.acceptChildren(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (found != null) return
            if (element is FirQualifiedAccessExpression) found = check(element, scopes)
            element.acceptChildren(this)
          }
        },
    )
    return found
  }

  private fun check(expression: FirQualifiedAccessExpression, scopes: FileScopes): String? {
    val reference = expression.calleeReference as? FirResolvedNamedReference ?: return null
    val callableId = (reference.resolvedSymbol as? FirCallableSymbol<*>)?.callableId ?: return null
    if (callableId.classId != null || callableId.isLocal) return null
    val name = reference.name
    val resolvedPackage = callableId.packageName
    val receiver = expression.explicitReceiver
    // A call qualified by its package only competes with the package's own declarations.
    val packageQualified = receiver is FirResolvedQualifier && receiver.relativeClassFqName == null
    val withReceiver = receiver != null && !packageQualified
    val call = expression is FirFunctionCall || expression is FirCallableReferenceAccess
    fun fits(kind: UnreadableDeclarations.Kind): Boolean =
        (call || kind.isProperty) && (!withReceiver || kind.isExtension)

    val candidates: List<Pair<FqName, Name>> =
        if (packageQualified) {
          listOf(resolvedPackage to callableId.callableName)
        } else {
          scopes.candidates(name, resolvedPackage, callableId.callableName)
        }
    for ((packageFqName, candidateName) in candidates) {
      val kind = declarations.kindsOf(packageFqName, candidateName).firstOrNull(::fits) ?: continue
      val shadowing = packageFqName.asString().ifEmpty { UnreadableDeclarations.ROOT_PACKAGE }
      return "its call `$name` resolves to `$callableId` here, but a dependency that this " +
          "compile cannot read declares ${kind.token} `$candidateName` in package `$shadowing`, " +
          "which the call sees no later than `$callableId`, so the full compile may resolve the " +
          "call to it (KOSABI_UNREADABLE_SHADOWING call=$name resolved=$callableId " +
          "shadowing=$shadowing)"
    }
    return null
  }

  /** The importing scopes of one file. */
  private class FileScopes(file: FirFile) {
    private val ownPackage = file.packageDirective.packageFqName

    /** Explicitly imported top-level names by the name they are visible as, with their origin. */
    private val explicit = HashMap<Name, MutableList<Pair<FqName, Name>>>()
    private val star = LinkedHashSet<FqName>()

    init {
      // By the imported name as written: the import of a package that no readable dependency
      // declares does not resolve to that package. A class name taken for a package names no
      // listed declaration.
      for (import in file.imports) {
        val fqName = import.importedFqName ?: continue
        if (import.isAllUnder) {
          star += fqName
        } else if (!fqName.isRoot) {
          val visible = import.aliasName ?: fqName.shortName()
          explicit.getOrPut(visible) { mutableListOf() } += fqName.parent() to fqName.shortName()
        }
      }
    }

    /**
     * The package and name of each top-level declaration that a call of [name], resolved to
     * [resolvedName] in [resolvedPackage], could have resolved to instead: those in the scope it
     * resolved in and in the scopes searched before it.
     */
    fun candidates(
        name: Name,
        resolvedPackage: FqName,
        resolvedName: Name,
    ): List<Pair<FqName, Name>> {
      val imported = explicit[name].orEmpty()
      val level =
          when {
            imported.any { it == resolvedPackage to resolvedName } -> 0
            resolvedPackage == ownPackage -> 1
            resolvedPackage in star -> 2
            else -> 3
          }
      return buildList {
        addAll(imported)
        if (level >= 1) add(ownPackage to name)
        if (level >= 2) star.forEach { add(it to name) }
      }
    }
  }
}

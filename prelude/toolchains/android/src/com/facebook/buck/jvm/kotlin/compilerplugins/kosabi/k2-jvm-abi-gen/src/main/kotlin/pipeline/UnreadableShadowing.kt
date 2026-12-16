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
@file:OptIn(org.jetbrains.kotlin.fir.symbols.SymbolInternals::class)

package com.facebook

import java.util.IdentityHashMap
import org.jetbrains.kotlin.fir.FirElement
import org.jetbrains.kotlin.fir.declarations.FirCallableDeclaration
import org.jetbrains.kotlin.fir.declarations.FirDeclaration
import org.jetbrains.kotlin.fir.declarations.FirFile
import org.jetbrains.kotlin.fir.declarations.FirFunction
import org.jetbrains.kotlin.fir.declarations.FirProperty
import org.jetbrains.kotlin.fir.expressions.FirCallableReferenceAccess
import org.jetbrains.kotlin.fir.expressions.FirFunctionCall
import org.jetbrains.kotlin.fir.expressions.FirImplicitInvokeCall
import org.jetbrains.kotlin.fir.expressions.FirQualifiedAccessExpression
import org.jetbrains.kotlin.fir.expressions.FirResolvedQualifier
import org.jetbrains.kotlin.fir.expressions.FirVarargArgumentsExpression
import org.jetbrains.kotlin.fir.references.FirResolvedNamedReference
import org.jetbrains.kotlin.fir.symbols.impl.FirCallableSymbol
import org.jetbrains.kotlin.fir.visitors.FirVisitorVoid
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name

/**
 * The top-level functions and properties that the module's dependencies declare but the source-only
 * ABI compile cannot read (the `unreadableDeclarations` option), per package and simple name.
 */
class UnreadableDeclarations(private val entries: Map<FqName, Map<Name, List<Entry>>>) {

  enum class Kind(val token: String, val isProperty: Boolean, val isExtension: Boolean) {
    FUNCTION("fun", isProperty = false, isExtension = false),
    EXTENSION_FUNCTION("ext-fun", isProperty = false, isExtension = true),
    PROPERTY("val", isProperty = true, isExtension = false),
    EXTENSION_PROPERTY("ext-val", isProperty = true, isExtension = true),
  }

  /**
   * One declaration. A function takes from [minArguments] to [maxArguments] value arguments
   * ([Int.MAX_VALUE] for a vararg or an unknown shape) and [contextParameters] context parameters
   * (null when the line does not say).
   */
  class Entry(
      val kind: Kind,
      val minArguments: Int = 0,
      val maxArguments: Int = Int.MAX_VALUE,
      val contextParameters: Int? = null,
      private val shape: String? = null,
  ) {
    /**
     * Whether this entry may be a declaration of [kind] that takes [min] to [max] arguments and
     * [context] context parameters.
     */
    fun describes(kind: Kind, min: Int, max: Int, context: Int): Boolean =
        this.kind == kind &&
            (shape == null || (minArguments == min && maxArguments == max)) &&
            (contextParameters == null || contextParameters == context)

    override fun toString(): String = kind.token + (shape?.let { " ($it arguments)" } ?: "")
  }

  fun entriesOf(packageFqName: FqName, name: Name): List<Entry> =
      entries[packageFqName]?.get(name).orEmpty()

  companion object {
    /** The package of top-level declarations in the root package. */
    const val ROOT_PACKAGE = "<root>"

    private const val FORMAT =
        "`<package> <fun|ext-fun|val|ext-val> <name> [<min>-<max|*>] [ctx=<n>]`"
    private val SHAPE = Regex("(\\d+)-(\\d+|\\*)")
    private val CONTEXT = Regex("ctx=(\\d+)")

    /**
     * Lines of `<package> <kind> <name> [<min>-<max|*>] [ctx=<n>]`: kind one of `fun`, `ext-fun`,
     * `val`, `ext-val` (a `var` is a `val` here); for a function, `<min>` counts the value
     * parameters without a default value other than a vararg, `<max>` all value parameters, `*`
     * when one is a vararg; `ctx=<n>` counts context parameters. A line without a shape takes any
     * arguments. Blank lines and lines starting with `#` are skipped.
     */
    fun parse(lines: List<String>): UnreadableDeclarations {
      val entries = HashMap<FqName, HashMap<Name, MutableList<Entry>>>()
      for (raw in lines) {
        val line = raw.trim()
        if (line.isEmpty() || line.startsWith("#")) continue
        val parts = line.split(Regex("\\s+"))
        val kind = Kind.entries.firstOrNull { it.token == parts.getOrNull(1) }
        require(parts.size in 3..5 && kind != null && Name.isValidIdentifier(parts[2])) {
          "expected $FORMAT, got `$line`"
        }
        var shape: MatchResult? = null
        var context: Int? = null
        for ((index, part) in parts.drop(3).withIndex()) {
          val shapeMatch = SHAPE.matchEntire(part)
          val contextMatch = CONTEXT.matchEntire(part)
          when {
            shapeMatch != null && index == 0 && !kind.isProperty -> shape = shapeMatch
            contextMatch != null && context == null -> context = contextMatch.groupValues[1].toInt()
            else -> throw IllegalArgumentException("expected $FORMAT, got `$line`")
          }
        }
        val min = shape?.groupValues?.get(1)?.toInt() ?: 0
        val max = shape?.groupValues?.get(2)?.let { if (it == "*") Int.MAX_VALUE else it.toInt() }
        require(max == null || min <= max) { "expected <min> <= <max> in `$line`" }
        val packageFqName = if (parts[0] == ROOT_PACKAGE) FqName.ROOT else FqName(parts[0])
        entries
            .getOrPut(packageFqName) { HashMap() }
            .getOrPut(Name.identifier(parts[2])) {
              mutableListOf()
            } += Entry(kind, min, max ?: Int.MAX_VALUE, context, shape?.value)
      }
      return UnreadableDeclarations(entries)
    }
  }
}

/**
 * Finds the calls and property reads of a body whose resolution a declaration from
 * [UnreadableDeclarations] could change: the call resolved to a top-level declaration, and a
 * declaration of the same simple name and a fitting kind and shape sits in a scope that Kotlin's
 * resolution tower searches no later than the one the call resolved in. The importing scopes in
 * priority order are the explicit imports, the file's own package, the star imports, then the
 * default imports. Members and local declarations win over all of them and are never reported.
 *
 * A function fits a call when it could take the call's value arguments (a trailing lambda is one):
 * a candidate takes each argument in one value parameter, a vararg several, and a value for each
 * parameter without a default, whether the arguments are named or not. Context parameters are not
 * checked: a declaration that needs one the call site lacks still counts.
 */
internal class UnreadableShadowing(private val declarations: UnreadableDeclarations) {

  /**
   * The first call of [function] that [declarations] could shadow, described, or null.
   * [ownDeclarations] are the top-level declarations of the module's own sources, which no entry
   * lists.
   */
  fun shadowedCall(
      function: FirFunction,
      file: FirFile,
      ownDeclarations: Set<FirDeclaration>,
  ): String? = firstShadowed(file, ownDeclarations) { function.acceptChildren(it) }

  /** As [shadowedCall], for an [expression] and everything in it: an initializer or a body. */
  fun shadowedRead(
      expression: FirElement,
      file: FirFile,
      ownDeclarations: Set<FirDeclaration>,
  ): String? = firstShadowed(file, ownDeclarations) { expression.accept(it) }

  private fun firstShadowed(
      file: FirFile,
      ownDeclarations: Set<FirDeclaration>,
      visit: (FirVisitorVoid) -> Unit,
  ): String? {
    val scopes = FileScopes(file)
    // The property reads called through `invoke`, with the number of arguments of the call.
    val invoked = IdentityHashMap<FirElement, Int>()
    var found: String? = null
    visit(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (found != null) return
            if (element is FirImplicitInvokeCall) {
              element.explicitReceiver?.let { invoked[it] = argumentCount(element) }
            }
            if (element is FirQualifiedAccessExpression) {
              found = check(element, scopes, invoked[element], ownDeclarations)
            }
            element.acceptChildren(this)
          }
        },
    )
    return found
  }

  private fun argumentCount(call: FirFunctionCall): Int =
      call.argumentList.arguments.sumOf {
        if (it is FirVarargArgumentsExpression) it.arguments.size else 1
      }

  private fun check(
      expression: FirQualifiedAccessExpression,
      scopes: FileScopes,
      invokeArguments: Int?,
      ownDeclarations: Set<FirDeclaration>,
  ): String? {
    val reference = expression.calleeReference as? FirResolvedNamedReference ?: return null
    val symbol = reference.resolvedSymbol as? FirCallableSymbol<*> ?: return null
    val callableId = symbol.callableId ?: return null
    if (callableId.classId != null || callableId.isLocal) return null
    val name = reference.name
    val resolvedPackage = callableId.packageName
    val receiver = expression.explicitReceiver
    // A call qualified by its package only competes with the package's own declarations.
    val packageQualified = receiver is FirResolvedQualifier && receiver.relativeClassFqName == null
    val withReceiver = receiver != null && !packageQualified
    val call =
        expression is FirFunctionCall ||
            expression is FirCallableReferenceAccess ||
            invokeArguments != null
    // Null for a callable reference, which takes any shape.
    val arguments =
        if (expression is FirFunctionCall) argumentCount(expression) else invokeArguments
    fun fits(entry: UnreadableDeclarations.Entry): Boolean =
        (call || entry.kind.isProperty) &&
            (!withReceiver || entry.kind.isExtension) &&
            (entry.kind.isProperty ||
                arguments == null ||
                arguments in entry.minArguments..entry.maxArguments)

    val candidates: List<Pair<FqName, Name>> =
        if (packageQualified) {
          listOf(resolvedPackage to callableId.callableName)
        } else {
          scopes.candidates(name, resolvedPackage, callableId.callableName)
        }
    // The resolved declaration itself, when a dependency provides it: the entry that lists it
    // is not another declaration. One entry stands for one declaration, so only one is set aside.
    val resolved = if (symbol.fir in ownDeclarations) null else shapeOf(symbol.fir)
    for ((packageFqName, candidateName) in candidates) {
      val fitting =
          declarations.entriesOf(packageFqName, candidateName).filter(::fits).toMutableList()
      if (
          resolved != null &&
              packageFqName == resolvedPackage &&
              candidateName == callableId.callableName
      ) {
        val (kind, min, max) = resolved
        val context = symbol.fir.contextParameters.size
        fitting
            .indexOfFirst { it.describes(kind, min, max, context) }
            .takeIf { it >= 0 }
            ?.let(fitting::removeAt)
      }
      val entry = fitting.firstOrNull() ?: continue
      val shadowing = packageFqName.asString().ifEmpty { UnreadableDeclarations.ROOT_PACKAGE }
      return "its call `$name` resolves to `$callableId` here, but a dependency that this " +
          "compile cannot read declares $entry `$candidateName` in package `$shadowing`, " +
          "which the call sees no later than `$callableId`, so the full compile may resolve the " +
          "call to it (KOSABI_UNREADABLE_SHADOWING call=$name resolved=$callableId " +
          "shadowing=$shadowing)"
    }
    return null
  }

  /** The kind of [declaration] and the numbers of arguments it takes, as an entry writes them. */
  private fun shapeOf(
      declaration: FirCallableDeclaration,
  ): Triple<UnreadableDeclarations.Kind, Int, Int>? {
    val extension = declaration.receiverParameter != null
    return when (declaration) {
      is FirFunction -> {
        val parameters = declaration.valueParameters
        Triple(
            if (extension) {
              UnreadableDeclarations.Kind.EXTENSION_FUNCTION
            } else {
              UnreadableDeclarations.Kind.FUNCTION
            },
            parameters.count { it.defaultValue == null && !it.isVararg },
            if (parameters.any { it.isVararg }) Int.MAX_VALUE else parameters.size,
        )
      }
      is FirProperty ->
          Triple(
              if (extension) {
                UnreadableDeclarations.Kind.EXTENSION_PROPERTY
              } else {
                UnreadableDeclarations.Kind.PROPERTY
              },
              0,
              Int.MAX_VALUE,
          )
      else -> null
    }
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

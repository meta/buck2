/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

@file:OptIn(org.jetbrains.kotlin.fir.symbols.SymbolInternals::class)

package com.facebook.buck.jvm.kotlin.compilerplugins.common

import com.facebook.kotlin.compilerplugins.common.isOwnDeclaration
import com.facebook.kotlin.compilerplugins.common.isSameModuleJava
import java.util.Collections
import java.util.IdentityHashMap
import java.util.Locale
import org.jetbrains.kotlin.builtins.StandardNames
import org.jetbrains.kotlin.builtins.jvm.JavaToKotlinClassMap
import org.jetbrains.kotlin.descriptors.ClassKind
import org.jetbrains.kotlin.descriptors.InlineClassRepresentation
import org.jetbrains.kotlin.descriptors.Visibilities
import org.jetbrains.kotlin.fir.FirElement
import org.jetbrains.kotlin.fir.FirEvaluatorResult
import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.contracts.FirContractDescription
import org.jetbrains.kotlin.fir.declarations.DirectDeclarationsAccess
import org.jetbrains.kotlin.fir.declarations.FirAnonymousFunction
import org.jetbrains.kotlin.fir.declarations.FirAnonymousInitializer
import org.jetbrains.kotlin.fir.declarations.FirAnonymousObject
import org.jetbrains.kotlin.fir.declarations.FirCallableDeclaration
import org.jetbrains.kotlin.fir.declarations.FirClass
import org.jetbrains.kotlin.fir.declarations.FirConstructor
import org.jetbrains.kotlin.fir.declarations.FirDeclaration
import org.jetbrains.kotlin.fir.declarations.FirDeclarationDataKey
import org.jetbrains.kotlin.fir.declarations.FirDeclarationDataRegistry
import org.jetbrains.kotlin.fir.declarations.FirDeclarationOrigin
import org.jetbrains.kotlin.fir.declarations.FirEnumEntry
import org.jetbrains.kotlin.fir.declarations.FirField
import org.jetbrains.kotlin.fir.declarations.FirFile
import org.jetbrains.kotlin.fir.declarations.FirFunction
import org.jetbrains.kotlin.fir.declarations.FirMemberDeclaration
import org.jetbrains.kotlin.fir.declarations.FirNamedFunction
import org.jetbrains.kotlin.fir.declarations.FirProperty
import org.jetbrains.kotlin.fir.declarations.FirPropertyAccessor
import org.jetbrains.kotlin.fir.declarations.FirRegularClass
import org.jetbrains.kotlin.fir.declarations.FirResolvedDeclarationStatus
import org.jetbrains.kotlin.fir.declarations.FirTypeAlias
import org.jetbrains.kotlin.fir.declarations.FirValueParameter
import org.jetbrains.kotlin.fir.declarations.primaryConstructorIfAny
import org.jetbrains.kotlin.fir.declarations.utils.effectiveVisibility
import org.jetbrains.kotlin.fir.declarations.utils.isConst
import org.jetbrains.kotlin.fir.declarations.utils.isExpect
import org.jetbrains.kotlin.fir.declarations.utils.isInline
import org.jetbrains.kotlin.fir.declarations.utils.isInlineOrValue
import org.jetbrains.kotlin.fir.declarations.utils.isSuspend
import org.jetbrains.kotlin.fir.declarations.utils.visibility
import org.jetbrains.kotlin.fir.declarations.valueClassRepresentation
import org.jetbrains.kotlin.fir.expressions.FirAnnotation
import org.jetbrains.kotlin.fir.expressions.FirAnonymousFunctionExpression
import org.jetbrains.kotlin.fir.expressions.FirCallableReferenceAccess
import org.jetbrains.kotlin.fir.expressions.FirContextArgumentListOwner
import org.jetbrains.kotlin.fir.expressions.FirDelegatedConstructorCall
import org.jetbrains.kotlin.fir.expressions.FirEqualityOperatorCall
import org.jetbrains.kotlin.fir.expressions.FirErrorExpression
import org.jetbrains.kotlin.fir.expressions.FirExpression
import org.jetbrains.kotlin.fir.expressions.FirExpressionEvaluator
import org.jetbrains.kotlin.fir.expressions.FirFunctionCall
import org.jetbrains.kotlin.fir.expressions.FirGetClassCall
import org.jetbrains.kotlin.fir.expressions.FirLiteralExpression
import org.jetbrains.kotlin.fir.expressions.FirNamedArgumentExpression
import org.jetbrains.kotlin.fir.expressions.FirPropertyAccessExpression
import org.jetbrains.kotlin.fir.expressions.FirQualifiedAccessExpression
import org.jetbrains.kotlin.fir.expressions.FirResolvable
import org.jetbrains.kotlin.fir.expressions.FirResolvedQualifier
import org.jetbrains.kotlin.fir.expressions.FirVarargArgumentsExpression
import org.jetbrains.kotlin.fir.expressions.FirWhenExpression
import org.jetbrains.kotlin.fir.expressions.FirWrappedArgumentExpression
import org.jetbrains.kotlin.fir.expressions.FirWrappedDelegateExpression
import org.jetbrains.kotlin.fir.expressions.impl.FirContractCallBlock
import org.jetbrains.kotlin.fir.expressions.resolvedArgumentMapping
import org.jetbrains.kotlin.fir.moduleData
import org.jetbrains.kotlin.fir.references.FirErrorNamedReference
import org.jetbrains.kotlin.fir.references.FirResolvedErrorReference
import org.jetbrains.kotlin.fir.references.FirResolvedNamedReference
import org.jetbrains.kotlin.fir.resolve.diagnostics.ConeVisibilityError
import org.jetbrains.kotlin.fir.resolve.providers.FirProvider
import org.jetbrains.kotlin.fir.resolve.providers.firProvider
import org.jetbrains.kotlin.fir.resolve.providers.symbolProvider
import org.jetbrains.kotlin.fir.resolve.transformers.isArrayConstructorWithLambda
import org.jetbrains.kotlin.fir.symbols.FirBasedSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirAnonymousFunctionSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirCallableSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirClassLikeSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirConstructorSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirNamedFunctionSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirPropertySymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirRegularClassSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirTypeAliasSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirTypeParameterSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirValueParameterSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirVariableSymbol
import org.jetbrains.kotlin.fir.types.AbbreviatedTypeAttribute
import org.jetbrains.kotlin.fir.types.ConeCapturedType
import org.jetbrains.kotlin.fir.types.ConeClassLikeType
import org.jetbrains.kotlin.fir.types.ConeDefinitelyNotNullType
import org.jetbrains.kotlin.fir.types.ConeErrorType
import org.jetbrains.kotlin.fir.types.ConeFlexibleType
import org.jetbrains.kotlin.fir.types.ConeIntegerLiteralType
import org.jetbrains.kotlin.fir.types.ConeIntersectionType
import org.jetbrains.kotlin.fir.types.ConeKotlinType
import org.jetbrains.kotlin.fir.types.ConeKotlinTypeProjection
import org.jetbrains.kotlin.fir.types.ConeStarProjection
import org.jetbrains.kotlin.fir.types.ConeTypeParameterType
import org.jetbrains.kotlin.fir.types.FirErrorTypeRef
import org.jetbrains.kotlin.fir.types.FirResolvedTypeRef
import org.jetbrains.kotlin.fir.types.FirTypeRef
import org.jetbrains.kotlin.fir.types.ProjectionKind
import org.jetbrains.kotlin.fir.types.coneType
import org.jetbrains.kotlin.fir.types.customAnnotations
import org.jetbrains.kotlin.fir.types.isMarkedNullable
import org.jetbrains.kotlin.fir.types.isSomeFunctionType
import org.jetbrains.kotlin.fir.types.isSuspendOrKSuspendFunctionType
import org.jetbrains.kotlin.fir.types.resolvedType
import org.jetbrains.kotlin.fir.unwrapFakeOverrides
import org.jetbrains.kotlin.fir.visitors.FirVisitorVoid
import org.jetbrains.kotlin.load.java.BuiltinSpecialProperties
import org.jetbrains.kotlin.load.java.SpecialGenericSignatures
import org.jetbrains.kotlin.name.CallableId
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name
import org.jetbrains.kotlin.name.StandardClassIds

private object EmptiedBodyHadLocalClassesKey : FirDeclarationDataKey()

private object EmptiedBodyHadEnumWhensKey : FirDeclarationDataKey()

private object EmptiedBodyHadLocalFunctionsKey : FirDeclarationDataKey()

private object EmptiedBodyHadLocalDelegatedPropertiesKey : FirDeclarationDataKey()

/**
 * Set on a declaration whose unresolved body the ABI pipeline emptied when that body had local
 * classes (see [hasLocalClassShapes]), which keepability can no longer see in the body itself.
 */
var FirDeclaration.emptiedBodyHadLocalClasses: Boolean? by
    FirDeclarationDataRegistry.data(EmptiedBodyHadLocalClassesKey)

/**
 * Whether [element] declares something the JVM backend numbers as a local class of its enclosing
 * declaration (`Outer$name$1`): an anonymous object, a lambda (inlined and invokedynamic ones take
 * a number too), a callable reference or a local class, including in a body emptied before body
 * resolution. Works on raw and on resolved FIR. A contract (`contract { ... }`) generates no code,
 * so its lambda is not one.
 */
fun hasLocalClassShapes(element: FirElement): Boolean {
  var found = false
  element.accept(
      object : FirVisitorVoid() {
        override fun visitElement(element: FirElement) {
          if (found) return
          if (element is FirContractCallBlock || element is FirContractDescription) return
          if (
              element is FirAnonymousFunction ||
                  element is FirAnonymousObject ||
                  element is FirCallableReferenceAccess ||
                  (element is FirRegularClass && element.symbol.classId.isLocal) ||
                  (element is FirDeclaration && element.emptiedBodyHadLocalClasses == true)
          ) {
            found = true
            return
          }
          element.acceptChildren(this)
        }
      },
  )
  return found
}

/**
 * Set on a declaration whose unresolved body the ABI pipeline emptied when that body had local
 * functions or local delegated properties (see [hasLocalFunctionShapes]), which keepability can no
 * longer see in the body itself.
 */
var FirDeclaration.emptiedBodyHadLocalFunctions: Boolean? by
    FirDeclarationDataRegistry.data(EmptiedBodyHadLocalFunctionsKey)

/**
 * Whether [element] declares a function that the JVM backend lifts into the enclosing class as a
 * local function: a named local function, or a local delegated property, whose accessors become
 * `name$lambda-N` methods. Includes bodies emptied before body resolution. Works on raw and on
 * resolved FIR; members of anonymous objects count too, which over-approximates.
 */
fun hasLocalFunctionShapes(element: FirElement): Boolean =
    (element as? FirDeclaration)?.emptiedBodyHadLocalFunctions == true ||
        hasNested(element) {
          (it is FirFunction && it.symbol is FirNamedFunctionSymbol) ||
              (it is FirProperty && it.delegate != null) ||
              (it is FirDeclaration && it.emptiedBodyHadLocalFunctions == true)
        }

/**
 * Set on a declaration whose unresolved body the ABI pipeline emptied when that body had local
 * delegated properties (see [hasLocalDelegatedPropertyShapes]).
 */
var FirDeclaration.emptiedBodyHadLocalDelegatedProperties: Boolean? by
    FirDeclarationDataRegistry.data(EmptiedBodyHadLocalDelegatedPropertiesKey)

/**
 * Whether [element] declares a delegated property nested in it: a local delegated property, or a
 * delegated member of an anonymous object, which over-approximates. Includes bodies emptied before
 * body resolution. Works on raw and on resolved FIR.
 */
fun hasLocalDelegatedPropertyShapes(element: FirElement): Boolean =
    (element as? FirDeclaration)?.emptiedBodyHadLocalDelegatedProperties == true ||
        hasNested(element) {
          (it is FirProperty && it.delegate != null) ||
              (it is FirDeclaration && it.emptiedBodyHadLocalDelegatedProperties == true)
        }

/** Whether [shape] holds for anything nested in [element], not counting [element] itself. */
private fun hasNested(element: FirElement, shape: (FirElement) -> Boolean): Boolean {
  var found = false
  element.acceptChildren(
      object : FirVisitorVoid() {
        override fun visitElement(element: FirElement) {
          if (found) return
          if (shape(element)) {
            found = true
            return
          }
          element.acceptChildren(this)
        }
      },
  )
  return found
}

/**
 * Set on a declaration whose unresolved body the ABI pipeline emptied when that body had a `when`
 * that may read a `$WhenMappings` table (see [hasEnumWhenShapes]), which keepability can no longer
 * see in the body itself.
 */
var FirDeclaration.emptiedBodyHadEnumWhens: Boolean? by
    FirDeclarationDataRegistry.data(EmptiedBodyHadEnumWhensKey)

/**
 * Whether [element] may have a `when` that the JVM backend lowers to a lookup in the
 * `$WhenMappings` class of its enclosing class: a `when` with a subject and a branch that compares
 * the subject with something other than a non-null literal. A comparison with an enum entry is one,
 * and so is `null` for an enum subject. Unresolved code cannot tell an enum subject or entry from
 * other values, so this over-approximates. Includes bodies emptied before body resolution. Works on
 * raw and on resolved FIR.
 */
fun hasEnumWhenShapes(element: FirElement): Boolean {
  var found = false
  element.accept(
      object : FirVisitorVoid() {
        override fun visitElement(element: FirElement) {
          if (found) return
          if (
              (element is FirWhenExpression &&
                  element.subjectVariable != null &&
                  element.branches.any { comparesWithNonLiteral(it.condition) }) ||
                  (element is FirDeclaration && element.emptiedBodyHadEnumWhens == true)
          ) {
            found = true
            return
          }
          element.acceptChildren(this)
        }
      },
  )
  return found
}

private fun comparesWithNonLiteral(condition: FirExpression): Boolean {
  var found = false
  condition.accept(
      object : FirVisitorVoid() {
        override fun visitElement(element: FirElement) {
          if (found) return
          if (
              element is FirEqualityOperatorCall &&
                  element.argumentList.arguments.none {
                    it is FirLiteralExpression && it.value != null
                  }
          ) {
            found = true
            return
          }
          element.acceptChildren(this)
        }
      },
  )
  return found
}

/**
 * What earlier same-named functions whose bodies the source-only ABI does not keep take from the
 * counters that a kept body continues: [localClasses] numbers of the `Outer$name$N` local classes,
 * and [liftedFunctions] numbers of the `name$lambda$N` methods the backend lifts into the class.
 */
private val SUPPRESS_BYTECODE_GENERATION =
    ClassId(FqName("kotlin.internal"), Name.identifier("SuppressBytecodeGeneration"))

private val ASSERT_CALLABLE_ID = CallableId(FqName("kotlin"), Name.identifier("assert"))

class NumberingReplay(val localClasses: Int, val liftedFunctions: Int) {
  operator fun plus(other: NumberingReplay) =
      NumberingReplay(localClasses + other.localClasses, liftedFunctions + other.liftedFunctions)
}

/**
 * Decides whether the body of a non-private inline function can be kept in the source-only ABI,
 * and, with [lowerableOnly], whether that of a private inline function that such a body calls can
 * be restored with it.
 *
 * Every declaration the function's signature and body reference (calls, types, implicit receivers
 * and type arguments) must be declared in this module's own Kotlin sources or be a library
 * declaration that [isLibraryDeclarationAllowed] accepts; unresolved references, and declarations
 * of Kosabi stub files, never qualify. With [lowerableOnly], the body must also have a shape that
 * k2-jvm-abi-gen can emit as a plain method body: see [hasLowerableShape].
 *
 * @param isLibraryDeclarationAllowed called with the fully qualified name of a library class, or of
 *   a top-level library function, property or typealias (then `isTopLevelMember` is true).
 * @param isStubFile true for the Kosabi stub files of the ABI compilation.
 */
class InlineBodyKeepability(
    private val session: FirSession,
    private val lowerableOnly: Boolean,
    private val isStubFile: (FirFile) -> Boolean = { false },
    private val isLibraryDeclarationAllowed: (fqName: String, isTopLevelMember: Boolean) -> Boolean,
    // Annotations named as triggers in this compilation's plugin options
    // (allopen/noarg/sam-with-receiver `annotation=` values, preset expansions):
    // rejected even when their package is allowlisted.
    private val pluginTriggerAnnotations: Set<String> = emptySet(),
    // Whether the backend compiles a lambda that is not inlined to an invokedynamic lambda (the
    // `-Xlambdas` scheme), or null if unknown; see [numberingReplayRejectReason].
    private val lambdasAreIndy: Boolean? = null,
    // Called before the rule reads a function's body, which can still be unresolved then (see
    // k2-jvm-abi-gen's lazily resolved stand-in sources).
    private val prepare: (FirFunction) -> Unit = {},
    // Annotations that the compilation names in `-opt-in`: accepted as opt-in markers when their
    // class does not show `@RequiresOptIn`, as a Kosabi stub of a dependency's marker does not.
    private val optInArgumentMarkers: Set<String> = emptySet(),
    // k2-jvm-abi-gen's `composableInlineBodies` option: a body that abi-gen lowers with the Compose
    // compiler's own extension (the body of a `@Composable` function, or one that holds a
    // composable lambda) may carry `@Composable` on the function, its types and its lambdas, and
    // may hold composable lambdas; a `@Composable` function may also be `@ReadOnlyComposable`.
    // Other Compose annotations stay rejected.
    private val composableBodies: Boolean = false,
    // Whether the body of the `actual` function of an `expect` function of this module reaches the
    // source-only ABI: the backend calls the `actual` function instead, and inlines its body. A
    // multiplatform compilation analyzes the `actual` declaration in another fragment's session.
    private val isActualKept: (FirCallableSymbol<*>) -> Boolean = { false },
    // Whether the session analyzes the platform fragment (`jvmMain`) or a single-fragment module,
    // rather than a fragment that the platform one refines (`commonMain`).
    private val isPlatformFragment: Boolean = true,
    // The applicability check's view of a body that only passes a value parameter on (see
    // [passThroughUses]): the class of that parameter's type need not be on the reduced classpath.
    private val passThroughParameters: Boolean = false,
    // Whether the backend finds the class that actualizes the `expect` class with this class id,
    // for a kept body that names it. A multiplatform compilation converts a kept body after
    // actualization, so the body still names the `expect` class. Null: no body names one.
    private val isExpectClassActualized: ((ClassId) -> Boolean)? = null,
    // Optional check for library typealiases so callers that index top-level typealiases
    // separately from top-level functions and properties avoid name collisions between them.
    private val isLibraryTypeAliasAllowed: (fqName: String) -> Boolean = {
      isLibraryDeclarationAllowed(it, true)
    },
) {
  /** The [optInArgumentMarkers] that each function's signature or body carries. */
  val optInArgumentMarkersOf: MutableMap<FirFunction, MutableSet<String>> = HashMap()

  private val verdicts = HashMap<FirFunction, Boolean>()
  private val rejectDetails = HashMap<FirFunction, String>()
  private val inProgress = HashSet<FirFunction>()
  private val numberingReplays = HashMap<FirFunction, NumberingReplay>()
  private val containerIndexes = IdentityHashMap<Any, ContainerNameIndex>()
  private val numberingChainsCache = IdentityHashMap<FirElement, List<List<InlineCallee>>>()
  private val localClassShapesCache = IdentityHashMap<FirElement, Boolean>()

  private class ContainerNameIndex(
      val declarations: List<FirDeclaration>,
      val byExactName: HashMap<Name, MutableList<FirDeclaration>>?,
      val byCaseInsensitiveName: HashMap<String, MutableList<FirDeclaration>>?,
  )

  private fun caseInsensitiveKey(s: String): String {
    val chars = CharArray(s.length)
    for (i in s.indices) {
      chars[i] = s[i].uppercaseChar().lowercaseChar()
    }
    return String(chars)
  }

  private fun cachedHasLocalClassShapes(element: FirElement): Boolean =
      localClassShapesCache.getOrPut(element) { hasLocalClassShapes(element) }

  @OptIn(DirectDeclarationsAccess::class)
  private fun containerIndex(function: FirFunction): ContainerNameIndex? {
    val classId = function.symbol.callableId?.classId
    val container: Any =
        (if (classId != null) regularClass(classId)
        else session.firProvider.getFirCallableContainerFile(function.symbol)) ?: return null
    return containerIndexes.getOrPut(container) {
      val declarations =
          when (container) {
            is FirRegularClass -> container.declarations
            is FirFile -> container.declarations
            else -> emptyList()
          }
      if (declarations.size <= 16) {
        return@getOrPut ContainerNameIndex(declarations, null, null)
      }
      val byExact = HashMap<Name, MutableList<FirDeclaration>>()
      val byCi = HashMap<String, MutableList<FirDeclaration>>()
      for (declaration in declarations) {
        val declName =
            when (declaration) {
              is FirFunction -> (declaration.symbol as? FirNamedFunctionSymbol)?.name
              is FirProperty -> declaration.name
              is FirRegularClass -> declaration.name
              else -> null
            } ?: continue
        if (declaration !is FirRegularClass) {
          byExact.getOrPut(declName) { ArrayList(2) }.add(declaration)
        }
        byCi.getOrPut(caseInsensitiveKey(declName.asString())) { ArrayList(2) }.add(declaration)
      }
      ContainerNameIndex(declarations, byExact, byCi)
    }
  }

  private fun candidatesByCaseInsensitiveName(
      function: FirFunction,
      name: Name,
  ): List<FirDeclaration>? {
    val index = containerIndex(function) ?: return null
    val byCi = index.byCaseInsensitiveName ?: return index.declarations
    return byCi[caseInsensitiveKey(name.asString())]
  }

  private fun candidatesByExactName(function: FirFunction, name: Name): List<FirDeclaration>? {
    val index = containerIndex(function) ?: return null
    val byExact = index.byExactName ?: return index.declarations
    return byExact[name]
  }

  /** The functions the applicability check reports as inline functions. */
  fun isCandidate(function: FirFunction): Boolean {
    // An `expect` declaration has no body and no code: its `actual` declaration is the candidate.
    if (function.status.isExpect) return false
    if (isWithoutBytecode(function)) return false
    if (function.symbol is FirNamedFunctionSymbol) {
      return function.isInline && !function.effectiveVisibility.privateApi
    }
    // Property accessors carry no name; the inline flag lives on the accessors themselves
    // (an `inline var` with explicit accessors has isInline=false on the property).
    if (function is FirPropertyAccessor) {
      return function.isInline && !function.effectiveVisibility.privateApi
    }
    return false
  }

  /**
   * Whether [function] is declared in a `@kotlin.internal.SuppressBytecodeGeneration` file (the
   * stdlib's `jvm/builtins`, whose `arrayOf` and `enumValues` have no body): the backend generates
   * no code for it and lowers each call to it as an intrinsic. There is no body to keep, and a body
   * that calls it inlines nothing from it.
   */
  fun isWithoutBytecode(function: FirFunction): Boolean {
    if (function.origin != FirDeclarationOrigin.Source) return false
    val symbol = function.symbol
    val file =
        runCatching {
          val classId = symbol.callableId?.classId
          if (classId != null) {
            firProviderOf(symbol).getFirClassifierContainerFileIfAny(classId.outermostClassId)
          } else {
            firProviderOf(symbol).getFirCallableContainerFile(symbol)
          }
        }
            .getOrNull() ?: return false
    return file.annotations.any {
      it.annotationTypeRef.coneTypeOrNull?.classId == SUPPRESS_BYTECODE_GENERATION
    }
  }

  fun isKeepable(function: FirFunction): Boolean {
    verdicts[function]?.let {
      return it
    }
    // A re-entrant query runs through the local-class numbering check: the check queries an
    // earlier same-named declaration whose own evaluation calls back into this function (an
    // overload that delegates to this one, for example). Calls alone cannot cycle, since the
    // compiler rejects recursive inline functions.
    // With lowerableOnly, answer optimistically. If the earlier declaration is genuinely keepable,
    // its body reaches the ABI and this function's classes number correctly; if it is not, abi-gen
    // reports the earlier declaration as its own error, failing the build before a misnumbered
    // body ships. Without lowerableOnly (applicability) no numbering check runs, so a cycle strips
    // as before.
    if (!inProgress.add(function)) return lowerableOnly
    val result =
        try {
          compute(function)
        } finally {
          inProgress.remove(function)
        }
    verdicts[function] = result
    return result
  }

  /**
   * A private inline function of this module, which a kept body may call: the backend inlines its
   * body into the kept body, so the ABI restores that body too (see [privateInlineCalleesOf]).
   */
  fun isPrivateInlineFunction(function: FirFunction): Boolean =
      function.symbol is FirNamedFunctionSymbol &&
          function.isInline &&
          (function.status as? FirResolvedDeclarationStatus)?.visibility == Visibilities.Private

  /**
   * The private inline functions of this module that [function]'s body and parameter defaults call.
   * Each of them is keepable when [function] is: [isKeepable] checks such a callee's body with the
   * same rules.
   */
  fun privateInlineCalleesOf(function: FirFunction): List<FirFunction> {
    val callees = mutableListOf<FirFunction>()
    function.acceptChildren(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (element is FirFunctionCall) {
              val callee =
                  ((element.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
                          as? FirNamedFunctionSymbol)
                      ?.unwrapFakeOverrides()
                      ?.fir
              if (
                  callee != null &&
                      callee.origin.fromSource &&
                      isPrivateInlineFunction(callee) &&
                      callees.none { it === callee }
              ) {
                callees += callee
              }
            }
            element.acceptChildren(this)
          }
        },
    )
    return callees
  }

  private fun compute(function: FirFunction): Boolean {
    prepare(function)
    val restorable = lowerableOnly && isPrivateInlineFunction(function)
    if (!(isCandidate(function) || restorable) || function.body == null) {
      return false
    }
    if (lowerableOnly) {
      shapeRejectReason(function)?.let {
        rejectDetails[function] = it
        return false
      }
    }
    unactualizedExpectClassRejectReason(function)?.let {
      rejectDetails[function] = it
      return false
    }
    val visitor = Visitor(function)
    function.accept(visitor)
    visitor.rejectDetail?.let { rejectDetails[function] = it }
    if (visitor.keepable && lowerableOnly) {
      (localClassNumberingRejectReason(function) ?: localDelegatedPropertyRejectReason(function))
          ?.let {
            rejectDetails[function] = it
            return false
          }
    }
    return visitor.keepable
  }

  /**
   * The JVM backend numbers the classes of a function's anonymous objects, lambdas and callable
   * references (`Outer$name$1`) with one counter per enclosing name, in declaration order, and an
   * inlined or invokedynamic lambda takes a number too. It keys the counter by the name in upper
   * case, and numbers the local classes of a nested class's constructors and `init` blocks under
   * `Outer$Nested`. A declaration earlier in the same container whose name differs at most in case
   * therefore takes the first numbers; its body reaches the ABI only when it is a kept inline
   * function, so otherwise the kept body's classes would be numbered from 1 instead of matching the
   * classes its callers' full compile names, unless the ABI replays the numbers the earlier body
   * takes (see [numberingReplayRejectReason]). A body without classes of its own (see
   * [hasOwnLocalClasses]) and without inlined lambdas (see [hasNumberedInlinedLambdas]) names no
   * local class number, so nothing before it matters. Shapes living in a called inline body are
   * invisible here; [transitiveNumberingDonors] finds them for the IR-time reconstruct-or-reject
   * decision instead of rejecting eagerly.
   */
  @OptIn(DirectDeclarationsAccess::class)
  private fun localClassNumberingRejectReason(function: FirFunction): String? {
    val name = (function.symbol as? FirNamedFunctionSymbol)?.name ?: return null
    if (!hasOwnLocalClasses(function) && !hasNumberedInlinedLambdas(function)) return null
    val inClass = function.symbol.callableId?.classId != null
    val candidates = candidatesByCaseInsensitiveName(function, name) ?: return null
    for (declaration in candidates) {
      if (declaration === function) return null
      val declarationName =
          when (declaration) {
            is FirFunction -> (declaration.symbol as? FirNamedFunctionSymbol)?.name
            is FirProperty -> declaration.name
            is FirRegularClass -> declaration.name.takeIf { inClass }
            else -> null
          }
      if (declarationName?.asString()?.equals(name.asString(), ignoreCase = true) != true) continue
      if (declaration is FirRegularClass) {
        if (
            declaration.declarations.any {
              (it is FirConstructor || it is FirAnonymousInitializer) &&
                  cachedHasLocalClassShapes(it)
            }
        ) {
          return "not lowerable: the constructors or `init` blocks of the nested class " +
              "`$declarationName` take the first numbers of the local classes of `$name`"
        }
        continue
      }
      if (!cachedHasLocalClassShapes(declaration)) continue
      if (declaration is FirFunction && isCandidate(declaration) && isKeepable(declaration)) {
        continue
      }
      if (declarationName != name) {
        return "not lowerable: an earlier `$declarationName`, whose name differs from `$name` " +
            "only in case, takes the first numbers of its local classes"
      }
      // An earlier function that inlines shaped bodies lowers real as a numbering donor (see
      // [transitiveNumberingDonors]), which takes its numbers itself.
      if (declaration is FirFunction && collectNumberingChains(declaration.body).isNotEmpty()) {
        continue
      }
      val reason = numberingReplayRejectReason(declaration, function) ?: continue
      return "not lowerable: an earlier `$name` takes the first numbers of its local classes, " +
          "which the source-only ABI cannot replay: $reason"
    }
    return null
  }

  /**
   * Earlier same-named declarations whose inlined content consumes this name's numbers. Each match
   * calls an in-module inline function whose body carries local-class shapes (see
   * [hasLocalClassShapes]), following the chain through shapeless inline middles, or reads a
   * property whose inline accessor body carries them. The shapes are invisible in the declaration
   * itself, but once inlined at IR time they shift a later same-named kept body. A bodyless
   * (library) inline callee ends nothing unless it is reified or an accessor: reified operations
   * regenerate per instantiation at the call site, and inline accessors inline there too.
   *
   * A candidate with no numbering needs of its own — no local classes (see [hasOwnLocalClasses])
   * and no transitive chains through in-module inline callees — emits no local classes, so a
   * purely-direct earlier donor (one that calls no in-module shaped body itself) cannot shift it:
   * such donors are dropped from the scan. (A same-named non-inline donor's own classes are its
   * implementation detail; they never inline into the candidate.) Donors with transitive content
   * still lower real: the reservation keeps inlined-lambda marker numbering exact.
   */
  fun transitiveNumberingDonors(function: FirFunction): NumberingDonorScan {
    val name = (function.symbol as? FirNamedFunctionSymbol)?.name ?: return NumberingDonorScan.None
    val candidates = candidatesByExactName(function, name)
    if (candidates.isNullOrEmpty() || candidates[0] === function) return NumberingDonorScan.None
    val consumerNeedsNumbering =
        hasOwnLocalClasses(function) || collectNumberingChains(function.body).isNotEmpty()
    val donors = mutableListOf<TransitiveDonor>()
    for (declaration in candidates) {
      if (declaration === function) break
      val declName =
          when (declaration) {
            is FirFunction -> (declaration.symbol as? FirNamedFunctionSymbol)?.name
            is FirProperty -> declaration.name
            else -> null
          }
      if (declName != name) continue
      if (declaration is FirFunction && declaration.isInline && isKeepable(declaration)) continue
      if (declaration is FirFunction) {
        // An earlier declaration with local-class shapes of its own consumes this name's numbers
        // just as inlined content does: the donor lowers real either way. The eager check already
        // rejects the combination when the consumer has classes of its own; without them the
        // consumer defers here instead of numbering silently from 1.
        val chains = collectNumberingChains(declaration.body)
        if (!cachedHasLocalClassShapes(declaration) && chains.isEmpty()) continue
        // Numbers that the ABI replays (see [numberingReplayRejectReason]) need no donor: lowering
        // it real as well would take them twice.
        if (chains.isEmpty() && numberingReplayRejectReason(declaration, function) == null) continue
        val flat = chains.flatten()
        donors +=
            TransitiveDonor(
                donor = declaration,
                callees = flat.map { it.symbol }.distinct(),
                terminals = flat.filter { it.body == null }.map { it.symbol }.distinct(),
                reason =
                    if (chains.isEmpty()) {
                      "not lowerable: an earlier `$name` declares local classes, which take " +
                          "the first numbers"
                    } else {
                      "not lowerable: an earlier `$name` inlines " +
                          chains.joinToString("; ") { chain ->
                            chain.joinToString(" → ") { it.display }
                          } +
                          ", whose local classes take the first numbers"
                    },
                donorDesc =
                    if (
                        hasMangledMemberReturn(declaration) || hasNestedNamedFunction(declaration)
                    ) {
                      null
                    } else {
                      jvmDescriptor(declaration)
                    },
            )
        continue
      }
      // A same-named property rejects only when it could carry numbering content: its delegate,
      // initializer or accessors hold local-class shapes (or did before emptying, via the
      // emptied-body marker). A provably-shapeless declaration (e.g. `const val compute = 1`)
      // consumes no numbers. Same-container properties are always local, so their bodies or
      // markers are visible here.
      if (
          declaration is FirProperty &&
              cachedHasLocalClassShapes(declaration) &&
              consumerNeedsNumbering
      ) {
        return NumberingDonorScan.Unmappable(
            "not lowerable: an earlier `$name` is not a function, so its inlined content " +
                "cannot be reconstructed",
        )
      }
    }
    if (!consumerNeedsNumbering && donors.all { it.callees.isEmpty() }) {
      // A candidate that emits no local classes needs no reservation: purely-direct donors'
      // classes never reach it.
      return NumberingDonorScan.None
    }
    return NumberingDonorScan.Found(donors)
  }

  /** The numbering-donor scan for one kept function: none, found, or never reconstructible. */
  sealed interface NumberingDonorScan {
    data object None : NumberingDonorScan

    data class Found(val donors: List<TransitiveDonor>) : NumberingDonorScan

    data class Unmappable(val reason: String) : NumberingDonorScan
  }

  /** An earlier same-named declaration calling inlinable bodies, with its consumer. */
  data class TransitiveDonor(
      /** The earlier declaration whose IR-time inlined content consumes the name's numbers. */
      val donor: FirFunction,
      /**
       * Every inline symbol on the consumption paths, direct first: the chains from the donor to
       * each shaped body. All must be kept for the content to be reconstructed.
       */
      val callees: List<FirCallableSymbol<*>>,
      /**
       * The bodyless symbols among [callees] (library reified functions, library inline accessors,
       * and bodyless callees with crossinline or suspend parameters such as `Sequence { }`): their
       * content regenerates from the library at the call site in every compilation, so the restore
       * gate does not require them kept.
       */
      val terminals: List<FirCallableSymbol<*>>,
      /** The keep-rejection text if the content cannot be reconstructed. */
      val reason: String,
      /**
       * The donor's JVM method descriptor, or null when it cannot be established exactly:
       * unmappable signature shapes (context receivers, type variables, literal types, local
       * classes, non-null value classes, suspend-function types), name-mangling parameter or
       * member-return types (unsigned and value classes, nullable or not), or a named local
       * function declared in the donor body (its private static helper cannot be named exactly).
       * Null reconstructs nothing: the consumer is rejected instead.
       */
      val donorDesc: String?,
  )

  /** One inline step on a consumption path: the symbol that must be kept, with its body. */
  private data class InlineCallee(
      val symbol: FirCallableSymbol<*>,
      val body: FirElement?,
      val display: String,
  )

  /**
   * Every chain of in-module inline callees from [body] to a shaped body, direct first. A call to
   * an inline function with shapes ends the chain; a shapeless inline callee continues through its
   * body (it inlines into the donor, and the shaped body behind it inlines further). A reified
   * library callee, or a library inline accessor, with no FIR body here ends the chain as a
   * terminal entry: it regenerates at the call site. Reads of properties with shaped inline
   * accessors match the same way. Non-inline and non-reified body-less function callees end
   * nothing: their classes are numbered where they are declared, not at the call site. Each direct
   * callee is followed with a fresh visited set, so chains that share a callee behind different
   * middles are each recorded.
   */
  private fun collectNumberingChains(body: FirElement?): List<List<InlineCallee>> {
    if (body == null) return emptyList()
    return numberingChainsCache.getOrPut(body) {
      val roots = mutableListOf<InlineCallee>()
      body.accept(
          object : FirVisitorVoid() {
            override fun visitElement(element: FirElement) {
              roots += inlineCallees(element)
              element.acceptChildren(this)
            }
          },
      )
      roots
          .flatMap { followNumberingChain(it, emptyList(), HashSet<FirCallableSymbol<*>>()) }
          .distinct()
    }
  }

  private fun followNumberingChain(
      callee: InlineCallee,
      chain: List<InlineCallee>,
      visited: Set<FirCallableSymbol<*>>,
  ): List<List<InlineCallee>> {
    if (callee.symbol in visited) return emptyList()
    val next = chain + callee
    if (callee.body == null) return listOf(next)
    if (cachedHasLocalClassShapes(callee.body)) return listOf(next)
    val found = mutableListOf<List<InlineCallee>>()
    callee.body.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            for (nested in inlineCallees(element)) {
              found += followNumberingChain(nested, next, visited + callee.symbol)
            }
            element.acceptChildren(this)
          }
        },
    )
    return found
  }

  /**
   * The in-module inline callees of one expression: called functions, and the inline accessors of
   * read or written properties. Each carries the body that inlines and the name the rejection
   * reports.
   */
  private fun inlineCallees(element: FirElement): List<InlineCallee> {
    if (element is FirFunctionCall) {
      val callee =
          (element.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
              as? FirNamedFunctionSymbol ?: return emptyList()
      val fir = callee.fir as? FirFunction ?: return emptyList()
      if (!fir.isInline) return emptyList()
      val body = fir.body
      if (body == null) {
        // A bodyless (library) inline callee regenerates nothing unless it is reified or it must
        // defer a lambda: a reified operation regenerates per instantiation at the call site, while
        // a crossinline or suspend parameter is boxed into a call-site class (e.g. stdlib
        // `Sequence { }` wraps its iterator in an anonymous object), consuming its numbers.
        val regenerates =
            fir.typeParameters.any { it.symbol.fir.isReified } ||
                fir.valueParameters.any { param ->
                  param.isCrossinline ||
                      (param.returnTypeRef.coneTypeOrNull as? ConeClassLikeType)
                          ?.lookupTag
                          ?.classId
                          ?.shortClassName
                          ?.asString()
                          ?.startsWith("SuspendFunction") == true
                }
        if (!regenerates) return emptyList()
        return listOf(InlineCallee(callee, null, "`${callee.callableId}`"))
      }
      return listOf(InlineCallee(callee, body, "`${callee.callableId}`"))
    }
    if (element is FirPropertyAccessExpression) {
      val property =
          (element.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
              as? FirPropertySymbol ?: return emptyList()
      val prop = property.callableId?.toString() ?: return emptyList()
      return listOfNotNull(property.getterSymbol, property.setterSymbol).mapNotNull { accessor ->
        val fir = accessor.fir as? FirPropertyAccessor ?: return@mapNotNull null
        if (!fir.isInline) return@mapNotNull null
        val display = "`$prop${if (accessor === property.getterSymbol) ".get" else ".set"}`"
        val body = fir.body
        if (body == null) {
          // A bodyless (library) inline accessor regenerates at the call site like a reified
          // terminal: record it; the restore gate exempts it the same way.
          return@mapNotNull InlineCallee(accessor, null, display)
        }
        InlineCallee(accessor, body, display)
      }
    }
    return emptyList()
  }

  /**
   * The JVM method descriptor for [function]'s erased signature, or null when it cannot be
   * established exactly. The extension receiver, if any, leads the parameters, as the backend
   * passes it; a suspend function gains the trailing continuation parameter the backend adds.
   * Nullable primitives box; most classes map by package. No descriptor form exists for context
   * parameters, type variables, literal types, local classes, non-null value classes and
   * suspend-function types: all fall back to null (fail closed). Unsigned and value-class
   * parameters are rejected before mapping (see [hasMangledParamType]).
   */
  /**
   * The bounds of the type parameters in scope of the descriptor [jvmDescriptor] builds, by name: a
   * type variable's lookup tag names it, and not every compiler version reaches its symbol from the
   * tag.
   */
  private var typeParameterBounds: Map<Name, List<ConeKotlinType>> = emptyMap()

  private fun jvmDescriptor(function: FirFunction): String? {
    val outer = typeParameterBounds
    val owner = function.symbol.callableId?.classId?.let(::regularClass)
    typeParameterBounds =
        (owner?.typeParameters.orEmpty() + function.typeParameters).associate { parameter ->
          parameter.symbol.name to parameter.symbol.resolvedBounds.map { it.coneType }
        }
    try {
      return jvmDescriptorInScope(function)
    } finally {
      typeParameterBounds = outer
    }
  }

  private fun jvmDescriptorInScope(function: FirFunction): String? {
    // Context parameters are not mapped: fail closed until their order is proven.
    if (function.contextParameters.isNotEmpty()) return null
    // An unsigned or value-class parameter mangles the JVM name with an unpredictable hash.
    if (hasMangledParamType(function)) return null
    val receivers =
        function.receiverParameter?.let {
          listOf(it.typeRef.coneTypeOrNull?.let(::jvmTypeDescriptor) ?: return null)
        } ?: emptyList()
    val params =
        function.valueParameters.map { param ->
          val typeRef = param.returnTypeRef.coneTypeOrNull ?: return null
          if (!param.isVararg) {
            jvmTypeDescriptor(typeRef) ?: return null
          } else {
            // A vararg erases to an array of the component's erased type: primitives stay
            // primitive, unlike the boxed components of a generic `Array`. FIR stores a
            // primitive vararg directly as its primitive array (`vararg xs: Int` is `IntArray`,
            // seen in the ABI compile itself) and any other vararg in the wrapped `Array<out T>`
            // form, whose `out` projection marks the component.
            val normalized =
                when (typeRef) {
                  is ConeFlexibleType -> typeRef.lowerBound
                  is ConeDefinitelyNotNullType -> typeRef.original
                  else -> typeRef
                }
            val arrayType =
                (normalized as? ConeClassLikeType)?.takeIf {
                  it.lookupTag.classId.shortClassName.asString() == "Array"
                }
            if (arrayType != null) {
              val arrayArg =
                  arrayType.typeArguments.singleOrNull() as? ConeKotlinTypeProjection ?: return null
              // Only an `out` projection is the wrapped form; an invariant `Array` is the
              // element itself (possibly an array, which boxes its own components). Wrapped
              // components erase in generic-argument mode (`vararg Array<UIntArray>` is
              // `UIntArray[]`, ground truth by javap).
              if (arrayArg.kind == ProjectionKind.OUT) {
                "[" + (jvmTypeDescriptorInner(arrayArg.type, false, true, true) ?: return null)
              } else {
                "[" + (jvmTypeDescriptor(normalized) ?: return null)
              }
            } else {
              // Already an array (`IntArray` and friends): its descriptor is exact as is.
              jvmTypeDescriptor(normalized) ?: return null
            }
          }
        }
    // A suspend function returns `Object` at the JVM level however it is declared.
    val returns =
        if (function.isSuspend) {
          "Ljava/lang/Object;"
        } else {
          function.returnTypeRef.coneTypeOrNull?.let { jvmTypeDescriptor(it, isReturn = true) }
              ?: return null
        }
    val suspension = if (function.isSuspend) "Lkotlin/coroutines/Continuation;" else ""
    return (receivers + params).joinToString(
        separator = "",
        prefix = "(",
        postfix = "$suspension)$returns",
    )
  }

  /**
   * Whether any value parameter (or the receiver, which the backend passes first) would mangle the
   * JVM name: unsigned and value-class parameter types gain an unpredictable hash suffix, so no
   * stub key can name them. Member value-class returns mangle too; see [hasMangledMemberReturn].
   */
  private fun hasMangledParamType(function: FirFunction): Boolean {
    val params =
        listOfNotNull(function.receiverParameter?.typeRef?.coneTypeOrNull) +
            function.valueParameters.mapNotNull { it.returnTypeRef.coneTypeOrNull }
    return params.any(::isMangledParamType)
  }

  private fun isMangledParamType(type: ConeKotlinType): Boolean =
      when (type) {
        is ConeFlexibleType -> isMangledParamType(type.lowerBound)
        is ConeDefinitelyNotNullType -> isMangledParamType(type.original)
        is ConeClassLikeType -> {
          // Nullable or not: an unsigned or value-class parameter mangles the JVM name with an
          // unpredictable hash (`a1-ExVfyTY(kotlin.UInt)`, ground truth by javap), so no stub key
          // can name it. A direct unsigned-array parameter keeps its plain name
          // (`ua(kotlin.UIntArray[])`), so unsigned arrays never flag parameters.
          val classId = type.lookupTag.classId
          if (
              classId.packageFqName.asString() == "kotlin" &&
                  classId.shortClassName.asString() in UNSIGNED_ARRAYS
          ) {
            return false
          }
          isMangledClassifier(classId)
        }
        else -> false
      }

  /**
   * Whether [classId] can mangle a JVM name: unsigned types, unsigned arrays and value classes do,
   * nullable or not (`a1-ExVfyTY`, `a2-v1W5SeY`, member `ta-g_c56RQ`, all ground truth by javap).
   * Value classes mangle from any package: user value classes behave exactly like `kotlin.UInt`, so
   * the inline-or-value check runs before the `kotlin` package gate.
   */
  private fun isMangledClassifier(classId: ClassId): Boolean {
    if (isInlineOrValueClass(classId)) return true
    if (classId.packageFqName.asString() != "kotlin") return false
    val short = classId.shortClassName.asString()
    return short in UNSIGNED || short in UNSIGNED_ARRAYS
  }

  /**
   * Whether [function]'s declared return type mangles a MEMBER's JVM name. Top-level functions
   * never mangle for the return type (`f1`, `f2` plain by javap); members do (`t1-OGnWXxg`,
   * `t2-gbq4QnA`, `t3-hIQOoDM`, `t4-iAqF9CU`, `ta-g_c56RQ`). Only the top-level classifier counts
   * (`List<UInt>` member returns stay plain).
   */
  private fun hasMangledMemberReturn(function: FirFunction): Boolean {
    if (function.symbol.callableId?.classId == null) return false
    val returnType = function.returnTypeRef.coneTypeOrNull ?: return false
    val normalized =
        when (returnType) {
          is ConeFlexibleType -> returnType.lowerBound
          is ConeDefinitelyNotNullType -> returnType.original
          else -> returnType
        }
    val classId = (normalized as? ConeClassLikeType)?.lookupTag?.classId ?: return false
    return isMangledClassifier(classId)
  }

  /**
   * Whether [function]'s body declares a named local function: it compiles to a private static
   * helper (`nested$inner`, ground truth by javap) that the stubber cannot name exactly, so such
   * donors fail closed. Lambdas and anonymous objects generate numbered classes instead, which the
   * numbering side effect reproduces exactly. The members of an anonymous object or a local class
   * (its constructor, accessors and functions) compile into that class.
   */
  private fun hasNestedNamedFunction(function: FirFunction): Boolean {
    val body = function.body ?: return false
    var found = false
    body.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (found) return
            if (element is FirClass) return
            if (element is FirFunction && element !is FirAnonymousFunction) {
              found = true
              return
            }
            element.acceptChildren(this)
          }
        },
    )
    return found
  }

  private val UNSIGNED = setOf("UByte", "UShort", "UInt", "ULong")

  private val UNSIGNED_ARRAYS = setOf("UByteArray", "UShortArray", "UIntArray", "ULongArray")

  private fun jvmTypeDescriptor(type: ConeKotlinType, isReturn: Boolean = false): String? =
      jvmTypeDescriptorInner(type, isReturn, type.isMarkedNullable, false)

  private fun jvmTypeDescriptorInner(
      type: ConeKotlinType,
      isReturn: Boolean,
      nullable: Boolean,
      isArrayComponent: Boolean,
  ): String? =
      when (type) {
        is ConeFlexibleType ->
            jvmTypeDescriptorInner(type.lowerBound, isReturn, nullable, isArrayComponent)
        is ConeDefinitelyNotNullType ->
            jvmTypeDescriptorInner(type.original, isReturn, false, isArrayComponent)
        is ConeErrorType -> null
        // A type variable erases to its bound, as a generic argument (`Object` without one). More
        // than one bound fails closed: the erasure picks one by kind.
        is ConeTypeParameterType -> {
          val bounds = typeParameterBounds[type.lookupTag.name]
          when (bounds?.size) {
            null -> null
            0 -> "Ljava/lang/Object;"
            1 -> jvmTypeDescriptorInner(bounds.single(), false, true, true)
            else -> null
          }
        }
        is ConeClassLikeType -> {
          val classId = type.lookupTag.classId
          if (classId.isLocal) return null
          val short = classId.shortClassName.asString()
          // Suspend-function values erase by lowering context, not by name.
          if (short.startsWith("SuspendFunction")) return null
          jdkDescriptor(classId)?.let {
            return it
          }
          when (classId.packageFqName.asString()) {
            "kotlin" -> kotlinDescriptor(classId, short, type, isReturn, nullable, isArrayComponent)
            "kotlin.collections" -> kotlinCollectionsDescriptor(classId, short)
            else -> {
              if (isInlineOrValueClass(classId)) {
                // A nullable value class erases to its box, which names it exactly; the
                // underlying type of a non-null one cannot be named here.
                if (!nullable) return null
              }
              val pkg = classId.packageFqName.asString()
              val pkgPrefix = if (pkg.isEmpty()) "" else pkg.replace('.', '/') + "/"
              "L$pkgPrefix${classId.relativeClassName.asString().replace('.', '$')};"
            }
          }
        }
        else -> null
      }

  /**
   * JVM descriptors for the classes the backend maps to the JDK, across the `kotlin` packages that
   * declare them. Collection interfaces live in `kotlin.collections`, the rest in `kotlin`;
   * anything else keeps its Kotlin class. A user class that happens to share a short name is never
   * mapped: the package must match too.
   */
  private fun jdkDescriptor(classId: ClassId): String? {
    val pkg = classId.packageFqName.asString()
    val short = classId.shortClassName.asString()
    val relative = classId.relativeClassName.asString()
    if (
        (pkg == "kotlin" || pkg == "kotlin.collections") &&
            (relative == "Map.Entry" || relative == "MutableMap.MutableEntry")
    ) {
      return "Ljava/util/Map\$Entry;"
    }
    if (pkg == "kotlin" || pkg == "kotlin.collections") {
      when (short) {
        "Collection",
        "MutableCollection" -> return "Ljava/util/Collection;"
        "List",
        "MutableList" -> return "Ljava/util/List;"
        "Set",
        "MutableSet" -> return "Ljava/util/Set;"
        "Map",
        "MutableMap" -> return "Ljava/util/Map;"
        "Iterable",
        "MutableIterable" -> return "Ljava/lang/Iterable;"
        "Iterator",
        "MutableIterator" -> return "Ljava/util/Iterator;"
        "ListIterator",
        "MutableListIterator" -> return "Ljava/util/ListIterator;"
      }
    }
    if (pkg == "kotlin.text" && (short == "StringBuilder" || short == "Appendable")) {
      return if (short == "StringBuilder") "Ljava/lang/StringBuilder;" else "Ljava/lang/Appendable;"
    }
    // Expect/actual classes FIR keeps unexpanded: `Cloneable` and `Int.Companion` (all ground
    // truth by javap). Other companions (`String.Companion`, ...) stay unmapped and fail closed
    // downstream.
    if (pkg == "kotlin" && relative == "Int.Companion") {
      return "Lkotlin/jvm/internal/IntCompanionObject;"
    }
    if (pkg == "kotlin.concurrent.atomics" && short == "AtomicInt") {
      return "Ljava/util/concurrent/atomic/AtomicInteger;"
    }
    if (pkg != "kotlin") return null
    return when (short) {
      "Any" -> "Ljava/lang/Object;"
      "String" -> "Ljava/lang/String;"
      "CharSequence" -> "Ljava/lang/CharSequence;"
      "Cloneable" -> "Ljava/lang/Cloneable;"
      "Comparable" -> "Ljava/lang/Comparable;"
      "Comparator" -> "Ljava/util/Comparator;"
      "Number" -> "Ljava/lang/Number;"
      "Enum" -> "Ljava/lang/Enum;"
      "Annotation" -> "Ljava/lang/annotation/Annotation;"
      "Throwable" -> "Ljava/lang/Throwable;"
      "Exception" -> "Ljava/lang/Exception;"
      "RuntimeException" -> "Ljava/lang/RuntimeException;"
      "Error" -> "Ljava/lang/Error;"
      "Appendable" -> "Ljava/lang/Appendable;"
      "Nothing" -> "Ljava/lang/Void;"
      else -> null
    }
  }

  /**
   * JVM descriptors for the `kotlin` package: primitives (boxed when nullable), arrays, the
   * function interfaces, and the classes the backend maps to the JDK. Anything else is a genuine
   * Kotlin class. `Unit?` stays an object reference; only a non-null `Unit` return is void.
   */
  private fun kotlinDescriptor(
      classId: ClassId,
      short: String,
      type: ConeClassLikeType,
      isReturn: Boolean,
      nullable: Boolean,
      isArrayComponent: Boolean,
  ): String? {
    if (short.startsWith("Function")) {
      return if (short.removePrefix("Function").toIntOrNull() in 0..22) {
        "Lkotlin/jvm/functions/$short;"
      } else {
        null
      }
    }
    if (!nullable) {
      when (short) {
        "Boolean" -> return "Z"
        "Byte" -> return "B"
        "Char" -> return "C"
        "Double" -> return "D"
        "Float" -> return "F"
        "Int" -> return "I"
        "Long" -> return "J"
        "Short" -> return "S"
        "Unit" -> return if (isReturn) "V" else "Lkotlin/Unit;"
        "UByte" -> return "B"
        "UShort" -> return "S"
        "UInt" -> return "I"
        "ULong" -> return "J"
      }
    } else {
      when (short) {
        "Boolean" -> return "Ljava/lang/Boolean;"
        "Byte" -> return "Ljava/lang/Byte;"
        "Char" -> return "Ljava/lang/Character;"
        "Double" -> return "Ljava/lang/Double;"
        "Float" -> return "Ljava/lang/Float;"
        "Int" -> return "Ljava/lang/Integer;"
        "Long" -> return "Ljava/lang/Long;"
        "Short" -> return "Ljava/lang/Short;"
        "UByte" -> return "Lkotlin/UByte;"
        "UShort" -> return "Lkotlin/UShort;"
        "UInt" -> return "Lkotlin/UInt;"
        "ULong" -> return "Lkotlin/ULong;"
        "Unit" -> return "Lkotlin/Unit;"
      }
    }
    if (short == "Array") {
      val argument = type.typeArguments.singleOrNull() ?: return null
      // Erasure keeps `out` components, but an `in` projection or a star erases to `Object`:
      // `Array<in String>` is `Object[]` while `Array<out Int>` is `Integer[]`.
      if (
          argument is ConeStarProjection ||
              (argument as? ConeKotlinTypeProjection)?.kind == ProjectionKind.IN
      ) {
        return "[Ljava/lang/Object;"
      }
      val component = (argument as? ConeKotlinTypeProjection)?.type ?: return null
      // A generic `Array` boxes its components (`Array<Int>` is `Integer[]`, `Array<UInt>` is
      // `UInt[]`); unsigned arrays stay classes (`Array<UIntArray>` is `UIntArray[]`).
      return "[" + (jvmTypeDescriptorInner(component, false, true, true) ?: return null)
    }
    when (short) {
      "BooleanArray" -> return "[Z"
      "ByteArray" -> return "[B"
      "CharArray" -> return "[C"
      "DoubleArray" -> return "[D"
      "FloatArray" -> return "[F"
      "IntArray" -> return "[I"
      "LongArray" -> return "[J"
      "ShortArray" -> return "[S"
      // In a generic component position unsigned arrays stay classes (`Array<UIntArray>` is
      // `UIntArray[]`); directly they erase to primitive arrays (`UIntArray` is `int[]`).
      "UByteArray" -> return if (isArrayComponent) "Lkotlin/UByteArray;" else "[B"
      "UShortArray" -> return if (isArrayComponent) "Lkotlin/UShortArray;" else "[S"
      "UIntArray" -> return if (isArrayComponent) "Lkotlin/UIntArray;" else "[I"
      "ULongArray" -> return if (isArrayComponent) "Lkotlin/ULongArray;" else "[J"
    }
    if (isInlineOrValueClass(classId)) return null
    return "Lkotlin/${classId.relativeClassName.asString().replace('.', '$')};"
  }

  /** The `kotlin.collections` classes the backend maps to the JDK; the rest stay Kotlin classes. */
  private fun kotlinCollectionsDescriptor(classId: ClassId, short: String): String =
      when (short) {
        "ArrayList" -> "Ljava/util/ArrayList;"
        "HashMap" -> "Ljava/util/HashMap;"
        "HashSet" -> "Ljava/util/HashSet;"
        "LinkedHashMap" -> "Ljava/util/LinkedHashMap;"
        "LinkedHashSet" -> "Ljava/util/LinkedHashSet;"
        else -> "Lkotlin/collections/${classId.relativeClassName.asString().replace('.', '$')};"
      }

  private fun isInlineOrValueClass(classId: ClassId): Boolean {
    val fir = session.symbolProvider.getClassLikeSymbolByClassId(classId)?.fir
    return fir is FirRegularClass && fir.isInlineOrValueCompat
  }

  /**
   * Whether the compiled [function] has numbered classes of its own: anonymous objects, callable
   * references, local classes, lambdas that are not inlined, and declarations whose emptied body
   * had local classes. A lambda passed to a parameter of an inline function that is not `noinline`,
   * or to the `init` of an `Array(size) { ... }` call, is inlined into the body and gets no class.
   * It still takes a number (see [hasLocalClassShapes]), but the number shows only in the debug
   * name of the marker variable of an inline call (`$i$a$-all-Outer$name$2`; an `Array` lambda has
   * none), so it is not counted here.
   */
  /**
   * The JVM backend lifts the accessors of a local delegated property into private methods of the
   * enclosing class, named after the enclosing declaration (`name$lambda-N`), which the kept body
   * calls through synthetic `access$name$lambda-N` accessors. N continues one counter per class and
   * name across the same-named declarations, in declaration order: lambdas, local functions and
   * local delegated properties of an earlier same-named function or property take numbers from it.
   * The backend also numbers every local delegated property of a class (`<v#N>`) for the
   * `KProperty` objects it creates when `getValue` or `setValue` reads its property. Inside a
   * lambda, that object lives in the lambda's class, which a consumer regenerates, with the number
   * of the enclosing class; in the body itself it lives in the lifted private method, which no
   * consumer reads. The source-only ABI lowers only kept bodies, so both numbers match the full
   * compile only when the bodies it empties take none of them, or when it replays the accessor
   * numbers that an earlier same-named body takes (see [numberingReplayRejectReason]).
   */
  @OptIn(DirectDeclarationsAccess::class)
  private fun localDelegatedPropertyRejectReason(function: FirFunction): String? {
    var inLambda = false
    var found = false
    function.acceptChildren(
        object : FirVisitorVoid() {
          var depth = 0

          override fun visitElement(element: FirElement) {
            if (element is FirProperty && element.delegate != null) {
              found = true
              if (depth > 0) inLambda = true
            }
            val nested = element is FirAnonymousFunction || element is FirAnonymousObject
            if (nested) depth++
            element.acceptChildren(this)
            if (nested) depth--
          }
        },
    )
    val shape =
        when {
          found -> "local delegated property"
          hasLiftedNamedInlinedLambdas(function) -> "inlined lambda with a receiver"
          else -> return null
        }
    val numbers = if (found) "its accessor methods" else "the lifted names of its lambdas"
    val name = (function.symbol as? FirNamedFunctionSymbol)?.name
    if (name != null) {
      val candidates = candidatesByExactName(function, name).orEmpty()
      for (declaration in candidates) {
        if (declaration === function) break
        val declName =
            when (declaration) {
              is FirFunction -> (declaration.symbol as? FirNamedFunctionSymbol)?.name
              is FirProperty -> declaration.name
              else -> null
            }
        if (declName != name) continue
        if (!cachedHasLocalClassShapes(declaration) && !hasLocalFunctionShapes(declaration))
            continue
        if (declaration is FirFunction && isCandidate(declaration) && isKeepable(declaration)) {
          continue
        }
        // An earlier function that inlines shaped bodies lowers real as a numbering donor (see
        // [transitiveNumberingDonors]), which takes its numbers itself: a replay would take them
        // twice.
        if (declaration is FirFunction && collectNumberingChains(declaration.body).isNotEmpty()) {
          continue
        }
        val reason = numberingReplayRejectReason(declaration, function) ?: continue
        return "not lowerable: $shape; an earlier `$name`, whose body the source-only ABI does " +
            "not keep, takes the first numbers of $numbers, which the source-only ABI cannot " +
            "replay: $reason"
      }
    }
    if (!inLambda) return null
    val symbol = (function as? FirPropertyAccessor)?.propertySymbol ?: function.symbol
    val classId = symbol.callableId?.classId
    val declarations =
        if (classId != null) regularClass(classId)?.declarations
        else session.firProvider.getFirCallableContainerFile(symbol)?.declarations
    if (declarations == null) {
      return "not lowerable: local delegated property in a lambda outside a known class"
    }
    fun isKept(other: FirFunction) = other === function || (isCandidate(other) && isKeepable(other))
    for (declaration in declarations) {
      val unkept =
          when (declaration) {
            // A nested class numbers its own local delegated properties.
            is FirRegularClass,
            is FirTypeAlias -> false
            is FirProperty ->
                listOfNotNull(declaration.initializer, declaration.delegate).any {
                  hasLocalDelegatedPropertyShapes(it)
                } ||
                    listOfNotNull(declaration.getter, declaration.setter).any {
                      hasLocalDelegatedPropertyShapes(it) && !isKept(it)
                    }
            is FirFunction -> hasLocalDelegatedPropertyShapes(declaration) && !isKept(declaration)
            else -> hasLocalDelegatedPropertyShapes(declaration)
          }
      if (unkept) {
        return "not lowerable: local delegated property in a lambda; " +
            "`${displayName(declaration)}`, whose body the source-only ABI does not keep, has " +
            "local delegated properties numbered with it"
      }
    }
    return null
  }

  /**
   * Whether the compiled [function] names the local class numbers of its inlined lambdas: the debug
   * name of an inlined lambda's marker variable carries the lambda's local class name
   * (`$i$a$-run-Outer$name$2`). The `init` lambda of an `Array(size) { ... }` call has none
   * (`ArrayConstructorLowering` inlines it into a loop).
   */
  private fun hasNumberedInlinedLambdas(function: FirFunction): Boolean {
    val arrayLambdas = HashSet<FirAnonymousFunction>()
    val lambdas = mutableListOf<FirAnonymousFunction>()
    function.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            val callee =
                ((element as? FirFunctionCall)?.calleeReference as? FirResolvedNamedReference)
                    ?.resolvedSymbol
            if (element is FirFunctionCall && callee?.isArrayConstructorWithLambda == true) {
              for (argument in element.argumentList.arguments) {
                val expression = (argument as? FirWrappedArgumentExpression)?.expression ?: argument
                (expression as? FirAnonymousFunctionExpression)?.let {
                  arrayLambdas += it.anonymousFunction
                }
              }
            }
            // A contract's lambda is no code of the compiled body.
            if (element is FirContractCallBlock || element is FirContractDescription) return
            if (element is FirAnonymousFunction) lambdas += element
            element.acceptChildren(this)
          }
        },
    )
    return lambdas.any { it !in arrayLambdas }
  }

  /**
   * Whether the compiled [function] names the lifted-function numbers of its inlined lambdas: the
   * backend names the receiver of an inlined lambda with a receiver after the lambda's lifted name
   * (`$this$name$lambda$1`), and the lifted name of a lambda nested in inlined lambdas starts with
   * theirs. Lambdas that are not inlined and local classes have their own classes, which number
   * what they contain under their own names.
   */
  private fun hasLiftedNamedInlinedLambdas(function: FirFunction): Boolean {
    val inlinedLambdas = HashSet<FirAnonymousFunction>()
    function.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (element is FirFunctionCall) collectInlinedLambdas(element, inlinedLambdas)
            element.acceptChildren(this)
          }
        },
    )
    var found = false
    function.acceptChildren(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (found) return
            when {
              element is FirContractCallBlock || element is FirContractDescription -> return
              element is FirAnonymousFunction && element !in inlinedLambdas -> return
              element is FirAnonymousFunction && element.receiverParameter != null -> {
                found = true
                return
              }
              element is FirAnonymousObject || element is FirRegularClass -> return
            }
            element.acceptChildren(this)
          }
        },
    )
    return found
  }

  private fun hasOwnLocalClasses(function: FirFunction): Boolean {
    val inlinedLambdas = HashSet<FirAnonymousFunction>()
    function.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (element is FirFunctionCall) collectInlinedLambdas(element, inlinedLambdas)
            element.acceptChildren(this)
          }
        },
    )
    var found = false
    function.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (found) return
            if (element is FirContractCallBlock || element is FirContractDescription) return
            if (
                (element is FirAnonymousFunction && element !in inlinedLambdas) ||
                    element is FirAnonymousObject ||
                    element is FirCallableReferenceAccess ||
                    (element is FirRegularClass && element.symbol.classId.isLocal) ||
                    (element is FirDeclaration && element.emptiedBodyHadLocalClasses == true)
            ) {
              found = true
              return
            }
            element.acceptChildren(this)
          }
        },
    )
    return found
  }

  /** The value parameters of a function that its body only passes on, with their uses. */
  private class PassThroughUses(val typeRefs: Set<FirTypeRef>, val accesses: Set<FirExpression>) {
    companion object {
      val NONE = PassThroughUses(emptySet(), emptySet())
    }
  }

  /**
   * The value parameters of [function] whose type is a library class that [isAllowedClass] rejects
   * but that [function]'s body only passes on, unchanged, as an argument of a call to a function
   * that is not inline: the parameter's declared type and its reads.
   *
   * Such a class reaches the compiled body only in the descriptors of [function] and of the callee,
   * which are signatures of their own, never as a class constant (a cast, an `is` check, a class
   * literal, a member access or an array of it), so the source-only ABI compiles the body the full
   * compile compiles when a Kosabi stub of the class has the class's JVM name. The class must
   * therefore be a top-level class or interface that is not a value class, written without a
   * typealias, outside `kotlin` and the Kotlin types mapped to Java ones; its type arguments must
   * pass [isAllowedType]. The parameter qualifies only when every read of it is such an argument: a
   * vararg or spread argument, a read in a lambda that is not inlined or in an anonymous object, a
   * receiver, a smart cast and any other use leave it to the usual rules.
   */
  private fun passThroughUses(function: FirFunction): PassThroughUses {
    val candidates =
        function.valueParameters.filter { isPassThroughType(it.returnTypeRef) }.map { it.symbol }
    if (candidates.isEmpty()) return PassThroughUses.NONE
    val reads = IdentityHashMap<FirValueParameterSymbol, MutableList<FirExpression>>()
    // Read in a lambda that is not inlined, or in an anonymous object.
    val readNested: MutableSet<FirValueParameterSymbol> =
        Collections.newSetFromMap(IdentityHashMap())
    val passed: MutableSet<FirExpression> = Collections.newSetFromMap(IdentityHashMap())
    val inlinedLambdas: MutableSet<FirAnonymousFunction> =
        Collections.newSetFromMap(IdentityHashMap())
    function.acceptChildren(
        object : FirVisitorVoid() {
          var nested = 0

          override fun visitElement(element: FirElement) {
            if (element is FirFunctionCall) {
              collectInlinedLambdas(element, inlinedLambdas)
              if (nested == 0) collectPassedParameterReads(element, passed)
            }
            if (element is FirQualifiedAccessExpression) {
              val symbol = (element.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
              if (symbol is FirValueParameterSymbol && symbol in candidates) {
                reads.getOrPut(symbol) { mutableListOf() } += element
                if (nested > 0) readNested += symbol
              }
            }
            val opens =
                element is FirAnonymousObject ||
                    (element is FirAnonymousFunction && element !in inlinedLambdas)
            if (opens) nested++
            element.acceptChildren(this)
            if (opens) nested--
          }
        },
    )
    val typeRefs: MutableSet<FirTypeRef> = Collections.newSetFromMap(IdentityHashMap())
    val accesses: MutableSet<FirExpression> = Collections.newSetFromMap(IdentityHashMap())
    for (parameter in candidates) {
      val uses = reads[parameter].orEmpty()
      if (parameter in readNested || uses.any { it !in passed }) continue
      typeRefs += parameter.fir.returnTypeRef
      accesses += uses
    }
    return PassThroughUses(typeRefs, accesses)
  }

  /**
   * The plain reads of a value parameter that [call] passes as an argument (see [passThroughUses]).
   */
  private fun collectPassedParameterReads(call: FirFunctionCall, into: MutableSet<FirExpression>) {
    val callee = (call.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol ?: return
    val notInline =
        callee is FirConstructorSymbol || (callee is FirNamedFunctionSymbol && !callee.isInline)
    if (!notInline) return
    for ((argument, parameter) in call.resolvedArgumentMapping ?: return) {
      if (parameter.isVararg) continue
      val expression =
          if (argument is FirWrappedArgumentExpression) {
            if (argument.isSpread) continue
            argument.expression
          } else {
            argument
          }
      if (
          expression is FirQualifiedAccessExpression &&
              expression.explicitReceiver == null &&
              expression.dispatchReceiver == null &&
              expression.extensionReceiver == null &&
              (expression.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol is
                  FirValueParameterSymbol
      ) {
        into += expression
      }
    }
  }

  private fun isPassThroughType(typeRef: FirTypeRef): Boolean {
    if (typeRef !is FirResolvedTypeRef) return false
    val type = typeRef.coneType as? ConeClassLikeType ?: return false
    if (type is ConeErrorType || type.attributes[AbbreviatedTypeAttribute::class] != null) {
      return false
    }
    val classId = type.lookupTag.classId
    if (classId.isLocal || classId.outerClassId != null) return false
    val fqName = classId.asSingleFqName()
    if (
        fqName.startsWith(Name.identifier("kotlin")) ||
            JavaToKotlinClassMap.mapKotlinToJava(fqName.toUnsafe()) != null
    ) {
      return false
    }
    val symbol = session.symbolProvider.getClassLikeSymbolByClassId(classId) ?: return false
    if (symbol.origin.fromSource || isOwnDeclaration(symbol, session)) return false
    val klass = symbol.fir as? FirRegularClass ?: return false
    if (klass.classKind != ClassKind.CLASS && klass.classKind != ClassKind.INTERFACE) return false
    if (klass.isInlineOrValueCompat || klass.isExpect) return false
    return type.typeArguments.all {
      it is ConeStarProjection || (it is ConeKotlinTypeProjection && isAllowedType(it.type))
    }
  }

  private fun collectInlinedLambdas(call: FirFunctionCall, into: MutableSet<FirAnonymousFunction>) {
    val callee = (call.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol ?: return
    val isInline =
        (callee as? FirNamedFunctionSymbol)?.fir?.isInline == true ||
            callee.isArrayConstructorWithLambda
    if (!isInline) return
    for ((argument, parameter) in call.resolvedArgumentMapping ?: return) {
      if (parameter.isNoinline) continue
      val expression = (argument as? FirWrappedArgumentExpression)?.expression ?: argument
      (expression as? FirAnonymousFunctionExpression)?.let { into += it.anonymousFunction }
    }
  }

  /**
   * For each kept function, the numbers that the earlier same-named functions whose bodies the
   * source-only ABI does not keep take before it and after the previous kept same-named function
   * (see [numberingReplayRejectReason]). The ABI adds a placeholder before the kept function that
   * takes them, and removes it after code generation.
   */
  fun numberingPlaceholders(kept: Set<FirFunction>): Map<FirFunction, NumberingReplay> {
    val placeholders = HashMap<FirFunction, NumberingReplay>()
    for ((earlier, replay) in numberingReplays) {
      val name = (earlier.symbol as FirNamedFunctionSymbol).name
      val declarations = containerDeclarations(earlier)
      val index = declarations.indexOfFirst { it === earlier }
      if (index < 0) continue
      val next =
          declarations.subList(index + 1, declarations.size).firstOrNull {
            it is FirFunction && it in kept && (it.symbol as? FirNamedFunctionSymbol)?.name == name
          } as FirFunction? ?: continue
      placeholders[next] = placeholders[next]?.let { it + replay } ?: replay
    }
    return placeholders
  }

  private class NumberingScan {
    var localClasses = 0
    var liftedFunctions = 0
    /** Named locals that number local classes under their own name, by upper-cased name. */
    val namedKeys = HashMap<String, String>()
    var reason: String? = null
  }

  private val numberingScans = HashMap<FirFunction, NumberingScan>()

  /**
   * Why the source-only ABI cannot replay the numbers that [declaration], an earlier same-named
   * declaration whose body it does not keep, takes from the counters that the kept [function]
   * continues; null after recording them in [numberingReplays].
   *
   * The backend numbers local classes per enclosing name (`InventNamesForLocalClasses`): a lambda,
   * an anonymous object or a callable reference takes the next number of `Outer$name`, unless it
   * sits in the initializer or delegate of a named local variable, which numbers it under
   * `Outer$name$variable`. It numbers lifted functions per class and name
   * (`InventNamesForLocalFunctions`): a lambda that is inlined or compiled to an invokedynamic
   * lambda takes the next number, and so does each accessor of a local delegated property; a lambda
   * that gets its own class takes none. Lambdas, anonymous objects, local classes and local
   * functions number what they contain under their own names, so only the declarations outside them
   * count.
   *
   * Only a non-inline function whose body was resolved (see `NonAbiBodySkipping`) without Kosabi
   * stubs qualifies, with no lambda or local declaration in a default value, and with only these
   * shapes outside lambdas: lambdas of a Kotlin function type that are neither suspend, annotated,
   * SAM-converted nor array initializers, and local delegated properties. Whether a lambda that is
   * not inlined gets its own class must follow from the `-Xlambdas` scheme ([lambdasAreIndy])
   * alone, so its function type has invariant arguments and fewer than 22 parameters
   * (`LambdaMetafactoryArgumentsBuilder`). A named local that numbers local classes under its own
   * name must not have a namesake in [function] that does too.
   */
  private fun numberingReplayRejectReason(
      declaration: FirDeclaration,
      function: FirFunction,
  ): String? {
    if (declaration !is FirFunction || declaration.symbol !is FirNamedFunctionSymbol) {
      return "it is not a function"
    }
    val scan = numberingScans.getOrPut(declaration) { scanNumbering(declaration, keysOnly = false) }
    scan.reason?.let {
      return it
    }
    val keptKeys = scanNumbering(function, keysOnly = true).namedKeys
    scan.namedKeys.entries
        .firstOrNull { it.key in keptKeys }
        ?.let {
          return "its local `${it.value}` numbers local classes under a name that a local of " +
              "this body uses"
        }
    numberingReplays[declaration] = NumberingReplay(scan.localClasses, scan.liftedFunctions)
    return null
  }

  /**
   * Counts what [function]'s body takes from the counters described at
   * [numberingReplayRejectReason], or records why it cannot. With [keysOnly], only collects the
   * named locals that number local classes under their own name.
   */
  private fun scanNumbering(function: FirFunction, keysOnly: Boolean): NumberingScan {
    val scan = NumberingScan()
    fun reject(reason: String) {
      if (!keysOnly && scan.reason == null) scan.reason = reason
    }
    if (!keysOnly) {
      val owner = function.symbol.callableId?.classId?.let(::regularClass)
      when {
        function.isInline -> reject("it is an inline function whose body the ABI does not keep")
        function.isSuspend -> reject("it is a suspend function")
        function.emptiedBodyHadLocalClasses == true ||
            function.emptiedBodyHadLocalFunctions == true -> reject("its body is not resolved")
        owner?.isInlineOrValueCompat == true -> reject("it is a member of a value class")
        function.valueParameters.any { parameter ->
          parameter.defaultValue?.let { hasLocalClassShapes(it) || hasLocalFunctionShapes(it) } ==
              true
        } -> reject("it has a lambda or a local declaration in a default value")
        !resolvesWithoutStubs(function) -> reject("it does not resolve without Kosabi stubs")
      }
      if (scan.reason != null) return scan
    }
    val inlined = HashSet<FirAnonymousFunction>()
    val notPlain = HashMap<FirAnonymousFunction, String>()
    function.body?.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (element is FirFunctionCall) classifyLambdaArguments(element, inlined, notPlain)
            element.acceptChildren(this)
          }
        },
    )
    // FIR shares some nodes between two parents, such as the expression of a wrapped delegate and
    // its `provideDelegate` call; IR has each lambda once.
    val counted = Collections.newSetFromMap(IdentityHashMap<FirAnonymousFunction, Boolean>())
    fun visit(element: FirElement, named: Boolean) {
      if (scan.reason != null) return
      when (element) {
        is FirAnonymousFunction -> {
          if (!counted.add(element)) return
          if (!named) scan.localClasses++
          val reason =
              when {
                !element.isLambda -> "it has an anonymous function"
                element.annotations.isNotEmpty() -> "it has an annotated lambda"
                element.isSuspend ||
                    element.typeRef.coneTypeOrNull?.isSuspendOrKSuspendFunctionType(session) ==
                        true -> "it has a suspend lambda"
                element in notPlain -> notPlain.getValue(element)
                element in inlined -> null.also { scan.liftedFunctions++ }
                else -> scan.notInlinedLambdaRejectReason(element)
              }
          reason?.let(::reject)
          return
        }
        is FirAnonymousObject -> {
          if (hasDelegateField(element)) {
            return reject("it declares an anonymous object with supertype delegation")
          }
          if (!named) scan.localClasses++
          element.primaryConstructorIfAny(session)?.fir?.delegatedConstructor?.argumentList?.let {
            visit(it, named)
          }
          return
        }
        is FirCallableReferenceAccess -> return reject("it has a callable reference")
        is FirRegularClass -> return reject("it declares a local class")
        is FirProperty -> {
          val delegate = element.delegate
          val parts = listOfNotNull(
              element.initializer,
              (delegate as? FirWrappedDelegateExpression)?.expression ?: delegate,
          )
          val isNamed = !element.name.isSpecial
          if (isNamed && (element.delegate != null || parts.any(::hasLocalClassShapes))) {
            scan.namedKeys[element.name.asString().uppercase(Locale.ROOT)] = element.name.asString()
          }
          if (element.delegate != null) scan.liftedFunctions += if (element.isVar) 2 else 1
          parts.forEach { visit(it, named || isNamed) }
          return
        }
        is FirFunction -> return reject("it declares a local function")
        else ->
            element.acceptChildren(
                object : FirVisitorVoid() {
                  override fun visitElement(element: FirElement) {
                    visit(element, named)
                  }
                },
            )
      }
    }
    function.body?.let { visit(it, named = false) }
    return scan
  }

  @OptIn(DirectDeclarationsAccess::class)
  private fun hasDelegateField(obj: FirAnonymousObject): Boolean =
      obj.declarations.any {
        it is FirField && it.origin == FirDeclarationOrigin.Synthetic.DelegateField
      }

  /**
   * Why the lifted-function number of [lambda], which is not inlined, cannot be predicted, or null
   * after counting it: with the invokedynamic scheme it takes one unless `LambdaMetafactory` cannot
   * build it, and with the class scheme it gets its own class and takes none.
   */
  private fun NumberingScan.notInlinedLambdaRejectReason(lambda: FirAnonymousFunction): String? {
    val type = lambda.typeRef.coneTypeOrNull
    return when {
      type == null || !type.isSomeFunctionType(session) ->
          "it has a lambda that is not of a function type"
      lambdasAreIndy == null ->
          "it has a lambda that is not inlined, and the `-Xlambdas` scheme is unknown"
      lambdasAreIndy == false -> null
      lambda.valueParameters.size +
          lambda.contextParameters.size +
          (if (lambda.receiverParameter != null) 1 else 0) >= 22 ->
          "it has a lambda with 22 or more parameters"
      type.typeArguments.any {
        it !is ConeKotlinType || it is ConeIntersectionType || it is ConeCapturedType
      } -> "it has a lambda whose function type has a projected type argument"
      else -> null.also { liftedFunctions++ }
    }
  }

  /**
   * Sorts the lambda arguments of [call]: those that the backend inlines into [inlined], and those
   * whose numbering [numberingReplayRejectReason] does not predict into [notPlain], with the
   * reason.
   */
  private fun classifyLambdaArguments(
      call: FirFunctionCall,
      inlined: MutableSet<FirAnonymousFunction>,
      notPlain: MutableMap<FirAnonymousFunction, String>,
  ) {
    val callee = (call.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
    // `DirectInvokeLowering` inlines a lambda that is invoked directly.
    for (receiver in
        listOfNotNull(call.explicitReceiver, call.dispatchReceiver, call.extensionReceiver)) {
      (receiver as? FirAnonymousFunctionExpression)?.let {
        notPlain[it.anonymousFunction] = "it has a lambda that is the receiver of a call"
      }
    }
    val isInline = (callee as? FirNamedFunctionSymbol)?.fir?.isInline == true
    for ((argument, parameter) in call.resolvedArgumentMapping ?: return) {
      val expression = (argument as? FirWrappedArgumentExpression)?.expression ?: argument
      val lambda = (expression as? FirAnonymousFunctionExpression)?.anonymousFunction ?: continue
      val parameterType = parameter.returnTypeRef.coneTypeOrNull
      when {
        (callee as? FirCallableSymbol<*>)?.origin == FirDeclarationOrigin.SamConstructor ->
            notPlain[lambda] = "it has a SAM-converted lambda"
        callee?.isArrayConstructorWithLambda == true ->
            notPlain[lambda] = "it has a lambda that builds an array"
        // `AssertionLowering` inlines the message lambda of `assert`.
        (callee as? FirCallableSymbol<*>)?.callableId == ASSERT_CALLABLE_ID ->
            notPlain[lambda] = "it has a lambda passed to `assert`"
        parameterType == null || !parameterType.isSomeFunctionType(session) ->
            notPlain[lambda] =
                "it has a lambda passed to a parameter that is not of a function type"
        isInline && !parameter.isNoinline && !parameterType.isMarkedNullable -> inlined += lambda
      }
    }
  }

  @OptIn(DirectDeclarationsAccess::class)
  private fun containerDeclarations(function: FirFunction): List<FirDeclaration> {
    val classId = function.symbol.callableId?.classId
    if (classId != null) return regularClass(classId)?.declarations.orEmpty()
    return session.firProvider.getFirCallableContainerFile(function.symbol)?.declarations.orEmpty()
  }

  /** Why [isKeepable] last failed for [function], if it recorded one. */
  fun keepRejectReason(function: FirFunction): String? = rejectDetails[function]

  /**
   * The first `expect` class that [function]'s signature or body names (in a type, a cast, a
   * constructor call) and that [isExpectClassActualized] refuses.
   */
  private fun unactualizedExpectClassRejectReason(function: FirFunction): String? {
    val isActualized = isExpectClassActualized ?: return null
    var expectClass: ClassId? = null
    function.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (expectClass != null) return
            expectClass =
                listOfNotNull(
                    element.coneTypeOrNull,
                    (element as? FirExpression)?.let {
                      runCatching { it.resolvedType }.getOrNull()
                    },
                )
                    .firstNotNullOfOrNull { unactualizedExpectClass(it, isActualized) }
            element.acceptChildren(this)
          }
        },
    )
    return expectClass?.let {
      "not keepable: `expect` class `${it.asString()}` has no `actual` class to name"
    }
  }

  private fun unactualizedExpectClass(
      type: ConeKotlinType,
      isActualized: (ClassId) -> Boolean,
      visited: MutableSet<ConeCapturedType> = Collections.newSetFromMap(IdentityHashMap()),
  ): ClassId? =
      when (type) {
        is ConeClassLikeType ->
            type.lookupTag.classId.takeIf { classId ->
              !classId.isLocal &&
                  (session.symbolProvider.getClassLikeSymbolByClassId(classId)
                          as? FirRegularClassSymbol)
                      ?.rawStatus
                      ?.isExpect == true &&
                  !isActualized(classId)
            }
                ?: type.typeArguments.firstNotNullOfOrNull {
                  (it as? ConeKotlinTypeProjection)?.type?.let { argument ->
                    unactualizedExpectClass(argument, isActualized, visited)
                  }
                }
        is ConeFlexibleType ->
            unactualizedExpectClass(type.lowerBound, isActualized, visited)
                ?: unactualizedExpectClass(type.upperBound, isActualized, visited)
        is ConeDefinitelyNotNullType ->
            unactualizedExpectClass(type.original, isActualized, visited)
        is ConeIntersectionType ->
            type.intersectedTypes.firstNotNullOfOrNull {
              unactualizedExpectClass(it, isActualized, visited)
            }
        is ConeCapturedType ->
            if (!visited.add(type)) null
            else
                (type.constructor.projection as? ConeKotlinTypeProjection)?.type?.let {
                  unactualizedExpectClass(it, isActualized, visited)
                }
        else -> null
      }

  /**
   * Shapes that the ABI cannot carry as one plain method body: members of interfaces, annotation
   * classes and multi-field value classes, and, in the body (see [Visitor]), local classes and
   * functions, anonymous objects with a delegated supertype, local classes numbered after an
   * earlier same-named declaration, `when` over an enum in a class whose other bodies the ABI does
   * not keep have one too (see [whenMappingsRejectReason]), local delegated properties numbered
   * after bodies the ABI does not keep (see [localDelegatedPropertyRejectReason]), `entries` of a
   * library enum (a class generated next to the caller), callable references to declarations the
   * ABI does not carry, non-Kotlin annotations other than opt-in markers (compiler plugins rewrite
   * annotated code), reads of own `const val`s whose value did not survive (unresolvable
   * initializers), uses of own inline properties and calls to own inline functions that are not
   * kept, and own declarations the ABI does not carry with the same signature: members of private
   * classes, private constructors and `const val`s, and private inline callees whose bodies are not
   * keepable themselves. Other private and protected functions and properties are lowerable: the
   * kept body reaches them through a synthetic accessor that the backend generates as in the full
   * compile, and inlines a private inline function from the body the ABI restores for it. Default
   * argument values are checked by the same visitor as ordinary body expressions instead (safe ones
   * are kept with real values; the backend emits the `$default` bridge from them).
   */
  private fun hasLowerableShape(function: FirFunction): Boolean =
      shapeRejectReason(function) == null

  private fun shapeRejectReason(function: FirFunction): String? {
    // Default values are checked by the body visitor below with the same rules as the body
    // itself, so unsafe ones still fail loud; the backend emits the `$default` bridge from them.
    val owner = function.symbol.callableId?.classId?.let(::regularClass) ?: return null
    // A member of a single-field value class compiles to a static `name-impl` method that takes
    // the underlying value, from the same IR as in the full compile.
    if (
        owner.isInlineOrValueCompat && owner.valueClassRepresentation !is InlineClassRepresentation
    ) {
      return "not lowerable: member of a multi-field value class"
    }
    if (owner.classKind == ClassKind.INTERFACE || owner.classKind == ClassKind.ANNOTATION_CLASS) {
      return "not lowerable: member of ${owner.classKind.name.lowercase()} class"
    }
    return null
  }

  private val FirElement.coneTypeOrNull: ConeKotlinType?
    get() = (this as? FirResolvedTypeRef)?.coneType

  /**
   * The JVM backend lowers a `when` over an enum to a lookup in a `$EnumSwitchMapping$N` table of
   * the `$WhenMappings` class nested in the enclosing class (the file facade for a top-level
   * function), and a consumer in another module that inlines the body copies that table from the
   * dependency's class. One `$WhenMappings` class serves every `when` of the class: the backend
   * numbers the tables by enum and the cases of each table by entry, in the order it meets them.
   * Nested named classes have their own `$WhenMappings` class.
   *
   * The source-only ABI lowers only kept bodies. When another function or accessor of the class has
   * such a `when` too, the ABI pipeline resolves its body (see `NonAbiBodySkipping`) and replays
   * the order in which the full compile meets its enums and entries ahead of the kept bodies (see
   * `InlineBodyStage`). The subjects of its `when`s must resolve without Kosabi stubs, its enum
   * `when`s must be lowered in place (not in a lambda that is not inlined, which the backend may
   * compile to its own class, or in a local function or a default value), and their enums must be
   * in the ABI. Any other declaration with such a `when` (a property initializer or delegate, an
   * `init` block, a constructor, an enum entry), or one in a value class, still rejects the kept
   * body, and so do the property initializers and `init` blocks of the class's companion object.
   */
  @OptIn(DirectDeclarationsAccess::class)
  private fun whenMappingsRejectReason(function: FirFunction): String? {
    val symbol = (function as? FirPropertyAccessor)?.propertySymbol ?: function.symbol
    val classId = symbol.callableId?.classId
    val owner = classId?.let(::regularClass)
    val declarations =
        if (classId != null) owner?.declarations
        else session.firProvider.getFirCallableContainerFile(symbol)?.declarations
    if (declarations == null) return "not lowerable: when over enum outside a known class"
    fun isKept(other: FirFunction) = other === function || (isCandidate(other) && isKeepable(other))
    fun unkept(declaration: FirDeclaration) =
        "not lowerable: when over enum; `${displayName(declaration)}`, whose body the " +
            "source-only ABI does not keep, shares its `\$WhenMappings` class"
    fun otherBodyRejectReason(other: FirFunction, declaration: FirDeclaration): String? =
        when {
          !hasEnumWhenShapes(other) || isKept(other) -> null
          other is FirConstructor ||
              (other.symbol !is FirNamedFunctionSymbol && other !is FirPropertyAccessor) ||
              other.emptiedBodyHadEnumWhens == true ||
              other.body == null ||
              owner?.isInlineOrValueCompat == true -> unkept(declaration)
          else -> replayedBodyRejectReason(other, displayName(declaration))
        }
    for (declaration in declarations) {
      val reason =
          when (declaration) {
            // Members of a class and top-level classes are never local.
            is FirRegularClass,
            is FirTypeAlias -> null
            is FirProperty ->
                if (
                    declaration.emptiedBodyHadEnumWhens == true ||
                        listOfNotNull(declaration.initializer, declaration.delegate).any {
                          hasEnumWhenShapes(it)
                        }
                ) {
                  unkept(declaration)
                } else {
                  listOfNotNull(declaration.getter, declaration.setter).firstNotNullOfOrNull {
                    otherBodyRejectReason(it, declaration)
                  }
                }
            is FirFunction -> otherBodyRejectReason(declaration, declaration)
            else -> if (hasEnumWhenShapes(declaration)) unkept(declaration) else null
          }
      if (reason != null) return reason
    }
    // The backend moves the backing fields of a companion object's properties, with their
    // initializers, and its `init` blocks into the outer class before it lowers `when`s.
    val companion =
        owner?.declarations?.firstOrNull { it is FirRegularClass && it.status.isCompanion }
            as FirRegularClass?
    for (declaration in companion?.declarations.orEmpty()) {
      val initializers =
          when (declaration) {
            is FirProperty -> listOfNotNull(declaration.initializer, declaration.delegate)
            is FirAnonymousInitializer -> listOf(declaration)
            else -> emptyList()
          }
      if (
          (declaration is FirProperty && declaration.emptiedBodyHadEnumWhens == true) ||
              initializers.any { hasEnumWhenShapes(it) }
      ) {
        return "not lowerable: when over enum; `${companion!!.name}.${displayName(declaration)}`, " +
            "whose initializer the backend moves into this class, shares its `\$WhenMappings` class"
      }
    }
    return null
  }

  /**
   * Why the order in which the full compile meets the enums and entries of [function]'s body cannot
   * be replayed in the source-only ABI, or null if it can. [function] is not kept, and its body was
   * resolved (see [whenMappingsRejectReason]).
   */
  private fun replayedBodyRejectReason(function: FirFunction, name: String): String? {
    val prefix = "not lowerable: when over enum; `$name` shares its `\$WhenMappings` class and"
    if (!whenSubjectsResolveWithoutStubs(function)) {
      return "$prefix has a `when` whose subject does not resolve without Kosabi stubs"
    }
    if (function.valueParameters.any { it.defaultValue?.let(::hasEnumWhenShapes) == true }) {
      return "$prefix has a `when` over an enum in a default value"
    }
    val inlinedLambdas = HashSet<FirAnonymousFunction>()
    function.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (element is FirFunctionCall) collectInlinedLambdas(element, inlinedLambdas)
            element.acceptChildren(this)
          }
        },
    )
    var reason: String? = null
    fun visit(element: FirElement, placement: String?) {
      if (reason != null) return
      val inner =
          when {
            element is FirAnonymousObject ||
                (element is FirRegularClass && element.symbol.classId.isLocal) -> {
              reason = "$prefix declares a local class"
              return
            }
            element is FirAnonymousFunction ->
                if (element in inlinedLambdas) placement else "a lambda that is not inlined"
            element is FirFunction && element !== function -> "a local function"
            else -> placement
          }
      if (element is FirWhenExpression) {
        val enum = enumSubjectClass(element)
        if (enum != null) {
          if (inner != null) {
            reason = "$prefix has a `when` over an enum in $inner"
            return
          }
          val dropped =
              enum.origin.fromSource &&
                  (enum.symbol.classId.isLocal || enum.effectiveVisibility.privateApi)
          if (dropped) {
            reason =
                "not lowerable: when over enum; the `\$WhenMappings` class has a table for " +
                    "`${enum.symbol.classId}`, which the source-only ABI does not carry"
            return
          }
        }
      }
      element.acceptChildren(
          object : FirVisitorVoid() {
            override fun visitElement(element: FirElement) {
              visit(element, inner)
            }
          },
      )
    }
    function.body?.let { visit(it, null) }
    return reason
  }

  /**
   * Whether the subject of every `when` in [function] has a type that resolves without Kosabi
   * stubs. Only the `when`s over an enum, their enums and their entries decide the order the full
   * compile meets them in; a subject typed through a stub may be an enum in the full compile.
   */
  private fun whenSubjectsResolveWithoutStubs(function: FirFunction): Boolean {
    var resolves = true
    function.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (!resolves) return
            if (element is FirWhenExpression) {
              val subject = element.subjectVariable
              resolves =
                  subject == null ||
                      subject.returnTypeRef.coneTypeOrNull?.let(::resolvesWithoutStubs) == true
            }
            element.acceptChildren(this)
          }
        },
    )
    return resolves
  }

  /** The enum class of the subject of [expression], if it has a subject of an enum type. */
  private fun enumSubjectClass(expression: FirWhenExpression): FirRegularClass? {
    val subject = expression.subjectVariable?.returnTypeRef?.coneTypeOrNull ?: return null
    return regularClass(subject.classId ?: return null)?.takeIf {
      it.classKind == ClassKind.ENUM_CLASS
    }
  }

  /**
   * Whether every reference and type in [function] resolved, to a declaration that is not in a
   * Kosabi stub file. A stub guesses its signatures, so a `when` subject typed through one may not
   * have the type it has in the full compile.
   */
  private fun resolvesWithoutStubs(function: FirFunction): Boolean {
    var resolves = true
    function.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (!resolves) return
            resolves =
                element !is FirErrorExpression &&
                    element !is FirErrorTypeRef &&
                    (element !is FirResolvedTypeRef || resolvesWithoutStubs(element.coneType)) &&
                    (element !is FirExpression ||
                        runCatching { element.resolvedType }
                            .getOrNull()
                            ?.let(::resolvesWithoutStubs) == true) &&
                    (element !is FirResolvable ||
                        when (val reference = element.calleeReference) {
                          is FirErrorNamedReference -> false
                          is FirResolvedNamedReference ->
                              !isStubDeclaration(reference.resolvedSymbol)
                          else -> true
                        })
            element.acceptChildren(this)
          }
        },
    )
    return resolves
  }

  private fun resolvesWithoutStubs(
      type: ConeKotlinType,
      visited: MutableSet<ConeCapturedType> = Collections.newSetFromMap(IdentityHashMap()),
  ): Boolean =
      when (type) {
        is ConeErrorType -> false
        is ConeClassLikeType -> {
          val classId = type.lookupTag.classId
          (classId.isLocal ||
              session.symbolProvider.getClassLikeSymbolByClassId(classId)?.let {
                !isStubDeclaration(it)
              } == true) &&
              type.typeArguments.all {
                it is ConeStarProjection ||
                    (it is ConeKotlinTypeProjection && resolvesWithoutStubs(it.type, visited))
              }
        }
        is ConeTypeParameterType,
        is ConeIntegerLiteralType -> true
        is ConeFlexibleType ->
            resolvesWithoutStubs(type.lowerBound, visited) &&
                resolvesWithoutStubs(type.upperBound, visited)
        is ConeDefinitelyNotNullType -> resolvesWithoutStubs(type.original, visited)
        is ConeIntersectionType -> type.intersectedTypes.all { resolvesWithoutStubs(it, visited) }
        is ConeCapturedType ->
            !visited.add(type) ||
                ((type.constructor.projection as? ConeKotlinTypeProjection)?.let {
                  resolvesWithoutStubs(it.type, visited)
                } != false &&
                    type.constructor.supertypes.orEmpty().all { resolvesWithoutStubs(it, visited) })
        else -> false
      }

  private fun isStubDeclaration(symbol: FirBasedSymbol<*>): Boolean {
    val file =
        when (symbol) {
          is FirClassLikeSymbol<*> ->
              if (symbol.origin.fromSource) {
                firProviderOf(symbol).getFirClassifierContainerFileIfAny(symbol)
              } else {
                null
              }
          is FirCallableSymbol<*> -> {
            val callable = symbol.unwrapFakeOverrides()
            if (callable.origin.fromSource && callable.callableId?.classId?.isLocal != true) {
              runCatching { firProviderOf(callable).getFirCallableContainerFile(callable) }
                  .getOrNull()
            } else {
              null
            }
          }
          else -> null
        }
    return file != null && isStubFile(file)
  }

  private fun displayName(declaration: FirDeclaration): String =
      when (declaration) {
        is FirConstructor -> "constructor"
        is FirAnonymousInitializer -> "init"
        is FirEnumEntry -> declaration.name.asString()
        is FirProperty -> declaration.name.asString()
        is FirFunction ->
            (declaration.symbol as? FirNamedFunctionSymbol)?.name?.asString()
                ?: declaration::class.simpleName.orEmpty()
        else -> declaration::class.simpleName.orEmpty()
      }

  private val ConeKotlinType.classId: ClassId?
    get() =
        when (this) {
          is ConeClassLikeType -> lookupTag.classId
          is ConeFlexibleType -> lowerBound.classId
          is ConeDefinitelyNotNullType -> original.classId
          else -> null
        }

  private fun regularClass(classId: ClassId): FirRegularClass? =
      session.symbolProvider.getClassLikeSymbolByClassId(classId)?.fir as? FirRegularClass

  private fun isOwn(symbol: FirBasedSymbol<*>, origin: FirDeclarationOrigin): Boolean {
    if (isSameModuleJava(origin)) return true
    // An unchanged file of an incremental round's own target; never a stub.
    if (!origin.fromSource && isOwnDeclaration(symbol, session)) return true
    if (origin is FirDeclarationOrigin.Enhancement) {
      return ownerOrigin(symbol)?.let(::isSameModuleJava) == true
    }
    if (!origin.fromSource || origin is FirDeclarationOrigin.Java) return false
    if (origin is FirDeclarationOrigin.Plugin) return false
    val file =
        when (symbol) {
          is FirClassLikeSymbol<*> ->
              firProviderOf(symbol).getFirClassifierContainerFileIfAny(symbol)
          is FirCallableSymbol<*> -> firProviderOf(symbol).getFirCallableContainerFile(symbol)
          else -> null
        }
    return file != null && !isStubFile(file)
  }

  // A multiplatform compilation analyzes each fragment (`commonMain`, `jvmMain`) in its own
  // session, and the backend emits them all as one module. A declaration of a fragment that this
  // one refines is a source of the module whose file only that fragment's provider knows.
  private fun firProviderOf(symbol: FirBasedSymbol<*>): FirProvider {
    val moduleData = symbol.moduleData
    return if (
        moduleData != session.moduleData &&
            moduleData in session.moduleData.allDependsOnDependencies
    ) {
      moduleData.session.firProvider
    } else {
      session.firProvider
    }
  }

  // Use-site enhanced copies of Java members carry no module info; attribute to the owner class.
  private fun ownerOrigin(symbol: FirBasedSymbol<*>): FirDeclarationOrigin? {
    val ownerClassId = (symbol as? FirCallableSymbol<*>)?.callableId?.classId ?: return null
    return session.symbolProvider.getClassLikeSymbolByClassId(ownerClassId)?.fir?.origin
  }

  private fun isAllowedClass(classId: ClassId): Boolean {
    // Anonymous objects and local classes are part of the body; with lowerableOnly, local classes
    // are rejected where they are declared and anonymous objects are checked member by member.
    if (classId.isLocal) return true
    val symbol = session.symbolProvider.getClassLikeSymbolByClassId(classId) ?: return false
    if (symbol.origin.fromSource || isOwnDeclaration(symbol, session)) {
      // With lowerableOnly: the ABI drops private classes.
      val private = (symbol.fir as? FirMemberDeclaration)?.effectiveVisibility?.privateApi != false
      return isOwn(symbol, symbol.origin) && !(lowerableOnly && private)
    }
    // A top-level typealias has no class file: the reduced classpath provides it through a file
    // facade, like a top-level member. A nested typealias lives in its enclosing class's metadata,
    // which availability jars strip for cache stability, so fall back to checking the enclosing
    // classifier (assuming a reduced classpath jar containing `Outer` also provides its nested
    // aliases).
    return if (symbol is FirTypeAliasSymbol && !classId.isNestedClass) {
      isLibraryTypeAliasAllowed(classId.asSingleFqName().asString())
    } else {
      isLibraryDeclarationAllowed(classId.asSingleFqName().asString(), false)
    }
  }

  /**
   * Whether source-only ABI generation resolves the typealiases written in [typeRef]. The body sees
   * the expanded types, but an alias that does not resolve there is replaced by a class stub
   * fabricated for its name. Inferred types also carry the aliases of library signatures, which
   * this module never wrote and which never get a stub, so only written types are checked.
   */
  private fun isAllowedWrittenAliases(typeRef: FirResolvedTypeRef): Boolean =
      typeRef.delegatedTypeRef == null || isAllowedAliases(typeRef.coneType)

  private fun isAllowedAliases(type: ConeKotlinType): Boolean =
      when (type) {
        is ConeClassLikeType -> {
          // The arguments of an expansion are not written; those of the alias are.
          val alias = type.attributes[AbbreviatedTypeAttribute::class]?.coneType
          (alias == null || isAllowedAlias(alias)) &&
              (alias ?: type).typeArguments.all {
                (it as? ConeKotlinTypeProjection)?.type?.let(::isAllowedAliases) != false
              }
        }
        else -> true
      }

  /** A constructor called through a typealias writes the alias at the call site. */
  private fun isAllowedConstructorAlias(call: FirFunctionCall): Boolean {
    val callee = (call.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
    if (callee !is FirConstructorSymbol) return true
    return call.resolvedType.attributes[AbbreviatedTypeAttribute::class]
        ?.coneType
        ?.let(::isAllowedAlias) != false
  }

  private fun isAllowedAlias(abbreviation: ConeKotlinType): Boolean {
    val classId = (abbreviation as ConeClassLikeType).lookupTag.classId
    val symbol = session.symbolProvider.getClassLikeSymbolByClassId(classId) ?: return false
    if (symbol.origin.fromSource || isOwnDeclaration(symbol, session)) {
      return isOwn(symbol, symbol.origin)
    }
    return if (symbol is FirTypeAliasSymbol && !classId.isNestedClass) {
      isLibraryTypeAliasAllowed(classId.asSingleFqName().asString())
    } else {
      isLibraryDeclarationAllowed(classId.asSingleFqName().asString(), false)
    }
  }

  private fun isAllowedWrittenSourceAliases(typeRef: FirTypeRef): Boolean =
      typeRef !is FirResolvedTypeRef ||
          typeRef.delegatedTypeRef == null ||
          isAllowedSourceAliases(typeRef.coneType)

  private fun isAllowedSourceAliases(
      type: ConeKotlinType,
      seenAliases: MutableSet<ClassId> = HashSet(),
  ): Boolean =
      when (type) {
        is ConeClassLikeType -> {
          val alias = type.attributes[AbbreviatedTypeAttribute::class]?.coneType
          val aliasOk =
              if (alias is ConeClassLikeType) {
                val classId = alias.lookupTag.classId
                !seenAliases.add(classId) ||
                    (isAllowedAlias(alias) && isAllowedSourceAliasExpansion(classId, seenAliases))
              } else {
                true
              }
          aliasOk &&
              (alias ?: type).typeArguments.all {
                (it as? ConeKotlinTypeProjection)?.type?.let { arg ->
                  isAllowedSourceAliases(arg, seenAliases)
                } != false
              }
        }
        is ConeFlexibleType ->
            isAllowedSourceAliases(type.lowerBound, seenAliases) &&
                isAllowedSourceAliases(type.upperBound, seenAliases)
        is ConeDefinitelyNotNullType -> isAllowedSourceAliases(type.original, seenAliases)
        is ConeIntersectionType ->
            type.intersectedTypes.all { isAllowedSourceAliases(it, seenAliases) }
        else -> true
      }

  private fun isAllowedSourceAliasExpansion(
      classId: ClassId,
      seenAliases: MutableSet<ClassId>,
  ): Boolean {
    val symbol =
        session.symbolProvider.getClassLikeSymbolByClassId(classId) as? FirTypeAliasSymbol
            ?: return true
    // Compiled aliases (including unchanged own-module aliases loaded from incremental outputs)
    // carry their fully expanded type in metadata and may reference absent intermediate jars in
    // their stored abbreviation; only aliases compiled from source in this round have their written
    // RHS walked (non-incremental and CI builds check every own alias from source).
    if (!symbol.origin.fromSource) return true
    val expanded = symbol.resolvedExpandedTypeRef.coneTypeOrNull ?: return false
    return isAllowedSourceAliases(expanded, seenAliases)
  }

  private fun isAllowedType(
      type: ConeKotlinType,
      visited: MutableSet<ConeCapturedType> = Collections.newSetFromMap(IdentityHashMap()),
  ): Boolean =
      when (type) {
        is ConeClassLikeType ->
            isAllowedClass(type.lookupTag.classId) &&
                type.typeArguments.all {
                  it is ConeStarProjection ||
                      (it is ConeKotlinTypeProjection && isAllowedType(it.type, visited))
                }
        is ConeTypeParameterType,
        is ConeIntegerLiteralType -> true
        is ConeFlexibleType ->
            isAllowedType(type.lowerBound, visited) && isAllowedType(type.upperBound, visited)
        is ConeDefinitelyNotNullType -> isAllowedType(type.original, visited)
        is ConeIntersectionType -> type.intersectedTypes.all { isAllowedType(it, visited) }
        is ConeCapturedType ->
            !visited.add(type) ||
                ((type.constructor.projection as? ConeKotlinTypeProjection)?.let {
                  isAllowedType(it.type, visited)
                } != false &&
                    type.constructor.supertypes.orEmpty().all { isAllowedType(it, visited) })
        // Error types and anything not modelled here.
        else -> false
      }

  private inner class Visitor(private val function: FirFunction) : FirVisitorVoid() {
    var keepable = true
    // First failing element, for diagnostics.
    var rejectDetail: String? = null
    private val whenMappingsReject by lazy { whenMappingsRejectReason(function) }
    private val composeLoweringEligible by
        lazy(LazyThreadSafetyMode.NONE) {
          composableBodies && (isComposable(function) || hasComposableLambda(function))
        }
    // Whether the visit is inside a value parameter: its default value converts without
    // `foldOwnConsts`.
    private var inValueParameter = 0
    private val passThrough: PassThroughUses =
        if (passThroughParameters) passThroughUses(function) else PassThroughUses.NONE
    // The class references of the annotations written on the types visited so far (`@A T`).
    private val typeAnnotationClassRefs: MutableSet<FirTypeRef> =
        Collections.newSetFromMap(IdentityHashMap())

    override fun visitElement(element: FirElement) {
      if (!keepable) return
      if (element is FirResolvedTypeRef) {
        element.annotations.mapTo(typeAnnotationClassRefs) { it.annotationTypeRef }
      }
      keepable = isAllowed(element) && (!lowerableOnly || isLowerable(element))
      if (!keepable && rejectDetail == null) rejectDetail = describeReject(element)
      if (element is FirValueParameter) inValueParameter++
      element.acceptChildren(this)
      if (element is FirValueParameter) inValueParameter--
    }

    private fun isAllowed(element: FirElement): Boolean =
        element !is FirErrorExpression &&
            (element !is FirErrorTypeRef || isInvisibleTypeAnnotationClass(element)) &&
            (element !is FirResolvedTypeRef ||
                element in passThrough.typeRefs ||
                (isAllowedType(element.coneType) && isAllowedWrittenAliases(element))) &&
            (element !is FirFunctionCall || isAllowedConstructorAlias(element)) &&
            (element !is FirExpression ||
                element in passThrough.accesses ||
                runCatching { element.resolvedType }.getOrNull()?.let(::isAllowedType) == true) &&
            (element !is FirQualifiedAccessExpression ||
                listOfNotNull(element.dispatchReceiver, element.extensionReceiver).all {
                  isAllowedType(it.resolvedType)
                }) &&
            (element !is FirResolvedQualifier ||
                element.qualifierSymbol?.classId?.let(::isAllowedClass) != false) &&
            (element !is FirResolvable ||
                (isAllowedReference(element) && !hasUnboundContextArguments(element)))

    // A type annotation whose class is not visible at the use site (`@kotlin.internal.NoInfer T`
    // under `@Suppress("INVISIBLE_REFERENCE")`) resolves to that class with a visibility
    // diagnostic, in the full compile too. The class is then checked like any resolved type, and
    // the annotation like any other.
    private fun isInvisibleTypeAnnotationClass(typeRef: FirErrorTypeRef): Boolean =
        typeRef in typeAnnotationClassRefs &&
            typeRef.diagnostic is ConeVisibilityError &&
            typeRef.coneType.let { it is ConeClassLikeType && it !is ConeErrorType }

    private fun isAllowedReference(resolvable: FirResolvable): Boolean {
      val symbol =
          when (val reference = resolvable.calleeReference) {
            is FirErrorNamedReference -> return false
            is FirResolvedNamedReference -> reference.resolvedSymbol
            else -> return true
          }
      when (symbol) {
        is FirValueParameterSymbol,
        is FirAnonymousFunctionSymbol,
        is FirTypeParameterSymbol -> return true
        is FirClassLikeSymbol<*> -> return isAllowedClass(symbol.classId)
        is FirPropertySymbol -> if (symbol.isLocal) return true
        is FirVariableSymbol<*> -> if (symbol.callableId?.classId == null) return true
        else -> {}
      }
      val callable = (symbol as? FirCallableSymbol<*>)?.unwrapFakeOverrides() ?: return false
      val callableId = callable.callableId ?: return false
      // `when`, `try`, `!!` and `?:` resolve through synthetic calls that generate no call.
      if (callableId.packageName == SYNTHETIC_PACKAGE) return true
      // A member of an anonymous object of this body; its own contents are visited in place.
      if (callable.isMemberOfLocalClass()) return true
      // A SAM constructor is synthetic: it resolves wherever its interface hierarchy, signature
      // types, and any source-owned alias it is called through resolve.
      if (callable.origin == FirDeclarationOrigin.SamConstructor) {
        return isAllowedSamConstructor(callable)
      }
      if (callable.origin.fromSource || isOwnDeclaration(callable, session)) {
        return isOwn(callable, callable.origin)
      }
      val classId =
          callableId.classId
              ?: return isLibraryDeclarationAllowed(callableId.asSingleFqName().asString(), true)
      return isAllowedClass(classId)
    }

    private fun isAllowedSamConstructor(callable: FirCallableSymbol<*>): Boolean {
      val samFunction = callable.fir as? FirFunction ?: return false
      val returnType = samFunction.returnTypeRef.coneTypeOrNull ?: return false
      val samClassId = returnType.classId ?: return false
      if (!areSamSupertypesAllowed(samClassId)) return false
      if (!isAllowedType(returnType) || !isAllowedSourceAliases(returnType)) return false
      if (
          !samFunction.valueParameters.all { param ->
            param.returnTypeRef.coneTypeOrNull?.let(::isAllowedType) == true
          }
      ) {
        return false
      }
      if (
          !samFunction.contextParameters.all { param ->
            param.returnTypeRef.coneTypeOrNull?.let(::isAllowedType) == true
          }
      ) {
        return false
      }
      return samFunction.typeParameters.all { tp ->
        tp.symbol.resolvedBounds.all { bound -> isAllowedType(bound.coneType) }
      }
    }

    private fun areSamSupertypesAllowed(samClassId: ClassId): Boolean {
      val seen = HashSet<ClassId>()
      val pending = ArrayDeque(listOf(samClassId))
      while (pending.isNotEmpty()) {
        val next = pending.removeLast()
        if (!seen.add(next)) continue
        if (!isAllowedClass(next)) return false
        val symbol =
            session.symbolProvider.getClassLikeSymbolByClassId(next) as? FirRegularClassSymbol
                ?: return false
        // Only Kotlin classes compiled from source in this round have written typealias spellings
        // that source-only ABI compilation must resolve; unchanged incremental outputs carry
        // metadata only (checked from source on full/CI builds), and Java sources cannot write
        // Kotlin typealiases (and hold unresolved `FirJavaTypeRef`s on their method declarations).
        val isKotlinSource = symbol.origin.fromSource && symbol.origin !is FirDeclarationOrigin.Java
        if (isKotlinSource && !areSourceSamSignatureAliasesAllowed(symbol)) return false
        for (ref in symbol.resolvedSuperTypeRefs) {
          val superType = ref.coneTypeOrNull ?: return false
          // Java raw generic superinterfaces surface as `ConeRawType` (`ConeFlexibleType`).
          val rawSuperType = (superType as? ConeFlexibleType)?.lowerBound ?: superType
          if (rawSuperType !is ConeClassLikeType || rawSuperType is ConeErrorType) return false
          if (!isAllowedType(superType)) return false
          if (isKotlinSource && !isAllowedSourceAliases(superType)) return false
          pending += rawSuperType.lookupTag.classId
        }
      }
      return true
    }

    @OptIn(DirectDeclarationsAccess::class)
    private fun areSourceSamSignatureAliasesAllowed(symbol: FirRegularClassSymbol): Boolean {
      val firClass = symbol.fir
      if (
          !firClass.typeParameters.all { tp ->
            tp.symbol.resolvedBounds.all(::isAllowedWrittenSourceAliases)
          }
      ) {
        return false
      }
      // Check written typealiases (`delegatedTypeRef != null`) on every non-private member (both
      // abstract SAM methods and inherited default methods/properties, which can become
      // `DefaultImpls` forwarders). Expanded types for the SAM constructor and supertypes are
      // checked in `isAllowedSamConstructor` / `areSamSupertypesAllowed`; checking only written
      // aliases here avoids falsely rejecting a default member whose signature names a plain
      // off-classpath class (which Kosabi stubs under the same binary name) or an inferred library
      // abbreviation the module never wrote.
      for (declaration in firClass.declarations) {
        when (declaration) {
          is FirNamedFunction -> {
            if (declaration.visibility == Visibilities.Private) continue
            if (!isAllowedWrittenSourceAliases(declaration.returnTypeRef)) return false
            if (
                !declaration.valueParameters.all {
                  isAllowedWrittenSourceAliases(it.returnTypeRef)
                }
            ) {
              return false
            }
            if (
                !declaration.contextParameters.all {
                  isAllowedWrittenSourceAliases(it.returnTypeRef)
                }
            ) {
              return false
            }
            if (
                declaration.receiverParameter?.typeRef?.let(::isAllowedWrittenSourceAliases) ==
                    false
            ) {
              return false
            }
            if (
                !declaration.typeParameters.all { tp ->
                  tp.symbol.resolvedBounds.all(::isAllowedWrittenSourceAliases)
                }
            ) {
              return false
            }
          }
          is FirProperty -> {
            if (declaration.visibility == Visibilities.Private) continue
            if (!isAllowedWrittenSourceAliases(declaration.returnTypeRef)) return false
            if (
                !declaration.contextParameters.all {
                  isAllowedWrittenSourceAliases(it.returnTypeRef)
                }
            ) {
              return false
            }
            if (
                declaration.receiverParameter?.typeRef?.let(::isAllowedWrittenSourceAliases) ==
                    false
            ) {
              return false
            }
            if (
                !declaration.typeParameters.all { tp ->
                  tp.symbol.resolvedBounds.all(::isAllowedWrittenSourceAliases)
                }
            ) {
              return false
            }
          }
          else -> Unit
        }
      }
      return true
    }

    private fun isLowerable(element: FirElement): Boolean =
        when (element) {
          // Anonymous objects are lowered like lambdas: the backend emits the object's class next
          // to the inline function from the same IR as the full compile, and the visitor checks
          // the object's members with the same rules as the body.
          is FirAnonymousObject -> true
          // A delegated supertype's `$$delegate` field: its members need the module's delegation
          // info, which kept bodies are not converted with.
          is FirField -> false
          is FirRegularClass,
          is FirTypeAlias -> false
          // Lambdas generate a synthetic class in the ABI jar, which is self-contained: the
          // visitor above already checks the lambda's contents with the same rules as the body,
          // and the backend emits the class exactly as the full compile does. A composable lambda
          // is the exception: the Compose plugin rewrites it (composer parameters, a composable
          // lambda instance), and only a body that abi-gen lowers with that plugin gets it.
          is FirAnonymousFunction -> composableBodies || !isComposableLambda(element)
          // Callable references are lowered like lambdas: the reference class (or adapter) is
          // named after the enclosing function and emitted from the same IR as in the full
          // compile. The referenced declaration must survive in the ABI with the same signature,
          // and must not be composable: the Compose plugin rewrites composable signatures, which
          // the reference class lowered in the ABI action would not match. A reference to an
          // `expect` function is kept as a call to it is (see [isActualKept]): k2-jvm-abi-gen
          // remaps it to the `actual` function.
          is FirCallableReferenceAccess ->
              (element.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol.let {
                it is FirCallableSymbol<*> &&
                    isLowerableCallee(it.unwrapFakeOverrides(), throughAccessorAllowed = false) &&
                    !hasComposeSignature(it.unwrapFakeOverrides())
              }
          // The accessors of a local delegated property are lifted into the enclosing class from
          // the same IR as in the full compile; see [localDelegatedPropertyRejectReason].
          is FirPropertyAccessor ->
              element === function ||
                  element.propertySymbol.isMemberOfLocalClass() ||
                  (element.propertySymbol.isLocal && element.propertySymbol.fir.delegate != null)
          is FirFunction -> element === function || element.symbol.isMemberOfLocalClass()
          is FirAnnotation ->
              annotationFqn(element)?.let { isKeepableAnnotation(it, pluginTriggerAnnotations) } ==
                  true ||
                  isOptInMarker(element) ||
                  isOptInArgumentMarker(element) ||
                  isTypedefAnnotation(element) ||
                  (composableBodies &&
                      annotationFqn(element) == COMPOSABLE &&
                      (isComposable(function) || hasComposableLambda(function))) ||
                  // The Compose plugin lowers a read-only composable without groups, from the
                  // same annotation in both compiles.
                  (composableBodies &&
                      annotationFqn(element) == READ_ONLY_COMPOSABLE &&
                      isComposable(function))
          is FirWhenExpression -> !isWhenOverEnum(element) || whenMappingsReject == null
          is FirResolvable ->
              (element.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol.let {
                it !is FirCallableSymbol<*> ||
                    isLowerableCallee(
                        it.unwrapFakeOverrides(),
                        superConstructorCall = element is FirDelegatedConstructorCall,
                    ) ||
                    isReifiedEnumEntries(element, it)
              }
          else -> true
        }

    // `enumEntries<T>()` of a reified type parameter reads no `$EntriesMappings` class: the
    // backend writes a reified-operation marker that each call site's inliner replaces for its
    // own enum, from the same instructions in the full compile and in the kept body.
    private fun isReifiedEnumEntries(element: FirElement, callee: FirCallableSymbol<*>): Boolean {
      if (element !is FirFunctionCall) return false
      if (callee.callableId?.asSingleFqName() != ENUM_ENTRIES_FUNCTION) return false
      val type = runCatching { element.resolvedType }.getOrNull() as? ConeClassLikeType
      val argument =
          (type?.typeArguments?.singleOrNull() as? ConeKotlinTypeProjection)?.type
              as? ConeTypeParameterType ?: return false
      // Only an inline function or accessor declares a reified type parameter, and a local one
      // cannot be inline, so it is a type parameter of the kept function or of its property.
      val typeParameters =
          function.typeParameters +
              (function as? FirPropertyAccessor)?.propertySymbol?.fir?.typeParameters.orEmpty()
      return typeParameters.any {
        it.symbol.name == argument.lookupTag.name && it.symbol.fir.isReified
      }
    }

    // Only anonymous objects of the body reach here as local classes: local classes and local
    // functions are rejected where they are declared, and a local type cannot leave its body.
    private fun FirCallableSymbol<*>.isMemberOfLocalClass(): Boolean =
        callableId?.classId?.isLocal == true

    private fun hasComposeSignature(callable: FirCallableSymbol<*>): Boolean {
      val declaration = callable.fir
      if (declaration.annotations.any { isComposeAnnotation(it) }) return true
      val types = buildList {
        add(declaration.returnTypeRef.coneType)
        declaration.receiverParameter?.typeRef?.coneType?.let(::add)
        (declaration as? FirFunction)?.valueParameters?.forEach { add(it.returnTypeRef.coneType) }
      }
      return types.any { hasComposeAnnotation(it) }
    }

    private fun hasComposeAnnotation(type: ConeKotlinType): Boolean =
        when (type) {
          is ConeFlexibleType -> hasComposeAnnotation(type.lowerBound)
          else ->
              type.customAnnotations.any { isComposeAnnotation(it) } ||
                  (type as? ConeClassLikeType)?.typeArguments.orEmpty().any {
                    (it as? ConeKotlinTypeProjection)?.type?.let(::hasComposeAnnotation) == true
                  }
        }

    private fun isComposeAnnotation(annotation: FirAnnotation): Boolean =
        annotationFqn(annotation)?.startsWith("androidx.compose.") == true

    // An opt-in marker (an annotation class annotated `@RequiresOptIn`) only gates use sites in the
    // frontend's opt-in checker; codegen ignores it. A stub of a dependency's marker carries no
    // `@RequiresOptIn`, so it stays rejected.
    private fun isOptInMarker(element: FirAnnotation): Boolean {
      val classId = element.annotationTypeRef.coneTypeOrNull?.classId ?: return false
      if (classId.asSingleFqName().asString() in pluginTriggerAnnotations) return false
      val symbol = session.symbolProvider.getClassLikeSymbolByClassId(classId) ?: return false
      return REQUIRES_OPT_IN in symbol.resolvedAnnotationClassIds
    }

    // An Android Lint typedef annotation (`@IntDef`, `@LongDef`, `@StringDef`) only validates
    // constant arguments in Android Lint; no compiler plugin rewrites the code it annotates.
    // A stub of a dependency's typedef carries no meta-annotation, so it stays rejected.
    // Plugin triggers, banned compiler-plugin packages, and annotations carrying compiler-plugin
    // or compile-time-reader meta-annotations stay rejected.
    private fun isTypedefAnnotation(element: FirAnnotation): Boolean {
      val classId = element.annotationTypeRef.coneTypeOrNull?.classId ?: return false
      val fqName = classId.asSingleFqName().asString()
      if (
          fqName in pluginTriggerAnnotations ||
              isComposeAnnotation(element) ||
              TYPEDEF_BANNED_ANNOTATION_PACKAGES.any { fqName == it || fqName.startsWith("$it.") }
      ) {
        return false
      }
      val symbol = session.symbolProvider.getClassLikeSymbolByClassId(classId) ?: return false
      val metaAnnotations = symbol.resolvedAnnotationClassIds
      if (metaAnnotations.any { it in TYPEDEF_BANNED_META_ANNOTATIONS }) return false
      return metaAnnotations.any { it in ANDROID_TYPEDEF_META_ANNOTATIONS }
    }

    // A marker's stub carries no `@RequiresOptIn`; the compilation's `-opt-in` naming it says the
    // module uses it as a marker. Plugin triggers and Compose annotations stay rejected.
    private fun isOptInArgumentMarker(element: FirAnnotation): Boolean {
      val fqName = annotationFqn(element) ?: return false
      if (
          fqName !in optInArgumentMarkers ||
              fqName in pluginTriggerAnnotations ||
              isComposeAnnotation(element)
      ) {
        return false
      }
      optInArgumentMarkersOf.getOrPut(function) { sortedSetOf() } += fqName
      return true
    }

    private fun annotationFqn(element: FirAnnotation): String? =
        element.annotationTypeRef.coneTypeOrNull?.classId?.asSingleFqName()?.asString()

    // A `commonMain` body sees the built-in classes without their JVM mapping, which the converted
    // body never gets: a member that the JVM names differently (`CharSequence.length` is
    // `length()`, `Collection.size` is `size()`, `Number.toInt` is `intValue()`) keeps its Kotlin
    // name there (`getLength()`), unlike in the full compile.
    private fun isJvmRenamedBuiltinInCommon(callable: FirCallableSymbol<*>): Boolean {
      if (isPlatformFragment || callable.origin.fromSource) return false
      val callableId = callable.callableId ?: return false
      val owner = callableId.classId ?: return false
      // A primitive's `Number` members (`Int.toLong`) compile to conversion instructions.
      if (owner in StandardClassIds.primitiveTypes) return false
      val declaringClasses = JVM_RENAMED_BUILTIN_MEMBERS[callableId.callableName] ?: return false
      return superclassIds(owner).any { it in declaringClasses }
    }

    // [classId] and the class ids of all its supertypes, as this session resolves them.
    private fun superclassIds(classId: ClassId): Set<ClassId> {
      val seen = HashSet<ClassId>()
      val pending = ArrayDeque(listOf(classId))
      while (pending.isNotEmpty()) {
        val next = pending.removeLast()
        if (!seen.add(next)) continue
        val klass = session.symbolProvider.getClassLikeSymbolByClassId(next)?.fir as? FirClass
        klass?.superTypeRefs?.forEach { ref ->
          (ref.coneTypeOrNull as? ConeClassLikeType)?.lookupTag?.classId?.let(pending::add)
        }
      }
      return seen
    }

    private fun describeReject(element: FirElement): String {
      if (element is FirResolvable && hasUnboundContextArguments(element)) {
        return "not keepable: inapplicable call to " +
            "`${(element.calleeReference as FirResolvedErrorReference).name}` without its " +
            "context arguments (a Kosabi stub may lack a supertype that the call needs)"
      }
      if (element is FirAnnotation) {
        return "not lowerable: annotation '${annotationFqn(element) ?: "unknown"}'"
      }
      val callee =
          ((element as? FirResolvable)?.calleeReference as? FirResolvedNamedReference)
              ?.resolvedSymbol as? FirCallableSymbol<*>
      if (callee != null && isJvmRenamedBuiltinInCommon(callee.unwrapFakeOverrides())) {
        return "not lowerable: a body of a fragment that the platform one refines reads " +
            "`${callee.callableId}`, which the JVM names differently"
      }
      if (
          element is FirErrorExpression ||
              element is FirErrorTypeRef ||
              (element is FirResolvable && element.calleeReference is FirErrorNamedReference)
      ) {
        return "unresolved reference"
      }
      return when (element) {
        is FirAnonymousFunction -> "not lowerable: composable lambda"
        is FirCallableReferenceAccess -> "not lowerable: callable reference"
        is FirField -> "not lowerable: anonymous object with a delegated supertype"
        is FirRegularClass -> "not lowerable: local class"
        is FirWhenExpression ->
            (if (isWhenOverEnum(element)) whenMappingsReject else null)
                ?: "not keepable: FirWhenExpression"
        else ->
            "not keepable: ${element::class.simpleName}" +
                (rejectedReference(element)?.let { " (`$it`)" } ?: "")
      }
    }

    // What a rejected element names, for the diagnostic: the callee of a call or an access, or the
    // class of a type.
    private fun rejectedReference(element: FirElement): String? =
        when (element) {
          is FirResolvable ->
              when (
                  val symbol =
                      (element.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
              ) {
                is FirCallableSymbol<*> -> symbol.callableId?.toString()
                is FirClassLikeSymbol<*> -> symbol.classId.toString()
                else -> null
              }
          is FirResolvedTypeRef ->
              element.coneType.classId?.toString() ?: element.coneType.toString()
          else -> null
        }

    // Codegen reads a `$WhenMappings` table that it generates next to the enclosing class.
    private fun isWhenOverEnum(expression: FirWhenExpression): Boolean {
      val subject = expression.subjectVariable?.returnTypeRef?.coneTypeOrNull ?: return false
      val kind = regularClass(subject.classId ?: return false)?.classKind
      return kind == null || kind == ClassKind.ENUM_CLASS
    }

    private fun isLowerableCallee(
        callable: FirCallableSymbol<*>,
        throughAccessorAllowed: Boolean = true,
        superConstructorCall: Boolean = false,
    ): Boolean {
      val callableId = callable.callableId ?: return true
      // Members of an anonymous object of this body are emitted with the object's class.
      if (callable.isMemberOfLocalClass()) return true
      if (
          callable is FirValueParameterSymbol || (callable as? FirPropertySymbol)?.isLocal == true
      ) {
        return true
      }
      if (!callable.origin.fromSource) {
        if (
            callable.origin == FirDeclarationOrigin.SamConstructor && hasComposeSignature(callable)
        ) {
          // Non-@Composable functions leave parameter defaults on `$default` rather than inside the
          // grafted lowered body (`ComposableInlineBodies.graft`), so a composable SAM constructor
          // in a default value is only lowered when the enclosing function itself is `@Composable`.
          return composeLoweringEligible && (inValueParameter == 0 || isComposable(function))
        }
        if (isJvmRenamedBuiltinInCommon(callable)) return false
        // `entries` of a library enum reads an `$EntriesMappings` class generated next to the
        // caller. A property of that name in a class that resolves and is not an enum class
        // (`Map.entries`) reads no such class.
        return callableId.asSingleFqName() != ENUM_ENTRIES_FUNCTION &&
            !(callable is FirPropertySymbol &&
                callableId.callableName.asString() == "entries" &&
                callableId.classId?.let(::regularClass)?.classKind.let {
                  it == null || it == ClassKind.ENUM_CLASS
                })
      }
      val status = (callable.fir as? FirMemberDeclaration)?.status as? FirResolvedDeclarationStatus
      // The kept body calls a private member, and a protected one unless the inline function is
      // itself protected, through a synthetic `access$` accessor that the backend generates in the
      // owner from the member's declaration, as in the full compile. The class ABI drops the
      // accessors and the private members, so consumers only need the accessor's descriptor in the
      // body to match. A private inline function is not called but inlined, from the body that
      // the ABI restores for it (see [privateInlineCalleesOf]). A member of a private class that is
      // not declared private needs no accessor, and the ABI drops it: it stays rejected.
      // A subclass's delegated `super(...)` constructor call (including in an anonymous object)
      // invokes the superclass's protected constructor directly with `INVOKESPECIAL`, never
      // through an `access$` accessor.
      val throughAccessor =
          status != null &&
              (status.visibility == Visibilities.Private ||
                  (status.visibility == Visibilities.Protected &&
                      !(superConstructorCall && callable is FirConstructorSymbol) &&
                      (function.status as? FirResolvedDeclarationStatus)?.visibility !=
                          Visibilities.Protected))
      // A healthy `const val` read folds to its literal in the full compile and in the restored
      // body (k2-jvm-abi-gen's `foldOwnConsts`): it needs neither an accessor nor the property.
      if (
          inValueParameter == 0 &&
              callable is FirPropertySymbol &&
              callable.fir.isConst &&
              isHealthyConst(callable.fir)
      ) {
        return true
      }
      if (status == null || (status.effectiveVisibility.privateApi && !throughAccessor)) {
        return false
      }
      if (throughAccessor && (!throughAccessorAllowed || !isAccessorReproducible(callable))) {
        return false
      }
      if (callable is FirPropertySymbol && callable.fir.status.isExpect) {
        return isActualKept(callable)
      }
      return when (callable) {
        // An own inline property, like an own inline function, is inlined from its kept accessor.
        is FirPropertySymbol ->
            (!callable.fir.isConst || isHealthyConst(callable.fir)) &&
                callable.fir.getter.let { it == null || !it.isInline || isKeepable(it) } &&
                callable.fir.setter.let { it == null || !it.isInline || isKeepable(it) }
        is FirNamedFunctionSymbol ->
            if (callable.fir.status.isExpect) {
              isActualKept(callable)
            } else {
              !callable.fir.isInline || isWithoutBytecode(callable.fir) || isKeepable(callable.fir)
            }
        else -> true
      }
    }

    // A synthetic accessor's descriptor erases the member's own signature, which the body's
    // expressions do not all show (a parameter's declared type, a type parameter's bound), so each
    // of those types must resolve as the body's own types do. Not handled: constructors, reached
    // through a synthetic constructor that the class ABI keeps, and `const val`s, whose reads the
    // backend folds instead.
    private fun isAccessorReproducible(callable: FirCallableSymbol<*>): Boolean {
      if (callable !is FirNamedFunctionSymbol && callable !is FirPropertySymbol) return false
      if (callable is FirPropertySymbol && callable.fir.isConst) return false
      val declaration = callable.fir
      val types = buildList {
        add(declaration.returnTypeRef)
        declaration.receiverParameter?.typeRef?.let(::add)
        declaration.contextParameters.forEach { add(it.returnTypeRef) }
        (declaration as? FirFunction)?.valueParameters?.forEach { add(it.returnTypeRef) }
        declaration.typeParameters.forEach { parameter -> addAll(parameter.symbol.resolvedBounds) }
      }
      return types.all { it is FirResolvedTypeRef && isAllowedType(it.coneType) }
    }

    // A same-module `const val` read is keepable only when the constant survives into the ABI
    // with its value; see [isFoldableConst].
    private fun isHealthyConst(property: FirProperty): Boolean =
        isFoldableConst(property) &&
            foldableConstLiteral(property) { !isStubDeclaration(it) } != null
  }

  // Public for tests: the keepability predicate without a compilation.
  companion object {
    val SYNTHETIC_PACKAGE = FqName("_synthetic")
    private val REQUIRES_OPT_IN = ClassId.topLevel(FqName("kotlin.RequiresOptIn"))
    private val ANDROID_TYPEDEF_META_ANNOTATIONS = setOf(
        ClassId.topLevel(FqName("androidx.annotation.IntDef")),
        ClassId.topLevel(FqName("androidx.annotation.LongDef")),
        ClassId.topLevel(FqName("androidx.annotation.StringDef")),
    )
    private val TYPEDEF_BANNED_ANNOTATION_PACKAGES = setOf(
        "androidx.compose",
        "kotlinx.serialization",
        "kotlinx.parcelize",
    )
    private val TYPEDEF_BANNED_META_ANNOTATIONS = setOf(
        ClassId.topLevel(FqName("androidx.compose.runtime.StableMarker")),
        ClassId.topLevel(FqName("kotlinx.serialization.MetaSerializable")),
        ClassId.topLevel(FqName("com.facebook.kosabi.CompileTimeRead")),
    )
    val ENUM_ENTRIES_FUNCTION = FqName("kotlin.enums.enumEntries")

    // The built-in members that the JVM backend maps to differently named Java members, by name,
    // with the classes that declare them, from the compiler's own tables: the properties
    // (`CharSequence.length`, `Collection.size`, `Map.keys`) and the functions (`Number.toInt`,
    // `CharSequence.get`, `MutableList.removeAt`, keyed by the Java signature of their class).
    private val JVM_RENAMED_BUILTIN_MEMBERS: Map<Name, Set<ClassId>> =
        buildMap<Name, MutableSet<ClassId>> {
          for (property in BuiltinSpecialProperties.SPECIAL_FQ_NAMES) {
            getOrPut(property.shortName()) { HashSet() } += ClassId.topLevel(property.parent())
          }
          for (signature in SpecialGenericSignatures.SIGNATURE_TO_JVM_REPRESENTATION_NAME.keys) {
            val javaClass = FqName(signature.substringBefore('.').replace('/', '.'))
            val name = Name.identifier(signature.substringAfter('.').substringBefore('('))
            getOrPut(name) { HashSet() } +=
                (JavaToKotlinClassMap.mapJavaToKotlin(javaClass) ?: ClassId.topLevel(javaClass))
          }
        }

    const val COMPOSABLE = "androidx.compose.runtime.Composable"
    const val READ_ONLY_COMPOSABLE = "androidx.compose.runtime.ReadOnlyComposable"

    /** Whether [function] is annotated `@Composable`. */
    fun isComposable(function: FirFunction): Boolean =
        function.annotations.any(::isComposableAnnotation)

    private fun isComposableAnnotation(annotation: FirAnnotation): Boolean =
        ((annotation.annotationTypeRef as? FirResolvedTypeRef)?.coneType as? ConeClassLikeType)
            ?.lookupTag
            ?.classId
            ?.asSingleFqName()
            ?.asString() == COMPOSABLE

    /**
     * Whether [lambda] is composable: annotated `@Composable`, or typed composable, which a lambda
     * also is by its expected type alone (`val f: @Composable () -> Unit = { ... }`).
     */
    fun isComposableLambda(lambda: FirAnonymousFunction): Boolean {
      if (lambda.annotations.any(::isComposableAnnotation)) return true
      val type = (lambda.typeRef as? FirResolvedTypeRef)?.coneType ?: return false
      if (type.customAnnotations.any(::isComposableAnnotation)) return true
      // The Compose plugin's own function type kinds (`ComposableFunctionN`).
      val classId = (type as? ConeClassLikeType)?.lookupTag?.classId ?: return false
      return classId.packageFqName.asString() == "androidx.compose.runtime.internal" &&
          classId.shortClassName.asString().contains("ComposableFunction")
    }

    /** Whether [function], in its body or its default values, holds a composable lambda. */
    fun hasComposableLambda(function: FirFunction): Boolean = holdsComposableLambda(function)

    /** Whether a default value of [function] holds a composable lambda. */
    fun hasComposableLambdaInDefaults(function: FirFunction): Boolean =
        function.valueParameters.any { parameter ->
          parameter.defaultValue?.let(::holdsComposableLambda) == true
        }

    private fun holdsComposableLambda(element: FirElement): Boolean {
      var found = false
      element.acceptChildren(
          object : FirVisitorVoid() {
            override fun visitElement(element: FirElement) {
              if (found) return
              if (element is FirAnonymousFunction && isComposableLambda(element)) {
                found = true
                return
              }
              element.acceptChildren(this)
            }
          },
      )
      return found
    }

    // Package-level allowlist: every annotation in these packages is lint-only — no
    // code-rewriting compiler plugin reads them, so a kept body means the same in the
    // source-only ABI and the full compile. Evidence per package:
    // - androidx.annotation / javax.annotation / org.jetbrains.annotations /
    //   com.facebook.infer.annotation: zero source references in every Meta kotlinc
    //   plugin (di, ditransformer, dataclassgenerate, litho-compiler-plugin, whole
    //   fbandroid/java/com/facebook/kotlin/compilerplugins tree) and in the prelude
    //   kotlin toolchain; the JetBrains triggers that matter here are option-driven
    //   (allopen/noarg/sam-with-receiver, covered by the pluginTriggerAnnotations
    //   subtraction) or hardcoded in banned packages (parcelize/serialization/compose).
    // Deliberately absent (fail-closed default rejects them): androidx.compose.*,
    // com.facebook.ultralight.*, com.facebook.litho.annotations.*, kotlinx.serialization.*,
    // kotlinx.parcelize.*. Mixed packages (e.g. com.whatsapp.annotation, which hosts the
    // allopen trigger OpenFinalClass) are never listed here — use KEEPABLE_ANNOTATIONS.
    val KEEPABLE_ANNOTATION_PACKAGES = setOf(
        // Pre-existing allowance: compiler-blessed annotations (OptIn, Suppress, ...).
        "kotlin",
        "androidx.annotation",
        "javax.annotation",
        "org.jetbrains.annotations",
        "com.facebook.infer.annotation",
    )

    // FQN-level allowlist for harmless annotations inside otherwise-mixed packages.
    // Add entries only with per-annotation no-reader evidence.
    val KEEPABLE_ANNOTATIONS = setOf<String>(
        // Lint-only (`@Retention(CLASS)` in android.jar); no compiler plugin reads it.
        "android.annotation.SuppressLint",
        // Lint-only `@IntDef` (`@Retention(SOURCE)`); no compiler plugin reads it.
        "com.instagram.common.util.concurrent.IgRunnablePriority",
    )

    // Whether an annotation may ride along on a kept inline body: allowlisted by
    // package or FQN, and not named as a trigger in this compilation's plugin options
    // (an allopen/noarg/sam-with-receiver `annotation=` value or preset expansion).
    // Unknown packages stay rejected (fail-closed).
    fun isKeepableAnnotation(annotationFqn: String, pluginTriggers: Set<String>): Boolean {
      if (annotationFqn in pluginTriggers) return false
      if (annotationFqn in KEEPABLE_ANNOTATIONS) return true
      return KEEPABLE_ANNOTATION_PACKAGES.any {
        annotationFqn == it || annotationFqn.startsWith("$it.")
      }
    }
  }
}

// A same-module `const val` read is keepable only when the constant survives into the ABI
// with its value. The FIR sanitizer clears the initializer of a const whose value cannot be
// resolved (a kept body reading such a const would inline a zeroed value at callers), so
// mirror the sanitizer's own health predicate here: an error expression anywhere in the
// initializer (following const references, which fold from the referenced value) makes the
// const unfoldable. A healthy const reaches the ABI jar with its ConstantValue, exactly
// like a dependency const, which the library branch already allows. The abi-gen restore
// pass also uses this to pre-fold such reads to literals: stock ConstEvaluationLowering
// misfires on a const-read feeding an interpreted call whose callee abi-gen stubbed to an
// empty body ("Cannot convert IrExpression to ConstantValue"), while the literal form
// compiles cleanly.
fun isFoldableConst(property: FirProperty): Boolean {
  if (!property.origin.fromSource || !property.isConst) return false
  val initializer = property.initializer ?: return false
  return !constInitializerHasErrors(initializer, HashSet())
}

/**
 * Walks a healthy const to its ultimate literal, following const-to-const chains. An initializer
 * that applies Kotlin's built-in operators only to literals and to own consts of the same kind
 * (`16 * 1024 * 1024`, `-1L`, `MAX * 4L`) folds to the literal that the frontend's const evaluator
 * computes for it, the value the full compile gives the const. [isAllowedConst] must accept every
 * const that the walk reads.
 */
fun foldableConstLiteral(
    property: FirProperty,
    isAllowedConst: (FirPropertySymbol) -> Boolean = { true },
): FirLiteralExpression? {
  val seen = HashSet<FirPropertySymbol>()
  var owner = property
  var current: FirElement? = property.initializer
  while (current != null) {
    when (current) {
      is FirLiteralExpression -> return current
      is FirFunctionCall -> {
        seen += owner.symbol
        if (!isBuiltinOperatorTree(current, isAllowedConst, seen)) return null
        val evaluated =
            FirExpressionEvaluator.evaluatePropertyInitializer(owner, owner.moduleData.session)
        return (evaluated as? FirEvaluatorResult.Evaluated)?.result as? FirLiteralExpression
      }
      is FirQualifiedAccessExpression -> {
        val symbol =
            (current.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
                as? FirPropertySymbol ?: return null
        if (!symbol.fir.isConst || !seen.add(symbol) || !isAllowedConst(symbol)) return null
        owner = symbol.fir
        current = symbol.fir.initializer
      }
      else -> return null
    }
  }
  return null
}

private val BUILTIN_OPERAND_CLASSES =
    setOf("Boolean", "Byte", "Char", "Double", "Float", "Int", "Long", "Short", "String").mapTo(
        HashSet(),
    ) {
      ClassId(StandardNames.BUILT_INS_PACKAGE_FQ_NAME, Name.identifier(it))
    }

/**
 * Whether [expression] is a literal, a read of an own source const whose initializer is such a
 * tree, or a call of a member of a built-in primitive or `String` class on such trees. A library
 * const, a const of a Kosabi stub (see [isAllowedConst]), a const already in [seen] (a cycle) and
 * any other call do not qualify.
 */
private fun isBuiltinOperatorTree(
    expression: FirExpression,
    isAllowedConst: (FirPropertySymbol) -> Boolean,
    seen: MutableSet<FirPropertySymbol>,
): Boolean =
    when (expression) {
      is FirLiteralExpression -> true
      is FirFunctionCall -> {
        val callee =
            (expression.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
                as? FirNamedFunctionSymbol
        val receiver = expression.explicitReceiver
        callee?.callableId?.classId in BUILTIN_OPERAND_CLASSES &&
            receiver != null &&
            isBuiltinOperatorTree(receiver, isAllowedConst, seen) &&
            expression.argumentList.arguments.all {
              isBuiltinOperatorTree(it, isAllowedConst, seen)
            }
      }
      is FirQualifiedAccessExpression -> {
        val symbol =
            (expression.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
                as? FirPropertySymbol
        val initializer = symbol?.fir?.initializer
        symbol != null &&
            symbol.fir.isConst &&
            symbol.fir.origin.fromSource &&
            isAllowedConst(symbol) &&
            initializer != null &&
            seen.add(symbol) &&
            try {
              isBuiltinOperatorTree(initializer, isAllowedConst, seen)
            } finally {
              seen.remove(symbol)
            }
      }
      else -> false
    }

private fun constInitializerHasErrors(
    element: FirElement,
    seenConsts: MutableSet<FirPropertySymbol>,
): Boolean =
    when (element) {
      is FirErrorExpression -> true
      is FirNamedArgumentExpression -> constInitializerHasErrors(element.expression, seenConsts)
      is FirWrappedArgumentExpression -> constInitializerHasErrors(element.expression, seenConsts)
      is FirVarargArgumentsExpression ->
          element.arguments.any { constInitializerHasErrors(it, seenConsts) }
      is FirGetClassCall ->
          runCatching {
                val argument = element.argument
                if (argument is FirQualifiedAccessExpression) {
                  argument.resolvedType is ConeErrorType
                } else {
                  element.resolvedType is ConeErrorType
                }
              }
              .getOrDefault(true)
      is FirQualifiedAccessExpression ->
          runCatching {
                if (
                    element.resolvedType is ConeErrorType ||
                        element.calleeReference is FirErrorNamedReference
                ) {
                  return@runCatching true
                }
                val calleeRef = element.calleeReference
                if (calleeRef is FirResolvedNamedReference) {
                  val symbol = calleeRef.resolvedSymbol
                  if (symbol is FirPropertySymbol && symbol.fir.isConst) {
                    if (!seenConsts.add(symbol)) return@runCatching true
                    val refInitializer = symbol.fir.initializer
                    if (
                        refInitializer == null ||
                            constInitializerHasErrors(refInitializer, seenConsts) ||
                            isTodoCall(refInitializer)
                    ) {
                      return@runCatching true
                    }
                    return@runCatching false
                  }
                }
                false
              }
              .getOrDefault(true)
      is FirFunctionCall ->
          runCatching {
                element.resolvedType is ConeErrorType ||
                    element.calleeReference is FirErrorNamedReference
              }
              .getOrDefault(true)
      else -> false
    }

private fun isTodoCall(element: FirElement): Boolean {
  if (element !is FirFunctionCall) return false
  val calleeRef = element.calleeReference
  if (calleeRef is FirResolvedNamedReference) {
    return calleeRef.name.asString() == "TODO"
  }
  return false
}

/**
 * Kotlin 2.5.20 deprecates `isInlineOrValue` with an error in favor of `isValue`, which earlier
 * compilers flag as not covering inline classes; `isInlineOrValue` is right for every supported
 * compiler.
 */
@Suppress("DEPRECATION_ERROR")
private val FirClass.isInlineOrValueCompat: Boolean
  get() = isInlineOrValue

/**
 * Whether [resolvable] resolved to an inapplicable candidate whose context parameters its call does
 * not bind. A Kosabi stub declares none of the supertypes of the class it stands for, so a call on
 * a stub value can resolve to its callee only as an inapplicable candidate (`this.impl()` on a stub
 * `Expression` for `context(c: C) fun Element.impl()`, when the full compile's `Expression` is an
 * `Element`). Resolution then stops before it binds the context arguments, and fir2ir converts the
 * extension receiver into the first context parameter's slot, so code generation fails on the body.
 */
private fun hasUnboundContextArguments(resolvable: FirResolvable): Boolean {
  val reference = resolvable.calleeReference as? FirResolvedErrorReference ?: return false
  val callee = reference.resolvedSymbol.fir as? FirCallableDeclaration ?: return false
  val bound = (resolvable as? FirContextArgumentListOwner)?.contextArguments?.size ?: 0
  return callee.contextParameters.size > bound
}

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
@file:OptIn(SymbolInternals::class, DirectDeclarationsAccess::class)

package com.facebook

import androidx.compose.compiler.plugins.kotlin.inference.ApplierInferencer
import androidx.compose.compiler.plugins.kotlin.inference.Item
import androidx.compose.compiler.plugins.kotlin.inference.LazyScheme
import androidx.compose.compiler.plugins.kotlin.inference.LazySchemeStorage
import androidx.compose.compiler.plugins.kotlin.inference.NodeAdapter
import androidx.compose.compiler.plugins.kotlin.inference.NodeKind
import androidx.compose.compiler.plugins.kotlin.inference.Open
import androidx.compose.compiler.plugins.kotlin.inference.Scheme
import androidx.compose.compiler.plugins.kotlin.inference.Token
import androidx.compose.compiler.plugins.kotlin.inference.TypeAdapter
import org.jetbrains.kotlin.KtFakeSourceElementKind
import org.jetbrains.kotlin.KtPsiSourceElement
import org.jetbrains.kotlin.KtRealSourceElementKind
import org.jetbrains.kotlin.com.intellij.psi.PsiElement
import org.jetbrains.kotlin.descriptors.ClassKind
import org.jetbrains.kotlin.descriptors.DescriptorVisibilities
import org.jetbrains.kotlin.descriptors.EffectiveVisibility
import org.jetbrains.kotlin.descriptors.Modality
import org.jetbrains.kotlin.fir.FirElement
import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.declarations.DirectDeclarationsAccess
import org.jetbrains.kotlin.fir.declarations.FirAnonymousFunction
import org.jetbrains.kotlin.fir.declarations.FirAnonymousInitializer
import org.jetbrains.kotlin.fir.declarations.FirClass
import org.jetbrains.kotlin.fir.declarations.FirConstructor
import org.jetbrains.kotlin.fir.declarations.FirDeclaration
import org.jetbrains.kotlin.fir.declarations.FirDeclarationOrigin
import org.jetbrains.kotlin.fir.declarations.FirFile
import org.jetbrains.kotlin.fir.declarations.FirFunction
import org.jetbrains.kotlin.fir.declarations.FirProperty
import org.jetbrains.kotlin.fir.declarations.FirPropertyAccessor
import org.jetbrains.kotlin.fir.declarations.FirReceiverParameter
import org.jetbrains.kotlin.fir.declarations.FirRegularClass
import org.jetbrains.kotlin.fir.declarations.FirResolvedDeclarationStatus
import org.jetbrains.kotlin.fir.declarations.FirValueParameter
import org.jetbrains.kotlin.fir.declarations.impl.FirDefaultPropertyAccessor
import org.jetbrains.kotlin.fir.declarations.toAnnotationClassIdSafe
import org.jetbrains.kotlin.fir.declarations.utils.isFun
import org.jetbrains.kotlin.fir.declarations.utils.sourceElement
import org.jetbrains.kotlin.fir.delegatedWrapperData
import org.jetbrains.kotlin.fir.expressions.FirAnnotation
import org.jetbrains.kotlin.fir.expressions.FirAnonymousFunctionExpression
import org.jetbrains.kotlin.fir.expressions.FirAnonymousObjectExpression
import org.jetbrains.kotlin.fir.expressions.FirBlock
import org.jetbrains.kotlin.fir.expressions.FirCallableReferenceAccess
import org.jetbrains.kotlin.fir.expressions.FirCheckNotNullCall
import org.jetbrains.kotlin.fir.expressions.FirCheckedSafeCallSubject
import org.jetbrains.kotlin.fir.expressions.FirElvisExpression
import org.jetbrains.kotlin.fir.expressions.FirExpression
import org.jetbrains.kotlin.fir.expressions.FirFunctionCall
import org.jetbrains.kotlin.fir.expressions.FirImplicitInvokeCall
import org.jetbrains.kotlin.fir.expressions.FirLiteralExpression
import org.jetbrains.kotlin.fir.expressions.FirOperation
import org.jetbrains.kotlin.fir.expressions.FirPropertyAccessExpression
import org.jetbrains.kotlin.fir.expressions.FirQualifiedAccessExpression
import org.jetbrains.kotlin.fir.expressions.FirResolvedQualifier
import org.jetbrains.kotlin.fir.expressions.FirReturnExpression
import org.jetbrains.kotlin.fir.expressions.FirSafeCallExpression
import org.jetbrains.kotlin.fir.expressions.FirSmartCastExpression
import org.jetbrains.kotlin.fir.expressions.FirSuperReceiverExpression
import org.jetbrains.kotlin.fir.expressions.FirThisReceiverExpression
import org.jetbrains.kotlin.fir.expressions.FirTypeOperatorCall
import org.jetbrains.kotlin.fir.expressions.FirVarargArgumentsExpression
import org.jetbrains.kotlin.fir.expressions.FirVariableAssignment
import org.jetbrains.kotlin.fir.expressions.FirWhenExpression
import org.jetbrains.kotlin.fir.expressions.FirWrappedArgumentExpression
import org.jetbrains.kotlin.fir.expressions.resolvedArgumentMapping
import org.jetbrains.kotlin.fir.java.VirtualFileBasedSourceElement
import org.jetbrains.kotlin.fir.moduleData
import org.jetbrains.kotlin.fir.references.FirNamedReference
import org.jetbrains.kotlin.fir.references.FirResolvedErrorReference
import org.jetbrains.kotlin.fir.references.FirResolvedNamedReference
import org.jetbrains.kotlin.fir.resolve.ScopeSession
import org.jetbrains.kotlin.fir.resolve.fullyExpandedType
import org.jetbrains.kotlin.fir.resolve.providers.firProvider
import org.jetbrains.kotlin.fir.resolve.providers.symbolProvider
import org.jetbrains.kotlin.fir.resolve.toRegularClassSymbol
import org.jetbrains.kotlin.fir.scopes.ProcessorAction
import org.jetbrains.kotlin.fir.scopes.ScopeFunctionRequiresPrewarm
import org.jetbrains.kotlin.fir.scopes.processOverriddenFunctions
import org.jetbrains.kotlin.fir.scopes.unsubstitutedScope
import org.jetbrains.kotlin.fir.symbols.FirBasedSymbol
import org.jetbrains.kotlin.fir.symbols.SymbolInternals
import org.jetbrains.kotlin.fir.symbols.impl.FirCallableSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirConstructorSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirFunctionSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirNamedFunctionSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirPropertyAccessorSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirPropertySymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirRegularClassSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirTypeAliasSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirValueParameterSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirVariableSymbol
import org.jetbrains.kotlin.fir.types.ConeClassLikeType
import org.jetbrains.kotlin.fir.types.ConeDefinitelyNotNullType
import org.jetbrains.kotlin.fir.types.ConeErrorType
import org.jetbrains.kotlin.fir.types.ConeKotlinType
import org.jetbrains.kotlin.fir.types.ConeKotlinTypeProjection
import org.jetbrains.kotlin.fir.types.ConeTypeParameterType
import org.jetbrains.kotlin.fir.types.ConeTypeProjection
import org.jetbrains.kotlin.fir.types.FirFunctionTypeRef
import org.jetbrains.kotlin.fir.types.FirResolvedTypeRef
import org.jetbrains.kotlin.fir.types.FirTypeProjectionWithVariance
import org.jetbrains.kotlin.fir.types.FirTypeRef
import org.jetbrains.kotlin.fir.types.FirUserTypeRef
import org.jetbrains.kotlin.fir.types.abbreviatedType
import org.jetbrains.kotlin.fir.types.classId
import org.jetbrains.kotlin.fir.types.coneType
import org.jetbrains.kotlin.fir.types.coneTypeOrNull
import org.jetbrains.kotlin.fir.types.contains
import org.jetbrains.kotlin.fir.types.customAnnotations
import org.jetbrains.kotlin.fir.types.isAny
import org.jetbrains.kotlin.fir.types.isMarkedNullable
import org.jetbrains.kotlin.fir.types.isNullableAny
import org.jetbrains.kotlin.fir.types.isSubtypeOf
import org.jetbrains.kotlin.fir.types.isUnit
import org.jetbrains.kotlin.fir.types.lowerBoundIfFlexible
import org.jetbrains.kotlin.fir.types.resolvedType
import org.jetbrains.kotlin.fir.unwrapFakeOverrides
import org.jetbrains.kotlin.fir.visitors.FirVisitorVoid
import org.jetbrains.kotlin.load.kotlin.JvmPackagePartSource
import org.jetbrains.kotlin.load.kotlin.KotlinJvmBinarySourceElement
import org.jetbrains.kotlin.name.CallableId
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name
import org.jetbrains.kotlin.util.OperatorNameConventions

/**
 * A composable's shape. Where code off the reduced classpath leaves its applier undecided,
 * source-only ABI generation writes the annotation the shape almost always has: [UNIT] composables
 * (no composable-lambda parameter, returning Unit) emit UI, [VALUE] composables return a value and
 * emit nothing, and [SCHEME] declarations have no safe default. An [UNKNOWN] declaration calls one
 * of its parameters whose type does not resolve here, which can be a composable lambda: it has no
 * shape to take a default from. A parameter of such a type that it only reads, as a model class,
 * leaves its shape as it is.
 */
enum class ApplierShape {
  UNIT,
  VALUE,
  SCHEME,
  UNKNOWN,
}

/** The applier a [ApplierShape.UNIT] composable defaults to. */
const val DEFAULT_UI_APPLIER: String = "androidx.compose.ui.UiComposable"

/** An applier annotation the Compose backend writes on a declaration. */
sealed class ComposableTargetAnnotation {
  data class Target(val applier: String) : ComposableTargetAnnotation()

  data class OpenTarget(val index: Int) : ComposableTargetAnnotation()

  /**
   * `@ComposableInferredTarget([scheme])`, with `@ComposableInferredTargetConstraints([positional],
   * [indexed])` beside it when either is not empty.
   */
  data class InferredTarget(
      val scheme: String,
      val positional: String = "",
      val indexed: String = "",
  ) : ComposableTargetAnnotation() {
    val hasConstraints: Boolean
      get() = positional.isNotEmpty() || indexed.isNotEmpty()
  }

  /**
   * A target constrained to [appliers], one `@ComposableTarget` each, after a
   * `@ComposableOpenTarget([index])` when [index] is not negative.
   */
  data class ConstrainedTarget(val index: Int, val appliers: List<String>) :
      ComposableTargetAnnotation()
}

/** An applier annotation as a declaration or type carries it, in the order they are written. */
sealed class ApplierAnnotationRead {
  /** `@ComposableTarget([applier])`. */
  data class Target(val applier: String?) : ApplierAnnotationRead()

  /** `@ComposableOpenTarget([index])`. */
  data class OpenTarget(val index: Int?) : ApplierAnnotationRead()

  /** An annotation class marked `@ComposableTargetMarker`, by its FQ name. */
  data class Marked(val marker: String?) : ApplierAnnotationRead()
}

/**
 * Reproduces the `@ComposableTarget` / `@ComposableInferredTarget` / `@ComposableOpenTarget`
 * annotations that the Compose backend (`ComposableTargetAnnotationsTransformer`) infers for the
 * module's composable declarations.
 *
 * The Compose backend infers them from function bodies, which the source-only ABI never lowers, so
 * the stub previously carried none and consumers lost the applier their own Compose checker and
 * applier inference need. This runs the Compose compiler's applier inference ([ApplierInferencer])
 * over the resolved FIR with the node model of the Compose backend transformer:
 * - the same declarations are inferred (composable, or taking a composable lambda; no explicit
 *   target, no `Any`-typed or type-parameter-typed parameter);
 * - calls are attributed to the nearest such declaration, so the body of a non-composable (inline)
 *   lambda counts towards its enclosing composable, as in the lowered IR;
 * - a call to a non-generic declaration of this module with a body shares that declaration's
 *   inferred scheme; any other callee contributes the scheme its annotations declare;
 * - the result is serialized exactly as the backend does: a scheme over composable-lambda
 *   parameters as `@ComposableInferredTarget`, otherwise the target as `@ComposableTarget` or
 *   `@ComposableOpenTarget`.
 *
 * The reduced source-only classpath can hide what a call contributes. A call that does not resolve
 * (or resolves to a stubsgen stand-in) can only add a constraint on the applier of the code it sits
 * in: it is skipped, so the result can lose a binding but never gain a wrong one, which is only
 * safe for a plain target. Wherever the effect of such a call or of an unresolved type on a
 * scheme's parameter links is unknown, the declaration is marked incomplete and only a bound target
 * token is emitted for it; a declaration with an unresolved type in its own signature gets nothing.
 * [notComputed] lists the declarations left without the annotation they may need, each with the
 * unresolved references that block it and the import each reference resolves through, so the
 * applicability rule, the codemod and the driver can act before the compare.
 */
class ComposableTargetInference(
    private val session: FirSession,
    private val stubSourcePaths: Set<String> = emptySet(),
    /**
     * Whether a call to an in-module generic function the backend infers but has not annotated yet,
     * whose scheme then comes from the call's argument types, links the lambdas passed to it with
     * the caller. The backend has annotated such a callee by then exactly when this compile has
     * written its scheme (visiting in the backend's order), unless code that does not resolve here
     * shapes that scheme: for those callees, [uncertainCallees], [ComposeAbiEmulationStage] keeps
     * only what holds both with and without the link. A function the backend does not infer is
     * never annotated, and the backend always links through its call.
     */
    private val linkThroughCallTypes: Boolean = true,
    /** The in-module declarations whose scheme depends on code that does not resolve here. */
    private val uncertainCallees: Set<FirBasedSymbol<*>> = emptySet(),
    /**
     * Lambdas that do not capture the caller's applier in this run. The backend lets a lambda whose
     * applier is still unbound when the enclosing call is inferred capture the caller's applier
     * (`ApplierInferencer.visitCall`). Code that does not resolve here can bind the lambda earlier
     * in the library compile, so for the lambdas [captureUncertainLambdas] returns the capture may
     * not happen there: code in the lambda's own region, or code hiding a binding of the callee's
     * parameter, may bind it first. Lambdas the backend hoists into singletons are read after their
     * call site either way, so only a callee with a parameter flowing into an unknown call lists
     * them here.
     */
    private val nonCapturing: Set<FirAnonymousFunction> = emptySet(),
    /**
     * Visibility the caller sees beyond this classpath, for predicting what the stub compile
     * computes from a fuller one. All three default to null, which keeps today's behavior: only
     * code that fails to resolve here counts as hidden.
     *
     * - [isHiddenClass]: classes absent from the reduced classpath, consulted in [isStandInClass]
     *   (types, and members of hidden classes through [isStandIn]).
     * - [isHiddenCallable]: callables absent from the reduced classpath, consulted in [isStandIn]
     *   with the symbol exactly as resolved (fake and substitution overrides reach it unwrapped).
     * - [isUnresolvableAccess]: calls and reads that resolve here but cannot on the reduced
     *   classpath (hidden-typed receiver or arguments), consulted before the known-call path and
     *   routed through the existing unknown handling.
     */
    private val isHiddenClass: ((ClassId) -> Boolean)? = null,
    private val isHiddenCallable: ((FirCallableSymbol<*>) -> Boolean)? = null,
    private val isUnresolvableAccess: ((FirQualifiedAccessExpression) -> Boolean)? = null,
    /**
     * Whether PSI-keyed results are computed. Abi-gen needs them (the IR stage keys annotations by
     * PSI); library compiles have no PSI (LightTree), so the rule runs symbol-keyed: the PSI-keyed
     * map stays empty and the no-source-element record never fires.
     */
    private val requirePsiKeys: Boolean = true,
    /**
     * Declarations of the module inferred as if they declared no applier: their applier
     * annotations, and those on the types of their composable-lambda positions, are ignored. The
     * applicability rule recomputes declared appliers with it, to tell a stale declaration.
     */
    private val ignoreDeclaredAppliersOf: Set<FirBasedSymbol<*>> = emptySet(),
    /** Where this run records what it reads besides the module's own sources, if anywhere. */
    private val reads: ApplierInferenceReads? = null,
) {
  /** The position types of [ignoreDeclaredAppliersOf], whose applier annotations are ignored. */
  private val ignoredTypes: Set<ConeKotlinType> =
      java.util.Collections.newSetFromMap(java.util.IdentityHashMap<ConeKotlinType, Boolean>())
          .also { types ->
            for (symbol in ignoreDeclaredAppliersOf) {
              val callable = symbol as? FirCallableSymbol<*> ?: continue
              for ((_, type) in targetParameters(callable)) types += type
              types += callable.resolvedReturnType
            }
          }

  /** Keyed by the declaration's PSI, which survives the FIR copies later stages make. */
  val annotations: MutableMap<PsiElement, ComposableTargetAnnotation> = LinkedHashMap()

  /** Display name of the declaration each emitted annotation belongs to, by annotation key. */
  val annotationOwners: MutableMap<PsiElement, String> = LinkedHashMap()

  /** Declarations whose applier scheme could not be fully computed on this classpath. */
  val notComputed: MutableList<UncomputedApplier> = mutableListOf()

  /**
   * Every declaration an applier annotation was computed for, by symbol. Populated in both modes:
   * without PSI keys this is the result the rule predicts with.
   */
  internal val symbolDecisions: MutableMap<FirFunctionSymbol<*>, ComposableTargetAnnotation> =
      LinkedHashMap()

  /** Declarations whose region holds code not on the classpath, decided or not. */
  internal val reachesHiddenCode: MutableMap<FirFunctionSymbol<*>, FirFunction> = LinkedHashMap()

  private val fileOf = HashMap<FirBasedSymbol<*>, FirFile>()
  private val ownerMap = HashMap<Any, FirFunction>()
  private val parameterOwners = HashMap<FirBasedSymbol<*>, Pair<FirFunction, Int>>()
  private val variableDeclarations = HashMap<FirBasedSymbol<*>, VariableNode>()
  private val safeCallSubjects = HashMap<FirCheckedSafeCallSubject, VariableNode>()
  private val inferredSchemes = HashMap<FirBasedSymbol<*>, Scheme>()
  private val current = HashMap<InferenceFunction, Scheme>()
  private val lazySchemes = HashMap<Node, LazyScheme>()

  /** Owners with a region whose contribution to the scheme's parameter links is unknown. */
  private val incomplete = HashSet<FirFunction>()

  /** Owners with a call or read that does not resolve on this classpath. */
  private val unknownCalls = HashSet<FirFunction>()

  /**
   * Callees with a composable-lambda parameter flowing into an unknown call: hidden code there may
   * bind the parameter before an argument is inferred in the library compile.
   */
  private val calleesWithParamIntoUnknown = HashSet<FirFunction>()

  /** Unresolved references recorded at the site, keyed by the owner attributed there. */
  private val unknownRefs = HashMap<FirFunction, MutableSet<UnresolvedApplierReference>>()

  /** [unknownRefs] propagated to enclosing owners and shared in-module callees. */
  private val propagatedRefs = HashMap<FirFunction, Set<UnresolvedApplierReference>>()

  /** Simple name -> imported FQN per file, alias-aware; star imports cannot resolve a name. */
  private val fileImports = HashMap<FirFile, Map<String, String>>()

  /** Owners with an unresolved type in their own signature. */
  private val tainted = HashSet<FirFunction>()

  /**
   * Owners whose region (nested lambdas and shared in-module callees included) holds code that does
   * not resolve here. Such code may bind an applier the inferred scheme leaves open, so only the
   * scheme's fully bound parts can be trusted.
   */
  private val uncertain = HashSet<FirFunction>()

  /** Owner -> in-module declarations whose inferred scheme its calls share. */
  private val sharedCallees = HashMap<FirFunction, MutableSet<FirFunction>>()
  private val trackedFunctions = LinkedHashSet<FirFunction>()

  /** Composable lambdas passed as arguments, with the in-module declaration they are passed to. */
  private val lambdaArguments = ArrayList<Pair<FirAnonymousFunction, FirFunction?>>()

  /** Argument lambdas visited after their call, as the backend reads its singletons. */
  private val deferredLambdas = HashSet<FirAnonymousFunction>()
  private val declarations = LinkedHashMap<FirBasedSymbol<*>, FirFunction>()
  private val enclosingOwner = HashMap<FirFunction, FirFunction>()

  private val enclosingReceiverTypes = ArrayDeque<ConeKotlinType>()
  private var currentOwner: FirFunction? = null

  /**
   * Depth of the non-composable lambdas being visited: their calls cannot be composable, so code
   * that does not resolve there cannot set an applier and is not reported.
   */
  private var nonComposableDepth = 0

  /**
   * Depth of the calls being visited that take part in inference, as the backend's `visitCall`
   * takes any call with composable-lambda arguments: inside a non-composable lambda (`LazyColumn {
   * items(x) { ... } }`) such a call still links the applier of the composable around it, so the
   * references that decide it are reported.
   */
  private var inferenceCallDepth = 0

  private val infer = ApplierInferencer(
      typeAdapter =
          object : TypeAdapter<InferenceFunction> {
            override fun declaredSchemaOf(type: InferenceFunction): Scheme = type.toDeclaredScheme()

            override fun currentInferredSchemeOf(type: InferenceFunction): Scheme? =
                if (type.schemeIsUpdatable) current[type] ?: declaredSchemaOf(type) else null

            override fun updatedInferredScheme(type: InferenceFunction, scheme: Scheme) {
              type.updateScheme(scheme)
              current[type] = scheme
            }
          },
      nodeAdapter =
          object : NodeAdapter<InferenceFunction, Node> {
            override fun containerOf(node: Node): Node =
                ownerMap[node.element]?.let { FunctionDeclarationNode(it) }
                    ?: (node as? ResolvedParameterNode)?.referenceContainer
                    ?: node

            override fun kindOf(node: Node): NodeKind = node.kind

            override fun schemeParameterIndexOf(node: Node, container: Node): Int =
                node.parameterIndex(container)

            override fun typeOf(node: Node): InferenceFunction? = node.function

            override fun referencedContainerOf(node: Node): Node? = node.referenceContainer
          },
      lazySchemeStorage =
          object : LazySchemeStorage<Node> {
            override fun getLazyScheme(node: Node): LazyScheme? = lazySchemes[node]

            override fun storeLazyScheme(node: Node, value: LazyScheme) {
              lazySchemes[node] = value
            }
          },
      errorReporter = silentErrorReporter(),
  )

  /**
   * The positions of [symbol]'s applier scheme, as the backend counts them: the context parameters,
   * the extension receiver, then the value parameters, in declaration order, each whose type is or
   * holds a composable lambda.
   */
  fun composableLambdaPositions(symbol: FirCallableSymbol<*>): List<FirBasedSymbol<*>> =
      targetParameters(symbol).filter { isOrHasComposableLambda(it.second) }.map { it.first }

  fun analyze(files: List<FirFile>) {
    // The backend reads files in name-sorted order, so a callee sorts before its
    // caller exactly when its file name does: visit in the same order so calls see
    // the same inferred-or-pristine callee schemes the backend saw.
    val sourceFiles =
        files.filter { it.sourceFile?.path !in stubSourcePaths }.sortedBy { it.sourceFile?.name }
    for (file in sourceFiles) file.accept(FileIndexer(file))
    for (file in sourceFiles) file.accept(InferenceVisitor())
    propagateIncompleteness()
    propagateReferences()
    // A declaration annotated through its callers before the backend reached it is not tracked,
    // but keeps the annotation.
    val decided = LinkedHashSet(trackedFunctions)
    for ((symbol, function) in declarations) if (symbol in inferredSchemes) decided += function
    for (function in decided) decide(function)
    for (function in decided) {
      if (function is FirAnonymousFunction || function.symbol.isLocalCallable()) continue
      if (
          function in unknownCalls ||
              function in incomplete ||
              function in tainted ||
              function in uncertain
      ) {
        reachesHiddenCode[function.symbol] = function
      }
    }
  }

  /**
   * The annotation source-only ABI generation defaults [function] to: the UI applier for a
   * [ApplierShape.UNIT] composable, a scheme with the UI applier at every position for a
   * [ApplierShape.SCHEME] declaration, none (null) for a [ApplierShape.VALUE] composable. A
   * [ApplierShape.SCHEME] declaration without a composable-lambda parameter takes the UI applier as
   * its target, as the backend writes no scheme without a parameter position
   * (`InferenceFunctionDeclaration.updateScheme`): its result is not written.
   *
   * A constructor has no applier of its own: the backend leaves its scheme's target `_`, as no call
   * it makes takes part in inference. A constructor whose every position declares its applier gets
   * no default, as the backend writes no scheme for it: inference cannot change it. A position the
   * declaration's code never reads, its extension receiver included, keeps `_`: nothing binds it. A
   * constructor whose code reads none of its positions gets no default either: the backend writes
   * no scheme whose every position is `_` on a constructor.
   */
  fun defaultAnnotation(function: FirFunction): ComposableTargetAnnotation? =
      when (shapeOf(function)) {
        ApplierShape.UNIT -> ComposableTargetAnnotation.Target(DEFAULT_UI_APPLIER)
        ApplierShape.VALUE,
        ApplierShape.UNKNOWN -> null
        ApplierShape.SCHEME -> {
          val constructor = function is FirConstructor
          val ui = Token(DEFAULT_UI_APPLIER)
          val symbol = function.symbol
          val returnType = expand(symbol.resolvedReturnType)
          val result = if (isOrHasComposableLambda(returnType)) typeScheme(returnType, ui) else null
          val positions = targetParameters(symbol).filter { isOrHasComposableLambda(it.second) }
          val positionTypes = positions.map { it.second }
          val read =
              if (function is FirConstructor) constructorReads(function)
              else readParameters(function)
          val parameters = positions.map { (parameter, type) ->
            parameterScheme(type, if (read != null && parameter !in read) Open(-1) else ui)
          }
          val target = if (constructor) Open(-1) else ui
          when {
            // The backend serializes a scheme only on a declaration with a composable-lambda
            // position; on any other it writes the target alone, and nothing for `_`.
            parameters.isEmpty() ->
                (target as? Token)?.let { ComposableTargetAnnotation.Target(it.value) }
            constructor &&
                (positionTypes + listOfNotNull(returnType.takeIf { result != null })).all {
                  declaresApplier(it)
                } -> null
            constructor && result == null && read != null && positions.none { it.first in read } ->
                null
            else -> Scheme(target, parameters, result).inferredTargetCompat()
          }
        }
      }

  /**
   * The parameters [function]'s code reads: its body and its parameters' default values, the
   * extension receiver through `this`, written or implicit. Null when code elsewhere can read them
   * too: a bodyless member's, through the bodies that implement it. A constructor's are
   * [constructorReads].
   */
  private fun readParameters(function: FirFunction): Set<FirBasedSymbol<*>>? {
    if (function is FirConstructor || function.body == null) return null
    val read = HashSet<FirBasedSymbol<*>>()
    val visitor = parameterReadsVisitor(read)
    function.body?.accept(visitor)
    function.valueParameters.forEach { it.defaultValue?.accept(visitor) }
    return read
  }

  /**
   * The parameters [constructor]'s code reads: its delegated constructor call, its body, its
   * parameters' default values and, for the primary constructor, the class's property initializers
   * and initializer blocks, which the backend compiles into it. The property that a `val` or `var`
   * parameter declares only stores the parameter, which binds nothing. Null when the frontend
   * emptied an initializer block, or a property initializer, of the class before inference ran
   * (`NonAbiBodySkipping`): the code it removed may read any of them.
   */
  private fun constructorReads(constructor: FirConstructor): Set<FirBasedSymbol<*>>? {
    val read = HashSet<FirBasedSymbol<*>>()
    val visitor = parameterReadsVisitor(read)
    constructor.delegatedConstructor?.accept(visitor)
    constructor.body?.accept(visitor)
    constructor.valueParameters.forEach { it.defaultValue?.accept(visitor) }
    if (constructor.isPrimary) {
      val klass = constructor.symbol.resolvedReturnType.toRegularClassSymbol(session)?.fir
      for (declaration in klass?.declarations.orEmpty()) {
        when (declaration) {
          is FirProperty ->
              if (declaration.source?.kind != KtFakeSourceElementKind.PropertyFromParameter) {
                val initializer = declaration.initializer
                // Source gives a property initializer as an expression: a block is the frontend's.
                if (initializer is FirBlock) return null
                initializer?.accept(visitor)
                declaration.delegate?.accept(visitor)
              }
          is FirAnonymousInitializer -> {
            val body = declaration.body
            // An initializer block from source has its source; the emptied one has none.
            if (body != null && body.source == null) return null
            body?.accept(visitor)
          }
          else -> {}
        }
      }
    }
    return read
  }

  /** Adds to [read] each parameter, or `this` receiver, that the code it visits reads. */
  private fun parameterReadsVisitor(read: MutableSet<FirBasedSymbol<*>>): FirVisitorVoid =
      object : FirVisitorVoid() {
        override fun visitElement(element: FirElement) {
          when (element) {
            is FirPropertyAccessExpression ->
                (element.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol?.let {
                  read += it
                }
            is FirThisReceiverExpression -> element.calleeReference.boundSymbol?.let { read += it }
            else -> {}
          }
          element.acceptChildren(this)
        }
      }

  /** Whether a composable-lambda position of [type] declares its applier, on its type or SAM. */
  private fun declaresApplier(type: ConeKotlinType): Boolean {
    if (type in ignoredTypes) return false
    val samAnnotations = samOwnerOf(type)?.let { annotationsOf(it) }.orEmpty()
    return annotationTarget(expand(type).customAnnotations + samAnnotations) !== UNSPECIFIED
  }

  /**
   * Whether the backend can annotate [callee] while it compiles this module: a declaration of the
   * module it infers ([isInferredByBackend]). It never annotates any other.
   */
  private fun isAnnotatedByBackend(callee: FirCallableSymbol<*>): Boolean =
      sourceFunctionOf(callee)?.let { isInferredByBackend(it) } == true

  /**
   * Whether this run takes the backend to have annotated [callee], which this compile has not, by
   * the time it reaches a call to it ([linkThroughCallTypes]).
   */
  private fun takenAsAnnotated(callee: FirCallableSymbol<*>): Boolean =
      !linkThroughCallTypes &&
          isAnnotatedByBackend(callee) &&
          sourceFunctionOf(callee)?.symbol?.let { it in uncertainCallees } == true

  /** The declarations whose inference depends on code that does not resolve here. */
  fun uncertainDeclarations(): Set<FirBasedSymbol<*>> =
      (unknownCalls.asSequence() + incomplete + tainted + uncertain).mapTo(
          HashSet<FirBasedSymbol<*>>(),
      ) {
        it.symbol
      }

  /** Whether a parameter of [type] may take a composable lambda: as an argument of unknown type. */
  fun mayHoldComposableLambdaType(type: ConeKotlinType): Boolean = mayHoldComposableLambda(type)

  /** Whether [type] is or holds a composable lambda, as the backend's inference reads types. */
  fun isComposableRelevantType(type: ConeKotlinType): Boolean = isOrHasComposableLambda(type)

  /**
   * Whether the backend decides from the parameter's type, not from [argument]'s own, whether it
   * infers through [argument]: a safe call, an elvis, a block, a `when` with a subject, or `null`.
   */
  fun isTypedByParameter(argument: FirExpression): Boolean =
      isBlockLike(argument) || isNullLiteral(argument)

  /**
   * Whether [scheme] (as the backend serializes it) is kept by source-only ABI generation where
   * code off the classpath leaves its declaration uncertain but complete: nothing elsewhere can
   * bind it. Null when it does not parse.
   */
  fun isFixedScheme(scheme: String): Boolean? =
      parseScheme(scheme)?.let { !it.mayBeBoundElsewhere() }

  /**
   * The shape that decides the applier source-only ABI generation defaults [function] to when code
   * not on the classpath leaves it undecided ([ApplierShape]).
   */
  fun shapeOf(function: FirFunction): ApplierShape {
    val symbol = function.symbol
    if (callsUnresolvedParameter(function)) return ApplierShape.UNKNOWN
    if (
        targetParameters(symbol).any { (_, type) -> isOrHasComposableLambda(type) } ||
            isOrHasComposableLambda(symbol.resolvedReturnType)
    ) {
      return ApplierShape.SCHEME
    }
    return if (expand(symbol.resolvedReturnType).isUnit) ApplierShape.UNIT else ApplierShape.VALUE
  }

  /**
   * Whether the Compose backend infers [function]'s applier: a composable, or a declaration taking
   * a composable lambda, without an explicit applier annotation or parameters too wide to infer.
   */
  fun isInferredByBackend(function: FirFunction): Boolean {
    val symbol = function.symbol
    // The backend infers only declarations with source, not a data class's generated `copy`.
    if (
        function.origin is FirDeclarationOrigin.Synthetic ||
            function.source?.kind is KtFakeSourceElementKind.DataClassGeneratedMembers
    ) {
      return false
    }
    return !hasSchemeSpecified(symbol) &&
        (isComposableFunction(function) || hasComposableParameter(symbol)) &&
        !hasOverlyWideParameters(symbol) &&
        !hasOpenTypeParameters(symbol)
  }

  /**
   * The applier the backend infers for [function] when interface delegation (`by`) generated it.
   * Its body forwards every parameter to the member it wraps, so it takes that member's declared
   * scheme, one applier variable shared by every position the member leaves unwritten. A member
   * that writes its own scheme passes it on through the copied annotations instead.
   *
   * The forwarding call goes to the delegate's own member: where the class of the delegate's type
   * overrides the wrapped member, as an object that implements the interface does, the call takes
   * that override's scheme, and a target with no parameter position is written too.
   */
  fun delegatedMemberAnnotation(function: FirFunction): ComposableTargetAnnotation? {
    if (function.origin != FirDeclarationOrigin.Delegated) return null
    val wrappedFunction = function.delegatedWrapperData?.wrapped as? FirFunction ?: return null
    val wrapped = wrappedFunction.symbol
    val symbol = function.symbol
    if (hasSchemeSpecified(symbol) || hasSchemeSpecified(wrapped)) return null
    if (!isComposableFunction(function) && !hasComposableParameter(symbol)) return null
    if (hasOverlyWideParameters(symbol) || hasOpenTypeParameters(symbol)) return null
    val override = delegateOverride(function, wrapped)
    if (override != null) {
      val scheme = DeclarationFunction(override).toDeclaredScheme(Open(0))
      if (scheme.parameters.isNotEmpty()) return scheme.inferredTargetCompat()
      return when (val target = scheme.target) {
        is Token -> ComposableTargetAnnotation.Target(target.value)
        // The member's own target is a variable only the call binds, so the backend numbers it
        // nowhere: it writes the appliers the override constrains it to, and nothing for an
        // unconstrained one.
        is Open ->
            (openTargetAnnotationCompat(target) as? ComposableTargetAnnotation.ConstrainedTarget)
                ?.copy(index = -1)
      }
    }
    val scheme = declarationScheme(wrapped, Open(0))
    if (scheme.parameters.isEmpty()) return null
    return scheme.inferredTargetCompat()
  }

  /**
   * The member that overrides [wrapped] in the class of the delegate's type, which the forwarding
   * call of the delegated [function] calls; null where that class does not override it.
   * `FirImplementationByDelegationWithDifferentGenericSignatureChecker` reads the delegate's
   * members from the same scope.
   */
  @OptIn(ScopeFunctionRequiresPrewarm::class)
  private fun delegateOverride(
      function: FirFunction,
      wrapped: FirFunctionSymbol<*>,
  ): FirNamedFunctionSymbol? {
    val member = wrapped as? FirNamedFunctionSymbol ?: return null
    // The delegate's own type is its initializer's: the field takes the supertype it implements.
    val delegate =
        function.delegatedWrapperData?.delegateFieldSymbol?.resolvedInitializer ?: return null
    recordExpressionSources(delegate)
    // [expand] reads the aliases the type is written with.
    val owner = expand(delegate.resolvedType).toRegularClassSymbol(session) ?: return null
    recordHierarchy(owner)
    val scope =
        owner.unsubstitutedScope(
            session,
            ScopeSession(),
            withForcedTypeCalculator = false,
            memberRequiredPhase = null,
        )
    val original = member.unwrapFakeOverrides()
    var found: FirNamedFunctionSymbol? = null
    scope.processFunctionsByName(member.name) { candidate ->
      val declaration = candidate.unwrapFakeOverrides()
      if (found != null || declaration == original) return@processFunctionsByName
      scope.processOverriddenFunctions(candidate) { overridden ->
        if (overridden.unwrapFakeOverrides() == original) {
          found = declaration
          ProcessorAction.STOP
        } else {
          ProcessorAction.NEXT
        }
      }
    }
    return found
  }

  /**
   * The applier the backend infers for the `ComposeDefaultImpls` wrapper of the abstract composable
   * [function] (`ComposableDefaultParamLowering`). The wrapper's body calls [function], which the
   * backend never infers without a body, so the wrapper takes its declared scheme, one applier
   * variable shared by every position it leaves unwritten, with the context parameters and the
   * receiver after the value parameters, as the wrapper takes them (`valueArgs + receivers` in the
   * lowering's `makeDefaultParameterWrapper`). A variable in one position only is no more than the
   * wrapper declares itself, and the backend writes nothing then. A function that writes its own
   * scheme passes it on through the copied annotations instead.
   */
  fun defaultWrapperAnnotation(function: FirFunction): ComposableTargetAnnotation? {
    val symbol = function.symbol
    if (hasSchemeSpecified(symbol) || !isComposableFunction(function)) return null
    if (function.body != null) return null
    if (hasOverlyWideParameters(symbol) || hasOpenTypeParameters(symbol)) return null
    val scheme = declarationScheme(symbol, Open(0))
    if (scheme.parameters.isEmpty() || scheme.unwrittenPositions() < 2) return null
    val receivers =
        targetParameters(symbol).take(valueParameterOffset(symbol)).count { (_, type) ->
          isOrHasComposableLambda(type)
        }
    val parameters = scheme.parameters.drop(receivers) + scheme.parameters.take(receivers)
    return Scheme(scheme.target, parameters, scheme.result).inferredTargetCompat()
  }

  /**
   * The applier the backend infers for the `ComposeDefaultImpls` wrapper of the open composable
   * [function], to which source-only ABI generation writes [annotation]. The backend infers the
   * wrapper after it moves the receivers after the value parameters, and the wrapper's body passes
   * each parameter to [function], so the wrapper takes [function]'s applier with its scheme in the
   * wrapper's parameter order.
   */
  fun openDefaultWrapperAnnotation(
      function: FirFunction,
      annotation: ComposableTargetAnnotation,
  ): ComposableTargetAnnotation? {
    if (annotation !is ComposableTargetAnnotation.InferredTarget) return annotation
    val symbol = function.symbol
    val receivers =
        targetParameters(symbol).take(valueParameterOffset(symbol)).count { (_, type) ->
          isOrHasComposableLambda(type)
        }
    val scheme =
        inferredSchemeCompat(annotation.scheme, annotation.positional, annotation.indexed) {
          parseScheme(it)
        } ?: return null
    val parameters = scheme.parameters.drop(receivers) + scheme.parameters.take(receivers)
    return Scheme(scheme.target, parameters, scheme.result).inferredTargetCompat()
  }

  /**
   * The ABI-visible [reachesHiddenCode] declarations whose shape takes a default, with their PSI
   * keys.
   */
  internal fun shapeDefaults():
      Map<FirFunctionSymbol<*>, Pair<PsiElement?, ComposableTargetAnnotation>> =
      reachesHiddenCode
          .filterValues { isAbiVisible(it) && !hasSchemeSpecified(it.symbol) }
          .mapNotNull { (symbol, function) ->
            defaultAnnotation(function)?.let { symbol to (function.psiKey() to it) }
          }
          .toMap()

  /**
   * The ABI-visible declarations among [symbols] whose shape takes a default, with their PSI keys.
   */
  internal fun shapeDefaultsOf(
      symbols: Collection<FirFunctionSymbol<*>>,
  ): Map<FirFunctionSymbol<*>, Pair<PsiElement?, ComposableTargetAnnotation>> =
      symbols
          .mapNotNull { symbol ->
            declarations[symbol]
                ?.takeIf { isAbiVisible(it) && !hasSchemeSpecified(it.symbol) }
                ?.let { function ->
                  defaultAnnotation(function)?.let { symbol to (function.psiKey() to it) }
                }
          }
          .toMap()

  private fun isAbiVisible(function: FirFunction): Boolean =
      when ((function.status as? FirResolvedDeclarationStatus)?.effectiveVisibility) {
        EffectiveVisibility.Local,
        EffectiveVisibility.PrivateInClass,
        EffectiveVisibility.PrivateInFile -> false
        else -> true
      }

  private fun decide(function: FirFunction) {
    if (function is FirAnonymousFunction || function.symbol.isLocalCallable()) return
    // The backend writes no scheme on a declaration that declares its applier.
    if (hasSchemeSpecified(function.symbol)) return
    val key = function.psiKey()
    val name = function.displayName()
    val scheme = inferredSchemes[function.symbol]
    if (scheme == null || (scheme.parameters.isEmpty() && scheme.target !is Token)) {
      if (function in unknownCalls || function in incomplete || function in tainted) {
        recordNotComputed(
            function,
            name,
            "no applier inferred; its body uses code not on the classpath",
        )
      } else if (function in uncertain) {
        // Undecided only through a same-module callee or a nested lambda that uses code not on
        // the classpath: its references are that code's.
        recordNotComputed(
            function,
            name,
            "no applier inferred; a callee in this module uses code not on the classpath",
        )
      }
      if (scheme == null) return
    }
    if (function in tainted) {
      recordNotComputed(function, name, "unresolved type in its signature")
      return
    }
    val annotation =
        if (scheme.parameters.isNotEmpty()) {
          if (function in incomplete || (function in uncertain && scheme.mayBeBoundElsewhere())) {
            recordNotComputed(
                function,
                name,
                "parameter appliers depend on code not on the classpath",
            )
            return
          }
          scheme.inferredTargetCompat()
        } else {
          when (val target = scheme.target) {
            is Token -> ComposableTargetAnnotation.Target(target.value)
            is Open -> {
              val written = openTargetAnnotationCompat(target) ?: return
              if (function in incomplete || function in uncertain) {
                recordNotComputed(
                    function,
                    name,
                    "open target depends on code not on the classpath",
                )
                return
              }
              written
            }
          }
        }
    // Decided per symbol in both modes: the library compile has no PSI, so the symbol map is
    // what the rule predicts with there.
    symbolDecisions[function.symbol] = annotation
    if (!requirePsiKeys) return
    if (key == null) {
      // Without PSI keys there is nothing to record here: the symbol map above is the result.
      // An annotation was computed but no source element can carry it: the IR stage keys
      // annotations by PSI, so without an entry this declaration would vanish silently.
      recordNotComputed(
          function,
          name,
          "computed applier has no source element to attach to",
      )
      return
    }
    annotations[key] = annotation
    annotationOwners[key] = name
  }

  private fun recordNotComputed(function: FirFunction, name: String, reason: String) {
    notComputed += UncomputedApplier(name, reason, refsFor(function))
  }

  /** The blocking references of [function], propagated and in a stable order. */
  private fun refsFor(function: FirFunction): List<UnresolvedApplierReference> =
      propagatedRefs[function].orEmpty().sortedWith(REF_ORDER)

  /** Blocking references by declaration display name, merged over overloads. */
  fun referencesByDeclaration(): Map<String, List<UnresolvedApplierReference>> =
      propagatedRefs.entries.groupBy({ it.key.displayName() }, { it.value }).mapValues { (_, sets)
        ->
        sets.flatten().distinct().sortedWith(REF_ORDER)
      }

  /**
   * Entries for declarations this run and [other] computed differently: neither run records these
   * in [notComputed], but no annotation is emitted for them either, so without an entry they would
   * vanish silently. Declarations already in either run's [notComputed] keep that entry instead.
   */
  fun disagreementEntries(other: ComposableTargetInference): List<UncomputedApplier> {
    val reported = (notComputed + other.notComputed).mapTo(HashSet()) { it.declaration }
    val ownRefs = referencesByDeclaration()
    val otherRefs = other.referencesByDeclaration()
    return (annotations.keys + other.annotations.keys)
        .filter { key -> annotations[key] != other.annotations[key] }
        .mapNotNull { key ->
          val name = annotationOwners[key] ?: other.annotationOwners[key] ?: return@mapNotNull null
          if (name in reported) return@mapNotNull null
          name to
              (ownRefs[name].orEmpty() + otherRefs[name].orEmpty()).distinct().sortedWith(REF_ORDER)
        }
        .groupBy({ it.first }, { it.second })
        .map { (name, refLists) ->
          UncomputedApplier(
              declaration = name,
              reason = "inference runs disagree; applier not reliably computable on this classpath",
              references = refLists.flatten().distinct().sortedWith(REF_ORDER),
          )
        }
  }

  /**
   * Symbol-keyed form of [disagreementEntries] for runs without PSI keys: declarations the runs
   * computed differently, excluding ones already in either run's [notComputed]. Declarations are
   * named as [notComputed] names them.
   */
  internal fun symbolDisagreementEntries(
      other: ComposableTargetInference,
  ): List<UncomputedApplier> {
    val reported = (notComputed + other.notComputed).mapTo(HashSet()) { it.declaration }
    return (symbolDecisions.keys + other.symbolDecisions.keys)
        .filter { symbol -> symbolDecisions[symbol] != other.symbolDecisions[symbol] }
        .mapNotNull { symbol ->
          val name = symbolName(symbol) ?: return@mapNotNull null
          if (name in reported) return@mapNotNull null
          name to
              ((symbolFunction(symbol)?.let { propagatedRefs[it] }.orEmpty() +
                      other.symbolFunction(symbol)?.let { other.propagatedRefs[it] }.orEmpty())
                  .distinct()
                  .sortedWith(REF_ORDER))
        }
        .groupBy({ it.first }, { it.second })
        .map { (name, refLists) ->
          UncomputedApplier(
              declaration = name,
              reason = "inference runs disagree; applier not reliably computable on this classpath",
              references = refLists.flatten().distinct().sortedWith(REF_ORDER),
          )
        }
  }

  private fun symbolFunction(symbol: FirFunctionSymbol<*>): FirFunction? = runCatching {
    symbol.fir as? FirFunction
  }
      .getOrNull()

  private fun symbolName(symbol: FirFunctionSymbol<*>): String? =
      symbolFunction(symbol)?.displayName() ?: symbol.callableId?.toString()

  private fun propagateIncompleteness() {
    for ((nested, outer) in enclosingOwner) {
      if (nested in incomplete || nested in tainted) markIncomplete(outer)
    }
    var changed = true
    while (changed) {
      changed = false
      for ((owner, callees) in sharedCallees) {
        if (owner !in incomplete && callees.any { it in incomplete || it in tainted }) {
          incomplete += owner
          changed = true
        }
      }
      for ((nested, outer) in enclosingOwner) {
        if (nested in incomplete && outer !in incomplete) {
          incomplete += outer
          changed = true
        }
      }
    }
    uncertain += unknownCalls
    uncertain += incomplete
    uncertain += tainted
    changed = true
    while (changed) {
      changed = false
      for ((nested, outer) in enclosingOwner) {
        if (nested in uncertain && uncertain.add(outer)) changed = true
      }
      for ((owner, callees) in sharedCallees) {
        if (owner !in uncertain && callees.any { it in uncertain }) {
          uncertain += owner
          changed = true
        }
      }
    }
  }

  /** An unbound target, or a parameter applier linked to one, could still be bound. */
  private fun Scheme.mayBeBoundElsewhere(): Boolean =
      target !is Token || parameters.any { it.hasOpenIndex() } || result?.hasOpenIndex() == true

  private fun Scheme.hasOpenIndex(): Boolean =
      (target as? Open)?.let { it.index >= 0 } == true ||
          parameters.any { it.hasOpenIndex() } ||
          result?.hasOpenIndex() == true

  /**
   * Lambdas whose capture of the caller's applier depends on code that does not resolve here: code
   * in the lambda's own region, or code hiding a binding of the callee's parameter, may bind the
   * lambda before the call is inferred in the library compile. Lambdas the backend hoists into
   * singletons ([deferredLambdas]) are read after their call site either way, so their own region
   * cannot bind them first; a callee with a parameter flowing into an unknown call
   * ([calleesWithParamIntoUnknown]) still can, through the parameter. Call after [analyze].
   */
  fun captureUncertainLambdas(): Set<FirAnonymousFunction> =
      lambdaArguments
          .filter { (lambda, callee) ->
            (lambda in uncertain && lambda !in deferredLambdas) ||
                (callee != null && callee in calleesWithParamIntoUnknown)
          }
          .mapTo(HashSet()) { it.first }

  private fun markIncomplete(owner: FirFunction) {
    var cursor: FirFunction? = owner
    while (cursor != null && incomplete.add(cursor)) cursor = enclosingOwner[cursor]
  }

  /**
   * A declaration is blocked by the unresolved references in its own body, its nested lambdas, and
   * the in-module callees whose scheme it shares: the same fixpoint [propagateIncompleteness] runs
   * for uncertainty.
   */
  private fun propagateReferences() {
    val merged = HashMap<FirFunction, MutableSet<UnresolvedApplierReference>>()
    unknownRefs.forEach { (owner, refs) ->
      merged.getOrPut(owner) { LinkedHashSet() } += refs
    }
    var changed = true
    while (changed) {
      changed = false
      for ((nested, outer) in enclosingOwner) {
        if (merged.getOrPut(outer) { LinkedHashSet() }.addAll(merged[nested].orEmpty())) {
          changed = true
        }
      }
      for ((owner, callees) in sharedCallees) {
        val into = merged.getOrPut(owner) { LinkedHashSet() }
        for (callee in callees) if (into.addAll(merged[callee].orEmpty())) changed = true
      }
    }
    propagatedRefs.putAll(merged)
  }

  /**
   * Records a call or read that does not resolve here. [name] is the reference as written;
   * [receiver] the qualifier's root identifier when it has one. The import is the one the reference
   * resolves through: the name's own explicit import (a top-level function, or an extension such as
   * `Modifier.tagged()`), else the root identifier's (a qualifier such as `WdsTheme.colors`). A
   * root without an explicit import (a local, a parameter, an implicit `this`) names the class of
   * [receiverExpression]'s type the reduced classpath lacks instead: providing that class is what
   * lets the reference resolve.
   */
  private fun recordUnknownReference(
      owner: FirFunction,
      element: FirElement,
      name: String?,
      receiver: String?,
      kind: UnresolvedApplierReferenceKind,
      receiverExpression: FirExpression? = null,
  ) {
    val file = fileOf[owner.symbol]
    val imports = file?.let(::importsOf).orEmpty()
    val root = receiver ?: name
    // When a qualified access invokes an imported extension function or property (e.g.
    // `modifier.onVisibleWithLifecycle()` or `LocalContext.current.activityOrNull`), the member
    // name's own explicit import identifies its provider rather than the receiver's root.
    val importFqn =
        imports[name]?.takeUnless { resolvesToMember(element) }
            ?: imports[receiver]
            ?: receiverExpression?.let { classNamedBy(owner, unwrap(it)) }
            ?: resolvedDeclarationFqn(element)
    recordReference(
        owner,
        UnresolvedApplierReference(
            name = name ?: root ?: sourceTextOf(element) ?: "?",
            kind = kind,
            receiver = receiver,
            importFqn = importFqn,
            file = file?.sourceFile?.path,
        ),
    )
    if (element is FirQualifiedAccessExpression) {
      recordReceiverStandInTypes(owner, element)
      if (
          element.explicitReceiver == null &&
              element.dispatchReceiver == null &&
              element.extensionReceiver == null
      ) {
        for (enclosingReceiver in enclosingReceiverTypes) {
          recordStandInTypeReferences(owner, enclosingReceiver)
        }
      }
      for (typeArg in element.typeArguments) {
        val coneType =
            (typeArg as? FirTypeProjectionWithVariance)?.typeRef?.coneTypeOrNull ?: continue
        recordStandInTypeReferences(owner, coneType)
      }
      val errorCallee =
          (element.calleeReference as? FirResolvedErrorReference)?.resolvedSymbol
              as? FirCallableSymbol<*>
      if (errorCallee != null) {
        recordStandInTypeReferences(owner, errorCallee.resolvedReturnType)
        errorCallee.receiverParameterSymbol?.resolvedType?.let {
          recordStandInTypeReferences(owner, it)
        }
        if (errorCallee is FirFunctionSymbol<*>) {
          for (param in errorCallee.valueParameterSymbols) {
            recordStandInTypeReferences(owner, param.resolvedReturnType)
          }
        }
      }
    }
  }

  /**
   * Records stand-in classes carried by the receiver chain of an unresolved/stand-in qualified
   * access (e.g. `route.arguments` where `route: PrimeRoute`), skipping bare qualifier references
   * (`FirResolvedQualifier`) so star-imported qualifier diagnostics stay unchanged.
   */
  private fun recordReceiverStandInTypes(
      owner: FirFunction,
      access: FirQualifiedAccessExpression,
  ) {
    val visited = HashSet<FirExpression>()
    fun walkReceiver(expression: FirExpression) {
      val unwrapped = unwrap(expression)
      if (!visited.add(unwrapped) || unwrapped is FirResolvedQualifier) return
      recordStandInTypeReferences(owner, unwrapped.resolvedType)
      if (unwrapped is FirQualifiedAccessExpression) {
        listOfNotNull(
            unwrapped.explicitReceiver,
            unwrapped.dispatchReceiver,
            unwrapped.extensionReceiver,
        )
            .forEach(::walkReceiver)
      }
    }
    listOfNotNull(access.explicitReceiver, access.dispatchReceiver, access.extensionReceiver)
        .forEach(::walkReceiver)
  }

  private fun recordStandInClassId(owner: FirFunction, classId: ClassId) {
    if (!isMissingOrStandInClass(classId)) return
    val file = fileOf[owner.symbol]
    recordReference(
        owner,
        UnresolvedApplierReference(
            name = classId.shortClassName.asString(),
            kind = UnresolvedApplierReferenceKind.READ,
            receiver = null,
            importFqn = classId.asSingleFqName().asString(),
            file = file?.sourceFile?.path,
        ),
    )
  }

  private fun recordStandInTypeReferences(
      owner: FirFunction,
      type: ConeKotlinType,
  ) {
    val seen = HashSet<ClassId>()
    fun walk(t: ConeKotlinType) {
      val expanded = expand(t)
      // An error type names no class (its lookup tag is `<error>`); its type arguments still can.
      expanded
          .takeUnless { it is ConeErrorType }
          ?.classId
          ?.let { classId ->
            if (seen.add(classId)) {
              recordStandInClassId(owner, classId)
              if (!classId.isLocal && !isStandInClass(classId)) {
                val symbol = session.symbolProvider.getClassLikeSymbolByClassId(classId)
                if (symbol is FirRegularClassSymbol) {
                  for (superType in symbol.resolvedSuperTypes) {
                    walk(superType)
                  }
                }
              }
            }
          }
      for (arg in expanded.typeArguments) {
        (arg as? ConeKotlinTypeProjection)?.type?.let(::walk)
      }
    }
    walk(type)
  }

  private fun isMissingOrStandInClass(classId: ClassId): Boolean =
      !classId.isLocal &&
          (isStandInClass(classId) ||
              session.symbolProvider.getClassLikeSymbolByClassId(classId) == null)

  /**
   * Whether [type], or a supertype of a class it names, is a class no classpath entry provides and
   * no stand-in replaces: code off the stub classpath, found by the walk of
   * [recordStandInTypeReferences].
   */
  private fun namesOffClasspathClass(type: ConeKotlinType): Boolean {
    val seen = HashSet<ClassId>()
    fun walk(t: ConeKotlinType): Boolean {
      val expanded = expand(t)
      // An error type names no class (its lookup tag is `<error>`); its type arguments still can.
      val classId = expanded.takeUnless { it is ConeErrorType }?.classId
      if (classId != null && seen.add(classId) && !classId.isLocal && !isStandInClass(classId)) {
        val symbol = session.symbolProvider.getClassLikeSymbolByClassId(classId) ?: return true
        if (symbol is FirRegularClassSymbol && symbol.resolvedSuperTypes.any { walk(it) }) {
          return true
        }
      }
      return expanded.typeArguments.any { argument ->
        (argument as? ConeKotlinTypeProjection)?.type?.let { walk(it) } == true
      }
    }
    return walk(type)
  }

  /**
   * Diagnostic-only walk over a lambda skipped by [visitUnknownContext], so unresolved or stand-in
   * calls/reads inside it still report their providers without altering inference state.
   */
  private fun recordUnknownReferencesInSkippedSubtree(
      owner: FirFunction,
      root: FirElement,
  ) {
    root.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            when (element) {
              is FirFunctionCall -> {
                val callee = resolvedCallee(element)
                if (callee == null || isStandIn(callee)) {
                  recordUnknownReference(
                      owner,
                      element,
                      element.calleeReference.name.asString(),
                      receiverRootOf(element),
                      UnresolvedApplierReferenceKind.CALL,
                  )
                  for (arg in flatten(element.argumentList.arguments.map { unwrap(it) })) {
                    if (arg is FirResolvedQualifier) {
                      arg.relativeClassFqName?.let {
                        recordStandInClassId(owner, ClassId(arg.packageFqName, it, false))
                      }
                    } else {
                      recordStandInTypeReferences(owner, arg.resolvedType)
                    }
                  }
                }
              }
              is FirPropertyAccessExpression -> {
                val ref = element.calleeReference
                val unresolved =
                    ref !is FirResolvedNamedReference || ref is FirResolvedErrorReference
                val standIn =
                    (ref as? FirResolvedNamedReference)
                        ?.resolvedSymbol
                        ?.let { it as? FirCallableSymbol<*> }
                        ?.let { !it.isLocalCallable() && isStandIn(it) } == true
                if (unresolved || standIn) {
                  recordUnknownReference(
                      owner,
                      element,
                      (ref as? FirNamedReference)?.name?.asString(),
                      receiverRootOf(element),
                      UnresolvedApplierReferenceKind.READ,
                  )
                }
              }
              else -> {}
            }
            element.acceptChildren(this)
          }
        },
    )
  }

  /**
   * Whether [element] resolves in this compile to a member (not a constructor): an import of its
   * name, such as a readable top-level function of the same name, does not provide it.
   */
  private fun resolvesToMember(element: FirElement): Boolean {
    val reference =
        (element as? FirQualifiedAccessExpression)?.calleeReference as? FirResolvedNamedReference
            ?: return false
    if (reference is FirResolvedErrorReference) return false
    val symbol = reference.resolvedSymbol as? FirCallableSymbol<*> ?: return false
    return symbol !is FirConstructorSymbol && symbol.dispatchReceiverType != null
  }

  /**
   * The declaration [element] resolves to in this compile, by FQN: the class of a member or a
   * constructor, else the top-level callable. Only a library compile resolves hidden code, so this
   * names what a reference needs where it is written without an import (same package, implicit
   * receiver).
   */
  private fun resolvedDeclarationFqn(element: FirElement): String? {
    val access = element as? FirQualifiedAccessExpression ?: return null
    val reference = access.calleeReference as? FirResolvedNamedReference ?: return null
    if (reference is FirResolvedErrorReference) return null
    val symbol = reference.resolvedSymbol as? FirCallableSymbol<*> ?: return null
    if (symbol.isLocalCallable()) return null
    val callableId = symbol.callableId ?: return null
    val classId = callableId.classId
    if (classId != null) return classId.takeUnless { it.isLocal }?.asSingleFqName()?.asString()
    return callableId.asSingleFqName().asString()
  }

  /**
   * Whether the code being visited cannot call composables: a non-composable lambda a call does not
   * inline, or the body of a declaration that is not composable. The library compiles, so a call or
   * read there that does not resolve here is not composable either.
   */
  private fun inNonComposableCode(): Boolean = nonComposableDepth > 0

  private fun recordReference(owner: FirFunction, reference: UnresolvedApplierReference) {
    if (nonComposableDepth > 0 && inferenceCallDepth == 0) return
    unknownRefs.getOrPut(owner) { LinkedHashSet() } += reference
  }

  /** Records each class in [type] the reduced classpath lacks as a type reference of [owner]. */
  private fun recordUnknownTypes(owner: FirFunction, type: ConeKotlinType?) {
    if (type == null) return
    val file = fileOf[owner.symbol]?.sourceFile?.path
    for (classId in unknownClassesOf(type)) {
      recordReference(
          owner,
          UnresolvedApplierReference(
              name = classId.shortClassName.asString(),
              kind = UnresolvedApplierReferenceKind.TYPE,
              importFqn = classId.asSingleFqName().asString(),
              file = file,
          ),
      )
    }
  }

  /**
   * Records the classes a type written in [owner]'s file names through explicit imports, for a type
   * that does not resolve here and so names no class itself.
   */
  private fun recordWrittenTypes(owner: FirFunction, typeRef: FirTypeRef?) {
    val file = fileOf[owner.symbol] ?: return
    for ((name, fqName) in writtenTypeImports(file, typeRef)) {
      recordReference(
          owner,
          UnresolvedApplierReference(
              name = name,
              kind = UnresolvedApplierReferenceKind.TYPE,
              importFqn = fqName,
              file = file.sourceFile?.path,
          ),
      )
    }
  }

  /** The explicitly imported names [typeRef] is written with, with their imports. */
  private fun writtenTypeImports(file: FirFile, typeRef: FirTypeRef?): List<Pair<String, String>> {
    val imports = importsOf(file)
    return writtenTypeNames(typeRef)
        .mapNotNull { name -> imports[name]?.let { name to it } }
        .filter { (_, fqName) -> !resolvesToRealClass(FqName(fqName)) }
        .distinct()
  }

  /**
   * The names a type is written with, read from FIR rather than source text (a light-tree build has
   * no PSI): a user type's root identifier and its type arguments' names, and a function type's
   * receiver, parameter and return types' names.
   */
  private fun writtenTypeNames(typeRef: FirTypeRef?): List<String> =
      when (val written = (typeRef as? FirResolvedTypeRef)?.delegatedTypeRef ?: typeRef) {
        is FirUserTypeRef ->
            listOfNotNull(written.qualifier.firstOrNull()?.name?.asString()) +
                written.qualifier.flatMap { part ->
                  part.typeArgumentList.typeArguments.flatMap { argument ->
                    writtenTypeNames((argument as? FirTypeProjectionWithVariance)?.typeRef)
                  }
                }
        is FirFunctionTypeRef ->
            (listOfNotNull(written.receiverTypeRef, written.returnTypeRef) +
                    written.parameters.map { it.returnTypeRef })
                .flatMap { writtenTypeNames(it) }
        else -> emptyList()
      }

  /** Whether [fqName] names a class this classpath provides (any package/class split). */
  private fun resolvesToRealClass(fqName: FqName): Boolean {
    val segments = fqName.pathSegments()
    for (split in segments.size - 1 downTo 0) {
      val packageFqName = FqName.fromSegments(segments.take(split).map { it.asString() })
      val relative = FqName.fromSegments(segments.drop(split).map { it.asString() })
      val classId = ClassId(packageFqName, relative, isLocal = false)
      if (session.symbolProvider.getClassLikeSymbolByClassId(classId) != null) {
        return !isStandInClass(classId)
      }
    }
    return false
  }

  /**
   * The class [expression]'s type names that the reduced classpath lacks, as an FQN: a stand-in, a
   * class missing from the classpath, or a class the declared type of a local or parameter names
   * through an explicit import where the type does not resolve at all.
   */
  private fun classNamedBy(owner: FirFunction, expression: FirExpression): String? {
    unknownClassesOf(expression.resolvedType).firstOrNull()?.let {
      return it.asSingleFqName().asString()
    }
    if (!expression.resolvedType.hasError()) return null
    val file = fileOf[owner.symbol] ?: return null
    return writtenTypeImports(file, declaredTypeRefOf(expression)).firstOrNull()?.second
  }

  /** The declared type of a parameter or local [expression] reads, as written. */
  private fun declaredTypeRefOf(expression: FirExpression): FirTypeRef? {
    val access = unwrap(expression) as? FirPropertyAccessExpression ?: return null
    val symbol =
        (access.calleeReference as? FirResolvedNamedReference)
            ?.takeUnless { it is FirResolvedErrorReference }
            ?.resolvedSymbol ?: return null
    return when (symbol) {
      is FirValueParameterSymbol -> runCatching { symbol.fir.returnTypeRef }.getOrNull()
      is FirPropertySymbol ->
          if (symbol.isLocal) runCatching { symbol.fir.returnTypeRef }.getOrNull() else null
      else -> null
    }
  }

  /**
   * The classes in [type] the reduced classpath lacks: stubsgen stand-ins, named after the import
   * they replace, and classes a resolved signature names that no classpath entry provides.
   */
  private fun unknownClassesOf(type: ConeKotlinType): Set<ClassId> {
    val found = LinkedHashSet<ClassId>()
    fun visit(part: ConeKotlinType) {
      // An error type names no class (its lookup tag is `<error>`).
      if (part is ConeErrorType) return
      val bound = part.lowerBoundIfFlexible()
      val unwrapped = (bound as? ConeDefinitelyNotNullType)?.original ?: bound
      unwrapped.classId?.let { classId ->
        if (isMissingOrStandInClass(classId)) {
          found += classId
        }
      }
      for (argument in unwrapped.typeArguments) {
        (argument as? ConeKotlinTypeProjection)?.type?.let { visit(it) }
      }
    }
    visit(type)
    return found
  }

  /**
   * Records what blocks a call that resolves to its real callee but is inapplicable here: the
   * classes the reduced classpath lacks in the callee's own parameter types, and in what decides
   * the type of each argument (a lambda's result, a local's initializer, an unresolved reference
   * the argument is built from).
   */
  private fun recordInapplicableCall(
      owner: FirFunction,
      call: FirFunctionCall,
      candidate: FirCallableSymbol<*>,
  ) {
    for (type in targetParameterTypes(candidate)) recordUnknownTypes(owner, type)
    for (argument in call.typeArguments) {
      recordUnknownTypes(
          owner,
          (argument as? FirTypeProjectionWithVariance)?.typeRef?.coneTypeOrNull,
      )
    }
    val seen = HashSet<FirElement>()
    call.explicitReceiver?.let { recordBlockingRefs(owner, it, seen) }
    for (argument in flatten(call.argumentList.arguments)) recordBlockingRefs(owner, argument, seen)
  }

  /** Records what decides [expression]'s type where that type is unknown here. */
  private fun recordBlockingRefs(
      owner: FirFunction,
      expression: FirExpression,
      seen: MutableSet<FirElement>,
  ) {
    val e = unwrap(expression)
    if (!seen.add(e)) return
    recordUnknownTypes(owner, e.resolvedType)
    when (e) {
      is FirAnonymousFunctionExpression -> {
        val lambda = e.anonymousFunction
        recordUnknownTypes(owner, lambda.returnTypeRef.coneTypeOrNull)
        for (result in lambdaResults(lambda)) recordBlockingRefs(owner, result, seen)
      }
      is FirFunctionCall -> {
        val callee = resolvedCallee(e)
        if (callee == null || isStandIn(callee)) {
          recordUnknownReference(
              owner,
              e,
              e.calleeReference.name.asString(),
              receiverRootOf(e),
              UnresolvedApplierReferenceKind.CALL,
              e.explicitReceiver ?: e.dispatchReceiver ?: e.extensionReceiver,
          )
        }
        // A scope function such as `apply` takes its receiver's type.
        receiverOf(e)?.let { recordBlockingRefs(owner, it, seen) }
      }
      is FirPropertyAccessExpression -> {
        val reference = e.calleeReference
        val symbol =
            (reference as? FirResolvedNamedReference)
                ?.takeUnless { it is FirResolvedErrorReference }
                ?.resolvedSymbol
        if (
            symbol == null ||
                (symbol is FirCallableSymbol<*> && !symbol.isLocalCallable() && isStandIn(symbol))
        ) {
          recordUnknownReference(
              owner,
              e,
              (reference as? FirNamedReference)?.name?.asString(),
              receiverRootOf(e),
              UnresolvedApplierReferenceKind.READ,
              e.explicitReceiver ?: e.dispatchReceiver ?: e.extensionReceiver,
          )
        } else {
          if (symbol is FirPropertySymbol && symbol.isLocal) {
            val local = runCatching { symbol.fir }.getOrNull()
            (local?.initializer ?: local?.delegate)?.let { recordBlockingRefs(owner, it, seen) }
          }
          // An unknown read already names its receiver's root and import.
          e.explicitReceiver?.let { recordBlockingRefs(owner, it, seen) }
        }
      }
      is FirSmartCastExpression -> recordBlockingRefs(owner, e.originalExpression, seen)
      is FirTypeOperatorCall ->
          e.argumentList.arguments.firstOrNull()?.let { recordBlockingRefs(owner, it, seen) }
      else -> {}
    }
  }

  /** The expressions [lambda] returns: its explicit returns and its implicit last expression. */
  private fun lambdaResults(lambda: FirAnonymousFunction): List<FirExpression> {
    val results = ArrayList<FirExpression>()
    lambda.body?.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (element is FirReturnExpression && element.target.labeledElement == lambda) {
              results += element.result
            }
            if (element !is FirAnonymousFunction) element.acceptChildren(this)
          }
        },
    )
    if (results.isEmpty()) {
      (lambda.body?.statements?.lastOrNull() as? FirExpression)?.let { results += it }
    }
    return results
  }

  /**
   * The callee an inapplicable call resolves to, when that is the real declaration: such a call
   * fails on a type the reduced classpath lacks, not on the callee.
   */
  private fun visibleCandidateOf(call: FirFunctionCall): FirCallableSymbol<*>? {
    val reference = call.calleeReference as? FirResolvedErrorReference ?: return null
    val candidate = reference.resolvedSymbol as? FirCallableSymbol<*> ?: return null
    recordRead(candidate)
    return candidate.takeUnless { isStandIn(it) }
  }

  /**
   * Whether [argument] is a lambda whose calls cannot be composable: passed to a non-composable
   * function-type parameter of a non-inline callee, a `noinline` one, or one marked
   * `@DisallowComposableCalls`.
   */
  fun isNonComposableLambdaArgument(
      call: FirQualifiedAccessExpression,
      callee: FirCallableSymbol<*>,
      argument: FirExpression,
  ): Boolean {
    val lambda = (unwrap(argument) as? FirAnonymousFunctionExpression)?.anonymousFunction
    if (lambda == null || isComposableFunction(lambda)) return false
    val mapping = (call as? FirFunctionCall)?.resolvedArgumentMapping ?: return false
    val parameter = mapping[argument] ?: mapping[unwrap(argument)] ?: return false
    val type = parameter.returnTypeRef.coneTypeOrNull ?: return false
    if (isOrHasComposableLambda(type)) return false
    if (expand(type).customAnnotations.any { classIdOf(it) == DISALLOW_COMPOSABLE_CALLS }) {
      return true
    }
    val classId = expand(type).classId ?: return false
    val functionType =
        isKotlinFunctionClass(classId) ||
            (classId.packageFqName == KOTLIN_COROUTINES &&
                classId.shortClassName.asString().startsWith("SuspendFunction"))
    if (!functionType) return false
    val function = runCatching { callee.fir as? FirFunction }.getOrNull() ?: return false
    return !function.status.isInline || parameter.isNoinline
  }

  /** The root identifier of a call or read qualifier, e.g. `WdsTheme` for `WdsTheme.colors`. */
  private fun receiverRootOf(access: FirQualifiedAccessExpression): String? {
    val receiver = access.explicitReceiver ?: access.dispatchReceiver ?: return null
    return firRootOf(unwrap(receiver)) ?: sourceRootOf(receiver)
  }

  /**
   * The root identifier through FIR: qualifier chains recurse to their head (`A.b.c` is rooted at
   * `A`), and a resolved qualifier reads back as written. Anything else (`this`, a call result) has
   * no imported root and falls through to the source text.
   */
  private fun firRootOf(expression: FirExpression): String? =
      when (val e = unwrap(expression)) {
        is FirPropertyAccessExpression -> {
          val qualifier = e.explicitReceiver ?: e.dispatchReceiver
          if (qualifier != null) firRootOf(qualifier)
          else (e.calleeReference as? FirNamedReference)?.name?.asString()
        }
        is FirResolvedQualifier -> sourceRootOf(e)
        else -> null
      }

  /** The root identifier of a source fragment: `A` for `A`, `A.b`, `(A).b` and `A<T>.b`. */
  private fun sourceRootOf(element: FirElement): String? =
      (element.source as? KtPsiSourceElement)?.psi?.text?.let { rootIdent(it) }

  private fun rootIdent(text: String): String? {
    val ident =
        text.trimStart().trimStart('(').trimStart().takeWhile { it.isLetterOrDigit() || it == '_' }
    return ident.ifEmpty { null }?.takeUnless { it == "this" || it == "super" }
  }

  private fun importsOf(file: FirFile): Map<String, String> =
      fileImports.getOrPut(file) {
        file.imports
            .mapNotNull { import ->
              if (import.isAllUnder) null
              else {
                val fqName = import.importedFqName ?: return@mapNotNull null
                val simpleName = import.aliasName?.asString() ?: fqName.shortName().asString()
                simpleName to fqName.asString()
              }
            }
            .toMap()
      }

  private fun sourceTextOf(element: FirElement): String? =
      (element.source as? KtPsiSourceElement)?.psi?.text?.take(80)?.replace('\n', ' ')

  // --- Traversal -----------------------------------------------------------------------------

  private inner class FileIndexer(private val file: FirFile) : FirVisitorVoid() {
    override fun visitElement(element: FirElement) {
      if (element is FirFunction) {
        fileOf[element.symbol] = file
        declarations[element.symbol] = element
      }
      element.acceptChildren(this)
    }
  }

  private inner class InferenceVisitor : FirVisitorVoid() {
    /** Enclosing public-API inline functions: their lambdas stay inline at the use site. */
    private var publicInlineDepth = 0
    private val classes = ArrayDeque<FirRegularClass>()

    override fun visitElement(element: FirElement) {
      when (element) {
        is FirFunction -> handleFunctionDeclaration(element)
        is FirRegularClass -> {
          classes.addLast(element)
          try {
            element.acceptChildren(this)
          } finally {
            classes.removeLast()
          }
        }
        is FirProperty ->
            if (element.isLocal) handleLocalVariable(element)
            else visitInitialized(element, listOfNotNull(element.initializer, element.delegate))
        is FirAnonymousInitializer -> visitInitialized(element, listOfNotNull(element.body))
        is FirFunctionCall -> handleFunctionCall(element)
        is FirPropertyAccessExpression -> handlePropertyAccess(element)
        is FirSafeCallExpression -> handleSafeCall(element)
        is FirVariableAssignment -> handleAssignment(element)
        is FirCallableReferenceAccess -> {
          // Its type, which inference reads where it is passed, is its declaration's.
          if (currentOwner != null) {
            recordRead((element.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol)
          }
          element.acceptChildren(this)
        }
        else -> element.acceptChildren(this)
      }
    }

    /**
     * A member property or an `init` block. The backend compiles [initializers] into the primary
     * constructor: where they use one of its composable parameters, code in them decides the
     * constructor's applier as code in its body does.
     */
    private fun visitInitialized(element: FirDeclaration, initializers: List<FirElement>) {
      val constructor = constructorInitializedBy(initializers)
      if (constructor == null) {
        element.acceptChildren(this)
        return
      }
      val visitor = this
      element.acceptChildren(
          object : FirVisitorVoid() {
            override fun visitElement(child: FirElement) {
              if (initializers.none { it === child }) return child.accept(visitor)
              val depth = nonComposableDepth
              val callDepth = inferenceCallDepth
              currentOwner = constructor
              nonComposableDepth++
              inferenceCallDepth = 0
              try {
                child.accept(visitor)
              } finally {
                currentOwner = null
                nonComposableDepth = depth
                inferenceCallDepth = callDepth
              }
            }
          },
      )
    }

    /**
     * The enclosing class's primary constructor, when [initializers] use a composable parameter.
     */
    private fun constructorInitializedBy(initializers: List<FirElement>): FirConstructor? {
      if (currentOwner != null || initializers.isEmpty()) return null
      val constructor =
          classes.lastOrNull()?.declarations?.firstOrNull { it is FirConstructor && it.isPrimary }
              as? FirConstructor ?: return null
      if (constructor !in trackedFunctions) return null
      var uses = false
      for (initializer in initializers) {
        initializer.accept(
            object : FirVisitorVoid() {
              override fun visitElement(element: FirElement) {
                if (uses) return
                val reference =
                    (element as? FirQualifiedAccessExpression)?.calleeReference
                        as? FirResolvedNamedReference
                if (
                    reference != null &&
                        parameterOwners[reference.resolvedSymbol]?.first === constructor
                ) {
                  uses = true
                  return
                }
                element.acceptChildren(this)
              }
            },
        )
      }
      return constructor.takeIf { uses }
    }

    /**
     * The backend sees a write through another module's setter (`state.value = content`) as a call
     * to the setter, which takes part in inference as any call with a composable argument does: its
     * scheme comes from the stored value's type.
     */
    private fun handleAssignment(assignment: FirVariableAssignment) {
      assignment.acceptChildren(this)
      val owner = currentOwner ?: return
      val access = assignment.lValue as? FirQualifiedAccessExpression ?: return
      val reference = access.calleeReference as? FirResolvedNamedReference ?: return
      if (reference is FirResolvedErrorReference) return
      recordRead(reference.resolvedSymbol)
      val property =
          (reference.resolvedSymbol as? FirPropertySymbol)?.unwrapFakeOverrides()
              as? FirPropertySymbol ?: return
      if (property.isLocal || property.moduleData == session.moduleData) return
      val setter = property.setterSymbol ?: return
      val value = assignment.rValue
      val type = value.resolvedType
      if (!isOrHasComposableLambda(type)) return
      if (isStandIn(property) || isUnresolvableAccess?.invoke(access) == true) {
        unknownCalls += owner
        return
      }
      ownerMap[assignment] = owner
      infer.visitCall(
          AssignmentNode(assignment),
          SetterTargetNode(assignment, setter, type),
          listOf(resolveExpressionOrNull(value) ?: inferenceNodeOf(value)),
      )
    }

    /**
     * The backend sees `receiver?.selector` as a temporary variable initialized with the receiver,
     * so `content?.invoke()` reaches the parameter through that variable.
     */
    private fun handleSafeCall(safeCall: FirSafeCallExpression) {
      val subject = safeCall.checkedSubjectRef.value
      val receiver = safeCall.receiver
      val type = receiver.resolvedType
      if (isOrHasComposableLambda(type)) {
        currentOwner?.let { ownerMap[subject] = it }
        val initializerNode = resolveExpressionOrNull(receiver) ?: ElementExpressionNode(receiver)
        val node = VariableNode(subject, type)
        safeCallSubjects[subject] = node
        infer.visitVariable(node, initializerNode)
      }
      safeCall.acceptChildren(this)
    }

    private fun handleFunctionDeclaration(function: FirFunction) {
      val receiverType = function.receiverParameter?.typeRef?.coneTypeOrNull
      if (receiverType != null) enclosingReceiverTypes.addLast(receiverType)
      try {
        handleFunctionDeclarationBody(function)
      } finally {
        if (receiverType != null) enclosingReceiverTypes.removeLast()
      }
    }

    private fun handleFunctionDeclarationBody(function: FirFunction) {
      // A composable body is a composable context again inside a non-composable lambda
      // (`LazyColumn { item { ... } }`): its calls can set appliers, so they are reported.
      if (nonComposableDepth == 0 || !isComposableFunction(function)) {
        return handleFunctionBody(function)
      }
      val depth = nonComposableDepth
      nonComposableDepth = 0
      handleFunctionBody(function)
      nonComposableDepth = depth
    }

    private fun handleFunctionBody(function: FirFunction) {
      val symbol = function.symbol
      val tracked =
          !hasSchemeNow(symbol) &&
              (isComposableFunction(function) || hasComposableParameter(symbol)) &&
              !hasOverlyWideParameters(symbol) &&
              !hasOpenTypeParameters(symbol)
      val publicInline =
          function.status.isInline &&
              (function.status.visibility == DescriptorVisibilities.PUBLIC ||
                  function.status.visibility == DescriptorVisibilities.PROTECTED)
      if (publicInline) publicInlineDepth++
      if (!tracked) {
        // A body that already has a scheme (pre-bound by its call, or annotated)
        // still runs under its own owner: calls in it unify with this function,
        // not the enclosing caller. Without this, a lambda argument the call
        // pre-bound visits its deferred body under the caller and binds it directly.
        // Bodies without a scheme keep the caller's owner, as before.
        if (hasSchemeNow(symbol)) {
          val oldUntrackedOwner = currentOwner
          currentOwner = function
          visitBody(function)
          currentOwner = oldUntrackedOwner
        } else {
          visitBody(function)
        }
        if (publicInline) publicInlineDepth--
        return
      }
      trackedFunctions += function
      val oldOwner = currentOwner
      oldOwner?.let { enclosingOwner[function] = it }
      currentOwner = function
      var index = 0
      for ((parameterSymbol, type) in targetParameters(symbol)) {
        if (isOrHasComposableLambda(type)) {
          parameterOwners[parameterSymbol] = function to index++
        }
      }
      if (signatureHasErrors(symbol)) {
        tainted += function
        for ((_, type) in targetParameters(symbol)) recordStandInTypeReferences(function, type)
        recordStandInTypeReferences(function, symbol.resolvedReturnType)
        for (typeRef in targetTypeRefs(function) + function.returnTypeRef) {
          if (typeRef.coneTypeOrNull?.hasError() == true) recordWrittenTypes(function, typeRef)
        }
      }
      visitBody(function)
      currentOwner = oldOwner
      if (publicInline) publicInlineDepth--
    }

    /**
     * Visits [function]'s body. The body of a declaration that is not composable, a constructor's
     * default values included, is code that calls no composable ([inNonComposableCode]).
     */
    private fun visitBody(function: FirFunction) {
      if (function is FirAnonymousFunction || isComposableFunction(function)) {
        function.acceptChildren(this)
        return
      }
      val callDepth = inferenceCallDepth
      nonComposableDepth++
      inferenceCallDepth = 0
      try {
        function.acceptChildren(this)
      } finally {
        nonComposableDepth--
        inferenceCallDepth = callDepth
      }
    }

    private fun handleLocalVariable(variable: FirProperty) {
      val delegate = variable.delegate
      if (delegate != null) {
        // The backend tracks the `x$delegate` variable and resolves reads of `x` to it.
        val delegateType = delegate.resolvedType
        if (isOrHasComposableLambda(delegateType)) {
          currentOwner?.let { ownerMap[delegate] = it }
          val initializerNode = resolveExpressionOrNull(delegate) ?: ElementExpressionNode(delegate)
          val node = VariableNode(delegate, delegateType)
          variableDeclarations[variable.symbol] = node
          infer.visitVariable(node, initializerNode)
        }
      } else {
        val type = variable.returnTypeRef.coneTypeOrNull
        if (type != null && isOrHasComposableLambda(type)) {
          currentOwner?.let { ownerMap[variable] = it }
          val initializer = variable.initializer
          if (initializer != null) {
            val initializerNode =
                resolveExpressionOrNull(initializer) ?: ElementExpressionNode(initializer)
            val node = VariableNode(variable, type)
            variableDeclarations[variable.symbol] = node
            infer.visitVariable(node, initializerNode)
          }
        }
      }
      variable.acceptChildren(this)
    }

    private fun handleFunctionCall(call: FirFunctionCall) {
      val owner = currentOwner
      if (owner == null) {
        call.acceptChildren(this)
        return
      }
      val callee = resolvedCallee(call)
      if (callee != null && isUnresolvableAccess?.invoke(call) == true) {
        // Resolves here but cannot on the reduced classpath (hidden-typed receiver or
        // arguments): the stub compile cannot make this link.
        handleUnknownCall(call, owner)
        return
      }
      if (callee == null) {
        val candidate = visibleCandidateOf(call)
        if (candidate != null && isKnownValueInvoke(call, candidate)) {
          handleInapplicableInvoke(call, candidate, owner)
          return
        }
      }
      if (callee == null || isStandIn(callee)) {
        handleUnknownCall(call, owner)
        return
      }
      if (
          callee.origin == FirDeclarationOrigin.SamConstructor && isSamComposable(call.resolvedType)
      ) {
        // A composable `fun interface` built from a lambda is an object of its own, as Compose
        // lowers it: no call links the lambda to the value.
        visitCallChildren(call, emptyMap(), owner)
        return
      }
      val arguments = targetArguments(call, callee)
      val parameterTypes = targetParameterTypes(callee)
      val unknownContexts = HashMap<FirExpression, ConeKotlinType?>()
      for (index in arguments.indices) {
        val paramType = parameterTypes.getOrNull(index)
        if (paramType?.isUnknown() != false) {
          arguments[index]?.let { unknownContexts[unwrap(it)] = paramType }
        }
      }
      if (callee is FirConstructorSymbol) {
        // A constructor call is not an IrCall; the backend transformer ignores it.
        visitCallChildren(call, unknownContexts, owner, callee = callee)
        return
      }
      val composableCall =
          hasComposableAnnotation(callee) ||
              (isInvoke(call, callee) &&
                  receiverOf(call)?.resolvedType?.let { isComposableFunctionType(it) } == true)
      val hasComposableArguments = arguments.any {
        it != null && unwrap(it).resolvedType.let { t -> isOrHasComposableLambda(t) }
      }
      if ((!composableCall && !hasComposableArguments) || isExcluded(callee)) {
        visitCallChildren(call, unknownContexts, owner, callee = callee)
        return
      }
      processCall(call, callee, owner, arguments, parameterTypes, receiverOf(call))
    }

    private fun handlePropertyAccess(access: FirPropertyAccessExpression) {
      val owner = currentOwner
      if (owner == null) {
        access.acceptChildren(this)
        return
      }
      val reference = access.calleeReference
      if (reference !is FirResolvedNamedReference || reference is FirResolvedErrorReference) {
        // An unresolved read can only constrain the applier of the code it sits in.
        handleUnknownRead(
            access,
            owner,
            (reference as? FirNamedReference)?.name?.asString(),
        )
        return
      }
      val symbol = reference.resolvedSymbol as? FirCallableSymbol<*>
      recordRead(symbol)
      if (symbol != null && !symbol.isLocalCallable() && isStandIn(symbol)) {
        // A stand-in's real getter may be composable.
        handleUnknownRead(
            access,
            owner,
            (reference as? FirNamedReference)?.name?.asString(),
        )
        return
      }
      if (isUnresolvableAccess?.invoke(access) == true) {
        // Resolves here but cannot on the reduced classpath: the stub compile cannot make
        // this link.
        handleUnknownRead(
            access,
            owner,
            (reference as? FirNamedReference)?.name?.asString(),
        )
        return
      }
      val property = symbol as? FirPropertySymbol
      val getter = property?.takeUnless { it.isLocal }?.getterSymbol
      if (getter == null || !hasComposableAnnotation(getter) || isExcluded(getter)) {
        access.acceptChildren(this)
        return
      }
      processCall(
          access,
          getter,
          owner,
          targetArguments(access, getter),
          targetParameterTypes(getter),
          access.dispatchReceiver,
      )
    }

    private fun processCall(
        call: FirQualifiedAccessExpression,
        callee: FirCallableSymbol<*>,
        owner: FirFunction,
        arguments: List<FirExpression?>,
        parameterTypes: List<ConeKotlinType?>,
        receiver: FirExpression?,
    ) {
      inferenceCallDepth++
      try {
        processCallIn(call, callee, owner, arguments, parameterTypes, receiver)
      } finally {
        inferenceCallDepth--
      }
    }

    private fun processCallIn(
        call: FirQualifiedAccessExpression,
        callee: FirCallableSymbol<*>,
        owner: FirFunction,
        arguments: List<FirExpression?>,
        parameterTypes: List<ConeKotlinType?>,
        receiver: FirExpression?,
    ) {
      // Arguments the backend would pass to inference, in parameter order. An argument whose
      // inclusion depends on an unresolved type makes the parameter alignment unknown.
      var alignmentUnknown = false
      val unknownContexts = HashMap<FirExpression, ConeKotlinType?>()
      // An argument, or what the backend passes for one left at its default
      // ([CallArgument.Default]).
      val included = ArrayList<CallArgument>()
      // Lambdas the backend hoists into singletons are read after their call site: their bodies
      // are visited after the call below, so the call still sees them unbound and they capture.
      val deferred = HashSet<FirExpression>()
      val defaulted =
          if (hasComposableAnnotation(callee)) defaultedPositions(callee) else emptySet()
      // The first defaulted position whose inclusion depends on an unresolved type: it shifts the
      // alignment of every argument included after it.
      var unknownDefault = Int.MAX_VALUE
      var receiversIncluded = 0
      arguments.forEachIndexed { index, argument ->
        val parameterType = parameterTypes.getOrNull(index)
        if (argument == null) {
          // ComposerParamTransformer replaces omitted default arguments on @Composable calls with
          // IrComposite(origin = DEFAULT_VALUE), which ComposableTargetAnnotationsTransformer
          // includes when the parameter type is/has a composable lambda. A scheme the callee
          // declares holds that parameter, which keeps later arguments in place; one built from the
          // call's types ([CallTypeFunction]) holds only the arguments passed, so the later ones
          // shift.
          if (index !in defaulted) return@forEachIndexed
          when {
            parameterType == null || parameterType.isUnknown() -> {
              unknownDefault = minOf(unknownDefault, index)
              if (parameterType != null && mayHoldComposableLambda(parameterType)) {
                recordStandInTypeReferences(owner, parameterType)
              }
            }
            isOrHasComposableLambda(parameterType) -> {
              if (index > unknownDefault) alignmentUnknown = true
              val defaultType = if (expand(parameterType).isMarkedNullable) null else parameterType
              included += CallArgument.Default(call, index, defaultType)
            }
          }
          return@forEachIndexed
        }
        val expression = unwrap(argument)
        if (parameterType == null || parameterType.isUnknown()) {
          unknownContexts[expression] = parameterType
        }
        val inclusion = includeArgument(expression, parameterType)
        if (index > unknownDefault && inclusion != false) alignmentUnknown = true
        when (inclusion) {
          true -> {
            if (index < valueParameterOffset(callee)) receiversIncluded++
            included += CallArgument.Expr(expression)
            (expression as? FirAnonymousFunctionExpression)?.let {
              if (isSingletonizable(it.anonymousFunction, callee, index)) {
                deferred += expression
              }
            }
          }
          false -> {}
          null -> {
            alignmentUnknown = true
            if (parameterType != null) {
              recordStandInTypeReferences(owner, parameterType)
            }
            recordStandInTypeReferences(owner, expression.resolvedType)
            recordAlignmentBlockers(owner, callee, index, expression, parameterType)
          }
        }
      }
      if (alignmentUnknown) markIncomplete(owner)
      ownerMap[call] = owner
      visitCallChildren(call, unknownContexts, owner, deferred, callee)
      if (alignmentUnknown) {
        visitDeferred(deferred)
        return
      }

      val isInvoke = call is FirFunctionCall && isInvoke(call, callee)
      val receiverType = receiver?.resolvedType
      val target =
          (if (isInvoke || (receiverType != null && isSamComposable(receiverType)))
              receiver?.let { resolveExpressionOrNull(it) }
          else null) ?: CallTargetNode(call, callee)
      if (target.isOverlyWide()) {
        visitDeferred(deferred)
        return
      }
      target.referenceContainer?.let { container ->
        (container.element as? FirFunction)?.let {
          sharedCallees.getOrPut(owner) { HashSet() } += it
        }
      }
      val linked =
          if (
              target.function is CallTypeFunction &&
                  target.referenceContainer == null &&
                  takenAsAnnotated(callee)
          )
              emptyList()
          // The call to another module's `ComposeDefaultImpls` wrapper passes the context arguments
          // and the receiver after the value arguments ([defaultWrapperParameters]).
          else if (receiversIncluded > 0 && target is CallTargetNode && target.callsWrapper) {
            included.drop(receiversIncluded) + included.take(receiversIncluded)
          } else included
      val calleeDeclaration = (target.referenceContainer?.element as? FirFunction)
      for (argument in linked) {
        ((argument as? CallArgument.Expr)?.expression as? FirAnonymousFunctionExpression)?.let {
          lambdaArguments += it.anonymousFunction to calleeDeclaration
          if (it in deferred) deferredLambdas += it.anonymousFunction
        }
      }
      infer.visitCall(
          CallExpressionNode(call),
          target,
          linked.map { argument ->
            when (argument) {
              is CallArgument.Expr ->
                  resolveExpressionOrNull(argument.expression)
                      ?: inferenceNodeOf(argument.expression)
              is CallArgument.Default ->
                  DefaultArgumentNode(argument.call, argument.index, argument.type)
            }
          },
      )
      visitDeferred(deferred)
    }

    /**
     * Whether [call] invokes a composable lambda value the inference tracks, whatever its
     * arguments: an argument the source-only compile cannot type makes such an invoke inapplicable,
     * but it still calls that value.
     */
    private fun isKnownValueInvoke(
        call: FirFunctionCall,
        candidate: FirCallableSymbol<*>,
    ): Boolean {
      if (!isInvoke(call, candidate)) return false
      val receiver = receiverOf(call) ?: return false
      return isComposableFunctionType(receiver.resolvedType) &&
          resolveExpressionOrNull(receiver) != null
    }

    /**
     * An invoke [isKnownValueInvoke] accepts links its value's applier as the backend's resolved
     * call does. Arguments the source-only compile cannot type still hide code: a composable
     * position they fill leaves the caller incomplete.
     */
    private fun handleInapplicableInvoke(
        call: FirFunctionCall,
        candidate: FirCallableSymbol<*>,
        owner: FirFunction,
    ) {
      unknownCalls += owner
      recordInapplicableCall(owner, call, candidate)
      val arguments = targetArguments(call, candidate)
      val parameterTypes = targetParameterTypes(candidate)
      arguments.forEachIndexed { index, argument ->
        val type = argument?.let { unwrap(it).resolvedType } ?: return@forEachIndexed
        val parameterType = parameterTypes.getOrNull(index)
        if (type.isUnknown() && (parameterType == null || isOrHasComposableLambda(parameterType))) {
          markIncomplete(owner)
        }
      }
      processCall(call, candidate, owner, arguments, parameterTypes, receiverOf(call))
    }

    /**
     * A call that does not resolve on this classpath, or resolves to a guessed stand-in. Its own
     * contribution is dropped; lambdas passed to it are not attributed, since whether they are
     * composable (and to which applier they bind) is unknown.
     */
    private fun handleUnknownCall(call: FirFunctionCall, owner: FirFunction) {
      val mayBeComposable = !inNonComposableCode()
      val takesPart = mayTakeComposableArguments(call)
      if (takesPart) inferenceCallDepth++
      try {
        handleUnknownCallIn(call, owner, mayBeComposable)
      } finally {
        if (takesPart) inferenceCallDepth--
      }
    }

    /**
     * Whether an unknown call may take a composable lambda: it is passed a lambda, a value of a
     * composable function type, or a value whose type is unknown here.
     */
    private fun mayTakeComposableArguments(call: FirFunctionCall): Boolean =
        call.argumentList.arguments.any { argument ->
          val expression = unwrap(argument)
          expression is FirAnonymousFunctionExpression ||
              expression.resolvedType.hasError() ||
              isOrHasComposableLambda(expression.resolvedType)
        }

    private fun handleUnknownCallIn(
        call: FirFunctionCall,
        owner: FirFunction,
        mayBeComposable: Boolean,
    ) {
      // Only a composable call can bind the owner's applier; what it is passed still can.
      if (mayBeComposable) unknownCalls += owner
      // A call to a real callee only some argument, receiver or type argument blocks (the reduced
      // view of a library compile, or a candidate the call is inapplicable to) names those.
      val candidate = visibleCandidateOf(call) ?: resolvedCallee(call)?.takeUnless { isStandIn(it) }
      val recorded = unknownRefs[owner]?.size ?: 0
      if (candidate != null) recordInapplicableCall(owner, call, candidate)
      // A call whose blocking types name nothing is reported as the call itself.
      if (candidate == null || (unknownRefs[owner]?.size ?: 0) == recorded) {
        recordUnknownReference(
            owner,
            call,
            call.calleeReference.name.asString(),
            receiverRootOf(call),
            UnresolvedApplierReferenceKind.CALL,
            call.explicitReceiver ?: call.dispatchReceiver ?: call.extensionReceiver,
        )
      }
      val arguments = call.argumentList.arguments.map { unwrap(it) }
      for (expression in flatten(arguments)) {
        if (expression is FirResolvedQualifier) {
          expression.relativeClassFqName?.let {
            recordStandInClassId(owner, ClassId(expression.packageFqName, it, false))
          }
        } else {
          recordStandInTypeReferences(owner, expression.resolvedType)
        }
        if (
            expression !is FirAnonymousFunctionExpression &&
                (resolveExpressionOrNull(expression) != null ||
                    isOrHasComposableLambda(expression.resolvedType))
        ) {
          markIncomplete(owner)
        }
        // A parameter flowing into an unknown call may be bound by hidden
        // code: the pre-binding of arguments to it is uncertain.
        calleesWithParamIntoUnknown += paramOwnersIntoUnknown(expression)
      }
      // A lambda the call's one inapplicable candidate takes as a non-composable function is that
      // kind of code wherever the call resolves: the caller's own code through an inline callee,
      // or code that cannot call composables.
      val typed = candidateTypedLambdas(call)
      visitCallChildren(
          call,
          (arguments.toSet() - typed).associateWith { null },
          owner,
          callee = candidate?.takeIf { typed.isNotEmpty() },
      )
    }

    /**
     * The lambda arguments [call]'s inapplicable candidate maps to non-composable functions, where
     * stand-ins block the call. Where an argument the candidate does not take as it is
     * ([candidateTakes]) has a type that is or extends a class off the stub classpath
     * ([namesOffClasspathClass]), what the call resolves to with that class is unknown here: its
     * lambdas stay unknown, the caller stays uncomputed, and its report names the class.
     */
    private fun candidateTypedLambdas(call: FirFunctionCall): Set<FirExpression> {
      if (visibleCandidateOf(call) == null) return emptySet()
      val mapping = call.resolvedArgumentMapping ?: return emptySet()
      val parameters = HashMap<FirExpression, FirValueParameter>()
      for ((argument, parameter) in mapping) {
        parameters[argument] = parameter
        parameters[unwrap(argument)] = parameter
      }
      val blocking =
          flatten(call.argumentList.arguments).filterNot { candidateTakes(it, parameters[it]) }
      if (blocking.any { namesOffClasspathClass(it.resolvedType) }) return emptySet()
      val result = HashSet<FirExpression>()
      for ((argument, parameter) in mapping) {
        val expression = unwrap(argument)
        val lambda = (expression as? FirAnonymousFunctionExpression)?.anonymousFunction ?: continue
        if (isComposableFunction(lambda)) continue
        val type = parameter.returnTypeRef.coneTypeOrNull ?: continue
        val expanded = expand(type)
        if (expanded.hasError() || isOrHasComposableLambda(type)) continue
        val classId = expanded.classId ?: continue
        val functionType =
            isKotlinFunctionClass(classId) ||
                (classId.packageFqName == KOTLIN_COROUTINES &&
                    classId.shortClassName.asString().startsWith("SuspendFunction"))
        if (functionType) result += expression
      }
      return result
    }

    /**
     * Whether the inapplicable candidate takes [argument] as it is: the argument's type is a
     * subtype of its [parameter]'s here. An argument mapped to no parameter or to a vararg one, or
     * a type with an error in it, is never taken so.
     */
    private fun candidateTakes(argument: FirExpression, parameter: FirValueParameter?): Boolean {
      if (parameter == null || parameter.isVararg) return false
      val parameterType = parameter.returnTypeRef.coneTypeOrNull ?: return false
      val argumentType = argument.resolvedType
      if (argumentType.hasError() || parameterType.hasError()) return false
      return argumentType.isSubtypeOf(parameterType, session, false)
    }

    /**
     * A read that does not resolve here, resolves to a guessed stand-in, or resolves only through
     * code hidden on the reduced classpath. Its contribution is dropped; the read can only
     * constrain the applier of the code it sits in.
     */
    private fun handleUnknownRead(
        access: FirPropertyAccessExpression,
        owner: FirFunction,
        name: String?,
    ) {
      if (!inNonComposableCode()) unknownCalls += owner
      recordUnknownReference(
          owner,
          access,
          name,
          receiverRootOf(access),
          UnresolvedApplierReferenceKind.READ,
          access.explicitReceiver ?: access.dispatchReceiver ?: access.extensionReceiver,
      )
      access.acceptChildren(this)
    }

    /**
     * The functions whose composable-lambda parameter [expression] reads, following locals to their
     * initializers: hidden code at this use could bind the argument through it.
     */
    private fun paramOwnersIntoUnknown(expression: FirExpression): Set<FirFunction> {
      val found = HashSet<FirFunction>()
      val seen = HashSet<FirElement>()
      val queue = ArrayDeque<FirExpression>()
      queue.add(expression)
      while (queue.isNotEmpty()) {
        val current = unwrap(queue.removeFirst())
        if (!seen.add(current)) continue
        when (val node = resolveExpressionOrNull(current)) {
          is ResolvedParameterNode ->
              (node.referenceContainer.element as? FirFunction)?.let { found += it }
          is VariableNode -> {
            val initializer = (node.element as? FirProperty)?.initializer
            if (initializer != null) queue.add(initializer)
          }
          else -> {}
        }
      }
      return found
    }

    /**
     * Visits the receivers and arguments of [call]. An argument in [unknownContexts] flows into a
     * parameter whose type is unknown here, so lambdas in it (directly, or through `if`, `when` and
     * the like) have an unknown expected type: they are not attributed and leave [owner]
     * incomplete. Calls nested in such an argument are visited normally. Arguments in [deferred]
     * are skipped here and visited by [visitDeferred] after the call is inferred.
     */
    private fun visitCallChildren(
        call: FirQualifiedAccessExpression,
        unknownContexts: Map<FirExpression, ConeKotlinType?>,
        owner: FirFunction,
        deferred: Set<FirExpression> = emptySet(),
        callee: FirCallableSymbol<*>? = null,
    ) {
      val receivers =
          listOfNotNull(call.explicitReceiver, call.dispatchReceiver, call.extensionReceiver)
      receivers
          .distinctBy { System.identityHashCode(it) }
          .forEach { if (it !in deferred) it.accept(this) }
      val argumentList = (call as? FirFunctionCall)?.argumentList ?: return
      for (argument in argumentList.arguments) {
        val expression = unwrap(argument)
        if (expression in unknownContexts) {
          visitUnknownContext(expression, owner, unknownContexts[expression])
        } else if (expression !in deferred) {
          val nonComposable =
              callee != null && isNonComposableLambdaArgument(call, callee, argument)
          val depth = inferenceCallDepth
          if (nonComposable) {
            nonComposableDepth++
            inferenceCallDepth = 0
          }
          expression.accept(this)
          if (nonComposable) {
            nonComposableDepth--
            inferenceCallDepth = depth
          }
        }
      }
    }

    /**
     * An argument whose inclusion in inference depends on a type that does not resolve here: the
     * classes hiding it, in the parameter's type and in the argument's.
     */
    private fun recordAlignmentBlockers(
        owner: FirFunction,
        callee: FirCallableSymbol<*>,
        index: Int,
        expression: FirExpression,
        parameterType: ConeKotlinType?,
    ) {
      recordUnknownTypes(owner, parameterType)
      recordUnknownTypes(owner, expression.resolvedType)
      if (parameterType?.hasError() == true) {
        recordWrittenTypes(
            owner,
            sourceFunctionOf(callee)?.let { targetTypeRefs(it).getOrNull(index) },
        )
      }
      if (expression.resolvedType.hasError())
          recordWrittenTypes(owner, declaredTypeRefOf(expression))
    }

    /** Visits lambdas [visitCallChildren] skipped, with the call inferred before them. */
    private fun visitDeferred(deferred: Set<FirExpression>) {
      deferred.forEach { it.accept(this) }
    }

    /**
     * Whether the backend hoists the lambda argument into a file-level singleton
     * (`ComposerLambdaMemoization`): a composable Unit-returning lambda that captures nothing,
     * passed to a non-inlined parameter outside a public inline function's scope. The backend reads
     * singletons after their call site, so the deferred body still finds the call unbound.
     */
    private fun isSingletonizable(
        lambda: FirAnonymousFunction,
        callee: FirCallableSymbol<*>,
        argIndex: Int,
    ): Boolean {
      if (!isComposableFunction(lambda)) return false
      if (lambda.returnTypeRef.coneTypeOrNull?.let { expand(it).classId != UNIT } != false) {
        return false
      }
      if (publicInlineDepth > 0) return false
      if (isInlineLambdaTarget(callee, argIndex)) return false
      return !lambdaCapturesOuterValues(lambda)
    }

    /** Whether the argument is passed to an inlined parameter of an inline call. */
    private fun isInlineLambdaTarget(callee: FirCallableSymbol<*>, argIndex: Int): Boolean {
      val function = runCatching { callee.fir as? FirFunction }.getOrNull() ?: return true
      if (!function.status.isInline) return false
      val paramIndex = argIndex - valueParameterOffset(callee)
      if (paramIndex < 0) return false
      val parameter = function.valueParameters.getOrNull(paramIndex) ?: return true
      return !parameter.isNoinline
    }

    private fun visitUnknownContext(
        expression: FirExpression,
        owner: FirFunction,
        unknownParameterType: ConeKotlinType?,
    ) {
      val visitor = this
      expression.accept(
          object : FirVisitorVoid() {
            override fun visitElement(element: FirElement) {
              when (element) {
                // Code that cannot call composables passes on only the composable values the
                // lambda reads.
                is FirAnonymousFunctionExpression ->
                    if (!inNonComposableCode() || readsComposableValue(element)) {
                      markIncomplete(owner)
                      if (unknownParameterType != null) {
                        recordStandInTypeReferences(owner, unknownParameterType)
                      }
                      element.anonymousFunction.receiverParameter?.typeRef?.coneTypeOrNull?.let {
                        recordStandInTypeReferences(owner, it)
                      }
                      recordUnknownReferencesInSkippedSubtree(owner, element)
                    }
                is FirQualifiedAccessExpression,
                is FirAnonymousObjectExpression,
                is FirDeclaration -> element.accept(visitor)
                else -> element.acceptChildren(this)
              }
            }
          },
      )
    }
  }

  /** Whether [lambda] reads a value of a type that holds a composable lambda. */
  fun readsComposableValue(lambda: FirAnonymousFunctionExpression): Boolean {
    var found = false
    lambda.anonymousFunction.body?.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (found) return
            val symbol =
                ((element as? FirQualifiedAccessExpression)?.calleeReference
                        as? FirResolvedNamedReference)
                    ?.resolvedSymbol as? FirVariableSymbol<*>
            recordRead(symbol)
            if (symbol != null && isOrHasComposableLambda(symbol.resolvedReturnType)) {
              found = true
              return
            }
            element.acceptChildren(this)
          }
        },
    )
    return found
  }

  // --- Inference nodes, mirroring ComposableTargetAnnotationsTransformer -----------------------

  private abstract inner class Node {
    abstract val element: Any
    abstract val kind: NodeKind
    abstract val function: InferenceFunction?
    open val referenceContainer: Node?
      get() = null

    open fun parameterIndex(node: Node): Int = -1

    open fun isOverlyWide(): Boolean = function?.isOverlyWide() == true

    override fun hashCode(): Int = element.hashCode() * 31

    override fun equals(other: Any?): Boolean = other is Node && other.element == element
  }

  private inner class FunctionDeclarationNode(override val element: FirFunction) : Node() {
    override val kind: NodeKind
      get() = NodeKind.Function

    override val function: InferenceFunction = DeclarationFunction(element.symbol)
    override val referenceContainer: Node?
      get() = this.takeIf { hasBody(element) }
  }

  private inner class FunctionExpressionNode(override val element: FirAnonymousFunctionExpression) :
      Node() {
    // The inferencer treats lambda and expression arguments alike except that only lambdas capture.
    override val kind: NodeKind
      get() =
          if (element.anonymousFunction in nonCapturing) NodeKind.Expression else NodeKind.Lambda

    override val function: InferenceFunction = DeclarationFunction(element.anonymousFunction.symbol)
    override val referenceContainer: Node
      get() = FunctionDeclarationNode(element.anonymousFunction)
  }

  private inner class CallExpressionNode(override val element: FirExpression) : Node() {
    override val kind: NodeKind
      get() = NodeKind.Expression

    override val function: InferenceFunction = TypeFunction(element.resolvedType)
  }

  private sealed class CallArgument {
    data class Expr(val expression: FirExpression) : CallArgument()

    data class Default(
        val call: FirQualifiedAccessExpression,
        val index: Int,
        val type: ConeKotlinType?,
    ) : CallArgument()
  }

  private inner class DefaultArgumentNode(
      call: FirQualifiedAccessExpression,
      index: Int,
      type: ConeKotlinType?,
  ) : Node() {
    override val element: Any = Pair(call, index)
    override val kind: NodeKind
      get() = NodeKind.Expression

    override val function: InferenceFunction =
        if (type != null) TypeFunction(type)
        else
            object : InferenceFunction() {
              override val schemeIsUpdatable: Boolean
                get() = false

              override fun updateScheme(scheme: Scheme) {}

              override fun toDeclaredScheme(defaultTarget: Item): Scheme = Scheme(defaultTarget)
            }
  }

  private inner class ElementExpressionNode(override val element: FirExpression) : Node() {
    override val kind: NodeKind
      get() = NodeKind.Expression

    override val function: InferenceFunction = TypeFunction(element.resolvedType)
  }

  private inner class UnknownElementNode(override val element: FirElement) : Node() {
    override val kind: NodeKind
      get() = NodeKind.Expression

    override val function: InferenceFunction?
      get() = null
  }

  private inner class VariableNode(override val element: FirElement, val type: ConeKotlinType) :
      Node() {
    override val kind: NodeKind
      get() = NodeKind.Variable

    override val function: InferenceFunction
      get() = TypeFunction(type)
  }

  private inner class CallTargetNode(
      override val element: FirQualifiedAccessExpression,
      callee: FirCallableSymbol<*>,
  ) : Node() {
    override fun equals(other: Any?): Boolean = other is CallTargetNode && super.equals(other)

    override fun hashCode(): Int = super.hashCode() * 31

    override val kind: NodeKind
      get() = NodeKind.Function

    private val wrappedMember =
        defaultImplsMember(callee) ?: callee.takeIf { callsLibraryDefaultImpls(it) }

    val callsWrapper: Boolean
      get() = wrappedMember != null && fileOf[wrappedMember.unwrapFakeOverrides()] == null

    override val function: InferenceFunction =
        when {
          wrappedMember != null -> CallTypeFunction(element, wrappedMember)
          hasSchemeNow(callee) -> DeclarationFunction(callee)
          else -> CallTypeFunction(element, callee)
        }

    override val referenceContainer: Node? =
        if (wrappedMember != null || isGenericFunction(callee)) null
        else
            sourceFunctionOf(callee)
                ?.takeIf { hasBody(it) && it.typeParameters.isEmpty() }
                ?.let { FunctionDeclarationNode(it) }
  }

  private inner class ResolvedParameterNode(
      override val element: FirExpression,
      override val function: InferenceFunction,
      val container: Node,
      val index: Int,
  ) : Node() {
    override val kind: NodeKind
      get() = NodeKind.ParameterReference

    override fun parameterIndex(node: Node): Int = if (node.function == function) index else -1

    override val referenceContainer: Node
      get() = container

    override fun equals(other: Any?): Boolean =
        other is ResolvedParameterNode && other.element == element

    override fun hashCode(): Int = element.hashCode() * 31 + 103
  }

  private fun inferenceNodeOf(element: FirElement): Node {
    (element as? FirExpression)?.let(::functionTypeConversionArgument)?.let {
      // A lambda converted to a composable `fun interface` becomes an object of its own, as
      // Compose lowers it: its applier binds nothing where it is converted.
      if (isSamComposable((element as FirExpression).resolvedType)) {
        return ElementExpressionNode(element)
      }
      return inferenceNodeOf(it)
    }
    return when (element) {
      is FirFunction -> FunctionDeclarationNode(element)
      is FirAnonymousFunctionExpression -> FunctionExpressionNode(element)
      is FirWrappedArgumentExpression -> inferenceNodeOf(element.expression)
      is FirTypeOperatorCall ->
          element.argumentList.arguments.firstOrNull()?.let { inferenceNodeOf(it) }
              ?: ElementExpressionNode(element)
      is FirSmartCastExpression -> inferenceNodeOf(element.originalExpression)
      is FirFunctionCall -> CallExpressionNode(element)
      is FirExpression -> ElementExpressionNode(element)
      else -> UnknownElementNode(element)
    }
  }

  /** Resolves references to tracked composable-lambda parameters and local variables. */
  private fun resolveExpressionOrNull(expression: FirExpression): Node? =
      when (val e = unwrap(expression)) {
        is FirTypeOperatorCall ->
            if (e.operation == FirOperation.AS) {
              e.argumentList.arguments.firstOrNull()?.let { resolveExpressionOrNull(it) }
            } else null
        is FirSmartCastExpression -> resolveExpressionOrNull(e.originalExpression)
        // The backend infers through `!!` as through any generic call that returns its argument.
        is FirCheckNotNullCall ->
            e.argumentList.arguments.firstOrNull()?.let { resolveExpressionOrNull(it) }
        is FirCheckedSafeCallSubject -> safeCallSubjects[e]
        // `this` of a composable extension receiver, as the backend reads its receiver parameter.
        is FirThisReceiverExpression ->
            e.calleeReference.boundSymbol?.let { parameterReference(e, it) }
        is FirPropertyAccessExpression -> {
          val reference = e.calleeReference
          val symbol =
              (reference as? FirResolvedNamedReference)
                  ?.takeUnless { it is FirResolvedErrorReference }
                  ?.resolvedSymbol
          when (symbol) {
            is FirValueParameterSymbol -> parameterReference(e, symbol)
            is FirPropertySymbol -> variableDeclarations[symbol]
            else -> null
          }
        }
        else -> null
      }

  /** A read of [parameter], when it is a composable-lambda position of a declaration inferred. */
  private fun parameterReference(expression: FirExpression, parameter: FirBasedSymbol<*>): Node? =
      parameterOwners[parameter]?.let { (function, index) ->
        ResolvedParameterNode(
            expression,
            DeclarationFunction(function.symbol),
            FunctionDeclarationNode(function),
            index,
        )
      }

  // --- Scheme construction -------------------------------------------------------------------

  private abstract inner class InferenceFunction {
    abstract val schemeIsUpdatable: Boolean

    abstract fun updateScheme(scheme: Scheme)

    abstract fun toDeclaredScheme(defaultTarget: Item = Open(0)): Scheme

    open fun isOverlyWide(): Boolean = false
  }

  private inner class DeclarationFunction(val symbol: FirCallableSymbol<*>) : InferenceFunction() {
    override val schemeIsUpdatable: Boolean
      get() = true

    override fun updateScheme(scheme: Scheme) {
      inferredSchemes[symbol] = scheme
    }

    override fun toDeclaredScheme(defaultTarget: Item): Scheme =
        writtenScheme(symbol)?.takeIf { it.parameters.isNotEmpty() }
            ?: declaredInferredScheme(symbol)
            ?: declarationScheme(symbol, defaultTarget)

    override fun hashCode(): Int = symbol.hashCode() * 31

    override fun equals(other: Any?): Boolean =
        other is DeclarationFunction && other.symbol == symbol
  }

  /** A property write as the setter call the backend sees: it gives no value. */
  private inner class AssignmentNode(override val element: FirVariableAssignment) : Node() {
    override val kind: NodeKind
      get() = NodeKind.Expression

    override val function: InferenceFunction = TypeFunction(session.builtinTypes.unitType.coneType)
  }

  /** The setter a property write calls ([InferenceVisitor.handleAssignment]). */
  private inner class SetterTargetNode(
      private val assignment: FirVariableAssignment,
      setter: FirCallableSymbol<*>,
      valueType: ConeKotlinType,
  ) : Node() {
    override val element: Any
      get() = assignment.lValue

    override fun equals(other: Any?): Boolean = other is SetterTargetNode && super.equals(other)

    override fun hashCode(): Int = super.hashCode() * 37

    override val kind: NodeKind
      get() = NodeKind.Function

    override val function: InferenceFunction = SetterCallFunction(setter, valueType)
  }

  /** The scheme of a call to another module's setter, from the type of the value it stores. */
  private inner class SetterCallFunction(
      private val setter: FirCallableSymbol<*>,
      private val valueType: ConeKotlinType,
  ) : InferenceFunction() {
    override val schemeIsUpdatable: Boolean
      get() = false

    override fun updateScheme(scheme: Scheme) {}

    override fun toDeclaredScheme(defaultTarget: Item): Scheme {
      val target =
          annotationTarget(annotationsOf(setter)).let {
            if (it === UNSPECIFIED) defaultTarget else it
          }
      return Scheme(target, listOf(typeScheme(valueType, defaultTarget)), null)
    }
  }

  /** The scheme of a call to a callee without a declared scheme, from the substituted types. */
  private inner class CallTypeFunction(
      private val call: FirQualifiedAccessExpression,
      private val callee: FirCallableSymbol<*>,
  ) : InferenceFunction() {
    override val schemeIsUpdatable: Boolean
      get() = false

    override fun updateScheme(scheme: Scheme) {}

    override fun toDeclaredScheme(defaultTarget: Item): Scheme {
      val target =
          annotationTarget(annotationsOf(callee)).let {
            if (it === UNSPECIFIED) defaultTarget else it
          }
      val arguments = targetArguments(call, callee)
      val parameterDefault = if (callsDefaultImpls(callee)) UNSPECIFIED else defaultTarget
      val parameters =
          when {
            takenAsAnnotated(callee) -> emptyList()
            callsLibraryDefaultImpls(callee) -> defaultWrapperParameters(callee)
            else ->
                arguments
                    .filterNotNull()
                    .map { unwrap(it).resolvedType }
                    .filter { isOrHasComposableLambda(it) }
                    .map { typeScheme(it, parameterDefault) }
          }
      val callType = call.resolvedType
      val result =
          if (isOrHasComposableLambda(callType)) typeScheme(callType, defaultTarget) else null
      return Scheme(target, parameters, result)
    }

    override fun isOverlyWide(): Boolean = hasOverlyWideParameters(callee)
  }

  private inner class TypeFunction(private val type: ConeKotlinType) : InferenceFunction() {
    override val schemeIsUpdatable: Boolean
      get() = false

    override fun updateScheme(scheme: Scheme) {}

    override fun toDeclaredScheme(defaultTarget: Item): Scheme = typeScheme(type, defaultTarget)
  }

  private fun declaredInferredScheme(symbol: FirBasedSymbol<*>): Scheme? {
    val annotations = annotationsOf(symbol)
    val scheme =
        annotations
            .firstOrNull { classIdOf(it) == COMPOSABLE_INFERRED_TARGET }
            ?.let { stringArgument(it, SCHEME) } ?: return null
    val constraints = annotations.firstOrNull {
      classIdOf(it) == COMPOSABLE_INFERRED_TARGET_CONSTRAINTS
    }
    return inferredSchemeCompat(
        scheme,
        constraints?.let { stringArgument(it, POSITIONAL) },
        constraints?.let { stringArgument(it, INDEXED) },
    ) {
      parseScheme(it)
    }
  }

  private fun declarationScheme(symbol: FirCallableSymbol<*>, defaultTarget: Item): Scheme {
    var target = writtenScheme(symbol)?.target ?: annotationTarget(annotationsOf(symbol))
    if (target === UNSPECIFIED) {
      val file = fileOf[symbol]
      target = if (file == null) defaultTarget else annotationTarget(file.annotations)
    }
    val source = sourceFunctionOf(symbol)
    val effectiveDefault = if (source == null || !hasBody(source)) defaultTarget else UNSPECIFIED
    val returnType = expand(symbol.resolvedReturnType)
    val result =
        if (isOrHasComposableLambda(returnType)) typeScheme(returnType, effectiveDefault) else null
    val parameters =
        targetParameters(symbol)
            .map { it.second }
            .filter { isOrHasComposableLambda(it) }
            .map { parameterScheme(it, effectiveDefault) }
    // The backend merges the scheme of the last overridden declaration, but computes it from the
    // overriding declaration itself (InferenceFunctionDeclaration.toScheme reads `function`), so
    // the merge does not change the scheme.
    return Scheme(target, parameters, result)
  }

  private fun Scheme.unwrittenPositions(): Int =
      (if ((target as? Open)?.index == 0) 1 else 0) +
          parameters.sumOf { it.unwrittenPositions() } +
          (result?.unwrittenPositions() ?: 0)

  private fun parameterScheme(type: ConeKotlinType, defaultTarget: Item): Scheme {
    if (type in ignoredTypes) return typeScheme(type, defaultTarget)
    val samAnnotations = samOwnerOf(type)?.let { annotationsOf(it) }.orEmpty()
    val target =
        annotationTarget(expand(type).customAnnotations + samAnnotations).let {
          if (it === UNSPECIFIED) defaultTarget else it
        }
    return typeScheme(type, target)
  }

  private fun typeScheme(
      rawType: ConeKotlinType,
      defaultTarget: Item,
      ignoreAppliers: Boolean = rawType in ignoredTypes,
  ): Scheme =
      walkSchemeType(rawType) { type, parameters, result ->
        val target =
            (if (ignoreAppliers) UNSPECIFIED else annotationTarget(type.customAnnotations)).let {
              if (it === UNSPECIFIED) defaultTarget else it
            }
        Scheme(target, parameters, result)
      }

  /**
   * The positions [typeScheme] reads in [rawType], folded by [build]: the type as expanded, and,
   * for a scheme function type, each of its type arguments that is or holds a composable lambda,
   * the parameters before the result, walked the same way. [typeScheme] and [maskingOf] both walk
   * with it, so what an ignored declaration's position type masks is what [maskingOf] reports.
   */
  private fun <T> walkSchemeType(
      rawType: ConeKotlinType,
      build: (type: ConeKotlinType, parameters: List<T>, result: T?) -> T,
  ): T {
    val type = expand(rawType)
    val typeArguments: List<ConeTypeProjection> =
        if (isSchemeFunctionType(type)) type.typeArguments.toList() else emptyList()

    fun valueOf(argument: ConeTypeProjection): T? =
        (argument as? ConeKotlinTypeProjection)
            ?.type
            ?.takeIf { isOrHasComposableLambda(it) }
            ?.let { walkSchemeType(it, build) }

    val parameters = typeArguments.take(maxOf(0, typeArguments.size - 1)).mapNotNull { valueOf(it) }
    val result = typeArguments.lastOrNull()?.let { valueOf(it) }
    return build(type, parameters, result)
  }

  /**
   * What ignoring a declaration whose position type is [type] can mask: the declaration's
   * `ignoredTypes` entry suppresses the appliers on every position [walkSchemeType] reaches in it
   * ([typeScheme]), and a SAM's applier ([parameterScheme], [declaresApplier]).
   * [TypeMasking.UNCLASSIFIABLE] for a position whose type the walk does not model.
   */
  fun maskingOf(type: ConeKotlinType): TypeMasking {
    var unclassifiable = false
    val masks =
        walkSchemeType<Boolean>(type) { position, parameters, result ->
          if (
              position.hasError() ||
                  (position !is ConeClassLikeType && position !is ConeTypeParameterType)
          ) {
            unclassifiable = true
          }
          annotationTarget(position.customAnnotations) !== UNSPECIFIED ||
              parameters.any { it } ||
              result == true
        }
    val samMasks =
        samOwnerOf(type)?.let {
          annotationTarget(it.resolvedAnnotationsWithArguments) !== UNSPECIFIED
        } == true
    return when {
      unclassifiable -> TypeMasking.UNCLASSIFIABLE
      masks || samMasks -> TypeMasking.APPLIERS
      else -> TypeMasking.NOTHING
    }
  }

  /**
   * [type]'s scheme as a parameter position reads it, its appliers read or, as for an ignored
   * declaration's position type, ignored ([ignored]), under a default target no annotation names:
   * what [maskingOf] predicts the difference of.
   */
  fun positionScheme(type: ConeKotlinType, ignored: Boolean): String {
    val default = Token("<default>")
    return (if (ignored) typeScheme(type, default, ignoreAppliers = true)
        else parameterScheme(type, default))
        .serializeCompat()
  }

  private fun annotationTarget(annotations: List<FirAnnotation>): Item =
      annotationTargetCompat(applierAnnotationReads(annotations), UNSPECIFIED) {
        annotations
            .firstOrNull { classIdOf(it) == COMPOSABLE_TARGET }
            ?.let { annotation -> stringArgument(annotation, APPLIER)?.let { Token(it) } }
            ?: annotations
                .firstOrNull { classIdOf(it) == COMPOSABLE_OPEN_TARGET }
                ?.let { annotation -> intArgument(annotation, INDEX)?.let { Open(it) } }
            ?: annotations
                .firstOrNull { isTargetMarked(it) }
                ?.let { classIdOf(it)?.asSingleFqName()?.asString()?.let { name -> Token(name) } }
            ?: UNSPECIFIED
      }

  private fun applierAnnotationReads(
      annotations: List<FirAnnotation>,
  ): List<ApplierAnnotationRead> = annotations.mapNotNull {
    when {
      classIdOf(it) == COMPOSABLE_TARGET ->
          ApplierAnnotationRead.Target(stringArgument(it, APPLIER))
      classIdOf(it) == COMPOSABLE_OPEN_TARGET ->
          ApplierAnnotationRead.OpenTarget(intArgument(it, INDEX))
      isTargetMarked(it) ->
          ApplierAnnotationRead.Marked(classIdOf(it)?.asSingleFqName()?.asString())
      else -> null
    }
  }

  /**
   * Reads a `@ComposableInferredTarget` scheme in the format the Compose compiler writes: `[target
   * (* | [parameter]...) (:result)?]`, where the target is an applier name (quoted when it holds
   * other characters), an index, or `_`. The backend's reader is internal to its module.
   */
  private fun parseScheme(value: String): Scheme? {
    var i = 0
    fun peek(): Char = if (i < value.length) value[i] else '\u0000'
    fun item(): Item? =
        when {
          peek() == '_' -> Open(-1).also { i++ }
          peek().isDigit() -> {
            val start = i
            while (peek().isDigit()) i++
            value.substring(start, i).toIntOrNull()?.let { Open(it) }
          }
          peek() == '"' -> {
            i++
            val token = StringBuilder()
            while (peek() != '"') {
              if (peek() == '\\') i++
              if (peek() == '\u0000') return null
              token.append(peek())
              i++
            }
            i++
            Token(token.toString())
          }
          peek().isLetter() -> {
            val start = i
            while (peek().isLetterOrDigit() || peek() == '.' || peek() == '_' || peek() == '$') i++
            Token(value.substring(start, i))
          }
          else -> null
        }
    fun scheme(): Scheme? {
      if (peek() != '[') return null
      i++
      val target = item() ?: return null
      val anyParameters = peek() == '*'
      val parameters = ArrayList<Scheme>()
      if (anyParameters) i++ else while (peek() == '[') parameters += scheme() ?: return null
      var result: Scheme? = null
      if (peek() == ':') {
        i++
        result = scheme() ?: return null
      }
      if (peek() != ']') return null
      i++
      return Scheme(target, parameters, result, anyParameters)
    }
    return scheme()?.takeIf { i == value.length }
  }

  /** No applier annotation; the backend's `Item.isUnspecified`, which is internal to its module. */
  private val UNSPECIFIED = Open(-1, isUnspecified = true)

  // --- Predicates, mirroring the backend's checks on lowered IR --------------------------------

  /**
   * The scheme the backend has written to an in-module declaration so far. It annotates a
   * declaration each time inference refines its scheme, and later checks read those annotations: a
   * generic callee visited before the call contributes its inferred scheme, one visited after
   * contributes only the call's argument types.
   */
  private fun writtenScheme(symbol: FirBasedSymbol<*>): Scheme? =
      inferredSchemes[symbol]?.takeIf {
        it.parameters.isNotEmpty() || isWrittenTargetCompat(it.target)
      }

  private fun hasSchemeNow(symbol: FirBasedSymbol<*>): Boolean =
      hasSchemeSpecified(symbol) || writtenScheme(symbol) != null

  private fun hasSchemeSpecified(symbol: FirBasedSymbol<*>): Boolean =
      annotationsOf(symbol).any {
        val classId = classIdOf(it)
        classId == COMPOSABLE_TARGET ||
            classId == COMPOSABLE_OPEN_TARGET ||
            classId == COMPOSABLE_INFERRED_TARGET ||
            isTargetMarked(it)
      }

  /** Whether [function] is composable: annotated, or a lambda of a composable function type. */
  fun isComposableFunction(function: FirFunction): Boolean =
      hasComposableAnnotation(function.symbol) ||
          (function is FirAnonymousFunction &&
              function.typeRef.coneTypeOrNull?.let { isComposableFunctionType(it) } == true)

  /**
   * Whether the lambda references a value declared outside it, as `ComposerLambdaMemoization`
   * counts captures: a value parameter or local resolves to its declaration, while a call to a
   * local function or the construction of a local class always captures. Unresolved references
   * cannot be values declared outside, so they capture nothing.
   */
  private fun lambdaCapturesOuterValues(lambda: FirAnonymousFunction): Boolean {
    val declared = HashSet<FirBasedSymbol<*>>()
    lambda.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            when (element) {
              is FirValueParameter -> declared += element.symbol
              // The lambda's own extension receiver, which `this` binds to.
              is FirReceiverParameter -> declared += element.symbol
              is FirProperty -> declared += element.symbol
              is FirFunction -> declared += element.symbol
              is FirClass -> declared += element.symbol
              else -> {}
            }
            element.acceptChildren(this)
          }
        },
    )
    var captures = false
    lambda.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (captures) return
            when (element) {
              is FirThisReceiverExpression -> {
                val bound: FirBasedSymbol<*>? = element.calleeReference.boundSymbol
                if (bound == null || bound !in declared) captures = true
              }
              is FirSuperReceiverExpression -> captures = true
              is FirPropertyAccessExpression -> captures = captures || capturesValue(element)
              is FirFunctionCall -> captures = captures || capturesLocal(element)
              is FirCallableReferenceAccess ->
                  captures = captures || capturesValue(element) || capturesLocal(element)
              else -> {}
            }
            element.acceptChildren(this)
          }

          private fun capturesValue(access: FirQualifiedAccessExpression): Boolean {
            val symbol =
                (access.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
                    ?: return false
            return symbol is FirValueParameterSymbol && symbol !in declared ||
                symbol is FirPropertySymbol && symbol.isLocalCallable() && symbol !in declared
          }

          private fun capturesLocal(access: FirQualifiedAccessExpression): Boolean {
            val symbol =
                (access.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
                    ?: return false
            return symbol is FirNamedFunctionSymbol && symbol.isLocalCallable() ||
                symbol is FirConstructorSymbol && symbol.callableId?.classId?.isLocal == true
          }
        },
    )
    return captures
  }

  private fun hasComposableParameter(symbol: FirCallableSymbol<*>): Boolean =
      targetParameters(symbol).any { (_, type) ->
        isComposableLambda(type) || isSamComposable(type)
      }

  private fun hasOverlyWideParameters(symbol: FirCallableSymbol<*>): Boolean =
      targetParameters(symbol).any { (_, type) ->
        val bound = type.lowerBoundIfFlexible()
        bound.isAny || bound.isNullableAny
      }

  private fun hasOpenTypeParameters(symbol: FirCallableSymbol<*>): Boolean =
      targetParameters(symbol).any { (_, type) ->
        val bound = type.lowerBoundIfFlexible()
        bound is ConeTypeParameterType ||
            (bound is ConeDefinitelyNotNullType && bound.original is ConeTypeParameterType)
      }

  /**
   * Whether [function]'s code calls one of its context or value parameters whose type does not
   * resolve here, as `body()` does: the parameter can then be a composable lambda the declaration's
   * scheme lacks.
   */
  private fun callsUnresolvedParameter(function: FirFunction): Boolean {
    val unresolved =
        (function.contextParameters + function.valueParameters)
            .filter { it.returnTypeRef.coneTypeOrNull?.hasError() == true }
            .map { it.symbol }
            .toSet()
    if (unresolved.isEmpty()) return false
    val names = unresolved.map { it.name }.toSet()
    var calls = false
    function.body?.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (calls) return
            if (element is FirFunctionCall) {
              val receiver =
                  element.explicitReceiver?.let { unwrap(it) } as? FirPropertyAccessExpression
              val receiverSymbol =
                  (receiver?.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
              if (receiverSymbol in unresolved || element.calleeReference.name in names) {
                calls = true
                return
              }
            }
            element.acceptChildren(this)
          }
        },
    )
    return calls
  }

  private fun signatureHasErrors(symbol: FirCallableSymbol<*>): Boolean =
      symbol.resolvedReturnType.hasError() ||
          targetParameters(symbol).any { (_, type) -> type.hasError() }

  private fun isGenericFunction(callee: FirCallableSymbol<*>): Boolean =
      callee.typeParameterSymbols.isNotEmpty() ||
          callee.dispatchReceiverType?.typeArguments?.isNotEmpty() == true

  /** The backend's `isInvoke`: an `invoke` of a function type, or any call through `invoke`. */
  private fun isInvoke(call: FirFunctionCall, callee: FirCallableSymbol<*>): Boolean {
    if (call is FirImplicitInvokeCall) return true
    if (callee.name != OperatorNameConventions.INVOKE) return false
    val owner = callee.callableId?.classId ?: return false
    return isKotlinFunctionClass(owner) || isComposableFunctionClass(owner)
  }

  private fun isExcluded(callee: FirCallableSymbol<*>): Boolean {
    val callableId = callee.callableId ?: return false
    val property = (callee as? FirPropertyAccessorSymbol)?.propertySymbol?.callableId
    return property == CURRENT_COMPOSER || callableId == COMPOSABLE_LAMBDA
  }

  /** Whether the backend counts the argument in `infer.visitCall`, or null if unknowable here. */
  private fun includeArgument(expression: FirExpression, parameterType: ConeKotlinType?): Boolean? {
    if (
        expression is FirAnonymousFunctionExpression &&
            isComposableFunction(expression.anonymousFunction)
    ) {
      return true
    }
    if (isComposableParameterReference(expression)) return true
    val parameterKnown = parameterType != null && !parameterType.isUnknown()
    if (isBlockLike(expression) || isNullLiteral(expression)) {
      return if (parameterKnown) isOrHasComposableLambda(parameterType!!) else null
    }
    val type = expression.resolvedType
    if (type.isUnknown()) {
      // The argument's real type is unknown, but it can only be a composable lambda where the
      // parameter accepts one.
      return if (parameterKnown && !mayHoldComposableLambda(parameterType!!)) false else null
    }
    return isOrHasComposableLambda(type)
  }

  private fun mayHoldComposableLambda(parameterType: ConeKotlinType): Boolean {
    val bound = expand(parameterType)
    return isOrHasComposableLambda(bound) ||
        bound.isAny ||
        bound.isNullableAny ||
        bound.contains { it is ConeTypeParameterType }
  }

  private fun isComposableParameterReference(expression: FirExpression): Boolean {
    val access = expression as? FirPropertyAccessExpression ?: return false
    val symbol =
        (access.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
            as? FirValueParameterSymbol ?: return false
    if (parameterOwners[symbol] == null) return false
    val type = symbol.resolvedReturnType
    return isComposableLambda(type) || isSamComposable(type)
  }

  /** Expressions the backend sees as an `IrBlock` (safe calls, elvis, `when` with a subject). */
  private fun isBlockLike(expression: FirExpression): Boolean =
      expression is FirSafeCallExpression ||
          expression is FirElvisExpression ||
          expression is FirBlock ||
          (expression is FirWhenExpression && expression.subjectVariable != null)

  private fun isNullLiteral(expression: FirExpression): Boolean =
      expression is FirLiteralExpression && expression.value == null

  private fun isOrHasComposableLambda(rawType: ConeKotlinType): Boolean {
    // A stand-in, or a type alias the classpath lacks, holds nothing the backend could see here.
    if (
        listOfNotNull(rawType.abbreviatedType, rawType).any { part ->
          part.classId?.let { isStandInClass(it) } == true
        }
    ) {
      return false
    }
    val type = expand(rawType)
    return isComposableLambda(type) ||
        isSamComposable(type) ||
        type.typeArguments.any {
          (it as? ConeKotlinTypeProjection)?.type?.let { arg -> isOrHasComposableLambda(arg) } ==
              true
        }
  }

  /**
   * The backend's `isComposableLambda` on lowered types: a composable function type (lowered to
   * `FunctionN<..., Composer, Int, R>`), `ComposableLambda`, or any type with a `Composer` type
   * argument.
   */
  private fun isComposableLambda(rawType: ConeKotlinType): Boolean {
    val type = expand(rawType)
    val classId = type.classId
    if (classId == COMPOSABLE_LAMBDA_TYPE) return true
    if (
        type.typeArguments.any {
          (it as? ConeKotlinTypeProjection)?.type?.let { arg -> expand(arg).classId } == COMPOSER
        }
    ) {
      return true
    }
    return isComposableFunctionType(type)
  }

  /** `@Composable (..) -> R`: a Compose function-type kind, or a function type annotated so. */
  private fun isComposableFunctionType(rawType: ConeKotlinType): Boolean {
    val type = expand(rawType)
    val classId = type.classId ?: return false
    if (isComposableFunctionClass(classId) || isKComposableFunctionClass(classId)) return true
    return (isKotlinFunctionClass(classId) || isKFunctionClass(classId)) &&
        type.customAnnotations.any { classIdOf(it) == COMPOSABLE }
  }

  /** Function types whose type arguments make up a scheme (the backend's `IrType.isFunction`). */
  private fun isSchemeFunctionType(type: ConeKotlinType): Boolean {
    val classId = type.classId ?: return false
    return isKotlinFunctionClass(classId) || isComposableFunctionClass(classId)
  }

  private fun isSamComposable(type: ConeKotlinType): Boolean =
      samOwnerOf(type)?.let { hasComposableAnnotation(it) } == true

  private fun samOwnerOf(type: ConeKotlinType): FirNamedFunctionSymbol? {
    val expanded = expand(type)
    val classSymbol = expanded.toRegularClassSymbol(session)
    if (classSymbol == null) {
      recordMissing(expanded.classId)
      return null
    }
    // Its kind is read, and a `fun interface`'s abstract member too.
    recordRead(classSymbol)
    if (classSymbol.classKind != ClassKind.INTERFACE || !classSymbol.resolvedStatus.isFun) {
      return null
    }
    return classSymbol.declarationSymbols.filterIsInstance<FirNamedFunctionSymbol>().singleOrNull {
      it.resolvedStatus.modality == Modality.ABSTRACT
    }
  }

  private fun isTargetMarked(annotation: FirAnnotation): Boolean {
    val classId = classIdOf(annotation) ?: return false
    if (classId == COMPOSABLE || classId == COMPOSABLE_TARGET) return false
    val annotationClass =
        expand(annotation.annotationTypeRef.coneTypeOrNull ?: return false)
            .toRegularClassSymbol(session)
    if (annotationClass == null) {
      recordMissing(classId)
      return false
    }
    recordRead(annotationClass)
    return annotationClass.resolvedAnnotationClassIds.any { it == COMPOSABLE_TARGET_MARKER }
  }

  // --- FIR helpers ---------------------------------------------------------------------------

  /**
   * Context parameters, then the extension receiver, then value parameters: the backend's
   * `targetParameters`, every parameter but the dispatch receiver in IR order.
   */
  private fun targetParameters(
      symbol: FirCallableSymbol<*>,
  ): List<Pair<FirBasedSymbol<*>, ConeKotlinType>> {
    val result = ArrayList<Pair<FirBasedSymbol<*>, ConeKotlinType>>()
    for (parameter in contextParametersOf(symbol)) result +=
        parameter to parameter.resolvedReturnType
    receiverTypeOf(symbol)?.let { receiver ->
      result += (receiverOwnerOf(symbol).receiverParameterSymbol ?: symbol) to receiver
    }
    if (symbol is FirFunctionSymbol<*>) {
      for (parameter in symbol.valueParameterSymbols) result +=
          parameter to parameter.resolvedReturnType
    }
    return result
  }

  /** An accessor's extension receiver belongs to its property: `this` in its body binds to it. */
  private fun receiverOwnerOf(symbol: FirCallableSymbol<*>): FirCallableSymbol<*> =
      if (symbol is FirPropertyAccessorSymbol) symbol.propertySymbol else symbol

  private fun receiverTypeOf(symbol: FirCallableSymbol<*>): ConeKotlinType? =
      receiverOwnerOf(symbol).resolvedReceiverType

  /** An accessor's context parameters belong to its property. */
  private fun contextParametersOf(symbol: FirCallableSymbol<*>): List<FirValueParameterSymbol> =
      if (symbol is FirPropertyAccessorSymbol) symbol.propertySymbol.contextParameterSymbols
      else symbol.contextParameterSymbols

  /** The number of [symbol]'s [targetParameters] before its value parameters. */
  private fun valueParameterOffset(symbol: FirCallableSymbol<*>): Int =
      contextParametersOf(symbol).size + (if (receiverTypeOf(symbol) != null) 1 else 0)

  private fun targetParameterTypes(symbol: FirCallableSymbol<*>): List<ConeKotlinType?> =
      targetParameters(symbol).map { it.second }

  /** The types [function]'s [targetParameters] are written with, in that order. */
  private fun targetTypeRefs(function: FirFunction): List<FirTypeRef> =
      function.contextParameters.map { it.returnTypeRef } +
          listOfNotNull(function.receiverParameter?.typeRef) +
          function.valueParameters.map { it.returnTypeRef }

  /**
   * The positions of [callee]'s value parameters with a default value in [targetArguments]'s order,
   * the vararg excluded: a call leaves them out only to pass that value.
   */
  private fun defaultedPositions(callee: FirCallableSymbol<*>): Set<Int> {
    val function = callee as? FirFunctionSymbol<*> ?: return emptySet()
    val offset = valueParameterOffset(callee)
    return function.valueParameterSymbols
        .withIndex()
        .filter { (_, parameter) -> parameter.hasDefaultValue && !parameter.isVararg }
        .mapTo(HashSet()) { it.index + offset }
  }

  /**
   * One argument per [targetParameters] position of [callee]: the context arguments, the extension
   * receiver, then the value arguments (null when defaulted).
   */
  private fun targetArguments(
      call: FirQualifiedAccessExpression,
      callee: FirCallableSymbol<*>,
  ): List<FirExpression?> {
    val result = ArrayList<FirExpression?>()
    contextParametersOf(callee).indices.mapTo(result) { call.contextArguments.getOrNull(it) }
    if (receiverTypeOf(callee) != null) result += call.extensionReceiver
    val function = callee as? FirFunctionSymbol<*> ?: return result
    if (call !is FirFunctionCall) return result
    val mapping = call.resolvedArgumentMapping
    val byParameter = HashMap<FirValueParameterSymbol, FirExpression>()
    mapping?.forEach { (argument, parameter) ->
      byParameter.putIfAbsent(parameter.symbol, argument)
    }
    val byName = HashMap<Name, FirExpression>()
    mapping?.forEach { (argument, parameter) -> byName.putIfAbsent(parameter.name, argument) }
    for (parameter in function.valueParameterSymbols) {
      result += byParameter[parameter] ?: byName[parameter.name]
    }
    return result
  }

  private fun receiverOf(call: FirFunctionCall): FirExpression? =
      call.dispatchReceiver ?: call.explicitReceiver

  private fun resolvedCallee(call: FirFunctionCall): FirCallableSymbol<*>? {
    val reference = call.calleeReference
    if (reference !is FirResolvedNamedReference || reference is FirResolvedErrorReference) {
      return null
    }
    return (reference.resolvedSymbol as? FirCallableSymbol<*>)?.also { recordRead(it) }
  }

  /** The declaration in this module's sources, if [symbol] is one. */
  private fun sourceFunctionOf(symbol: FirCallableSymbol<*>): FirFunction? {
    if (fileOf[symbol] == null) return null
    return symbol.fir as? FirFunction
  }

  /**
   * Whether a call to [callee] goes through the static wrapper the backend generates in
   * `ComposeDefaultImpls` for an open, abstract or interface composable with default values. The
   * backend infers that wrapper's composable parameters independently of its applier, as for a
   * function with a body.
   */
  private fun callsDefaultImpls(callee: FirCallableSymbol<*>): Boolean {
    val function = callee.unwrapFakeOverrides() as? FirNamedFunctionSymbol ?: return false
    val status = function.resolvedStatus
    return hasComposableAnnotation(function) &&
        !status.isExpect &&
        !status.isOverride &&
        (status.modality == Modality.OPEN || status.modality == Modality.ABSTRACT) &&
        function.dispatchReceiverType != null &&
        function.valueParameterSymbols.any { it.hasDefaultValue }
  }

  /**
   * Whether a call to [callee] goes through the `ComposeDefaultImpls` wrapper of another module's
   * member.
   */
  private fun callsLibraryDefaultImpls(callee: FirCallableSymbol<*>): Boolean =
      fileOf[callee.unwrapFakeOverrides()] == null && callsDefaultImpls(callee)

  /**
   * The parameter positions of the `ComposeDefaultImpls` wrapper the backend builds for another
   * module's [member] (`ComposableDefaultParamLowering.makeDefaultParameterWrapper`): its value
   * parameters, then its extension receiver. The wrapper has a body, so a position its type leaves
   * unwritten binds nothing. It copies the member's annotations, and the backend reads a scheme
   * written there against the wrapper's parameters in their order.
   */
  private fun defaultWrapperParameters(member: FirCallableSymbol<*>): List<Scheme> {
    declaredInferredScheme(member.unwrapFakeOverrides())?.let {
      return it.parameters
    }
    val types = targetParameterTypes(member).filterNotNull()
    val receivers = valueParameterOffset(member)
    return (types.drop(receivers) + types.take(receivers))
        .filter { isOrHasComposableLambda(it) }
        .map { parameterScheme(it, UNSPECIFIED) }
  }

  /**
   * The member of another module that [callee], an override, overrides and whose
   * `ComposeDefaultImpls` wrapper a call to [callee] goes through ([callsDefaultImpls]): the
   * backend infers the call as one to that member, not to the override. A function read from a jar
   * carries no `override` status, so its owner's scope decides what it overrides.
   */
  @OptIn(ScopeFunctionRequiresPrewarm::class)
  private fun defaultImplsMember(callee: FirCallableSymbol<*>): FirNamedFunctionSymbol? {
    val override = callee.unwrapFakeOverrides() as? FirNamedFunctionSymbol ?: return null
    if (!hasComposableAnnotation(override)) return null
    val owner = override.dispatchReceiverType?.toRegularClassSymbol(session) ?: return null
    val scope =
        owner.unsubstitutedScope(
            session,
            ScopeSession(),
            withForcedTypeCalculator = false,
            memberRequiredPhase = null,
        )
    scope.processFunctionsByName(override.name) {}
    var found: FirNamedFunctionSymbol? = null
    scope.processOverriddenFunctions(override) { overridden ->
      if (fileOf[overridden] == null && callsDefaultImpls(overridden)) {
        found = overridden
        ProcessorAction.STOP
      } else {
        ProcessorAction.NEXT
      }
    }
    return found
  }

  /**
   * Whether the backend sees [function] with a body. A constructor always has one there, with the
   * class's initializers in the primary constructor's, so its composable parameters are as
   * independent as a function body's.
   */
  private fun hasBody(function: FirFunction): Boolean =
      function.body != null || function is FirDefaultPropertyAccessor || function is FirConstructor

  /**
   * A declaration stubsgen fabricated for a missing dependency, or a member of such a class: its
   * signature is a guess, and a call to it may stand for a function (`WdsTheme(content)` resolves
   * to the constructor of a stand-in class named after the unresolved import).
   */
  private fun isStandIn(symbol: FirCallableSymbol<*>): Boolean {
    if (fileOf[symbol] != null) return false
    // A callable the caller knows is hidden counts as a stand-in as resolved.
    if (isHiddenCallable?.invoke(symbol) == true) return true
    symbol.callableId?.classId?.let { if (isStandInClass(it)) return true }
    session.firProvider.getFirCallableContainerFile(symbol)?.sourceFile?.path?.let {
      return it in stubSourcePaths
    }
    val location =
        when (val source = symbol.containerSource) {
          is JvmPackagePartSource -> source.knownJvmBinaryClass?.location
          is KotlinJvmBinarySourceElement -> source.binaryClass.location
          else -> null
        }
    return isStubLocation(location)
  }

  private val standInClasses = HashMap<ClassId, Boolean>()

  private fun isStandInClass(classId: ClassId): Boolean =
      standInClasses.getOrPut(classId) {
        // Local classes are declared in this module's own sources.
        if (classId.isLocal) return@getOrPut false
        // A class the caller knows is hidden on the reduced classpath counts as a stand-in even
        // where it resolves here.
        if (isHiddenClass?.invoke(classId) == true) return@getOrPut true
        val symbol = session.symbolProvider.getClassLikeSymbolByClassId(classId)
        if (symbol == null) {
          recordMissing(classId)
          return@getOrPut false
        }
        val sourcePath =
            session.firProvider.getFirClassifierContainerFileIfAny(classId)?.sourceFile?.path
        val standIn =
            if (sourcePath != null) {
              sourcePath in stubSourcePaths
            } else {
              // Stubsgen compiles its stand-ins as Java classes into
              // `__<target>_stubgen_stubs.jar`.
              isStubLocation(
                  when (val source = symbol.sourceElement) {
                    is KotlinJvmBinarySourceElement -> source.binaryClass.location
                    is VirtualFileBasedSourceElement -> source.virtualFile.path
                    else -> null
                  },
              )
            }
        // A stand-in stands for a class the reduced classpath misses, which can appear there.
        if (standIn) recordMissing(classId) else recordRead(symbol)
        standIn
      }

  private fun isStubLocation(location: String?): Boolean {
    if (location == null) return false
    val path = location.substringBefore("!/")
    return "stubgen_stubs" in path || path.substringAfterLast('/') == "stubs.jar"
  }

  private fun FirBasedSymbol<*>.isLocalCallable(): Boolean =
      (this as? FirCallableSymbol<*>)?.let { it.isLocal || it.callableId?.isLocal == true } == true

  private fun annotationsOf(symbol: FirBasedSymbol<*>): List<FirAnnotation> {
    recordRead(symbol)
    return if (symbol in ignoreDeclaredAppliersOf) {
      symbol.resolvedAnnotationsWithArguments.filterNot { isApplierAnnotation(it) }
    } else {
      symbol.resolvedAnnotationsWithArguments
    }
  }

  /** Records in [reads] that [symbol]'s declaration was read. */
  private fun recordRead(symbol: FirBasedSymbol<*>?) {
    if (symbol != null) reads?.declarations?.add(symbol)
  }

  /**
   * Records in [reads] what gives [expression] its type: every callable, class and type alias it
   * names, in its receivers, arguments and types too. A factory whose return type changes, or an
   * alias that expands to another class, changes the type.
   */
  private fun recordExpressionSources(expression: FirExpression) {
    if (reads == null) return
    expression.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            when (element) {
              is FirResolvedQualifier ->
                  element.relativeClassFqName?.let {
                    recordRead(
                        session.symbolProvider.getClassLikeSymbolByClassId(
                            ClassId(element.packageFqName, it, false),
                        ),
                    )
                  }
              is FirQualifiedAccessExpression ->
                  recordRead(
                      (element.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol,
                  )
              // A type it names, as a cast's or a type argument's: its aliases are read.
              is FirResolvedTypeRef -> expand(element.coneType)
              else -> {}
            }
            element.acceptChildren(this)
          }
        },
    )
  }

  /**
   * Records in [reads] [klass] and every class it extends: a member found in their scope, or one
   * that is missing there, decides what was read, and an override added to any of them changes it.
   */
  private fun recordHierarchy(klass: FirRegularClassSymbol) {
    if (reads == null) return
    val seen = HashSet<FirRegularClassSymbol>()
    fun visit(symbol: FirRegularClassSymbol) {
      if (!seen.add(symbol)) return
      recordRead(symbol)
      symbol.resolvedSuperTypes.forEach { type ->
        type.fullyExpandedType(session).toRegularClassSymbol(session)?.let(::visit)
      }
    }
    visit(klass)
  }

  /** Records in [reads] that [classId] was looked up and missed. */
  private fun recordMissing(classId: ClassId?) {
    if (classId != null && !classId.isLocal) reads?.missingClasses?.add(classId)
  }

  /** Records in [reads] the classes the unresolved parts of [type] name, where they name one. */
  private fun recordErrorTypes(type: ConeKotlinType) {
    if (reads == null) return
    type.contains { part ->
      if (part is ConeErrorType) recordMissing(runCatching { part.lookupTag.classId }.getOrNull())
      false
    }
  }

  /** Records in [reads] the type aliases [type] is written with: expanding it reads them. */
  private fun recordTypeAliases(type: ConeKotlinType) {
    if (reads == null) return
    var part: ConeKotlinType? = type.abbreviatedType ?: type.lowerBoundIfFlexible()
    // An alias can expand to another one.
    repeat(MAX_ALIAS_DEPTH) {
      val classId = part?.classId ?: return
      val alias =
          session.symbolProvider.getClassLikeSymbolByClassId(classId) as? FirTypeAliasSymbol
              ?: return
      if (!reads.declarations.add(alias)) return
      part = alias.resolvedExpandedTypeRef.coneType
    }
  }

  private fun isApplierAnnotation(annotation: FirAnnotation): Boolean {
    val classId = classIdOf(annotation)
    return classId == COMPOSABLE_TARGET ||
        classId == COMPOSABLE_OPEN_TARGET ||
        classId == COMPOSABLE_INFERRED_TARGET ||
        isTargetMarked(annotation)
  }

  private fun hasComposableAnnotation(symbol: FirBasedSymbol<*>): Boolean =
      annotationsOf(symbol).any { classIdOf(it) == COMPOSABLE }

  private fun classIdOf(annotation: FirAnnotation): ClassId? =
      annotation.toAnnotationClassIdSafe(session)

  private fun stringArgument(annotation: FirAnnotation, name: Name): String? =
      (annotation.argumentMapping.mapping[name] as? FirLiteralExpression)?.value as? String

  private fun intArgument(annotation: FirAnnotation, name: Name): Int? =
      ((annotation.argumentMapping.mapping[name] as? FirLiteralExpression)?.value as? Number)
          ?.toInt()

  private fun unwrap(expression: FirExpression): FirExpression =
      if (expression is FirWrappedArgumentExpression) unwrap(expression.expression) else expression

  /** Arguments with wrappers removed and varargs (as a stand-in's `vararg Any?`) spread out. */
  private fun flatten(arguments: List<FirExpression>): List<FirExpression> = arguments.flatMap {
    when (val expression = unwrap(it)) {
      is FirVarargArgumentsExpression -> flatten(expression.arguments)
      else -> listOf(expression)
    }
  }

  private fun expand(type: ConeKotlinType): ConeKotlinType {
    val expanded = type.fullyExpandedType(session)
    if (expanded !== type || type.abbreviatedType != null) recordTypeAliases(type)
    return expanded.lowerBoundIfFlexible()
  }

  private fun ConeKotlinType.hasError(): Boolean {
    val hasError = contains { it is ConeErrorType }
    if (hasError) recordErrorTypes(this)
    return hasError
  }

  /** An unresolved type, or a stubsgen stand-in whose real shape is unknown. */
  private fun ConeKotlinType.isUnknown(): Boolean {
    val unknown = contains {
      it is ConeErrorType || it.classId?.let { classId -> isStandInClass(classId) } == true
    }
    if (unknown) recordErrorTypes(this)
    return unknown
  }

  private fun FirFunction.psiKey(): PsiElement? {
    val source = source ?: return null
    if (source.kind != KtRealSourceElementKind) return null
    return (source as? KtPsiSourceElement)?.psi
  }

  private fun FirFunction.displayName(): String =
      when (this) {
        is FirPropertyAccessor -> "${propertySymbol.callableId}.getter"
        is FirConstructor -> "${symbol.callableId}.<init>"
        else -> symbol.callableId.toString()
      }

  private companion object {
    private val RUNTIME = FqName("androidx.compose.runtime")
    private val INTERNAL = FqName("androidx.compose.runtime.internal")
    private val KOTLIN = FqName("kotlin")
    private val KOTLIN_REFLECT = FqName("kotlin.reflect")
    val COMPOSABLE = ClassId(RUNTIME, Name.identifier("Composable"))
    val COMPOSABLE_TARGET = ClassId(RUNTIME, Name.identifier("ComposableTarget"))
    val COMPOSABLE_OPEN_TARGET = ClassId(RUNTIME, Name.identifier("ComposableOpenTarget"))
    val COMPOSABLE_INFERRED_TARGET = ClassId(RUNTIME, Name.identifier("ComposableInferredTarget"))
    val COMPOSABLE_INFERRED_TARGET_CONSTRAINTS =
        ClassId(RUNTIME, Name.identifier("ComposableInferredTargetConstraints"))
    val COMPOSABLE_TARGET_MARKER = ClassId(RUNTIME, Name.identifier("ComposableTargetMarker"))
    val DISALLOW_COMPOSABLE_CALLS = ClassId(RUNTIME, Name.identifier("DisallowComposableCalls"))
    val KOTLIN_COROUTINES = FqName("kotlin.coroutines")
    val COMPOSER = ClassId(RUNTIME, Name.identifier("Composer"))
    val COMPOSABLE_LAMBDA_TYPE = ClassId(INTERNAL, Name.identifier("ComposableLambda"))
    val CURRENT_COMPOSER = CallableId(RUNTIME, Name.identifier("currentComposer"))
    val COMPOSABLE_LAMBDA = CallableId(INTERNAL, Name.identifier("composableLambda"))
    val APPLIER = Name.identifier("applier")
    val INDEX = Name.identifier("index")
    val SCHEME = Name.identifier("scheme")
    val POSITIONAL = Name.identifier("positional")
    val INDEXED = Name.identifier("indexed")
    val UNIT = ClassId(KOTLIN, Name.identifier("Unit"))

    /** How many type aliases deep an expansion is recorded. */
    const val MAX_ALIAS_DEPTH = 8

    /** Stable order for reported references: file, then kind, then the reference itself. */
    val REF_ORDER = compareBy<UnresolvedApplierReference>(
        { it.file },
        { it.kind },
        { it.receiver },
        { it.name },
        { it.importFqn },
    )

    fun isKotlinFunctionClass(classId: ClassId): Boolean =
        classId.packageFqName == KOTLIN &&
            !classId.isNestedClass &&
            classId.shortClassName.asString().startsWith("Function")

    fun isKFunctionClass(classId: ClassId): Boolean =
        classId.packageFqName == KOTLIN_REFLECT &&
            classId.shortClassName.asString().startsWith("KFunction")

    fun isComposableFunctionClass(classId: ClassId): Boolean =
        classId.packageFqName == INTERNAL &&
            classId.shortClassName.asString().startsWith("ComposableFunction")

    fun isKComposableFunctionClass(classId: ClassId): Boolean =
        classId.packageFqName == INTERNAL &&
            classId.shortClassName.asString().startsWith("KComposableFunction")
  }
}

/**
 * One declaration's outcome per inference run: what each pass computed, and what holds when both
 * agree. A null side was not computed there (recorded in [DecidedAppliers.notComputed]).
 */
data class SymbolDecision(
    val linked: ComposableTargetAnnotation?,
    val unlinked: ComposableTargetAnnotation?,
    val decided: ComposableTargetAnnotation?,
)

/**
 * What the two applier-inference runs hold for a module: the annotations abi-gen writes keyed by
 * PSI ([annotations], empty without PSI keys), every declaration's per-run and agreed outcome keyed
 * by symbol ([symbols], populated in both modes), and the declarations left without the annotation
 * they may need ([notComputed]).
 */
data class DecidedAppliers(
    val annotations: Map<PsiElement, ComposableTargetAnnotation>,
    val symbols: Map<FirFunctionSymbol<*>, SymbolDecision>,
    val notComputed: List<UncomputedApplier>,
)

/**
 * Runs the two applier-inference passes exactly as abi-gen does and returns what both agree on, so
 * the applicability rule predicts precisely what abi-gen emits.
 *
 * [session] is the module's FIR session, [files] its FIR files, [stubPaths] the paths of stubsgen
 * stub files among the sources. The visibility hooks ([isHiddenClass], [isHiddenCallable],
 * [isUnresolvableAccess]) mark code the fuller classpath sees but the reduced one does not; all
 * default to null (abi-gen's behavior). [requirePsiKeys] selects abi-gen mode (PSI-keyed
 * annotations plus the no-source-element record); without it only the symbol-keyed results are
 * computed (library compiles have no PSI).
 *
 * Throws like the passes do; callers that must not fail (abi-gen) catch and record instead.
 */
/**
 * The positions of [symbol]'s applier scheme
 * ([ComposableTargetInference.composableLambdaPositions]), for tools that name a scheme's positions
 * in source.
 */
fun composableLambdaPositions(
    session: FirSession,
    symbol: FirCallableSymbol<*>,
): List<FirBasedSymbol<*>> =
    if (!COMPOSE_APPLIER_INFERENCE_SUPPORTED) emptyList()
    else
        ComposableTargetInference(session, requirePsiKeys = false).composableLambdaPositions(symbol)

/** What ignoring a declaration can mask through one of its position types. */
enum class TypeMasking {
  /** Nothing: no position of the type carries an applier. */
  NOTHING,

  /** Appliers on positions of the type or of its SAM. */
  APPLIERS,

  /** Unknown: a position's type is one the walk does not model. */
  UNCLASSIFIABLE,
}

/**
 * What ignoring a declaration's appliers masks through each of its position types, in [session]
 * ([ComposableTargetInference.maskingOf]), with the walk the inference reads them by.
 */
fun typeMasking(session: FirSession): (ConeKotlinType) -> TypeMasking {
  if (!COMPOSE_APPLIER_INFERENCE_SUPPORTED) return { TypeMasking.UNCLASSIFIABLE }
  val inference = ComposableTargetInference(session, requirePsiKeys = false)
  return inference::maskingOf
}

/** [ComposableTargetInference.positionScheme] in [session], for tests of [typeMasking]. */
fun positionScheme(session: FirSession, type: ConeKotlinType, ignored: Boolean): String =
    ComposableTargetInference(session, requirePsiKeys = false).positionScheme(type, ignored)

fun decideAppliers(
    session: FirSession,
    files: List<FirFile>,
    stubPaths: Set<String> = emptySet(),
    isHiddenClass: ((ClassId) -> Boolean)? = null,
    isHiddenCallable: ((FirCallableSymbol<*>) -> Boolean)? = null,
    isUnresolvableAccess: ((FirQualifiedAccessExpression) -> Boolean)? = null,
    requirePsiKeys: Boolean = true,
    shapeDefaults: Boolean = false,
    ignoreDeclaredAppliersOf: Set<FirBasedSymbol<*>> = emptySet(),
    reads: ApplierInferenceReads? = null,
): DecidedAppliers {
  if (!COMPOSE_APPLIER_INFERENCE_SUPPORTED) {
    return DecidedAppliers(emptyMap(), emptyMap(), emptyList())
  }
  // The backend makes some links only depending on what it has inferred so far, which can
  // depend on code that does not resolve here. One run makes every such link, the other
  // none; an annotation is written only when both agree.
  val linked = ComposableTargetInference(
      session,
      stubPaths,
      isHiddenClass = isHiddenClass,
      isHiddenCallable = isHiddenCallable,
      isUnresolvableAccess = isUnresolvableAccess,
      requirePsiKeys = requirePsiKeys,
      ignoreDeclaredAppliersOf = ignoreDeclaredAppliersOf,
      reads = reads,
  )
      .also { it.analyze(files) }
  val unlinked = ComposableTargetInference(
      session,
      stubPaths,
      linkThroughCallTypes = false,
      uncertainCallees = linked.uncertainDeclarations(),
      nonCapturing = linked.captureUncertainLambdas(),
      isHiddenClass = isHiddenClass,
      isHiddenCallable = isHiddenCallable,
      isUnresolvableAccess = isUnresolvableAccess,
      requirePsiKeys = requirePsiKeys,
      ignoreDeclaredAppliersOf = ignoreDeclaredAppliersOf,
      reads = reads,
  )
      .also { it.analyze(files) }
  val decided =
      linked.annotations.filter { (key, annotation) ->
        unlinked.annotations[key] == annotation
      }
  val agreed =
      linked.symbolDecisions.filter { (symbol, annotation) ->
        unlinked.symbolDecisions[symbol] == annotation
      }
  // Declarations the runs do not agree on take their shape's default: the runs differ only where
  // code off the classpath is involved, in the declaration's region or in a callee of the module.
  val disagreed =
      (linked.symbolDecisions.keys + unlinked.symbolDecisions.keys).filterTo(HashSet()) { symbol ->
        linked.symbolDecisions[symbol] != unlinked.symbolDecisions[symbol]
      }
  val defaults =
      if (!shapeDefaults) emptyMap()
      else
          (unlinked.shapeDefaults() + linked.shapeDefaults() + linked.shapeDefaultsOf(disagreed))
              .filterKeys { it !in agreed }
  val symbols =
      (linked.symbolDecisions.keys + unlinked.symbolDecisions.keys + defaults.keys).associateWith {
          symbol ->
        SymbolDecision(
            linked = linked.symbolDecisions[symbol],
            unlinked = unlinked.symbolDecisions[symbol],
            decided = agreed[symbol] ?: defaults[symbol]?.second,
        )
      }
  // Whatever the runs agree to emit, the declarations neither could compute are recorded
  // for the applicability rule, the codemod and the driver.
  val notComputed =
      (linked.notComputed + unlinked.notComputed).distinct() +
          if (requirePsiKeys) linked.disagreementEntries(unlinked)
          else linked.symbolDisagreementEntries(unlinked)
  val withDefaults =
      decided + defaults.values.mapNotNull { (key, annotation) -> key?.let { it to annotation } }
  return DecidedAppliers(withDefaults, symbols, notComputed)
}

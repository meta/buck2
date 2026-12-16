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
@file:OptIn(org.jetbrains.kotlin.fir.declarations.DirectDeclarationsAccess::class)

package com.facebook

import com.facebook.buck.jvm.kotlin.compilerplugins.common.emptiedBodyHadEnumWhens
import com.facebook.buck.jvm.kotlin.compilerplugins.common.emptiedBodyHadLocalClasses
import com.facebook.buck.jvm.kotlin.compilerplugins.common.emptiedBodyHadLocalDelegatedProperties
import com.facebook.buck.jvm.kotlin.compilerplugins.common.emptiedBodyHadLocalFunctions
import com.facebook.buck.jvm.kotlin.compilerplugins.common.hasEnumWhenShapes
import com.facebook.buck.jvm.kotlin.compilerplugins.common.hasLocalClassShapes
import com.facebook.buck.jvm.kotlin.compilerplugins.common.hasLocalDelegatedPropertyShapes
import com.facebook.buck.jvm.kotlin.compilerplugins.common.hasLocalFunctionShapes
import java.util.IdentityHashMap
import org.jetbrains.kotlin.KtFakeSourceElementKind
import org.jetbrains.kotlin.builtins.StandardNames
import org.jetbrains.kotlin.descriptors.ClassKind
import org.jetbrains.kotlin.fir.FirElement
import org.jetbrains.kotlin.fir.FirElementWithResolveState
import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.SessionConfiguration
import org.jetbrains.kotlin.fir.declarations.FirAnonymousInitializer
import org.jetbrains.kotlin.fir.declarations.FirCallableDeclaration
import org.jetbrains.kotlin.fir.declarations.FirClass
import org.jetbrains.kotlin.fir.declarations.FirConstructor
import org.jetbrains.kotlin.fir.declarations.FirDeclaration
import org.jetbrains.kotlin.fir.declarations.FirFile
import org.jetbrains.kotlin.fir.declarations.FirFunction
import org.jetbrains.kotlin.fir.declarations.FirProperty
import org.jetbrains.kotlin.fir.declarations.FirRegularClass
import org.jetbrains.kotlin.fir.declarations.FirResolvePhase
import org.jetbrains.kotlin.fir.declarations.toAnnotationClassIdSafe
import org.jetbrains.kotlin.fir.declarations.utils.effectiveVisibility
import org.jetbrains.kotlin.fir.declarations.utils.isConst
import org.jetbrains.kotlin.fir.declarations.utils.isFun
import org.jetbrains.kotlin.fir.declarations.utils.isInline
import org.jetbrains.kotlin.fir.declarations.utils.isOverride
import org.jetbrains.kotlin.fir.expressions.FirAnnotation
import org.jetbrains.kotlin.fir.expressions.FirBlock
import org.jetbrains.kotlin.fir.expressions.FirLiteralExpression
import org.jetbrains.kotlin.fir.expressions.FirQualifiedAccessExpression
import org.jetbrains.kotlin.fir.expressions.builder.buildEmptyExpressionBlock
import org.jetbrains.kotlin.fir.expressions.canBeUsedForConstVal
import org.jetbrains.kotlin.fir.references.FirNamedReference
import org.jetbrains.kotlin.fir.references.FirResolvedNamedReference
import org.jetbrains.kotlin.fir.resolve.ResolutionMode
import org.jetbrains.kotlin.fir.resolve.ScopeSession
import org.jetbrains.kotlin.fir.resolve.fullyExpandedType
import org.jetbrains.kotlin.fir.resolve.toRegularClassSymbol
import org.jetbrains.kotlin.fir.resolve.toSymbol
import org.jetbrains.kotlin.fir.resolve.transformers.FirGlobalResolveProcessor
import org.jetbrains.kotlin.fir.resolve.transformers.FirTransformerBasedResolveProcessor
import org.jetbrains.kotlin.fir.resolve.transformers.ReturnTypeCalculator
import org.jetbrains.kotlin.fir.resolve.transformers.ReturnTypeCalculatorForFullBodyResolve
import org.jetbrains.kotlin.fir.resolve.transformers.body.resolve.FirBodyResolveTransformer
import org.jetbrains.kotlin.fir.resolve.transformers.createAllCompilerResolveProcessors
import org.jetbrains.kotlin.fir.resolve.transformers.createCompilerProcessorByPhase
import org.jetbrains.kotlin.fir.scopes.CallableCopyTypeCalculator
import org.jetbrains.kotlin.fir.symbols.FirLazyDeclarationResolver
import org.jetbrains.kotlin.fir.symbols.SymbolInternals
import org.jetbrains.kotlin.fir.symbols.impl.FirCallableSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirNamedFunctionSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirTypeParameterSymbol
import org.jetbrains.kotlin.fir.types.ConeDefinitelyNotNullType
import org.jetbrains.kotlin.fir.types.ConeKotlinType
import org.jetbrains.kotlin.fir.types.ConeKotlinTypeProjection
import org.jetbrains.kotlin.fir.types.ConeTypeParameterType
import org.jetbrains.kotlin.fir.types.FirImplicitTypeRef
import org.jetbrains.kotlin.fir.types.FirResolvedTypeRef
import org.jetbrains.kotlin.fir.types.classId
import org.jetbrains.kotlin.fir.types.coneType
import org.jetbrains.kotlin.fir.types.coneTypeOrNull
import org.jetbrains.kotlin.fir.types.customAnnotations
import org.jetbrains.kotlin.fir.types.hasResolvedType
import org.jetbrains.kotlin.fir.types.lowerBoundIfFlexible
import org.jetbrains.kotlin.fir.unwrapFakeOverrides
import org.jetbrains.kotlin.fir.visitors.FirVisitorVoid
import org.jetbrains.kotlin.fir.withFileAnalysisExceptionWrapping
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name

/**
 * Runs every compiler resolve phase over [firFiles], like `FirSession.runResolution`, but empties
 * the bodies that source-only ABI generation never reads before `BODY_RESOLVE` runs.
 *
 * Kosabi converts FIR to IR with `SKIP_BODIES`: fir2ir replaces each function, accessor,
 * constructor and anonymous-initializer body with a placeholder, and the IR stripper replaces the
 * placeholder with a stub. The resolved FIR of those bodies is never read, yet resolving it was
 * most of the frontend's time.
 *
 * The phases before `BODY_RESOLVE` already resolve everything the ABI needs from a declaration: its
 * signature, an implicit return type (whose body that phase resolves), a const initializer,
 * contracts and header annotation arguments. After them, only the bodies of inline functions and
 * inline accessors are still read ([InlineBodyStage] keeps some of them), so those are left alone,
 * as is every body that is already resolved. A non-inline function with a later same-named inline
 * candidate also keeps its body: the numbering check reads its calls (transitively inlined shapes),
 * and the resolution cost is one body per overload set. Delegated properties and accessors that use
 * `field` keep their bodies. Initializers that can contribute `HAS_CONSTANT` stay intact. Local
 * declarations live inside bodies and are not visited.
 *
 * In a class (or file) where an inline body has a `when` that may read the class's `$WhenMappings`
 * class, the functions and accessors with such a `when` keep their bodies too: [InlineBodyStage]
 * replays the order in which the full compile meets their enums and entries (see
 * `InlineBodyKeepability`).
 *
 * When [keepComposableBodies] is true (Compose ABI emulation), bodies that
 * [ComposableTargetInference] reads are kept as well: `@Composable` and target-marked functions,
 * overrides, and functions whose signature mentions a composable lambda, `Composer`, or a `fun
 * interface`. All other non-ABI bodies are still emptied.
 */
internal fun FirSession.runResolutionSkippingNonAbiBodies(
    firFiles: List<FirFile>,
    deferred: Set<String> = emptySet(),
    scopeSession: ScopeSession = ScopeSession(),
    bodyReturnTypeCalculator: ReturnTypeCalculator? = null,
    keepComposableBodies: Boolean = false,
    lazySkeletons: LazySkeletonSymbolProvider? = null,
): Pair<ScopeSession, List<FirFile>> {
  for (processor in createAllCompilerResolveProcessors(this, scopeSession)) {
    val phase = processor.phase
    if (phase != null) {
      lazySkeletons?.currentPhase = phase
    }
    val files =
        if (phase in DEFERRED_PHASES && deferred.isNotEmpty()) {
          firFiles.filter { it.sourceFile?.path !in deferred }
        } else if (
            lazySkeletons != null &&
                phase != null &&
                phase > LazySkeletonSymbolProvider.EAGER_CATCH_UP_MAX
        ) {
          firFiles.filter {
            (!lazySkeletons.isLazySkeleton(it) || lazySkeletons.needsEagerTypeResolution(it)) &&
                !lazySkeletons.hasCompletedPhase(it, phase)
          }
        } else {
          firFiles.filter {
            lazySkeletons == null || phase == null || !lazySkeletons.hasCompletedPhase(it, phase)
          }
        }
    if (phase == FirResolvePhase.BODY_RESOLVE) {
      val composeSession = if (keepComposableBodies) this else null
      for (file in files) {
        emptyNonAbiBodies(file.declarations, composeSession)
      }
    }
    processor.beforePhase()
    try {
      if (processor.phase == FirResolvePhase.BODY_RESOLVE && bodyReturnTypeCalculator != null) {
        resolveBodies(files, scopeSession, bodyReturnTypeCalculator)
        continue
      }
      when (processor) {
        is FirTransformerBasedResolveProcessor ->
            for (file in files) {
              if (phase != null && lazySkeletons?.hasCompletedPhase(file, phase) == true) continue
              if (phase != null) lazySkeletons?.beginOuterPhase(file, phase)
              try {
                withFileAnalysisExceptionWrapping(file) { processor.processFile(file) }
                if (phase != null) lazySkeletons?.finishOuterPhase(file, phase)
              } finally {
                if (phase != null) lazySkeletons?.endOuterPhase(file)
              }
            }
        is FirGlobalResolveProcessor -> {
          if (phase != null && lazySkeletons != null) {
            for (file in files) lazySkeletons.beginOuterPhase(file, phase)
          }
          try {
            processor.process(files)
            if (phase != null && lazySkeletons != null) {
              for (file in files) lazySkeletons.finishOuterPhase(file, phase)
            }
          } finally {
            if (phase != null && lazySkeletons != null) {
              for (file in files) lazySkeletons.endOuterPhase(file)
            }
          }
        }
      }
    } finally {
      processor.afterPhase()
    }
    if (phase != null && phase > LazySkeletonSymbolProvider.EAGER_CATCH_UP_MAX) {
      lazySkeletons?.drainPendingEagerTypeFiles()
    }
  }
  return scopeSession to firFiles
}

/**
 * `BODY_RESOLVE` as the compiler runs it, but with [returnTypeCalculator]: the compiler's own
 * calculator expects every implicit type to be resolved by then, which is not true of the files
 * that [DeferredResolution] holds back.
 */
private fun FirSession.resolveBodies(
    files: List<FirFile>,
    scopeSession: ScopeSession,
    returnTypeCalculator: ReturnTypeCalculator,
) {
  val transformer = FirBodyResolveTransformer(
      this,
      FirResolvePhase.BODY_RESOLVE,
      implicitTypeOnly = false,
      scopeSession = scopeSession,
      returnTypeCalculator = returnTypeCalculator,
  )
  for (file in files) {
    withFileAnalysisExceptionWrapping(file) {
      file.transform<FirFile, ResolutionMode>(transformer, ResolutionMode.ContextIndependent)
    }
  }
}

/** The phases that [runResolutionSkippingNonAbiBodies] leaves to [DeferredResolution]. */
private val DEFERRED_PHASES =
    setOf(FirResolvePhase.IMPLICIT_TYPES_BODY_RESOLVE, FirResolvePhase.BODY_RESOLVE)

/**
 * The files that [runResolutionSkippingNonAbiBodies] resolves without its [DEFERRED_PHASES]. The
 * implicit types of a file are resolved when another file reads one of them (through
 * [lazyResolver], which this installs as the session's lazy declaration resolver; the compiler's
 * own resolver does nothing); [resolve] runs every deferred phase on the files needed whole.
 */
internal class DeferredResolution(
    private val session: FirSession,
    private val scopeSession: ScopeSession,
    files: List<FirFile>,
) {
  private val pendingImplicitTypes: MutableMap<String, FirFile> = LinkedHashMap()
  private val pendingBodies: MutableMap<String, FirFile> = LinkedHashMap()
  private val fileOf: MutableMap<FirDeclaration, String> = IdentityHashMap()
  private val firFileOf: MutableMap<String, FirFile> = HashMap()

  /** Optional hook to advance a lazy skeleton file through pre-body phases on demand. */
  var onLazyPhaseRequested: ((FirFile, FirResolvePhase) -> Unit)? = null

  init {
    for (file in files) {
      register(file)
    }
  }

  /** Registers an additional stand-in file whose implicit types and body stay deferred. */
  fun register(file: FirFile) {
    val path = file.sourceFile?.path ?: return
    if (path in pendingBodies) return
    pendingImplicitTypes[path] = file
    pendingBodies[path] = file
    firFileOf[path] = file
    index(file.declarations, path)
  }

  private fun index(declarations: List<FirDeclaration>, path: String) {
    for (declaration in declarations) {
      fileOf[declaration] = path
      if (declaration is org.jetbrains.kotlin.fir.declarations.FirTypeParameterRefsOwner) {
        for (tp in declaration.typeParameters) {
          if (tp is FirDeclaration) fileOf[tp] = path
        }
      }
      when (declaration) {
        is FirRegularClass -> index(declaration.declarations, path)
        is FirFunction -> {
          declaration.receiverParameter?.let { fileOf[it] = path }
          for (vp in declaration.valueParameters) fileOf[vp] = path
        }
        is FirProperty -> {
          declaration.receiverParameter?.let { fileOf[it] = path }
          declaration.getter?.let { fileOf[it] = path }
          declaration.setter?.let { fileOf[it] = path }
          declaration.backingField?.let { fileOf[it] = path }
        }
        else -> {}
      }
    }
  }

  @OptIn(SessionConfiguration::class)
  fun install() {
    session.register(FirLazyDeclarationResolver::class, lazyResolver)
  }

  private val lazyResolver =
      object : FirLazyDeclarationResolverCompat() {
        override fun startResolvingPhase(phase: FirResolvePhase) {}

        override fun finishResolvingPhase(phase: FirResolvePhase) {}

        override fun lazyResolveToPhase(
            element: FirElementWithResolveState,
            toPhase: FirResolvePhase,
        ) {
          val wholeOnRead = resolveWholeOnRead && depth == 0
          val path =
              when (element) {
                is FirFile -> element.sourceFile?.path
                is FirDeclaration -> fileOf[element]
                else -> null
              } ?: return
          val file = firFileOf[path]
          if (file != null && toPhase >= FirResolvePhase.TYPES) {
            onLazyPhaseRequested?.invoke(
                file,
                minOf(toPhase, FirResolvePhase.ANNOTATION_ARGUMENTS),
            )
          }
          if (toPhase < FirResolvePhase.IMPLICIT_TYPES_BODY_RESOLVE && !wholeOnRead) return
          if (toPhase >= FirResolvePhase.BODY_RESOLVE || wholeOnRead) {
            resolve(listOf(path))
          } else {
            resolveImplicitTypes(path)
          }
        }

        override fun lazyResolveToPhaseWithCallableMembers(
            clazz: FirClass,
            toPhase: FirResolvePhase,
        ) {
          lazyResolveToPhase(clazz, toPhase)
        }

        override fun lazyResolveToPhaseRecursively(
            element: FirElementWithResolveState,
            toPhase: FirResolvePhase,
        ) {
          lazyResolveToPhase(element, toPhase)
        }
      }

  /** Resolves a deferred implicit type when a body reads it. */
  val returnTypeCalculator: ReturnTypeCalculator =
      object : ReturnTypeCalculator() {
        private val delegate = ReturnTypeCalculatorForFullBodyResolve.Default

        override val callableCopyTypeCalculator: CallableCopyTypeCalculator
          get() = delegate.callableCopyTypeCalculator

        override fun tryCalculateReturnTypeOrNull(
            declaration: FirCallableDeclaration,
        ): FirResolvedTypeRef? {
          if (declaration.returnTypeRef is FirImplicitTypeRef) {
            fileOf[declaration.unwrapFakeOverrides()]?.let(::resolveImplicitTypes)
          }
          return delegate.tryCalculateReturnTypeOrNull(declaration)
        }
      }

  private fun resolveImplicitTypes(path: String) {
    val file = pendingImplicitTypes.remove(path) ?: return
    onLazyPhaseRequested?.invoke(file, FirResolvePhase.ANNOTATION_ARGUMENTS)
    run(listOf(file), FirResolvePhase.IMPLICIT_TYPES_BODY_RESOLVE)
  }

  /**
   * Once set (before fir2ir), any lazy resolution of a deferred declaration resolves its file
   * whole: fir2ir reads the bodies of the declarations it converts, such as property initializers.
   * A read made while a deferred file is being resolved, or inside [withoutWholeReads], resolves
   * only what it asks for: a body resolve reads the signatures of other files, never their bodies,
   * and resolving another file whole inside one can fail its data-flow analysis.
   */
  var resolveWholeOnRead = false

  /** How many resolutions, or [withoutWholeReads] blocks, are running. */
  private var depth = 0

  /** Runs [block] with [resolveWholeOnRead] reads resolving only the phase they ask for. */
  fun <T> withoutWholeReads(block: () -> T): T = nested(block)

  private inline fun <T> nested(block: () -> T): T {
    depth++
    try {
      return block()
    } finally {
      depth--
    }
  }

  /**
   * Runs on each file [resolve] resolves whole once [resolveWholeOnRead] is set (fir2ir reads it).
   */
  var onResolvedWhole: (FirFile) -> Unit = {}

  /** Whether the file at [path] is not resolved whole: fir2ir does not convert it. */
  fun isPending(path: String?): Boolean = path in pendingBodies

  /** Resolves the implicit types of the deferred declarations that [function] reads. */
  @OptIn(SymbolInternals::class)
  fun resolveImplicitTypesReadBy(function: FirFunction) {
    if (pendingImplicitTypes.isEmpty()) return
    function.accept(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (element is FirQualifiedAccessExpression) {
              val symbol =
                  (element.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
                      as? FirCallableSymbol<*>
              symbol?.unwrapFakeOverrides()?.fir?.let { fileOf[it] }?.let(::resolveImplicitTypes)
            }
            element.acceptChildren(this)
          }
        },
    )
  }

  /** Runs the deferred phases on the files at [paths]. */
  fun resolve(paths: Collection<String>) {
    paths.forEach(::resolveImplicitTypes)
    val files = paths.mapNotNull { pendingBodies.remove(it) }
    if (files.isEmpty()) return
    files.forEach { onLazyPhaseRequested?.invoke(it, FirResolvePhase.ANNOTATION_ARGUMENTS) }
    files.forEach { session.emptyNonAbiBodies(it.declarations) }
    nested { session.resolveBodies(files, scopeSession, returnTypeCalculator) }
    if (resolveWholeOnRead) files.forEach(onResolvedWhole)
  }

  private fun run(files: List<FirFile>, phase: FirResolvePhase) {
    val processor = phase.createCompilerProcessorByPhase(session, scopeSession)
    processor.beforePhase()
    try {
      nested {
        when (processor) {
          is FirTransformerBasedResolveProcessor ->
              for (file in files) {
                withFileAnalysisExceptionWrapping(file) { processor.processFile(file) }
              }
          is FirGlobalResolveProcessor -> processor.process(files)
        }
      }
    } finally {
      processor.afterPhase()
    }
  }
}

private val COMPOSE_RUNTIME = FqName("androidx.compose.runtime")
private val COMPOSE_INTERNAL = FqName("androidx.compose.runtime.internal")
private val COMPOSABLE_CLASS_ID = ClassId(COMPOSE_RUNTIME, Name.identifier("Composable"))
private val COMPOSABLE_TARGET_CLASS_ID =
    ClassId(COMPOSE_RUNTIME, Name.identifier("ComposableTarget"))
private val COMPOSABLE_OPEN_TARGET_CLASS_ID =
    ClassId(COMPOSE_RUNTIME, Name.identifier("ComposableOpenTarget"))
private val COMPOSABLE_INFERRED_TARGET_CLASS_ID =
    ClassId(COMPOSE_RUNTIME, Name.identifier("ComposableInferredTarget"))
private val COMPOSABLE_TARGET_MARKER_CLASS_ID =
    ClassId(COMPOSE_RUNTIME, Name.identifier("ComposableTargetMarker"))
private val COMPOSER_CLASS_ID = ClassId(COMPOSE_RUNTIME, Name.identifier("Composer"))
private val COMPOSABLE_LAMBDA_CLASS_ID =
    ClassId(COMPOSE_INTERNAL, Name.identifier("ComposableLambda"))

private val DIRECT_COMPOSE_ANNOTATIONS = setOf(
    COMPOSABLE_CLASS_ID,
    COMPOSABLE_TARGET_CLASS_ID,
    COMPOSABLE_OPEN_TARGET_CLASS_ID,
    COMPOSABLE_INFERRED_TARGET_CLASS_ID,
)

private fun isComposableFunctionClassId(classId: ClassId): Boolean {
  if (classId.packageFqName != COMPOSE_INTERNAL) return false
  val name = classId.shortClassName.asString()
  return name.startsWith("ComposableFunction") || name.startsWith("KComposableFunction")
}

private fun List<FirAnnotation>.hasComposeTargetAnnotation(session: FirSession): Boolean =
    any { ann ->
      val classId = ann.toAnnotationClassIdSafe(session) ?: return@any false
      if (classId in DIRECT_COMPOSE_ANNOTATIONS) return@any true
      val annClass =
          ann.annotationTypeRef.coneTypeOrNull
              ?.fullyExpandedType(session)
              ?.toRegularClassSymbol(
                  session,
              ) ?: return@any false
      annClass.resolvedAnnotationClassIds.any { it == COMPOSABLE_TARGET_MARKER_CLASS_ID }
    }

private fun ConeKotlinType.mayMentionComposable(
    session: FirSession,
    visited: MutableSet<ConeKotlinType> = HashSet(),
): Boolean {
  val expanded = fullyExpandedType(session).lowerBoundIfFlexible()
  if (!visited.add(expanded)) return false
  if (expanded is ConeDefinitelyNotNullType) {
    return expanded.original.mayMentionComposable(session, visited)
  }
  if (expanded is ConeTypeParameterType) {
    val typeParam = expanded.lookupTag.toSymbol(session) as? FirTypeParameterSymbol ?: return false
    return typeParam.resolvedBounds.any { bound ->
      bound.coneType.mayMentionComposable(session, visited)
    }
  }
  val classId = expanded.classId
  if (
      classId == COMPOSABLE_LAMBDA_CLASS_ID ||
          classId == COMPOSER_CLASS_ID ||
          (classId != null && isComposableFunctionClassId(classId))
  ) {
    return true
  }
  if (
      expanded.customAnnotations.any {
        it.toAnnotationClassIdSafe(session) == COMPOSABLE_CLASS_ID
      }
  ) {
    return true
  }
  val cls = expanded.toRegularClassSymbol(session)
  if (cls != null && cls.classKind == ClassKind.INTERFACE && cls.resolvedStatus.isFun) {
    return true
  }
  return expanded.typeArguments.any { projection ->
    (projection as? ConeKotlinTypeProjection)?.type?.mayMentionComposable(session, visited) == true
  }
}

private fun FirFunction.needsComposableBody(
    session: FirSession?,
    ownerProperty: FirProperty? = null,
): Boolean {
  if (session == null) return false
  if (isOverride || ownerProperty?.isOverride == true) return true
  if (
      annotations.hasComposeTargetAnnotation(session) ||
          ownerProperty?.annotations?.hasComposeTargetAnnotation(session) == true
  ) {
    return true
  }
  if (
      valueParameters.any {
        it.returnTypeRef.coneTypeOrNull?.mayMentionComposable(session) == true
      }
  ) {
    return true
  }
  if (
      contextParameters.any {
        it.returnTypeRef.coneTypeOrNull?.mayMentionComposable(session) == true
      } ||
          ownerProperty?.contextParameters?.any {
            it.returnTypeRef.coneTypeOrNull?.mayMentionComposable(session) == true
          } == true
  ) {
    return true
  }
  if (receiverParameter?.typeRef?.coneTypeOrNull?.mayMentionComposable(session) == true) {
    return true
  }
  if (
      ownerProperty?.receiverParameter?.typeRef?.coneTypeOrNull?.mayMentionComposable(session) ==
          true
  ) {
    return true
  }
  if (returnTypeRef.coneTypeOrNull?.mayMentionComposable(session) == true) return true
  return false
}

private fun FirProperty.needsComposableInitializer(session: FirSession?): Boolean {
  if (session == null) return false
  if (isOverride || annotations.hasComposeTargetAnnotation(session)) return true
  if (returnTypeRef.coneTypeOrNull?.mayMentionComposable(session) == true) return true
  return false
}

private fun FirRegularClass.isHandlerListClass(): Boolean = superTypeRefs.any {
  it.coneTypeOrNull?.classId?.shortClassName?.asString() == "HandlerList"
}

/**
 * Keeps unresolved return types intact (including implicit-type `var`s) and preserves initializers
 * of `val`s whose type can emit Kotlin metadata `HAS_CONSTANT` even without `const`.
 */
private fun FirProperty.mayHaveConstantInitializer(session: FirSession): Boolean {
  val type = returnTypeRef.coneTypeOrNull ?: return true
  return !isVar && type.fullyExpandedType(session).canBeUsedForConstVal()
}

private fun FirSession.emptyNonAbiBodies(
    declarations: List<FirDeclaration>,
    composeSession: FirSession? = null,
    isAnnotationClass: Boolean = false,
    isHandlerList: Boolean = false,
) {
  val keepEnumWhens = declarations.any { it.isInlineWithEnumWhens() }
  for ((index, declaration) in declarations.withIndex()) {
    when (declaration) {
      is FirRegularClass ->
          emptyNonAbiBodies(
              declaration.declarations,
              composeSession,
              isAnnotationClass = declaration.classKind == ClassKind.ANNOTATION_CLASS,
              isHandlerList = declaration.isHandlerListClass(),
          )
      is FirFunction ->
          if (
              !declaration.isInline &&
                  !hasLaterSameNamedInlineCandidate(declarations, index, declaration) &&
                  !declaration.needsComposableBody(composeSession)
          ) {
            declaration.emptyUnresolvedBody(keepEnumWhens)
            if (!isAnnotationClass) {
              declaration.emptyUnresolvedDefaultValues(keepEnumWhens)
            }
          }
      is FirProperty -> {
        // A delegated property's accessors call `getValue`/`setValue`, and body resolution
        // infers the delegate's type from those calls, so they keep their bodies. So do the
        // accessors of a property when one of them uses `field`: resolving that use sets
        // `isReferredViaField`, which decides whether a property with custom accessors gets a
        // backing field (`FirProperty.hasBackingField`).
        if (
            !declaration.isInline &&
                declaration.delegate == null &&
                !declaration.getter?.body.mentionsField() &&
                !declaration.setter?.body.mentionsField()
        ) {
          declaration.getter
              ?.takeUnless { it.isInline || it.needsComposableBody(composeSession, declaration) }
              ?.emptyUnresolvedBody(keepEnumWhens)
          declaration.setter
              ?.takeUnless { it.isInline || it.needsComposableBody(composeSession, declaration) }
              ?.emptyUnresolvedBody(keepEnumWhens)
        }
        val initializer = declaration.initializer
        if (
            initializer != null &&
                !initializer.hasResolvedType &&
                initializer !is FirLiteralExpression &&
                !declaration.isConst &&
                !declaration.mayHaveConstantInitializer(this) &&
                declaration.delegate == null &&
                !declaration.isInline &&
                !(isHandlerList && declaration.name.asString() == "handlers") &&
                declaration.source?.kind != KtFakeSourceElementKind.PropertyFromParameter &&
                !(keepEnumWhens && hasEnumWhenShapes(initializer)) &&
                !declaration.needsComposableInitializer(composeSession)
        ) {
          if (hasLocalClassShapes(initializer)) declaration.emptiedBodyHadLocalClasses = true
          if (hasEnumWhenShapes(initializer)) declaration.emptiedBodyHadEnumWhens = true
          if (hasLocalFunctionShapes(initializer)) declaration.emptiedBodyHadLocalFunctions = true
          if (hasLocalDelegatedPropertyShapes(initializer)) {
            declaration.emptiedBodyHadLocalDelegatedProperties = true
          }
          declaration.replaceInitializer(buildEmptyExpressionBlock())
        }
      }
      is FirAnonymousInitializer ->
          if (declaration.body.isUnresolved()) {
            if (hasLocalClassShapes(declaration.body!!)) {
              declaration.emptiedBodyHadLocalClasses = true
            }
            if (hasEnumWhenShapes(declaration.body!!)) declaration.emptiedBodyHadEnumWhens = true
            if (hasLocalDelegatedPropertyShapes(declaration.body!!)) {
              declaration.emptiedBodyHadLocalDelegatedProperties = true
            }
            declaration.replaceBody(buildEmptyExpressionBlock())
          }
      else -> {}
    }
  }
}

/**
 * Whether emptying [declaration]'s body would blind a later keepability check: a later
 * same-container declaration with the same name is an inline keepability candidate, whose local
 * class numbering depends on the calls this body makes (see InlineBodyKeepability).
 */
private fun hasLaterSameNamedInlineCandidate(
    declarations: List<FirDeclaration>,
    index: Int,
    declaration: FirFunction,
): Boolean {
  val name = (declaration.symbol as? FirNamedFunctionSymbol)?.name ?: return false
  for (i in index + 1 until declarations.size) {
    val later = declarations[i]
    if (
        later is FirFunction &&
            (later.symbol as? FirNamedFunctionSymbol)?.name == name &&
            later.isInline &&
            !later.effectiveVisibility.privateApi
    ) {
      return true
    }
  }
  return false
}

private fun FirDeclaration.isInlineWithEnumWhens(): Boolean =
    when (this) {
      is FirFunction -> isInline && body?.let(::hasEnumWhenShapes) == true
      is FirProperty ->
          listOfNotNull(getter, setter).any {
            it.isInline && it.body?.let(::hasEnumWhenShapes) == true
          }
      else -> false
    }

private fun FirFunction.emptyUnresolvedBody(keepEnumWhens: Boolean) {
  val body = body
  if (body.isUnresolved()) {
    if (keepEnumWhens && this !is FirConstructor && hasEnumWhenShapes(body!!)) return
    // The JVM backend numbers local classes per enclosing name, so a kept inline body's local
    // classes depend on those of an earlier same-named declaration (see InlineBodyKeepability).
    if (hasLocalClassShapes(body!!)) emptiedBodyHadLocalClasses = true
    // A kept inline body's `when` over an enum shares the class's `$WhenMappings` tables with the
    // `when`s of every other body of the class (see InlineBodyKeepability).
    if (hasEnumWhenShapes(body)) emptiedBodyHadEnumWhens = true
    // A kept inline body's local delegated properties are numbered with the local functions of an
    // earlier same-named declaration, and with every local delegated property of the class (see
    // InlineBodyKeepability).
    if (hasLocalFunctionShapes(body)) emptiedBodyHadLocalFunctions = true
    if (hasLocalDelegatedPropertyShapes(body)) emptiedBodyHadLocalDelegatedProperties = true
    replaceBody(buildEmptyExpressionBlock())
  }
}

private fun FirFunction.emptyUnresolvedDefaultValues(keepEnumWhens: Boolean) {
  for (param in valueParameters) {
    val defaultValue = param.defaultValue ?: continue
    if (defaultValue.hasResolvedType || defaultValue is FirLiteralExpression) continue
    if (keepEnumWhens && hasEnumWhenShapes(defaultValue)) continue
    if (hasLocalClassShapes(defaultValue)) emptiedBodyHadLocalClasses = true
    if (hasEnumWhenShapes(defaultValue)) emptiedBodyHadEnumWhens = true
    if (hasLocalFunctionShapes(defaultValue)) emptiedBodyHadLocalFunctions = true
    if (hasLocalDelegatedPropertyShapes(defaultValue)) {
      emptiedBodyHadLocalDelegatedProperties = true
    }
    param.replaceDefaultValue(buildEmptyExpressionBlock())
  }
}

private fun FirBlock?.isUnresolved(): Boolean = this != null && !hasResolvedType

/** Whether this body names `field` anywhere, which inside an accessor is its backing field. */
private fun FirBlock?.mentionsField(): Boolean {
  if (this == null) return false
  var found = false
  accept(
      object : FirVisitorVoid() {
        override fun visitElement(element: FirElement) {
          if (found) return
          if (element is FirNamedReference && element.name == StandardNames.BACKING_FIELD) {
            found = true
          } else {
            element.acceptChildren(this)
          }
        }
      },
  )
  return found
}

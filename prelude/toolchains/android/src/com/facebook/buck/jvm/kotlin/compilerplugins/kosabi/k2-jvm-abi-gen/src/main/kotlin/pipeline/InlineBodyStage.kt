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
@file:OptIn(
    com.facebook.DeprecatedForRemovalCompilerApiCompat::class,
    org.jetbrains.kotlin.fir.declarations.DirectDeclarationsAccess::class,
    org.jetbrains.kotlin.fir.symbols.SymbolInternals::class,
)

package com.facebook

import com.facebook.buck.jvm.kotlin.compilerplugins.common.InlineBodyKeepability
import com.facebook.buck.jvm.kotlin.compilerplugins.common.NumberingReplay
import com.facebook.buck.jvm.kotlin.compilerplugins.common.emptiedBodyHadEnumWhens
import com.facebook.buck.jvm.kotlin.compilerplugins.common.foldableConstLiteral
import com.facebook.buck.jvm.kotlin.compilerplugins.common.hasEnumWhenShapes
import com.facebook.buck.jvm.kotlin.compilerplugins.common.isFoldableConst
import com.facebook.buck.jvm.kotlin.compilerplugins.common.isStub
import java.lang.reflect.InvocationTargetException
import java.lang.reflect.Modifier
import java.util.Collections
import java.util.IdentityHashMap
import org.jetbrains.kotlin.backend.common.extensions.IrGenerationExtension
import org.jetbrains.kotlin.backend.common.extensions.IrPluginContext
import org.jetbrains.kotlin.backend.common.lower.DeclarationIrBuilder
import org.jetbrains.kotlin.cli.common.messages.CompilerMessageSeverity
import org.jetbrains.kotlin.cli.common.messages.MessageCollector
import org.jetbrains.kotlin.config.AnalysisFlags
import org.jetbrains.kotlin.config.JvmClosureGenerationScheme
import org.jetbrains.kotlin.config.KotlinCompilerVersion
import org.jetbrains.kotlin.config.LanguageFeature
import org.jetbrains.kotlin.descriptors.ClassKind
import org.jetbrains.kotlin.descriptors.DescriptorVisibilities
import org.jetbrains.kotlin.descriptors.Visibilities
import org.jetbrains.kotlin.fir.FirElement
import org.jetbrains.kotlin.fir.backend.Fir2IrComponentsStorage
import org.jetbrains.kotlin.fir.backend.Fir2IrConfiguration
import org.jetbrains.kotlin.fir.backend.Fir2IrConversionScope
import org.jetbrains.kotlin.fir.backend.Fir2IrDeclarationStorage
import org.jetbrains.kotlin.fir.backend.Fir2IrPluginContext
import org.jetbrains.kotlin.fir.backend.Fir2IrSymbolsMappingForLazyClasses
import org.jetbrains.kotlin.fir.backend.Fir2IrVisitor
import org.jetbrains.kotlin.fir.backend.FirMetadataSource
import org.jetbrains.kotlin.fir.declarations.FirDeclaration
import org.jetbrains.kotlin.fir.declarations.FirFile
import org.jetbrains.kotlin.fir.declarations.FirFunction
import org.jetbrains.kotlin.fir.declarations.FirMemberDeclaration
import org.jetbrains.kotlin.fir.declarations.FirProperty
import org.jetbrains.kotlin.fir.declarations.FirPropertyAccessor
import org.jetbrains.kotlin.fir.declarations.FirRegularClass
import org.jetbrains.kotlin.fir.declarations.FirTypeAlias
import org.jetbrains.kotlin.fir.declarations.getSingleMatchedExpectForActualOrNull
import org.jetbrains.kotlin.fir.declarations.utils.isInline
import org.jetbrains.kotlin.fir.expressions.FirAnnotation
import org.jetbrains.kotlin.fir.expressions.FirBlock
import org.jetbrains.kotlin.fir.expressions.FirExpression
import org.jetbrains.kotlin.fir.expressions.FirFunctionCall
import org.jetbrains.kotlin.fir.expressions.FirLiteralExpression
import org.jetbrains.kotlin.fir.expressions.FirQualifiedAccessExpression
import org.jetbrains.kotlin.fir.languageVersionSettings
import org.jetbrains.kotlin.fir.references.FirNamedReference
import org.jetbrains.kotlin.fir.references.FirResolvedNamedReference
import org.jetbrains.kotlin.fir.symbols.impl.FirCallableSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirNamedFunctionSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirPropertyAccessorSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirPropertySymbol
import org.jetbrains.kotlin.fir.types.ConeClassLikeType
import org.jetbrains.kotlin.fir.types.ConeKotlinType
import org.jetbrains.kotlin.fir.types.ConeTypeParameterType
import org.jetbrains.kotlin.fir.types.FirResolvedTypeRef
import org.jetbrains.kotlin.fir.types.coneType
import org.jetbrains.kotlin.fir.unwrapFakeOverrides
import org.jetbrains.kotlin.fir.visitors.FirVisitorVoid
import org.jetbrains.kotlin.ir.IrBuiltIns
import org.jetbrains.kotlin.ir.IrElement
import org.jetbrains.kotlin.ir.UNDEFINED_OFFSET
import org.jetbrains.kotlin.ir.builders.declarations.addValueParameter
import org.jetbrains.kotlin.ir.builders.declarations.buildFun
import org.jetbrains.kotlin.ir.builders.declarations.buildVariable
import org.jetbrains.kotlin.ir.builders.irBlock
import org.jetbrains.kotlin.ir.builders.irBlockBody
import org.jetbrains.kotlin.ir.builders.irBranch
import org.jetbrains.kotlin.ir.builders.irEquals
import org.jetbrains.kotlin.ir.builders.irGet
import org.jetbrains.kotlin.ir.builders.irNull
import org.jetbrains.kotlin.ir.builders.irTemporary
import org.jetbrains.kotlin.ir.builders.irUnit
import org.jetbrains.kotlin.ir.builders.irWhen
import org.jetbrains.kotlin.ir.declarations.IrClass
import org.jetbrains.kotlin.ir.declarations.IrConstructor
import org.jetbrains.kotlin.ir.declarations.IrDeclaration
import org.jetbrains.kotlin.ir.declarations.IrDeclarationContainer
import org.jetbrains.kotlin.ir.declarations.IrDeclarationOrigin
import org.jetbrains.kotlin.ir.declarations.IrDeclarationParent
import org.jetbrains.kotlin.ir.declarations.IrDeclarationWithVisibility
import org.jetbrains.kotlin.ir.declarations.IrEnumEntry
import org.jetbrains.kotlin.ir.declarations.IrExternalPackageFragment
import org.jetbrains.kotlin.ir.declarations.IrFile
import org.jetbrains.kotlin.ir.declarations.IrFunction
import org.jetbrains.kotlin.ir.declarations.IrModuleFragment
import org.jetbrains.kotlin.ir.declarations.IrProperty
import org.jetbrains.kotlin.ir.declarations.IrSimpleFunction
import org.jetbrains.kotlin.ir.declarations.IrTypeParametersContainer
import org.jetbrains.kotlin.ir.declarations.IrVariable
import org.jetbrains.kotlin.ir.expressions.IrBlock
import org.jetbrains.kotlin.ir.expressions.IrBlockBody
import org.jetbrains.kotlin.ir.expressions.IrBody
import org.jetbrains.kotlin.ir.expressions.IrCall
import org.jetbrains.kotlin.ir.expressions.IrConstructorCall
import org.jetbrains.kotlin.ir.expressions.IrDelegatingConstructorCall
import org.jetbrains.kotlin.ir.expressions.IrErrorExpression
import org.jetbrains.kotlin.ir.expressions.IrExpression
import org.jetbrains.kotlin.ir.expressions.IrFieldAccessExpression
import org.jetbrains.kotlin.ir.expressions.IrFunctionAccessExpression
import org.jetbrains.kotlin.ir.expressions.IrFunctionExpression
import org.jetbrains.kotlin.ir.expressions.IrFunctionReference
import org.jetbrains.kotlin.ir.expressions.IrGetEnumValue
import org.jetbrains.kotlin.ir.expressions.IrGetField
import org.jetbrains.kotlin.ir.expressions.IrGetValue
import org.jetbrains.kotlin.ir.expressions.IrMemberAccessExpression
import org.jetbrains.kotlin.ir.expressions.IrRichFunctionReference
import org.jetbrains.kotlin.ir.expressions.IrStatementOrigin
import org.jetbrains.kotlin.ir.expressions.IrWhen
import org.jetbrains.kotlin.ir.expressions.impl.IrConstImpl
import org.jetbrains.kotlin.ir.expressions.impl.IrGetEnumValueImpl
import org.jetbrains.kotlin.ir.expressions.impl.IrThrowImpl
import org.jetbrains.kotlin.ir.symbols.IrClassSymbol
import org.jetbrains.kotlin.ir.symbols.IrConstructorSymbol
import org.jetbrains.kotlin.ir.symbols.IrSimpleFunctionSymbol
import org.jetbrains.kotlin.ir.symbols.IrSymbol
import org.jetbrains.kotlin.ir.symbols.IrTypeParameterSymbol
import org.jetbrains.kotlin.ir.symbols.impl.IrFakeOverrideSymbolBase
import org.jetbrains.kotlin.ir.types.IrSimpleType
import org.jetbrains.kotlin.ir.types.IrType
import org.jetbrains.kotlin.ir.types.IrTypeProjection
import org.jetbrains.kotlin.ir.types.classOrNull
import org.jetbrains.kotlin.ir.types.classifierOrNull
import org.jetbrains.kotlin.ir.types.getClass
import org.jetbrains.kotlin.ir.types.impl.buildSimpleType
import org.jetbrains.kotlin.ir.types.impl.makeTypeProjection
import org.jetbrains.kotlin.ir.types.makeNullable
import org.jetbrains.kotlin.ir.util.TypeRemapper
import org.jetbrains.kotlin.ir.util.classId
import org.jetbrains.kotlin.ir.util.defaultType
import org.jetbrains.kotlin.ir.util.isEffectivelyExternal
import org.jetbrains.kotlin.ir.util.isFakeOverride
import org.jetbrains.kotlin.ir.util.isFunction
import org.jetbrains.kotlin.ir.util.isNullConst
import org.jetbrains.kotlin.ir.util.isNullable
import org.jetbrains.kotlin.ir.util.isSuspendFunction
import org.jetbrains.kotlin.ir.util.kotlinFqName
import org.jetbrains.kotlin.ir.util.parentAsClass
import org.jetbrains.kotlin.ir.util.remapTypes
import org.jetbrains.kotlin.ir.visitors.IrElementTransformerVoid
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name
import org.jetbrains.kotlin.psi.KtFile

/**
 * Keeps the bodies of non-private inline functions that resolve without Kosabi stubs and that the
 * ABI can carry as plain method bodies (see [InlineBodyKeepability]), and those of the private
 * inline functions that kept bodies call, which the backend inlines into them.
 *
 * Callers inline the body they find in the ABI jar. A kept body is converted to IR after the
 * body-skipping conversion, left alone by the IR stripper and generated as real code. Any other
 * non-private inline body fails the compilation; see [skipBody]. When no function is kept, every
 * later phase runs exactly as before.
 */
internal class InlineBodyStage : AbiGenStage {
  override val name = "InlineBodies"

  val keptFirFunctions: MutableSet<FirFunction> = Collections.newSetFromMap(IdentityHashMap())

  /**
   * The `actual` function of each `expect` function of the module, with the rule of its fragment's
   * session. A body converted after actualization still calls the `expect` function; see
   * [remapExpectCalls].
   */
  private val actuals:
      MutableMap<FirNamedFunctionSymbol, Pair<FirFunction, InlineBodyKeepability>> =
      HashMap()

  /** The `actual` property of each `expect` property of the module, with its fragment's rule. */
  private val actualProperties:
      MutableMap<FirPropertySymbol, Pair<FirProperty, InlineBodyKeepability>> =
      HashMap()

  /**
   * The class that `actual typealias Name<T, ...> = Target<T, ...>` gives each `expect` class of
   * the module, by the class ids of the two.
   */
  private val aliasTargets: MutableMap<ClassId, ClassId> = HashMap()

  /** The `actual` classes of a [multiplatform] module, by class id. */
  private val actualClasses: MutableSet<ClassId> = HashSet()

  /**
   * Whether the module has several fragments (`commonMain`, `jvmMain`), each in its own session.
   */
  private var multiplatform = false

  /** The IR function of each FIR function of a [multiplatform] module. */
  private var irFunctionsByFir: Map<FirFunction, IrSimpleFunction> = emptyMap()

  private var irPropertiesByFir: Map<FirProperty, IrProperty> = emptyMap()

  /** The classes of a [multiplatform] module that are not `expect` classes, by class id. */
  private var moduleClasses: Map<ClassId, IrClass> = emptyMap()

  /** The IR functions whose bodies were restored; the IR stripper leaves exactly these alone. */
  val restoredIrFunctions: MutableSet<IrSimpleFunction> =
      Collections.newSetFromMap(IdentityHashMap())

  /**
   * Kept functions deferred on numbering donors: each kept body restores only once all of its
   * donors have converted for the numbering side effect. Keyed by the kept function.
   */
  private val numberingDonors =
      IdentityHashMap<FirFunction, List<InlineBodyKeepability.TransitiveDonor>>()

  /** Each donor declaration with the (kept function, keep-rejection) pairs waiting on it. */
  private val donorConsumers =
      IdentityHashMap<FirFunction, MutableList<Pair<FirFunction, String>>>()

  /** Whether each visited donor converted cleanly. Absent until the donor's own visit. */
  private val donorConverted = IdentityHashMap<FirFunction, Boolean>()

  /** Each donor declaration with its exact post-codegen identity for the stubber. */
  private val donorMethods = IdentityHashMap<FirFunction, DonorMethod>()

  /**
   * Donor methods to stub post-codegen: real through codegen for the numbering side effect, then
   * replaced with throwing stubs. Read by the bytecode sanitizer.
   */
  val numberingDonorMethods = LinkedHashSet<DonorMethod>()

  /**
   * The lowering of kept inline `@Composable` bodies (the `composableInlineBodies` option); null
   * when it is off, and such bodies are not kept.
   */
  var composableInlineBodies: ComposableInlineBodies? = null

  /** The kept `@Composable` functions, whose bodies [composableInlineBodies] lowers. */
  val composableTargets: MutableSet<FirFunction> = Collections.newSetFromMap(IdentityHashMap())

  /**
   * The bodies that the body-skipping conversion gave the kept `@Composable` functions, which they
   * keep until their lowered bodies are grafted: the emulation reads them.
   */
  private val skippedComposableBodies: MutableMap<IrSimpleFunction, IrBody?> = IdentityHashMap()

  private val whenMappingsOrders = mutableListOf<WhenMappingsOrder>()

  /**
   * Draft ABI (`draft=true`): a body that cannot be kept is reported as a warning and the function
   * gets a throwing body, instead of failing the compilation.
   */
  var draft: Boolean = false

  /**
   * Refuses a body whose calls a declaration of an unreadable dependency could shadow (the
   * `unreadableDeclarations` option); null without the option.
   */
  var unreadableShadowing: UnreadableShadowing? = null

  /** The functions whose bodies a draft ABI replaces with a throwing body. */
  private val draftThrowingBodies: MutableSet<FirFunction> =
      Collections.newSetFromMap(IdentityHashMap())

  /**
   * Kept functions and the numbers that their placeholders take (see [addNumberingPlaceholder]).
   */
  private val numberingPlaceholders: MutableMap<FirFunction, NumberingReplay> = IdentityHashMap()
  private val numberingPlaceholderFunctions: MutableSet<IrSimpleFunction> =
      Collections.newSetFromMap(IdentityHashMap())

  /**
   * Runs the rule on every own source file and stand-in source file ([standInPaths]). Must run
   * before any FIR cleanup.
   */
  fun decide(
      analysisResults: FrontendOutputCompat,
      sourceFiles: List<KtFile>,
      messageCollector: MessageCollector,
      pluginTriggerAnnotations: Set<String> = emptySet(),
      lambdasScheme: JvmClosureGenerationScheme? = null,
      standInPaths: Set<String> = emptySet(),
      // Resolves the stand-in file at the path whole, before its bodies are read.
      resolveStandIn: (String) -> Unit = {},
      // Resolves the implicit types of the declarations that the function's body reads.
      resolveImplicitTypesReadBy: (FirFunction) -> Unit = {},
  ) {
    val stubPaths =
        sourceFiles.filter { it.isStub() }.map { it.viewProvider.virtualFile.path }.toSet()
    multiplatform = analysisResults.outputs.size > 1
    // A member of a class that a typealias actualizes is a member of the typealias's target, which
    // has no body in this module to keep: [remapExpectCalls] calls the target's member.
    val isActualKept: (FirCallableSymbol<*>) -> Boolean = { expect ->
      when {
        expect.callableId?.classId?.let { it in aliasTargets } == true -> true
        expect is FirNamedFunctionSymbol ->
            actuals[expect]?.let { (actual, rule) ->
              !actual.isInline || rule.isWithoutBytecode(actual) || rule.isKeepable(actual)
            } == true
        expect is FirPropertySymbol ->
            actualProperties[expect]?.let { (actual, rule) ->
              listOfNotNull(actual.getter, actual.setter).all {
                !it.isInline || rule.isKeepable(it)
              }
            } == true
        else -> false
      }
    }
    val rules =
        analysisResults.outputs.map { output ->
          // The functions of the stand-in files, and the file of each. A stand-in body is kept
          // only when a kept body inlines it (transitively), for that body to inline it; the
          // dependency's own build checks the others.
          val standInFiles: MutableMap<FirFunction, String> = IdentityHashMap()
          for (firFile in output.fir.toList()) {
            val path = firFile.sourceFile?.path ?: continue
            if (path in standInPaths)
                forEachFunction(firFile.declarations) { standInFiles[it] = path }
          }
          // Stub declarations stand in for dependencies with guessed signatures, so they never
          // count. The rules of all fragments exist before any decides: a body of one fragment
          // can call an `expect` function whose `actual` function another fragment's rule checks.
          val rule = InlineBodyKeepability(
              output.session,
              lowerableOnly = true,
              isStubFile = { it.sourceFile?.path in stubPaths },
              isLibraryDeclarationAllowed = { _, _ -> true },
              pluginTriggerAnnotations = pluginTriggerAnnotations,
              // As `JvmBackendConfig.lambdasScheme` decides it.
              lambdasAreIndy =
                  (lambdasScheme
                      ?: if (
                          output.session.languageVersionSettings.supportsFeature(
                              LanguageFeature.LightweightLambdas,
                          )
                      ) {
                        JvmClosureGenerationScheme.INDY
                      } else {
                        JvmClosureGenerationScheme.CLASS
                      }) == JvmClosureGenerationScheme.INDY,
              prepare = { function ->
                standInFiles[function]?.let(resolveStandIn)
                resolveImplicitTypesReadBy(function)
              },
              optInArgumentMarkers =
                  output.session.languageVersionSettings.getFlag(AnalysisFlags.optIn).toSet(),
              composableBodies = composableInlineBodies != null,
              isActualKept = isActualKept,
              isPlatformFragment = output === analysisResults.outputs.last(),
              // [remapExpectCalls] names the target of an `actual typealias` it records, or the
              // module's `actual` class.
              isExpectClassActualized =
                  if (multiplatform) {
                    { it in aliasTargets || it in actualClasses }
                  } else {
                    null
                  },
          )
          if (multiplatform)
              for (firFile in output.fir.toList()) collectActuals(firFile.declarations, rule)
          Triple(output, standInFiles, rule)
        }
    for ((output, standInFiles, rule) in rules) {
      val kept = mutableListOf<FirFunction>()
      val files: MutableMap<FirFunction, FirFile> = IdentityHashMap()
      val ownDeclarations: MutableSet<FirDeclaration> = Collections.newSetFromMap(IdentityHashMap())
      if (unreadableShadowing != null) {
        for (firFile in output.fir.toList()) {
          forEachFunction(firFile.declarations) { files[it] = firFile }
          val path = firFile.sourceFile?.path
          if (path !in stubPaths && path !in standInPaths) ownDeclarations += firFile.declarations
        }
      }
      for (firFile in output.fir.toList()) {
        if (firFile.sourceFile?.path in stubPaths) continue
        if (firFile.sourceFile?.path in standInPaths) continue
        forEachFunction(firFile.declarations) {
          val shadowed =
              if (unreadableShadowing != null && rule.isCandidate(it) && rule.isKeepable(it)) {
                shadowedCall(it, rule, standInFiles, files, ownDeclarations)
              } else {
                null
              }
          when {
            !rule.isCandidate(it) -> {}
            shadowed != null -> skipBody(messageCollector, functionDisplayName(it), shadowed, it)
            rule.isKeepable(it) -> {
              when (val scan = rule.transitiveNumberingDonors(it)) {
                is InlineBodyKeepability.NumberingDonorScan.None -> kept += it
                is InlineBodyKeepability.NumberingDonorScan.Unmappable ->
                    skipBody(messageCollector, functionDisplayName(it), scan.reason, it)
                is InlineBodyKeepability.NumberingDonorScan.Found -> {
                  val methods =
                      scan.donors.mapNotNull { donor ->
                        donorMethod(donor, firFile)?.let { donor to it }
                      }
                  if (methods.size != scan.donors.size) {
                    // A donor without an exact descriptor, owner or JVM name cannot be stubbed
                    // post-codegen: nothing can be reconstructed, so the consumer is rejected
                    // now, with the failing donor's own reason (not the first donor's).
                    val resolved = methods.mapTo(HashSet()) { it.first }
                    val culprit = scan.donors.firstOrNull { it !in resolved } ?: scan.donors.first()
                    skipBody(
                        messageCollector,
                        functionDisplayName(it),
                        culprit.reason,
                        it,
                    )
                  } else {
                    kept += it
                    numberingDonors[it] = scan.donors
                    for ((donor, method) in methods) {
                      donorMethods[donor.donor] = method
                      val waiting = donorConsumers.getOrPut(donor.donor) { mutableListOf() }
                      waiting += it to donor.reason
                    }
                  }
                }
              }
            }
            else ->
                skipBody(
                    messageCollector,
                    functionDisplayName(it),
                    rule.keepRejectReason(it) ?: "unresolved or not lowerable",
                    it,
                )
          }
        }
      }
      // The backend inlines a private inline callee's body into the kept body, so that body is
      // restored too, and the IR stripper keeps the callee in its class or file. The same holds
      // for a stand-in inline callee.
      while (kept.isNotEmpty()) {
        val function = kept.removeAt(kept.lastIndex)
        if (!keptFirFunctions.add(function)) continue
        standInFiles[function]?.let { keptStandInPaths += it }
        for (callee in rule.privateInlineCalleesOf(function)) {
          // The caller is keepable only when its private inline callees are.
          check(rule.isKeepable(callee)) { "${functionDisplayName(callee)} is not keepable" }
          kept += callee
        }
        if (standInFiles.isNotEmpty()) {
          for (callee in inlineCalleesOf(function, standInFiles)) {
            // The caller is keepable only when its same-module inline callees are.
            check(rule.isKeepable(callee)) { "${functionDisplayName(callee)} is not keepable" }
            kept += callee
          }
        }
      }
      for ((function, markers) in rule.optInArgumentMarkersOf) {
        if (function !in keptFirFunctions) continue
        messageCollector.report(
            CompilerMessageSeverity.WARNING,
            "kosabi inline bodies: the body of inline function `${functionDisplayName(function)}` " +
                "is kept with ${markers.joinToString { "'$it'" }}, which the classpath does not " +
                "show as an opt-in marker (a Kosabi stub); `-opt-in` names it, so it is kept as one.",
        )
      }
      numberingPlaceholders += rule.numberingPlaceholders(keptFirFunctions)
    }
    if (composableInlineBodies != null) {
      keptFirFunctions.filterTo(composableTargets) {
        InlineBodyKeepability.isComposable(it) || InlineBodyKeepability.hasComposableLambda(it)
      }
    }
  }

  /**
   * The paths of the stand-in files that declare a kept body: the files whose IR the backend needs.
   * See [decide].
   */
  val keptStandInPaths: MutableSet<String> = HashSet()

  /**
   * The first call that [unreadableShadowing] reports in [function] or in the inline bodies that
   * the backend inlines into it with it (private and stand-in inline callees, transitively).
   */
  private fun shadowedCall(
      function: FirFunction,
      rule: InlineBodyKeepability,
      standInFiles: Map<FirFunction, String>,
      files: Map<FirFunction, FirFile>,
      ownDeclarations: Set<FirDeclaration>,
  ): String? {
    val shadowing = unreadableShadowing ?: return null
    val seen: MutableSet<FirFunction> = Collections.newSetFromMap(IdentityHashMap())
    val pending = mutableListOf(function)
    while (pending.isNotEmpty()) {
      val next = pending.removeAt(pending.lastIndex)
      if (!seen.add(next)) continue
      val file = files[next] ?: continue
      shadowing.shadowedCall(next, file, ownDeclarations)?.let {
        return if (next === function) it else "$it, in `${functionDisplayName(next)}`"
      }
      pending += rule.privateInlineCalleesOf(next)
      if (standInFiles.isNotEmpty()) {
        pending += inlineCalleesOf(next, standInFiles)
      }
    }
    return null
  }

  /** The stand-in inline functions and property accessors that [function] calls. */
  private fun inlineCalleesOf(
      function: FirFunction,
      standInFiles: Map<FirFunction, String>,
  ): List<FirFunction> {
    val callees = mutableListOf<FirFunction>()
    function.acceptChildren(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            if (element is FirQualifiedAccessExpression) {
              when (
                  val callee =
                      (element.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
              ) {
                is FirNamedFunctionSymbol -> {
                  val fir = callee.unwrapFakeOverrides().fir
                  if (fir in standInFiles) callees += fir
                }
                is FirPropertySymbol ->
                    callee.unwrapFakeOverrides().fir.let { property ->
                      property.getter?.let { if (it in standInFiles) callees += it }
                      property.setter?.let { if (it in standInFiles) callees += it }
                    }
                else -> {}
              }
            }
            element.acceptChildren(this)
          }
        },
    )
    return callees.filter { it.isInline }
  }

  private fun forEachFunction(declarations: List<FirDeclaration>, action: (FirFunction) -> Unit) {
    for (declaration in declarations) {
      when (declaration) {
        is FirFunction -> action(declaration)
        // Property accessors are functions in FIR but not members of the declaration list:
        // without this, inline accessors are silently stripped to default stubs.
        is FirProperty -> {
          declaration.getter?.let(action)
          declaration.setter?.let(action)
        }
        is FirRegularClass -> forEachFunction(declaration.declarations, action)
        else -> {}
      }
    }
  }

  // Accessor symbols carry no callable id; name them through their property.
  private fun functionDisplayName(function: FirFunction): String {
    function.symbol.callableId?.let {
      return "$it"
    }
    val property =
        (function as? FirPropertyAccessor)?.propertySymbol?.callableId ?: return "<anonymous>"
    val accessor =
        if ((function.symbol as? FirPropertyAccessorSymbol)?.isGetter != false) ".get" else ".set"
    return "$property$accessor"
  }

  /**
   * Restores the kept `@Composable` bodies and lowers them with the Compose plugin (see
   * [ComposableInlineBodies]). Runs before the Compose ABI emulation; [createExtension] grafts the
   * lowered bodies into the emulated functions.
   */
  fun createComposableLoweringExtension(messageCollector: MessageCollector): IrGenerationExtension =
      object : IrGenerationExtension {
        override fun generate(moduleFragment: IrModuleFragment, pluginContext: IrPluginContext) {
          val lowering = composableInlineBodies ?: return
          val targets = mutableListOf<IrSimpleFunction>()
          moduleFragment.acceptChildren(
              object : IrElementVisitorVoidCompat() {
                override fun visitElement(element: IrElement) {
                  element.acceptChildren(this, null)
                }

                override fun visitSimpleFunction(declaration: IrSimpleFunction) {
                  if (firFunctionOf(declaration)?.let { it in composableTargets } != true) return
                  val skipped = declaration.body
                  restore(declaration, pluginContext, messageCollector, composable = true)
                  if (declaration in restoredIrFunctions) {
                    targets += declaration
                    skippedComposableBodies[declaration] = skipped
                  }
                }
              },
              null,
          )
          // For a function that is not composable, the lowering keeps a composable lambda of a
          // default value in the parameter, which the graft does not reach.
          val defaultLambdaTargets = targets.filter { target ->
            firFunctionOf(target)?.let {
              !InlineBodyKeepability.isComposable(it) &&
                  InlineBodyKeepability.hasComposableLambdaInDefaults(it)
            } == true
          }
          targets -= defaultLambdaTargets.toSet()
          for (target in defaultLambdaTargets) {
            target.body = skippedComposableBodies[target]
            dropComposableBody(
                target,
                "a composable lambda in a default value of a function that is not composable",
                messageCollector,
            )
          }
          val reasons =
              try {
                lowering.lower(moduleFragment, targets, pluginContext)
              } catch (e: VirtualMachineError) {
                throw e
              } catch (e: Throwable) {
                targets.associateWith { "lowering it failed: $e" }
              }
          lowering.pluginFailure?.let {
            // The plugin may have changed external declarations before it failed: no ABI, draft
            // or not, is written from this IR.
            messageCollector.report(
                CompilerMessageSeverity.ERROR,
                "Kosabi inline bodies: lowering the kept @Composable bodies failed: $it",
            )
          }
          for (target in targets) {
            // The emulation transforms the signature; [createExtension] grafts the lowered body.
            target.body = skippedComposableBodies[target]
            reasons[target]?.let { dropComposableBody(target, it, messageCollector) }
          }
        }
      }

  private fun dropComposableBody(
      function: IrSimpleFunction,
      reason: String,
      messageCollector: MessageCollector,
  ) {
    restoredIrFunctions -= function
    function.body = skippedComposableBodies[function]
    val firFunction = firFunctionOf(function) ?: return
    skipBody(
        messageCollector,
        "${firFunction.symbol.callableId}",
        "its @Composable body cannot be lowered here: $reason",
        firFunction,
    )
  }

  fun createExtension(
      messageCollector: MessageCollector,
      inlineDisabled: Boolean = false,
  ): IrGenerationExtension =
      object : IrGenerationExtension {
        override fun generate(moduleFragment: IrModuleFragment, pluginContext: IrPluginContext) {
          if (multiplatform) indexModule(moduleFragment)
          composableInlineBodies?.let { lowering ->
            for (function in restoredIrFunctions.toList()) {
              if (!lowering.isLowered(function)) continue
              val problem =
                  try {
                    lowering.graft(function)
                  } catch (e: VirtualMachineError) {
                    throw e
                  } catch (e: Throwable) {
                    "grafting the lowered body failed: $e"
                  }
              problem?.let { dropComposableBody(function, it, messageCollector) }
            }
            lowering.graftFailure?.let {
              messageCollector.report(
                  CompilerMessageSeverity.ERROR,
                  "Kosabi inline bodies: grafting the kept @Composable bodies failed: $it",
              )
            }
          }
          if (keptFirFunctions.isNotEmpty() || numberingDonors.isNotEmpty()) {
            moduleFragment.acceptChildren(
                object : IrElementVisitorVoidCompat() {
                  override fun visitElement(element: IrElement) {
                    element.acceptChildren(this, null)
                  }

                  override fun visitSimpleFunction(declaration: IrSimpleFunction) {
                    restore(declaration, pluginContext, messageCollector)
                  }
                },
                null,
            )
          }
          buildLocalClassFakeOverrides(restoredIrFunctions, moduleFragment, pluginContext)
          resolveFakeOverrideSymbols(restoredIrFunctions)
          // Module-scope bodies can carry calls whose callee is an unbound fake override
          // (inherited member): nothing downstream can resolve the owner and the JVM
          // backend crashes reading it. Rebind such callees to the matching declared
          // member of the receiver's class, grounded by the enclosing function's FIR.
          // Anything still unbound afterwards keeps the previous behavior.
          val funStack = ArrayDeque<IrSimpleFunction>()
          moduleFragment.acceptChildren(
              object : IrElementVisitorVoidCompat() {
                override fun visitSimpleFunction(declaration: IrSimpleFunction) {
                  if (declaration.body == null && !declaration.hasCompatDefaultValue()) {
                    return
                  }
                  funStack.addLast(declaration)
                  declaration.acceptChildren(this, null)
                  funStack.removeLast()
                }

                override fun visitElement(element: IrElement) {
                  if (element is IrCall && funStack.isNotEmpty() && !element.symbol.isBound) {
                    funStack
                        .lastOrNull()
                        ?.let { firFunctionOf(it)?.body }
                        ?.let { firBody ->
                          bindCallee(element, firBody, pluginContext)
                        }
                  }
                  element.acceptChildren(this, null)
                }
              },
              null,
          )
          dropBodiesWithUnboundCallees(messageCollector)
          recordWhenMappingsOrders(moduleFragment, pluginContext, messageCollector, inlineDisabled)
        }
      }

  /**
   * Replaces the bodies of the inline functions that a [draft] ABI could not keep with `throw
   * null`, the body jvm-abi-gen gives the state machine of a suspend inline function. Runs after
   * every other inline-body extension, which can still give up on a body.
   */
  fun createDraftThrowingBodyExtension(): IrGenerationExtension =
      object : IrGenerationExtension {
        override fun generate(moduleFragment: IrModuleFragment, pluginContext: IrPluginContext) {
          if (draftThrowingBodies.isEmpty()) return
          moduleFragment.acceptChildren(
              object : IrElementVisitorVoidCompat() {
                override fun visitElement(element: IrElement) {
                  element.acceptChildren(this, null)
                }

                override fun visitSimpleFunction(declaration: IrSimpleFunction) {
                  if (firFunctionOf(declaration) !in draftThrowingBodies) return
                  declaration.body =
                      DeclarationIrBuilder(pluginContext, declaration.symbol).irBlockBody {
                        +IrThrowImpl(
                            startOffset,
                            endOffset,
                            context.irBuiltIns.nothingType,
                            irNull(),
                        )
                      }
                  restoredIrFunctions -= declaration
                }
              },
              null,
          )
        }
      }

  /**
   * Adds the methods that replay the `$WhenMappings` order recorded by [recordWhenMappingsOrders],
   * and the placeholders that take the numbers of earlier same-named bodies the ABI does not keep
   * (see [addNumberingPlaceholder]). Runs after the IR stripper, which would drop a private method,
   * and checks that every replayed enum survived it.
   */
  fun createWhenMappingsOrderExtension(messageCollector: MessageCollector): IrGenerationExtension =
      object : IrGenerationExtension {
        override fun generate(moduleFragment: IrModuleFragment, pluginContext: IrPluginContext) {
          for (order in whenMappingsOrders) {
            addWhenMappingsOrderMethod(order, moduleFragment, pluginContext, messageCollector)
          }
          whenMappingsOrders.clear()
          for (function in restoredIrFunctions.toList()) {
            val replay = firFunctionOf(function)?.let { numberingPlaceholders[it] } ?: continue
            addNumberingPlaceholder(
                function,
                replay,
                moduleFragment,
                pluginContext,
                messageCollector,
            )
          }
          numberingPlaceholders.clear()
          numberingPlaceholderFunctions.clear()
        }
      }

  /**
   * Adds a private placeholder named like the kept [function] right before it, which takes the
   * numbers that earlier same-named bodies take in the full compile and the ABI empties (see
   * `InlineBodyKeepability.numberingReplayRejectReason`): one special-named local variable per
   * local class number (`InventNamesForLocalClasses` numbers it like an anonymous class), and a
   * local function named after [NUMBERING_PLACEHOLDER_MARKER], repeated once per lifted-function
   * number (`InventNamesForLocalFunctions` numbers a repeated local function name). Its parameters,
   * of type `DefaultConstructorMarker?` and named [NUMBERING_PLACEHOLDER_MARKER], one more for each
   * placeholder of the same name, keep its JVM signature apart from the class's other methods;
   * [NumberingPlaceholderRemover] removes it and its lifted local functions from the class file.
   */
  @Suppress("OPT_IN_USAGE_ERROR") // compatValueParameters: see restoreDefaultValues.
  private fun addNumberingPlaceholder(
      function: IrSimpleFunction,
      replay: NumberingReplay,
      moduleFragment: IrModuleFragment,
      pluginContext: IrPluginContext,
      messageCollector: MessageCollector,
  ) {
    val container = function.parent as? IrDeclarationContainer
    val index = container?.declarations?.indexOfFirst { it === function } ?: -1
    val marker = pluginContext.referenceClass(DEFAULT_CONSTRUCTOR_MARKER)
    // Each placeholder of a name takes one more marker parameter than the previous one.
    val sameNamed =
        container?.declarations.orEmpty().filter {
          it is IrSimpleFunction && it.name == function.name
        }
    val parameterCount = 1 + sameNamed.count { it in numberingPlaceholderFunctions }
    val clashes = sameNamed.any { other ->
      other !in numberingPlaceholderFunctions &&
          (other as IrSimpleFunction).compatValueParameters.let { parameters ->
            parameters.size == parameterCount && parameters.all { it.type.classOrNull == marker }
          }
    }
    if (
        container == null ||
            index < 0 ||
            marker == null ||
            clashes ||
            !isInModule(function, moduleFragment, null)
    ) {
      val firFunction = firFunctionOf(function) ?: return
      skipBody(
          messageCollector,
          functionDisplayName(firFunction),
          "not lowerable: the source-only ABI cannot replay the numbers that earlier " +
              "`${function.name}` bodies take",
          firFunction,
      )
      return
    }
    val factory = pluginContext.irFactory
    val placeholder =
        factory
            .buildFun {
              name = function.name
              returnType = pluginContext.irBuiltIns.unitType
              visibility = DescriptorVisibilities.PRIVATE
            }
            .also { it.parent = container as IrDeclarationParent }
    repeat(parameterCount) {
      placeholder.addValueParameter(
          NUMBERING_PLACEHOLDER_MARKER,
          marker.owner.defaultType.makeNullable(),
      )
    }
    placeholder.body =
        factory.createBlockBody(UNDEFINED_OFFSET, UNDEFINED_OFFSET).apply {
          repeat(replay.localClasses) {
            statements +=
                buildVariable(
                    placeholder,
                    UNDEFINED_OFFSET,
                    UNDEFINED_OFFSET,
                    IrDeclarationOrigin.DEFINED,
                    Name.special("<kosabi numbering>"),
                    pluginContext.irBuiltIns.anyNType,
                    isVar = true,
                )
          }
          // The first local function takes no number; each repetition of its name takes one. The
          // backend keeps the names used per class and name, so each placeholder of a name
          // declares its own.
          if (replay.liftedFunctions > 0) {
            repeat(replay.liftedFunctions + 1) {
              statements +=
                  factory
                      .buildFun {
                        name = Name.identifier("$NUMBERING_PLACEHOLDER_MARKER$parameterCount")
                        returnType = pluginContext.irBuiltIns.unitType
                        visibility = DescriptorVisibilities.LOCAL
                      }
                      .also {
                        it.parent = placeholder
                        it.body = factory.createBlockBody(UNDEFINED_OFFSET, UNDEFINED_OFFSET)
                      }
            }
          }
        }
    container.declarations.add(index, placeholder)
    numberingPlaceholderFunctions += placeholder
  }

  /**
   * Restored bodies are converted after fir2ir built the fake overrides of the module's classes, so
   * an anonymous object of a kept body has none, and a call to one of its inherited members cannot
   * be resolved. Builds them as fir2ir does (`Fir2IrPipeline.buildFakeOverrides`), each object
   * before the objects nested in it. Reflective like [resolveFakeOverrideSymbols]; an object it
   * cannot handle is left to the backend, which fails loud.
   */
  private fun buildLocalClassFakeOverrides(
      functions: Collection<IrSimpleFunction>,
      moduleFragment: IrModuleFragment,
      pluginContext: IrPluginContext,
  ) {
    val localClasses = mutableListOf<IrClass>()
    for (function in functions) {
      function.body?.acceptChildren(
          object : IrElementVisitorVoidCompat() {
            override fun visitElement(element: IrElement) {
              if (element is IrClass) localClasses += element
              element.acceptChildren(this, null)
            }
          },
          null,
      )
    }
    if (localClasses.isEmpty()) return
    reflectiveOrNull {
      val storage =
          Fir2IrPluginContext::class.java.declaredField("c").get(pluginContext)
              as Fir2IrComponentsStorage
      // A constructor this compiler version does not have leaves the objects to the backend, as a
      // missing class does (`firstOrNull`: `single` would throw past [reflectiveOrNull]).
      val delegatedStrategyConstructor =
          Class.forName("org.jetbrains.kotlin.fir.backend.Fir2IrDelegatedMembersGenerationStrategy")
              .constructors
              .firstOrNull { it.parameterCount == 5 } ?: return
      // No delegation info: the keepability check rejects objects with delegated supertypes.
      val delegatedStrategy =
          delegatedStrategyConstructor.newInstance(
              pluginContext.irFactory,
              pluginContext.irBuiltIns,
              storage.extensions,
              emptyMap<Any, Any>(),
              null,
          )
      // JVM: generic clashes from one supertype are allowed, and published API overrides from
      // other modules are not. Kotlin 2.5 adds the leaf module's descriptor, which fir2ir takes
      // from the module fragment.
      val strategyConstructor =
          Class.forName("org.jetbrains.kotlin.fir.backend.Fir2IrFakeOverrideStrategy")
              .constructors
              .firstOrNull { it.parameterCount == 3 || it.parameterCount == 4 } ?: return
      val strategy =
          if (strategyConstructor.parameterCount == 4) {
            strategyConstructor.newInstance(
                true,
                true,
                delegatedStrategy,
                moduleFragment.descriptor,
            )
          } else {
            strategyConstructor.newInstance(true, true, delegatedStrategy)
          }
      val typeSystem =
          Class.forName("org.jetbrains.kotlin.backend.jvm.JvmIrTypeSystemContext")
              .getConstructor(IrBuiltIns::class.java)
              .newInstance(pluginContext.irBuiltIns)
      val builderClass = Class.forName("org.jetbrains.kotlin.ir.overrides.IrFakeOverrideBuilder")
      val builderConstructor =
          builderClass.constructors.firstOrNull { it.parameterCount == 3 } ?: return
      val builder =
          builderConstructor.newInstance(
              typeSystem,
              strategy,
              storage.extensions.externalOverridabilityConditions,
          )
      val build =
          builderClass.getMethod(
              "buildFakeOverridesForClass",
              IrClass::class.java,
              Boolean::class.javaPrimitiveType,
          )
      for (irClass in localClasses) build.invoke(builder, irClass, false)
      strategy.javaClass.methods
          .firstOrNull { it.name == "clearFakeOverrideFields" }
          ?.invoke(strategy)
    }
  }

  /**
   * Restored bodies are converted after fir2ir resolved its special fake-override symbols, so a
   * call to an inherited member (a fake override of a library class, for example) still names an
   * unbound [org.jetbrains.kotlin.ir.symbols.impl.IrFakeOverrideSymbolBase], and the JVM backend
   * crashes reading its owner. Runs the compiler's own resolver over those bodies, as fir2ir does
   * for the rest of the module. Reflective because its constructor differs across compiler
   * versions; anything it cannot resolve is left to [bindCallee].
   */
  private fun resolveFakeOverrideSymbols(functions: Collection<IrSimpleFunction>) {
    if (functions.isEmpty()) return
    val visitor =
        try {
          val resolverClass =
              Class.forName(
                  "org.jetbrains.kotlin.backend.common.actualizer.SpecialFakeOverrideSymbolsResolver",
              )
          val visitorClass =
              Class.forName(
                  "org.jetbrains.kotlin.backend.common.actualizer.SpecialFakeOverrideSymbolsResolverVisitor",
              )
          val constructor =
              resolverClass.constructors.firstOrNull { it.parameterCount == 0 } ?: return
          visitorClass.getConstructor(resolverClass).newInstance(constructor.newInstance())
              as IrElementVisitorVoidCompat
        } catch (_: ReflectiveOperationException) {
          return
        } catch (_: ClassCastException) {
          return
        }
    for (function in functions) {
      try {
        function.accept(visitor, null)
      } catch (_: IllegalStateException) {
        // No override found for some symbol: bindCallee gets the remaining ones.
      }
    }
  }

  private fun restore(
      function: IrSimpleFunction,
      pluginContext: IrPluginContext,
      messageCollector: MessageCollector,
      composable: Boolean = false,
  ) {
    val firFunction = firFunctionOf(function) ?: return
    // A numbering donor converts at its own visit, before any consumer needs its side effect.
    if (convertNumberingDonor(function, firFunction, pluginContext, messageCollector)) return
    if (firFunction !in keptFirFunctions) return
    // Restored and lowered by createComposableLoweringExtension.
    if (!composable && firFunction in composableTargets) return
    // A deferred consumer restores only once all of its donors converted cleanly behind kept
    // callees: every in-module symbol on every consumption path must be present for the IR-time
    // inlining to reproduce the full compilation's numbering (library reified terminals regenerate
    // from the dependency in every compilation, so they need no keeping).
    numberingDonors[firFunction]?.let { donors ->
      fun isDonorReady(donor: InlineBodyKeepability.TransitiveDonor): Boolean =
          donorConverted[donor.donor] == true &&
              donor.callees.all { callee ->
                donor.terminals.any { it === callee } ||
                    keptFirFunctions.any { it.symbol === callee }
              }
      if (!donors.all(::isDonorReady)) {
        if (firFunction in keptFirFunctions) {
          keptFirFunctions -= firFunction
          skipBody(
              messageCollector,
              functionDisplayName(firFunction),
              (donors.firstOrNull { !isDonorReady(it) } ?: donors.first()).reason,
              firFunction,
          )
        }
        return
      }
    }
    val name = "${firFunction.symbol.callableId}"
    val body =
        try {
          convertBody(pluginContext, function, firFunction)
        } catch (e: Throwable) {
          val cause = (e as? InvocationTargetException)?.targetException ?: e
          when {
            isKosabiCompilerInternalsFailure(e) ->
                reportCompilerInternalsFailure(messageCollector, cause)
            e is Exception ->
                skipBody(messageCollector, name, "converting it to IR failed: $cause", firFunction)
            else -> throw e
          }
          return
        }
    var hasError = false
    body.acceptChildren(
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            if (element is IrErrorExpression) hasError = true
            element.acceptChildren(this, null)
          }
        },
        null,
    )
    if (hasError) {
      skipBody(messageCollector, name, "its IR contains error expressions", firFunction)
      return
    }
    if (draft && hasCallWithMissingArgument(body)) {
      skipBody(messageCollector, name, "its IR has a call without an argument", firFunction)
      return
    }
    foldOwnConsts(body)
    function.body = body
    if (!restoreDefaultValues(pluginContext, function, firFunction, messageCollector, name)) return
    restoredIrFunctions += function
  }

  private fun hasCallWithMissingArgument(body: IrElement): Boolean {
    var missing = false
    body.acceptChildren(
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            if (element is IrFunctionAccessExpression && element.hasMissingArgumentCompat()) {
              missing = true
            }
            element.acceptChildren(this, null)
          }
        },
        null,
    )
    return missing
  }

  // Converts a numbering donor for its IR-time side effect: the donor method lowers real so the
  // kept consumers behind it number their local classes exactly as in a full compile, and the
  // bytecode sanitizer stubs it post-codegen. Returns true when [firFunction] is a donor. Any
  // failure strips every waiting consumer with the transitive reason. Donor defaults are not
  // restored: the stubbed method is discarded.
  private fun convertNumberingDonor(
      function: IrSimpleFunction,
      firFunction: FirFunction,
      pluginContext: IrPluginContext,
      messageCollector: MessageCollector,
  ): Boolean {
    val consumers = donorConsumers[firFunction] ?: return false
    val identity = donorMethods[firFunction]
    if (identity == null) {
      for ((kept, reason) in consumers) {
        keptFirFunctions -= kept
        skipBody(messageCollector, functionDisplayName(kept), reason, kept)
      }
      donorConverted[firFunction] = false
      return true
    }
    val body =
        try {
          convertBody(pluginContext, function, firFunction)
        } catch (e: Throwable) {
          val cause = (e as? InvocationTargetException)?.targetException ?: e
          if (isKosabiCompilerInternalsFailure(e)) {
            reportCompilerInternalsFailure(messageCollector, cause)
            for ((kept, _) in consumers) keptFirFunctions -= kept
          } else if (e is Exception) {
            for ((kept, reason) in consumers) {
              if (keptFirFunctions.remove(kept)) {
                skipBody(messageCollector, functionDisplayName(kept), reason, kept)
              }
            }
          } else {
            throw e
          }
          donorConverted[firFunction] = false
          return true
        }
    var hasError = false
    body.acceptChildren(
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            if (element is IrErrorExpression) hasError = true
            element.acceptChildren(this, null)
          }
        },
        null,
    )
    if (hasError) {
      for ((kept, reason) in consumers) {
        if (keptFirFunctions.remove(kept)) {
          skipBody(messageCollector, functionDisplayName(kept), reason, kept)
        }
      }
      donorConverted[firFunction] = false
      return true
    }
    foldOwnConsts(body)
    function.body = body
    restoredIrFunctions += function
    numberingDonorMethods += identity
    donorConverted[firFunction] = true
    return true
  }

  // The JVM internal name of the class owning [donor]: package segments joined with `/`,
  // nested classes with `$`. A top-level donor lives in the file facade. Null when it cannot
  // be established exactly (fail closed: without the owner the donor cannot be stubbed
  // post-codegen, so its consumers are rejected instead).
  private fun donorOwnerInternalName(donor: FirFunction, firFile: FirFile): String? {
    donor.symbol.callableId?.classId?.let { classId ->
      if (classId.isLocal) return null
      val pkg = classId.packageFqName.asString()
      val pkgPrefix = if (pkg.isEmpty()) "" else pkg.replace('.', '/') + "/"
      return pkgPrefix + classId.relativeClassName.asString().replace('.', '$')
    }
    return fileFacadeInternalName(firFile)
  }

  /**
   * The exact post-codegen identity of [donor] for the stubber, or null when it cannot be
   * established. Only public donors are reconstructed: private declarations never reach codegen,
   * and internal JVM names carry module mangling the descriptor cannot name.
   */
  private fun donorMethod(
      donor: InlineBodyKeepability.TransitiveDonor,
      firFile: FirFile,
  ): DonorMethod? {
    val desc = donor.donorDesc ?: return null
    val (owner, name) = donorMethodIdentity(donor.donor, firFile) ?: return null
    return DonorMethod(owner, name, desc)
  }

  private fun donorMethodIdentity(donor: FirFunction, firFile: FirFile): Pair<String, String>? {
    // Public donors stub by source name. Top-level `internal fun` keeps its source name on JVM
    // (driver-verified on master: `public static final` with no suffix), so internal donors with
    // no class owner stub the same way. Internal class/object/companion members mangle and stay
    // Tier-2, as do private declarations (never reach codegen).
    val visibility = (donor as? FirMemberDeclaration)?.status?.visibility ?: return null
    val callableId = donor.symbol.callableId ?: return null
    if (
        visibility != Visibilities.Public &&
            (visibility != Visibilities.Internal || callableId.classId != null)
    ) {
      return null
    }
    val name = donorJvmName(donor) ?: return null
    val owner = donorOwnerInternalName(donor, firFile) ?: return null
    return owner to name
  }

  // The donor's JVM name: its `@JvmName`, or its source name. The donor is always public or
  // top-level internal here (see [donorMethodIdentity]), so the source name is exact.
  // Value-class/unsigned-param donors are excluded via a null descriptor before this runs.
  private fun donorJvmName(donor: FirFunction): String? {
    jvmNameAnnotationValue(donor.annotations)?.let {
      return it
    }
    return (donor.symbol as? FirNamedFunctionSymbol)?.name?.asString()
  }

  // The internal name of the file facade for [firFile]: its `@JvmName` (a dotted name carries its
  // own package), or the capitalized file stem with `Kt` (non-identifier ASCII characters become
  // `_`, as the backend sanitizes them; anything exotic fails closed below). A
  // `@JvmMultifileClass` part is named `<facade>__<File>Kt`; without `@JvmName` there is no exact
  // part name. A `@JvmPackageName` (the stdlib's `kotlin.collections.unsigned`) replaces the
  // package of the facade and its parts.
  private fun fileFacadeInternalName(firFile: FirFile): String? {
    val pkg =
        jvmAnnotationStringValue(firFile.annotations, "JvmPackageName")
            ?: firFile.packageDirective.packageFqName.asString()
    val pkgPrefix = if (pkg.isEmpty()) "" else pkg.replace('.', '/') + "/"
    // Backend identifier sanitization, ASCII-only and provably exact: anything else fails
    // closed. A leading digit or a `$` has no proven mapping either.
    val raw = firFile.name.substringAfterLast('/').substringBeforeLast('.')
    if (raw.isEmpty() || raw.first().isDigit() || raw.any { it.code > 127 || it == '$' }) {
      return null
    }
    val stem =
        raw.map { if (it.isLetterOrDigit() || it == '_') it else '_' }
            .joinToString("")
            .replaceFirstChar {
              it.uppercase()
            }
    val jvmName = jvmNameAnnotationValue(firFile.annotations)
    if (hasJvmAnnotation(firFile.annotations, "JvmMultifileClass")) {
      val facade = jvmName ?: return null
      return if ('.' in facade) facade.replace('.', '/') + "__" + stem + "Kt"
      else pkgPrefix + facade + "__" + stem + "Kt"
    }
    if (jvmName != null) {
      return if ('.' in jvmName) jvmName.replace('.', '/') else pkgPrefix + jvmName
    }
    return pkgPrefix + stem + "Kt"
  }

  private fun jvmNameAnnotationValue(annotations: List<FirAnnotation>): String? =
      jvmAnnotationStringValue(annotations, "JvmName")

  private fun jvmAnnotationStringValue(annotations: List<FirAnnotation>, short: String): String? {
    for (annotation in annotations) {
      val classId =
          (annotation.annotationTypeRef.coneTypeOrNull as? ConeClassLikeType)?.lookupTag?.classId
              ?: continue
      if (
          classId.packageFqName.asString() == "kotlin.jvm" &&
              classId.shortClassName.asString() == short
      ) {
        val name =
            (annotation.argumentMapping.mapping.values.firstOrNull() as? FirLiteralExpression)
                ?.value as? String
        if (name != null) return name
      }
    }
    return null
  }

  private fun hasJvmAnnotation(annotations: List<FirAnnotation>, short: String): Boolean =
      annotations.any { annotation ->
        val classId =
            (annotation.annotationTypeRef.coneTypeOrNull as? ConeClassLikeType)?.lookupTag?.classId
                ?: return@any false
        classId.packageFqName.asString() == "kotlin.jvm" &&
            classId.shortClassName.asString() == short
      }

  private val FirElement.coneTypeOrNull: ConeKotlinType?
    get() = (this as? FirResolvedTypeRef)?.coneType

  private fun firFunctionOf(function: IrSimpleFunction): FirFunction? =
      (function.metadata as? FirMetadataSource.Function)?.fir

  // Restores the parameter defaults the body-skipping conversion stubbed: the backend builds the
  // `$default` bridge from them. Anything unconvertible keeps the old behavior: a loud skip.
  @Suppress(
      "OPT_IN_USAGE_ERROR",
  ) // compatValueParameters carries a removal deprecation on the 2.3 bucket.
  private fun restoreDefaultValues(
      pluginContext: IrPluginContext,
      function: IrFunction,
      firFunction: FirFunction,
      messageCollector: MessageCollector,
      name: String,
  ): Boolean {
    val firDefaults = firFunction.valueParameters.map { it.defaultValue }
    if (firDefaults.all { it == null }) {
      // No defaults in FIR: clear any skip-stubs so a plain function results.
      function.compatValueParameters.forEach { it.defaultValue = null }
      return true
    }
    if (firDefaults.size != regularParameters(function, firFunction).size) {
      skipBody(
          messageCollector,
          name,
          "its parameter list changed shape during conversion",
          firFunction,
      )
      return false
    }
    val converter =
        defaultExpressionConverter()
            ?: run {
              skipBody(
                  messageCollector,
                  name,
                  "its default values need a newer fir2ir bridge",
                  firFunction,
              )
              return false
            }
    val restored =
        try {
          convertDefaults(pluginContext, function, firFunction, firDefaults, converter)
        } catch (e: Throwable) {
          val cause = (e as? InvocationTargetException)?.targetException ?: e
          if (isKosabiCompilerInternalsFailure(e)) {
            reportCompilerInternalsFailure(messageCollector, cause)
          } else if (e is Exception) {
            skipBody(
                messageCollector,
                name,
                "converting a default value to IR failed: $cause",
                firFunction,
            )
          } else {
            throw e
          }
          return false
        }
    if (!restored) {
      skipBody(messageCollector, name, "a default value did not convert cleanly", firFunction)
      return false
    }
    return true
  }

  // The IR counterparts of FIR's `valueParameters`: [compatValueParameters] also holds the context
  // parameters, first, which FIR keeps apart.
  private fun regularParameters(function: IrFunction, firFunction: FirFunction) =
      function.compatValueParameters.drop(firFunction.contextParameters.size)

  // Entry to fir2ir's expression converter across compiler versions (via its `$default` bridge
  // when it has trailing defaulted parameters). Null keeps the old behavior: a loud skip. The third
  // argument is the expected type, which fir2ir passes for a default value (the parameter's type):
  // it inserts the implicit not-null check of a platform-typed value. Dropped where the converter
  // takes none.
  private fun defaultExpressionConverter(): ((Any, Any, ConeKotlinType?) -> IrExpression?)? {
    val visitorClass = Fir2IrVisitor::class.java
    val instance =
        visitorClass.methods.singleOrNull {
          it.name.startsWith("convertToIrExpression\$") &&
              !it.name.endsWith("\$default") &&
              !Modifier.isStatic(it.modifiers) &&
              it.returnType == IrExpression::class.java &&
              it.parameterTypes.isNotEmpty() &&
              it.parameterTypes[0] == FirExpression::class.java
        } ?: return null
    if (instance.parameterTypes.size == 1) {
      return { visitor, expression, _ -> instance.invoke(visitor, expression) as? IrExpression }
    }
    val bridge =
        visitorClass.methods.singleOrNull {
          it.name == instance.name + "\$default" &&
              Modifier.isStatic(it.modifiers) &&
              it.returnType == IrExpression::class.java &&
              it.parameterTypes.size == instance.parameterTypes.size + 3 &&
              it.parameterTypes[0] == visitorClass &&
              it.parameterTypes.drop(1).dropLast(2) == instance.parameterTypes.toList() &&
              it.parameterTypes[instance.parameterTypes.size + 1] == Int::class.javaPrimitiveType &&
              it.parameterTypes[instance.parameterTypes.size + 2] == Any::class.java
        } ?: return null
    // Mask out every trailing parameter so the bridge substitutes its own defaults; the dummy
    // arguments are never read, they only satisfy the JVM signature (primitives need real zeros).
    val mask = ((1 shl instance.parameterTypes.size) - 1) xor 1
    val dummies: List<Any?> =
        instance.parameterTypes.drop(1).map {
          when (it) {
            Boolean::class.javaPrimitiveType -> false
            Int::class.javaPrimitiveType -> 0
            Long::class.javaPrimitiveType -> 0L
            else -> null
          }
        }
    val expectedTypeIndex = instance.parameterTypes.indexOf(ConeKotlinType::class.java)
    return { visitor, expression, expectedType ->
      val arguments = dummies.toMutableList()
      var argumentMask = mask
      if (expectedType != null && expectedTypeIndex > 0) {
        arguments[expectedTypeIndex - 1] = expectedType
        argumentMask = argumentMask and (1 shl expectedTypeIndex).inv()
      }
      bridge.invoke(null, visitor, expression, *arguments.toTypedArray(), argumentMask, null)
          as? IrExpression
    }
  }

  @Suppress("OPT_IN_USAGE_ERROR") // See restoreDefaultValues.
  private fun convertDefaults(
      pluginContext: IrPluginContext,
      irFunction: IrFunction,
      firFunction: FirFunction,
      firDefaults: List<org.jetbrains.kotlin.fir.expressions.FirExpression?>,
      converter: (Any, Any, ConeKotlinType?) -> IrExpression?,
  ): Boolean {
    val storage =
        Fir2IrPluginContext::class.java.declaredField("c").get(pluginContext)
            as Fir2IrComponentsStorage
    val scope =
        Fir2IrComponentsStorage::class.java.declaredField("conversionScope").get(storage)
            as Fir2IrConversionScope
    val skipBodies = Fir2IrConfiguration::class.java.declaredField("skipBodies")
    val remapperEnabled = remapperEnabledField()
    val parents =
        generateSequence(irFunction.parent) { (it as? IrDeclaration)?.parent }.toList().asReversed()
    return withParents(scope, parents, 0) {
      scope.withParent(irFunction) {
        scope.withFunction(irFunction) {
          val declarations = storage.declarationStorage
          val configuration = storage.configuration
          val remapping = storage.symbolsMappingForLazyClasses
          val remapped = remapperEnabled.getBoolean(remapping)
          val skipped = skipBodies.getBoolean(configuration)
          skipBodies.setBoolean(configuration, false)
          remapperEnabled.setBoolean(remapping, false)
          try {
            declarations.enterScope(irFunction.symbol)
            Fir2IrDeclarationStorage::class
                .java
                .getMethod("putParametersInScope", IrFunction::class.java, FirFunction::class.java)
                .invoke(declarations, irFunction, firFunction)
            var ok = true
            for ((index, firDefault) in firDefaults.withIndex()) {
              val irParameter = regularParameters(irFunction, firFunction)[index]
              if (firDefault == null) {
                irParameter.defaultValue = null
                continue
              }
              val converted =
                  converter.invoke(
                      storage.fir2IrVisitor,
                      firDefault,
                      firFunction.valueParameters[index].returnTypeRef.coneType,
                  )
              if (converted == null) {
                ok = false
                break
              }
              var hasError = converted is IrErrorExpression
              converted.acceptChildren(
                  object : IrElementVisitorVoidCompat() {
                    override fun visitElement(element: IrElement) {
                      if (element is IrErrorExpression) hasError = true
                      element.acceptChildren(this, null)
                    }
                  },
                  null,
              )
              if (hasError) {
                ok = false
                break
              }
              // A default value names `expect` declarations as a body does.
              irParameter.defaultValue =
                  pluginContext.irFactory.createExpressionBody(-1, -1, converted).also {
                    remapExpectCalls(it, pluginContext)
                    foldOwnConsts(it)
                  }
            }
            ok
          } finally {
            skipBodies.setBoolean(configuration, skipped)
            remapperEnabled.setBoolean(remapping, remapped)
            declarations.leaveScope(irFunction.symbol)
          }
        }
      }
    }
  }

  // Pre-folds reads of healthy same-module consts to literals in a restored kept body.
  // Without this, stock ConstEvaluationLowering misfires on a const-read feeding an
  // interpreted call whose callee abi-gen stubbed to an empty body: the call looks
  // trivially evaluable, execution yields a non-const, and the evaluated-const tracker
  // throws "Cannot convert IrExpression to ConstantValue". The literal form compiles
  // cleanly, and callers inlining this body would fold the const themselves. Reads of
  // non-literal-initialized consts are left alone (the keep rule already scoped them).
  private fun foldOwnConsts(body: IrBody) {
    body.transformChildren(
        object : IrElementTransformerVoid() {
          override fun visitGetField(expression: IrGetField): IrExpression {
            return foldConstRead(expression) ?: super.visitGetField(expression)
          }

          override fun visitCall(expression: IrCall): IrExpression {
            return foldConstRead(expression) ?: super.visitCall(expression)
          }
        },
        null,
    )
  }

  // Reads of a `const val` usually reach IR as a getter call; field-initializer
  // positions may carry them as direct field reads instead. Fold either shape.
  // A healthy const's initializer can reference another healthy const
  // (`const val DERIVED = BASE`): resolve the chain to its literal, mirroring
  // the keep gate, or the kept body reaches stock ConstEvaluationLowering with
  // an unfoldable read and misfires on the stubbed callee.
  private fun foldConstLiteral(property: FirProperty): Any? = foldableConstLiteral(property)?.value

  private fun foldConstRead(expression: IrCall): IrExpression? {
    // An unresolvable owner (notably a fake-override callee for an inherited member,
    // whose owner throws) can never be a same-module const read; leave such calls alone.
    val callee =
        try {
          expression.symbol.owner
        } catch (_: IllegalStateException) {
          return null
        }
    // The corresponding property's owner throws the same way for fake overrides (2.4 binds
    // them lazily); a const read is always a plain declared property.
    val property =
        try {
          callee.correspondingPropertySymbol?.owner
        } catch (_: IllegalStateException) {
          null
        }
            as? IrProperty ?: return null
    val fir = (property.metadata as? FirMetadataSource.Property)?.fir ?: return null
    if (!isFoldableConst(fir)) return null
    val value = foldConstLiteral(fir) ?: return null
    return irConstFor(
        value,
        expression.type,
        expression.startOffset,
        expression.endOffset,
    )
  }

  private fun foldConstRead(expression: IrGetField): IrExpression? {
    // Field reads resolve the same way: a fake-override field (inherited const) has no
    // owner in 2.4 and is never a foldable same-module const read.
    val field =
        try {
          expression.symbol.owner
        } catch (_: IllegalStateException) {
          return null
        }
    val property =
        try {
          field.correspondingPropertySymbol?.owner
        } catch (_: IllegalStateException) {
          null
        }
            as? IrProperty ?: return null
    val fir = (property.metadata as? FirMetadataSource.Property)?.fir ?: return null
    if (!isFoldableConst(fir)) return null
    val value = foldConstLiteral(fir) ?: return null
    return irConstFor(
        value,
        expression.type,
        expression.startOffset,
        expression.endOffset,
    )
  }

  private fun irConstFor(
      value: Any?,
      type: IrType,
      startOffset: Int,
      endOffset: Int,
  ): IrExpression? =
      when (value) {
        is String -> IrConstImpl.string(startOffset, endOffset, type, value)
        is Int -> IrConstImpl.int(startOffset, endOffset, type, value)
        is Long -> {
          // Raw FIR keeps integer literals as the parsed Long even for Int/Short/Byte
          // consts; narrow by the const's type like fir2ir toIrConst, or the backend
          // emits a long where an int is consumed.
          when (((type as? IrSimpleType)?.classifier as? IrClassSymbol)?.owner?.name?.asString()) {
            "Int",
            "UInt" -> IrConstImpl.int(startOffset, endOffset, type, value.toInt())
            "Short",
            "UShort" -> IrConstImpl.short(startOffset, endOffset, type, value.toShort())
            "Byte",
            "UByte" -> IrConstImpl.byte(startOffset, endOffset, type, value.toByte())
            else -> IrConstImpl.long(startOffset, endOffset, type, value)
          }
        }
        is Short -> IrConstImpl.short(startOffset, endOffset, type, value)
        is Byte -> IrConstImpl.byte(startOffset, endOffset, type, value)
        is Char -> IrConstImpl.char(startOffset, endOffset, type, value)
        is Boolean -> IrConstImpl.boolean(startOffset, endOffset, type, value)
        is Float -> IrConstImpl.float(startOffset, endOffset, type, value)
        is Double -> IrConstImpl.double(startOffset, endOffset, type, value)
        else -> null
      }

  /**
   * Converts the FIR body of [irFunction] with the components of the module's fir2ir run, so it
   * refers to exactly the IR declarations the rest of the module was converted to. fir2ir ran with
   * `skipBodies`, which has no per-function exemption, and the members used here are not public
   * API; a member that a compiler version lacks fails the compilation (see
   * [isKosabiCompilerInternalsFailure]).
   */
  private fun convertBody(
      pluginContext: IrPluginContext,
      irFunction: IrSimpleFunction,
      firFunction: FirFunction,
  ): IrBlockBody {
    val storage =
        Fir2IrPluginContext::class.java.declaredField("c").get(pluginContext)
            as Fir2IrComponentsStorage
    val scope =
        Fir2IrComponentsStorage::class.java.declaredField("conversionScope").get(storage)
            as Fir2IrConversionScope
    val skipBodies = Fir2IrConfiguration::class.java.declaredField("skipBodies")
    val remapperEnabled = remapperEnabledField()
    val firBody = firFunction.body ?: error("no FIR body")
    val parents =
        generateSequence(irFunction.parent) { (it as? IrDeclaration)?.parent }.toList().asReversed()
    return withParents(scope, parents, 0) {
      scope.withParent(irFunction) {
        scope.withFunction(irFunction) {
          val declarations = storage.declarationStorage
          // Lambdas in the body are converted through the member generator, which reads skipBodies.
          val configuration = storage.configuration
          val remapping = storage.symbolsMappingForLazyClasses
          val remapped = remapperEnabled.getBoolean(remapping)
          val skipped = skipBodies.getBoolean(configuration)
          skipBodies.setBoolean(configuration, false)
          remapperEnabled.setBoolean(remapping, false)
          try {
            declarations.enterScope(irFunction.symbol)
            Fir2IrDeclarationStorage::class
                .java
                .getMethod("putParametersInScope", IrFunction::class.java, FirFunction::class.java)
                .invoke(declarations, irFunction, firFunction)
            val converter = convertToIrBlockBodyMethod()
            val body =
                (if (converter.parameterCount == 1) {
                  converter.invoke(storage.fir2IrVisitor, firBody)
                } else {
                  // The newer API's null prologue is the ordinary block-conversion default.
                  converter.invoke(storage.fir2IrVisitor, firBody, null)
                })
                    as IrBlockBody
            remapExpectCalls(body, pluginContext)
            body
          } finally {
            skipBodies.setBoolean(configuration, skipped)
            remapperEnabled.setBoolean(remapping, remapped)
            declarations.leaveScope(irFunction.symbol)
          }
        }
      }
    }
  }

  /**
   * A restored body whose callee neither the conversion, [resolveFakeOverrideSymbols] nor
   * [bindCallee] bound (a fake override of the real stdlib's `commonMain`) crashes the backend's
   * lowerings ("should not be called"). Such a body is given up with the callee named, and the IR
   * stripper empties it, as it does every body that is not restored. A function without FIR has no
   * draft throwing body, so its emptied body fails the compilation.
   */
  internal fun dropBodiesWithUnboundCallees(messageCollector: MessageCollector) {
    for (function in restoredIrFunctions.toList()) {
      val callee = unboundCallee(function) ?: continue
      restoredIrFunctions -= function
      val reason = "its IR calls a symbol that nothing bound ($callee)"
      val firFunction = firFunctionOf(function)
      if (firFunction == null) {
        messageCollector.report(
            CompilerMessageSeverity.ERROR,
            "Kosabi inline bodies: the body of inline function `${function.kotlinFqName}` " +
                "cannot be kept in the source-only ABI: $reason. Its callers would inline an " +
                "empty body.",
        )
        continue
      }
      keptFirFunctions -= firFunction
      skipBody(messageCollector, functionDisplayName(firFunction), reason, firFunction)
    }
  }

  @Suppress("OPT_IN_USAGE_ERROR") // compatValueParameters: see restoreDefaultValues.
  private fun unboundCallee(function: IrSimpleFunction): String? {
    var found: String? = null
    val roots =
        listOfNotNull(function.body) + function.compatValueParameters.mapNotNull { it.defaultValue }
    for (root in roots) root.acceptChildren(
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            if (found != null) return
            if (element is IrMemberAccessExpression<*>) {
              val symbol = element.symbol
              if (runCatching { symbol.owner }.isFailure) found = "$symbol"
            }
            element.acceptChildren(this, null)
          }
        },
        null,
    )
    return found
  }

  private fun collectActuals(declarations: List<FirDeclaration>, rule: InlineBodyKeepability) {
    for (declaration in declarations) {
      when (declaration) {
        is FirFunction -> {
          val expect =
              (declaration.symbol as? FirNamedFunctionSymbol)
                  ?.getSingleMatchedExpectForActualOrNull()
          if (expect is FirNamedFunctionSymbol) actuals[expect] = declaration to rule
        }
        is FirProperty -> {
          val expect = declaration.symbol.getSingleMatchedExpectForActualOrNull()
          if (expect is FirPropertySymbol) actualProperties[expect] = declaration to rule
        }
        is FirTypeAlias -> {
          if (!declaration.status.isActual) continue
          // Only a target that takes the alias's type parameters in order: the remapped types keep
          // their arguments. The alias's own type parameters are the only ones in scope, so their
          // names identify them.
          val target = declaration.expandedTypeRef.coneType as? ConeClassLikeType ?: continue
          val parameters = declaration.typeParameters.map { it.symbol.name }
          if (
              target.typeArguments.size == parameters.size &&
                  target.typeArguments.withIndex().all { (index, argument) ->
                    (argument as? ConeTypeParameterType)?.lookupTag?.name == parameters[index]
                  }
          ) {
            aliasTargets[declaration.symbol.classId] = target.lookupTag.classId
          }
        }
        is FirRegularClass -> {
          if (declaration.status.isActual) actualClasses += declaration.symbol.classId
          collectActuals(declaration.declarations, rule)
        }
        else -> {}
      }
    }
  }

  private fun indexModule(moduleFragment: IrModuleFragment) {
    val functions: MutableMap<FirFunction, IrSimpleFunction> = IdentityHashMap()
    val properties: MutableMap<FirProperty, IrProperty> = IdentityHashMap()
    val classes: MutableMap<ClassId, IrClass> = HashMap()
    moduleFragment.acceptChildren(
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            if (element is IrClass && !element.isExpect) {
              element.classId?.let { classes[it] = element }
            }
            if (element is IrSimpleFunction) {
              firFunctionOf(element)?.let { functions[it] = element }
            }
            if (element is IrProperty) {
              (element.metadata as? FirMetadataSource.Property)?.fir?.let {
                properties[it] = element
              }
            }
            element.acceptChildren(this, null)
          }
        },
        null,
    )
    irFunctionsByFir = functions
    irPropertiesByFir = properties
    moduleClasses = classes
  }

  /**
   * A body converted after actualization still names the `expect` declarations where the full
   * compile names their `actual` declarations, which can live elsewhere: a top-level `actual`
   * function in a `jvmMain` file facade, or the members of the Java class that an `actual
   * typealias` names. Each `expect` class in the body's types becomes its `actual` class, and each
   * call to, or override of, an `expect` function becomes one to the matching `actual` function. A
   * declaration without a single match fails the body.
   */
  private fun remapExpectCalls(body: IrBody, pluginContext: IrPluginContext) {
    if (!multiplatform) return
    body.remapTypes(
        object : TypeRemapper {
          override fun enterScope(irTypeParametersContainer: IrTypeParametersContainer) {}

          override fun remapType(type: IrType): IrType = actualType(type, pluginContext)

          override fun leaveScope() {}
        },
    )
    body.acceptChildren(
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            when (element) {
              is IrCall -> {
                inheritedByExpectClass(element.symbol)?.let { (receiverClass, member) ->
                  inheritedMember(actualClass(receiverClass, pluginContext), member, pluginContext)
                      ?.let { element.symbol = it.symbol }
                }
                expectFunction(element.symbol)?.let {
                  element.symbol = actualFunction(it, pluginContext).symbol
                }
                element.superQualifierSymbol?.let { qualifier ->
                  if (qualifier.isBound && qualifier.owner.isExpect) {
                    element.superQualifierSymbol =
                        actualClass(qualifier.owner, pluginContext).symbol
                  }
                }
              }
              is IrFunctionReference -> {
                (element.symbol as? IrSimpleFunctionSymbol)?.let(::expectFunction)?.let {
                  element.symbol = actualFunction(it, pluginContext).symbol
                }
                (element.reflectionTarget as? IrSimpleFunctionSymbol)?.let(::expectFunction)?.let {
                  element.reflectionTarget = actualFunction(it, pluginContext).symbol
                }
              }
              is IrRichFunctionReference ->
                  (element.reflectionTargetSymbol as? IrSimpleFunctionSymbol)
                      ?.let(::expectFunction)
                      ?.let {
                        element.reflectionTargetSymbol = actualFunction(it, pluginContext).symbol
                      }
              is IrConstructorCall ->
                  expectConstructor(element.symbol)?.let {
                    element.symbol = actualConstructor(it, pluginContext).symbol
                  }
              is IrDelegatingConstructorCall ->
                  expectConstructor(element.symbol)?.let {
                    element.symbol = actualConstructor(it, pluginContext).symbol
                  }
              is IrSimpleFunction ->
                  element.overriddenSymbols =
                      element.overriddenSymbols.map { overridden ->
                        expectFunction(overridden)?.let { actualFunction(it, pluginContext).symbol }
                            ?: overridden
                      }
              else -> {}
            }
            element.acceptChildren(this, null)
          }
        },
        null,
    )
  }

  // A member of a class that a typealias actualizes can also come out of the conversion as a fake
  // override in the typealias's target that overrides nothing.
  private fun expectFunction(symbol: IrSimpleFunctionSymbol): IrSimpleFunction? =
      symbol
          .takeIf { it.isBound }
          ?.owner
          ?.takeIf {
            it.isExpect ||
                (it.parent as? IrClass)?.isExpect == true ||
                it.correspondingPropertySymbol?.owner?.isExpect == true ||
                isOrphanFakeOverride(it)
          }

  // A call to a member that a class inherits from an `expect` class (`get` of `MutableMap` from
  // `Map`, `name` of `KProperty` from `KCallable`) comes out of the conversion as an unbound fake
  // override: of the receiver's class, which the conversion already names by its `actual` class,
  // overriding the `expect` member. No fake-override resolver binds it, since the `actual` class's
  // fake overrides override the `actual` members. Returns the receiver's class and the inherited
  // member, for [inheritedMember] to find in the `actual` class.
  private fun inheritedByExpectClass(
      symbol: IrSimpleFunctionSymbol,
  ): Pair<IrClass, IrSimpleFunction>? {
    if (symbol.isBound || symbol !is IrFakeOverrideSymbolBase<*, *, *>) return null
    val receiverClass = symbol.containingClassSymbol.takeIf { it.isBound }?.owner ?: return null
    var original: IrSymbol = symbol
    val seen = HashSet<IrSymbol>()
    while (original is IrFakeOverrideSymbolBase<*, *, *> && seen.add(original)) {
      original = original.originalSymbol
    }
    val member = (original as? IrSimpleFunctionSymbol)?.takeIf { it.isBound }?.owner ?: return null
    if (!receiverClass.isExpect && expectFunction(member.symbol) == null) return null
    return receiverClass to member
  }

  // The member of [actualClass] that overrides [inherited], or the `actual` member of an `expect`
  // [inherited]. Matched by overrides, not by parameter erasures: the supertype's type arguments
  // substitute the inherited parameters (`find(key: K)` of `Table<K, V>` takes a `String` in
  // `Names : Table<String, Int>`). Without a single match the call stays unbound, and
  // [dropBodiesWithUnboundCallees] gives the body up.
  private fun inheritedMember(
      actualClass: IrClass,
      inherited: IrSimpleFunction,
      pluginContext: IrPluginContext,
  ): IrSimpleFunction? {
    val targets: Set<IrSimpleFunction> =
        Collections.newSetFromMap<IrSimpleFunction>(IdentityHashMap()).apply {
          add(inherited)
          expectFunction(inherited.symbol)?.let { add(actualFunction(it, pluginContext)) }
        }
    return actualClass.declarations
        .flatMap {
          when (it) {
            is IrSimpleFunction -> listOf(it)
            is IrProperty -> listOfNotNull(it.getter, it.setter)
            else -> emptyList()
          }
        }
        .filter { it.name == inherited.name && overridesAny(it, targets) }
        .singleOrNull()
  }

  private fun overridesAny(function: IrSimpleFunction, targets: Set<IrSimpleFunction>): Boolean {
    val seen = Collections.newSetFromMap<IrSimpleFunction>(IdentityHashMap())
    val pending = ArrayDeque(listOf(function))
    while (pending.isNotEmpty()) {
      val next = pending.removeLast()
      if (!seen.add(next)) continue
      if (next in targets) return true
      next.overriddenSymbols.forEach { if (it.isBound) pending += it.owner }
    }
    return false
  }

  private fun isOrphanFakeOverride(function: IrSimpleFunction): Boolean =
      function.isFakeOverride && function.overriddenSymbols.isEmpty()

  private fun expectConstructor(symbol: IrConstructorSymbol): IrConstructor? =
      symbol.takeIf { it.isBound }?.owner?.takeIf { it.isExpect || it.parentAsClass.isExpect }

  private fun actualType(type: IrType, pluginContext: IrPluginContext): IrType {
    if (type !is IrSimpleType) return type
    val classifier = type.classifier
    val actualClassifier =
        (classifier as? IrClassSymbol)
            ?.takeIf { it.isBound && it.owner.isExpect }
            ?.let { actualClass(it.owner, pluginContext).symbol } ?: classifier
    val arguments =
        type.arguments.map {
          if (it is IrTypeProjection)
              makeTypeProjection(actualType(it.type, pluginContext), it.variance)
          else it
        }
    if (
        actualClassifier === classifier &&
            arguments.indices.all { arguments[it] === type.arguments[it] }
    ) {
      return type
    }
    return type.buildSimpleType {
      this.classifier = actualClassifier
      this.arguments = arguments
    }
  }

  private fun actualClass(expect: IrClass, pluginContext: IrPluginContext): IrClass {
    if (!expect.isExpect) return expect
    val classId = expect.classId ?: error("`expect` class `${expect.name}` has no class id")
    return aliasTargets[classId]?.let { pluginContext.referenceClass(it)?.owner }
        ?: moduleClasses[classId]
        ?: error("no `actual` class for `expect` class `$classId`")
  }

  private fun actualFunction(
      expect: IrSimpleFunction,
      pluginContext: IrPluginContext,
  ): IrSimpleFunction {
    val owner = expect.parent as? IrClass
    val expectProperty = expect.correspondingPropertySymbol?.owner
    if (owner == null && expectProperty != null) {
      // A top-level `expect` property: the accessor of its `actual` property.
      val actual =
          (expectProperty.metadata as? FirMetadataSource.Property)
              ?.fir
              ?.let { actualProperties[it.symbol]?.first }
              ?.let { irPropertiesByFir[it] }
              ?: error("no `actual` property for `expect` property `${expectProperty.name}`")
      return (if (expect === expectProperty.getter) actual.getter else actual.setter)
          ?: error("`actual` property `${actual.name}` has no accessor for `${expect.name}`")
    }
    if (owner == null) {
      return (firFunctionOf(expect)?.symbol as? FirNamedFunctionSymbol)
          ?.let { actuals[it]?.first }
          ?.let { irFunctionsByFir[it] }
          ?: error("no `actual` function for `expect` function `${expect.name}`")
    }
    return actualMember(actualClass(owner, pluginContext), expect, pluginContext)
  }

  // The member of [actualClass] that matches [expect] by name and parameter erasures.
  private fun actualMember(
      actualClass: IrClass,
      expect: IrSimpleFunction,
      pluginContext: IrPluginContext,
  ): IrSimpleFunction {
    val owner = expect.parent as? IrClass
    val property = expect.correspondingPropertySymbol?.owner
    val candidates =
        if (property != null) {
          actualClass.declarations
              .filterIsInstance<IrProperty>()
              .filter { it.name == property.name }
              .mapNotNull { if (expect === property.getter) it.getter else it.setter }
              .filter { it !== expect && !isOrphanFakeOverride(it) }
        } else {
          actualClass.declarations.filterIsInstance<IrSimpleFunction>().filter {
            it !== expect &&
                !isOrphanFakeOverride(it) &&
                it.name == expect.name &&
                hasSameParameters(expect, it, pluginContext)
          }
        }
    val actual =
        candidates.singleOrNull()
            ?: error(
                "${candidates.size} members of `${actualClass.classId}` match `expect` member " +
                    "`${owner?.classId}.${expect.name}`",
            )
    // The full compile inlines the body of an inline `actual` member of this module, which the
    // rule checked only through its `expect` member.
    check(!actual.isInline || firFunctionOf(actual)?.origin?.fromSource != true) {
      "`actual` member `${actualClass.classId}.${actual.name}` is an inline function of this module"
    }
    return actual
  }

  private fun actualConstructor(
      expect: IrConstructor,
      pluginContext: IrPluginContext,
  ): IrConstructor {
    val actualClass = actualClass(expect.parentAsClass, pluginContext)
    val candidates =
        actualClass.declarations.filterIsInstance<IrConstructor>().filter {
          hasSameParameters(expect, it, pluginContext)
        }
    return candidates.singleOrNull()
        ?: error(
            "${candidates.size} constructors of `${actualClass.classId}` match an `expect` one",
        )
  }

  // The erasures of the parameters, with the `expect` side's classes taken as their `actual` ones.
  @Suppress("OPT_IN_USAGE_ERROR") // compatValueParameters: see restoreDefaultValues.
  private fun hasSameParameters(
      expect: IrFunction,
      candidate: IrFunction,
      pluginContext: IrPluginContext,
  ): Boolean {
    val expected = expect.compatValueParameters
    val actual = candidate.compatValueParameters
    return expected.size == actual.size &&
        expected.indices.all {
          erasure(actualType(expected[it].type, pluginContext)) == erasure(actual[it].type)
        }
  }

  private fun erasure(type: IrType): String? =
      when (val classifier = (type as? IrSimpleType)?.classifier) {
        is IrClassSymbol -> classifier.owner.classId?.asString()
        is IrTypeParameterSymbol ->
            classifier.owner.let {
              (if (it.parent is IrClass) "class#" else "function#") + it.index
            }
        else -> null
      }

  // A separately converted body can carry calls whose callee is an unbound fake override
  // (inherited member): module-scope fake-override binding already ran, so nothing downstream
  // can resolve the owner and the JVM backend crashes reading it. Rebind such callees to the
  // matching declared member of the receiver's class, resolved through the plugin context.
  // Anything still unbound afterwards keeps the previous behavior.
  // Collects the (declaring class, name) of every resolved function call in a FIR body.
  // Lowering changes the call count, so IR calls never pair positionally with these;
  // matching runs by name instead. FIR resolution sees through fake overrides to the
  // real declaration, so the class only scopes nothing: names match across the set.
  private fun collectFirCallNames(element: FirElement, out: MutableSet<String>) {
    if (element is FirFunctionCall) {
      (element.calleeReference as? FirNamedReference)?.name?.asString()?.let(out::add)
    }
    element.acceptChildren(
        object : FirVisitorVoid() {
          override fun visitElement(element: FirElement) {
            collectFirCallNames(element, out)
          }
        },
        null,
    )
  }

  private fun bindCallee(
      call: IrCall,
      firBody: FirBlock,
      pluginContext: IrPluginContext,
  ) {
    val names = mutableSetOf<String>()
    collectFirCallNames(firBody, names)
    if (names.isEmpty()) return
    // The receiver's class as converted at module scope carries bound declarations,
    // including its own (bound) fake overrides, which preserve virtual dispatch. Require
    // a unique name match so overloads never rebind to the wrong target.
    // (dispatchReceiver.type is an IR type: ConeClassLikeType never matches here.)
    val receiverType = call.dispatchReceiver?.type as? IrSimpleType ?: return
    val irClass =
        try {
          (receiverType.classifier as? IrClassSymbol)?.owner
        } catch (_: IllegalStateException) {
          return
        } ?: return
    val sameNamed =
        irClass.declarations
            .filterIsInstance<IrSimpleFunction>()
            .filter { it.name.asString() in names }
            .filter {
              try {
                it.symbol.owner
                true
              } catch (_: IllegalStateException) {
                false
              }
            }
    // A single same-named bound member rebinds exactly (no overload, no wrong target).
    if (sameNamed.size <= 1) {
      val target = sameNamed.singleOrNull() ?: return
      call.symbol = target.symbol
      return
    }
    // Overloads share the name: match the call's arity and argument types against the
    // candidates, then prefer the fake override, whose overridden chain preserves virtual
    // dispatch through the receiver's class. The unbound original cannot supply its own
    // chain, so matching runs candidate-side; anything still ambiguous keeps the previous
    // behavior (no rebind).
    val target = matchBySignature(call, sameNamed) ?: return
    call.symbol = target.symbol
  }

  @Suppress("OPT_IN_USAGE_ERROR")
  private fun matchBySignature(
      call: IrCall,
      candidates: List<IrSimpleFunction>,
  ): IrSimpleFunction? {
    val argCount = call.valueArgumentsCountCompat
    val arityOk = candidates.filter { fn ->
      val params = fn.compatValueParameters
      argCount <= params.size &&
          (argCount == params.size || params.drop(argCount).all { it.defaultValue != null })
    }
    if (arityOk.isEmpty()) return null
    val argTypes = (0 until argCount).map { call.getValueArgumentCompat(it)?.type }
    val typeOk = arityOk.filter { fn ->
      (0 until argCount).all { i -> isApplicable(argTypes[i], fn.compatValueParameters[i].type) }
    }
    if (typeOk.size == 1) return typeOk[0]
    if (typeOk.isEmpty()) return null
    // Several overloads share the erased signature: keep virtual dispatch by taking the
    // unique fake override, which routes through the receiver's overridden chain.
    return typeOk.filter { it.isFakeOverride }.singleOrNull()
  }

  private fun isApplicable(argType: IrType?, paramType: IrType?): Boolean {
    if (argType == null || paramType == null) return false
    if (argType == paramType) return true
    val paramClassifier = (paramType as? IrSimpleType)?.classifier
    if (paramClassifier is IrTypeParameterSymbol) {
      return try {
        val upperBounds = paramClassifier.owner.superTypes
        upperBounds.isNotEmpty() && upperBounds.all { isSubtypeOf(argType, it) }
      } catch (_: IllegalStateException) {
        false
      }
    }
    return isSubtypeOf(argType, paramType)
  }

  private fun isSubtypeOf(argType: IrType, targetType: IrType): Boolean {
    if (argType == targetType) return true
    val target = erasedName(targetType) ?: return false
    if (erasedName(argType) == target) return true
    // Transitive supertype walk, depth-capped; an unreadable owner declines to match.
    val seen = mutableSetOf<String>()
    var frontier = supertypesOf(argType)
    repeat(8) {
      if (frontier.isEmpty()) return false
      val next = mutableListOf<IrType>()
      for (superType in frontier) {
        val name = erasedName(superType) ?: continue
        if (name == target) return true
        if (seen.add(name)) next.addAll(supertypesOf(superType))
      }
      frontier = next
    }
    return false
  }

  private fun supertypesOf(type: IrType): List<IrType> =
      try {
        val classifier = (type as? IrSimpleType)?.classifier as? IrClassSymbol ?: return emptyList()
        classifier.owner.superTypes
      } catch (_: IllegalStateException) {
        emptyList()
      }

  private fun erasedName(type: IrType): String? {
    val classifier = (type as? IrSimpleType)?.classifier as? IrClassSymbol ?: return null
    // The classifier owner may be unbound; a throwing read just declines to match.
    return try {
      classifier.owner.kotlinFqName.asString()
    } catch (_: IllegalStateException) {
      null
    }
  }

  /**
   * fir2ir converts every body before it builds the fake overrides and turns on its lazy-class
   * symbol remapper; restored bodies are converted after that. With the remapper on, the
   * declaration storage returns a fake-override property that it already cached as the built fake
   * override, but it finds getters and backing fields by the symbol it cached, so every read of an
   * inherited member property after the first one in the module converts to an error expression
   * ("No getter or backing field found"). The conversion of restored bodies and defaults turns the
   * remapper off, as fir2ir's own conversion runs, and [resolveFakeOverrideSymbols] binds the
   * fake-override symbols afterwards.
   */
  private fun remapperEnabledField() =
      Fir2IrSymbolsMappingForLazyClasses::class.java.declaredField("isRemapperEnabled")

  private fun Class<*>.declaredField(name: String) =
      getDeclaredField(name).apply { isAccessible = true }

  // An `internal` member, so its JVM name ends in the compiler module's name: `fir2ir` up to Kotlin
  // 2.3, `org_jetbrains_kotlin_fir2ir` from 2.4.
  private fun convertToIrBlockBodyMethod() =
      Fir2IrVisitor::class.java.methods.singleOrNull {
        it.name.startsWith("convertToIrBlockBody\$") &&
            !Modifier.isStatic(it.modifiers) &&
            it.returnType == IrBlockBody::class.java &&
            (it.parameterTypes.contentEquals(arrayOf(FirBlock::class.java)) ||
                it.parameterTypes.contentEquals(arrayOf(FirBlock::class.java, List::class.java)))
      }
          ?: throw NoSuchMethodException(
              "${Fir2IrVisitor::class.java.name}.convertToIrBlockBody(${FirBlock::class.java.name})",
          )

  // Recreates the conversion scope that fir2ir had at the function: the file, then each enclosing
  // class from the outermost in.
  private fun <R> withParents(
      scope: Fir2IrConversionScope,
      parents: List<IrDeclarationParent>,
      index: Int,
      body: () -> R,
  ): R {
    if (index == parents.size) return body()
    val parent = parents[index]
    if (parent !is IrClass) {
      return scope.withParent(parent) { withParents(scope, parents, index + 1, body) }
    }
    return scope.withParent(parent) {
      scope.withClass(parent) {
        val firClass = (parent.metadata as? FirMetadataSource.Class)?.fir
        if (firClass == null) {
          withParents(scope, parents, index + 1, body)
        } else {
          var result: Result<R>? = null
          scope.withContainingFirClass(firClass) {
            result = runCatching { withParents(scope, parents, index + 1, body) }
          }
          result!!.getOrThrow()
        }
      }
    }
  }

  /**
   * The JVM backend gives each class (the file facade for top-level functions) one `$WhenMappings`
   * class, and numbers its tables by enum and the cases of each table by entry in the order in
   * which `MappedEnumWhenLowering` meets them across all bodies of the class. The source-only ABI
   * lowers only the kept bodies; where another function or accessor of the class has an enum `when`
   * too, `NonAbiBodySkipping` resolved its body and `InlineBodyKeepability` checked that the order
   * can be replayed. This records the order the full compile meets the enums and entries of the
   * class, from those bodies converted to IR and from the restored ones, in declaration order.
   * [createWhenMappingsOrderExtension] replays it in a private method placed first in the class,
   * which the backend lowers before the kept bodies, and [WhenMappingsOrderMethodRemover] removes
   * that method from the class file. A class whose enum `when`s are all in kept bodies needs no
   * replay: the backend numbers them itself.
   */
  private fun recordWhenMappingsOrders(
      moduleFragment: IrModuleFragment,
      pluginContext: IrPluginContext,
      messageCollector: MessageCollector,
      inlineDisabled: Boolean,
  ) {
    val containers = mutableListOf<IrDeclarationContainer>()
    fun collect(container: IrDeclarationContainer) {
      var hasRestored = false
      for (declaration in container.declarations) {
        when (declaration) {
          is IrClass -> collect(declaration)
          is IrSimpleFunction -> hasRestored = hasRestored || declaration in restoredIrFunctions
          is IrProperty ->
              hasRestored =
                  hasRestored ||
                      listOfNotNull(declaration.getter, declaration.setter).any {
                        it in restoredIrFunctions
                      }
          else -> {}
        }
      }
      if (hasRestored) containers += container
    }
    moduleFragment.files.forEach(::collect)
    for (container in containers) {
      recordWhenMappingsOrder(container, pluginContext, messageCollector, inlineDisabled)
    }
  }

  private fun recordWhenMappingsOrder(
      container: IrDeclarationContainer,
      pluginContext: IrPluginContext,
      messageCollector: MessageCollector,
      inlineDisabled: Boolean,
  ) {
    val functions =
        container.declarations
            .flatMap {
              when (it) {
                is IrSimpleFunction -> listOf(it)
                is IrProperty -> listOfNotNull(it.getter, it.setter)
                else -> emptyList()
              }
            }
            .filter { !it.isFakeOverride }
    val keptWithEnumWhens = functions.filter { it in restoredIrFunctions && hasEnumWhen(it) }
    if (keptWithEnumWhens.isEmpty()) return
    val recorder = EnumWhenOrderRecorder(pluginContext.irBuiltIns, inlineDisabled)
    var replayed = false
    var reason: String? = null
    for (function in functions) {
      val firFunction = firFunctionOf(function)
      val name = (firFunction as? FirPropertyAccessor)?.propertySymbol?.name ?: function.name
      val shares = "not lowerable: when over enum; `$name` shares its `\$WhenMappings` class and"
      if (function in restoredIrFunctions) {
        recorder.recordFunction(function)
      } else {
        val firBody = firFunction?.body ?: continue
        // An emptied body was never resolved; InlineBodyKeepability rejects the kept bodies of its
        // class.
        if (firFunction.emptiedBodyHadEnumWhens == true || !hasEnumWhenShapes(firBody)) continue
        val body =
            try {
              convertBody(pluginContext, function, firFunction)
            } catch (e: Throwable) {
              if (isKosabiCompilerInternalsFailure(e) || e !is Exception) throw e
              val cause = (e as? InvocationTargetException)?.targetException ?: e
              reason = reason ?: "$shares converting it to IR failed: $cause"
              replayed = true
              continue
            }
        val before = recorder.uses.size
        recorder.record(body)
        replayed = replayed || recorder.uses.size > before
      }
      recorder.problem?.let {
        reason = reason ?: "$shares $it"
        recorder.problem = null
        // The uses of a body that is not kept are unknown, so they must be replayed.
        if (function !in restoredIrFunctions) replayed = true
      }
    }
    // Only kept bodies meet enums: the backend numbers their tables as the full compile does.
    if (!replayed) return
    reason?.let { rejected ->
      for (function in keptWithEnumWhens) {
        val firFunction = firFunctionOf(function) ?: continue
        skipBody(messageCollector, functionDisplayName(firFunction), rejected, firFunction)
      }
      return
    }
    whenMappingsOrders += WhenMappingsOrder(container, recorder.uses.toList(), keptWithEnumWhens)
  }

  // Whether [function]'s IR has a `when` over an enum anywhere, its defaults included.
  @Suppress("OPT_IN_USAGE_ERROR")
  private fun hasEnumWhen(function: IrSimpleFunction): Boolean {
    var found = false
    val visitor =
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            if (found) return
            if (
                element is IrBlock &&
                    element.origin == IrStatementOrigin.WHEN &&
                    (element.statements.firstOrNull() as? IrVariable)?.type?.getClass()?.kind ==
                        ClassKind.ENUM_CLASS
            ) {
              found = true
              return
            }
            element.acceptChildren(this, null)
          }
        }
    function.compatValueParameters.forEach { it.defaultValue?.accept(visitor, null) }
    function.body?.accept(visitor, null)
    return found
  }

  private fun addWhenMappingsOrderMethod(
      order: WhenMappingsOrder,
      moduleFragment: IrModuleFragment,
      pluginContext: IrPluginContext,
      messageCollector: MessageCollector,
  ) {
    val container = order.container
    if (!isInModule(container as? IrDeclaration, moduleFragment, container)) return
    val dropped =
        order.uses
            .map { it.enumClass }
            .firstOrNull {
              !it.isEffectivelyExternalStub() && !isInModule(it, moduleFragment, null)
            }
    if (dropped != null) {
      for (function in order.keptFunctions) {
        val firFunction = firFunctionOf(function) ?: continue
        skipBody(
            messageCollector,
            functionDisplayName(firFunction),
            "not lowerable: when over enum; the `\$WhenMappings` class has a table for " +
                "`${dropped.kotlinFqName}`, which the source-only ABI does not carry",
            firFunction,
        )
      }
      return
    }
    val method =
        pluginContext.irFactory
            .buildFun {
              name = Name.identifier(WHEN_MAPPINGS_ORDER_METHOD)
              returnType = pluginContext.irBuiltIns.unitType
              visibility = DescriptorVisibilities.PRIVATE
            }
            .also { it.parent = container as IrDeclarationParent }
    val builder = DeclarationIrBuilder(pluginContext, method.symbol)
    method.body = builder.irBlockBody {
      for (use in order.uses) {
        val enumType = use.enumClass.defaultType
        val entry = use.entry
        +irBlock(origin = IrStatementOrigin.WHEN) {
          val subject =
              if (entry != null) {
                irTemporary(IrGetEnumValueImpl(-1, -1, enumType, entry.symbol))
              } else {
                val nullableType = enumType.makeNullable()
                irTemporary(IrConstImpl.constNull(-1, -1, nullableType), irType = nullableType)
              }
          val other =
              if (entry != null) IrGetEnumValueImpl(-1, -1, enumType, entry.symbol)
              else IrConstImpl.constNull(-1, -1, enumType.makeNullable())
          +irWhen(
              pluginContext.irBuiltIns.unitType,
              listOf(irBranch(irEquals(irGet(subject), other), irUnit())),
          )
        }
      }
    }
    container.declarations.add(0, method)
  }

  // Whether [declaration] (or [container], when it is a file) is still in the module after the IR
  // stripper.
  private fun isInModule(
      declaration: IrDeclaration?,
      moduleFragment: IrModuleFragment,
      container: IrDeclarationContainer?,
  ): Boolean {
    if (container is IrFile) return container in moduleFragment.files
    var current: IrDeclaration = declaration ?: return false
    while (true) {
      when (val parent = current.parent) {
        is IrFile -> return current in parent.declarations && parent in moduleFragment.files
        is IrClass -> {
          if (current !in parent.declarations) return false
          current = parent
        }
        else -> return false
      }
    }
  }

  // A library enum: the stripper never touches it.
  private fun IrClass.isEffectivelyExternalStub(): Boolean =
      origin == IrDeclarationOrigin.IR_EXTERNAL_DECLARATION_STUB ||
          origin == IrDeclarationOrigin.IR_EXTERNAL_JAVA_DECLARATION_STUB ||
          generateSequence(parent) { (it as? IrDeclaration)?.parent }
              .any {
                it is IrExternalPackageFragment
              }

  /**
   * The one decision for a body that cannot be kept: an empty body would miscompile every caller,
   * so the compilation fails. A [draft] ABI gives the function a throwing body instead (see
   * [createDraftThrowingBodyExtension]).
   */
  private fun skipBody(
      messageCollector: MessageCollector,
      name: String,
      reason: String,
      function: FirFunction,
  ) {
    if (draft) {
      draftThrowingBodies += function
      messageCollector.report(
          CompilerMessageSeverity.WARNING,
          "Kosabi inline bodies: the body of inline function `$name` cannot be kept in the " +
              "source-only ABI: $reason. The draft ABI gives it a throwing body.",
      )
      return
    }
    messageCollector.report(
        CompilerMessageSeverity.ERROR,
        "Kosabi inline bodies: the body of inline function `$name` cannot be kept in the " +
            "source-only ABI: $reason. Its callers would inline an empty body. Remove `inline`, " +
            "make the function private, or change its body; or set abi_generation_mode = \"class\".",
    )
  }
}

/**
 * The name of the parameter of the placeholder that takes the numbers of earlier same-named bodies,
 * and of the local functions it declares (see `InlineBodyStage.addNumberingPlaceholder`).
 */
internal const val NUMBERING_PLACEHOLDER_MARKER = "\$kosabi\$numbering"

/** The JVM descriptors of those placeholders. */
internal val NUMBERING_PLACEHOLDER_DESCRIPTOR =
    Regex("\\((Lkotlin/jvm/internal/DefaultConstructorMarker;)+\\)V")

private val DEFAULT_CONSTRUCTOR_MARKER =
    ClassId(FqName("kotlin.jvm.internal"), Name.identifier("DefaultConstructorMarker"))

/** The JVM name of the method that replays the `$WhenMappings` order of a class. */
internal const val WHEN_MAPPINGS_ORDER_METHOD = "\$kosabi\$whenMappingsOrder"

/** A table use of `MappedEnumWhenLowering`: an entry of [enumClass], or only the table if null. */
internal class EnumMappingUse(val enumClass: IrClass, val entry: IrEnumEntry?)

internal class WhenMappingsOrder(
    val container: IrDeclarationContainer,
    val uses: List<EnumMappingUse>,
    val keptFunctions: List<IrSimpleFunction>,
)

/**
 * Records the table uses of `MappedEnumWhenLowering` (via `EnumWhenLowering`, Kotlin 2.4) over IR
 * that fir2ir produced, in the order the lowering makes them: it lowers the `when`s nested in a
 * `when` first, then maps the entries of the branches in order, and creates a table when it first
 * maps an entry or `null` of its enum.
 *
 * Earlier lowerings may move or rewrite some `when`s before `MappedEnumWhenLowering` runs. Those
 * shapes set [problem] instead of guessing: an enum `when` in a lambda that is not inlined (it may
 * get its own class) or in a local function, a branch condition that is a call other than `==`
 * (`RangeContainsLowering` rewrites `in` checks), and a comparison with a call (a property read may
 * become a field read). Local classes and anonymous objects have their own `$WhenMappings` class
 * and are skipped.
 */
internal class EnumWhenOrderRecorder(
    private val irBuiltIns: IrBuiltIns,
    private val inlineDisabled: Boolean,
) {
  val uses = mutableListOf<EnumMappingUse>()
  var problem: String? = null
  private val inlinedLambdas: MutableSet<IrFunctionExpression> =
      Collections.newSetFromMap(IdentityHashMap())

  /** Records [function]'s parameter defaults, then its body, as the lowering visits them. */
  @Suppress("OPT_IN_USAGE_ERROR") // compatValueParameters carries a removal deprecation on 2.3.
  fun recordFunction(function: IrSimpleFunction) {
    function.compatValueParameters.forEach { parameter ->
      parameter.defaultValue?.let { visit(it, nested = null) }
    }
    function.body?.let { visit(it, nested = null) }
  }

  fun record(body: IrElement) = visit(body, nested = null)

  private fun visit(element: IrElement, nested: String?) {
    when (element) {
      is IrClass -> return
      is IrFunctionExpression -> {
        val inner =
            if (element in inlinedLambdas) nested else nested ?: "a lambda that is not inlined"
        visitChildren(element.function, inner)
        return
      }
      is IrFunction -> {
        visitChildren(element, nested ?: "a local function")
        return
      }
      is IrFunctionAccessExpression -> collectInlinedLambdas(element)
      else -> {}
    }
    visitChildren(element, nested)
    if (element is IrBlock) recordWhen(element, nested)
  }

  private fun visitChildren(element: IrElement, nested: String?) {
    element.acceptChildren(
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            visit(element, nested)
          }
        },
        null,
    )
  }

  // `PrepareCallableReferencesForInlining`: a lambda passed for a parameter of an inline function
  // that is a regular, non-`noinline` parameter of a non-null function type is inlined.
  @Suppress("OPT_IN_USAGE_ERROR")
  private fun collectInlinedLambdas(call: IrFunctionAccessExpression) {
    if (inlineDisabled) return
    val callee =
        try {
          call.symbol.owner
        } catch (_: IllegalStateException) {
          return
        }
    if (!callee.isInline) return
    callee.compatValueParameters.forEachIndexed { index, parameter ->
      val argument =
          call.getValueArgumentCompat(index) as? IrFunctionExpression ?: return@forEachIndexed
      val type = parameter.type
      if (
          !parameter.isNoinline &&
              !type.isNullable() &&
              (type.isFunction() || type.isSuspendFunction())
      ) {
        inlinedLambdas += argument
      }
    }
  }

  // `EnumWhenLowering.visitBlock`.
  private fun recordWhen(block: IrBlock, nested: String?) {
    if (block.origin != IrStatementOrigin.WHEN || block.statements.size != 2) return
    val subject = block.statements[0] as? IrVariable ?: return
    val subjectClass = subject.type.getClass() ?: return
    if (subjectClass.kind != ClassKind.ENUM_CLASS || subjectClass.isEffectivelyExternal()) return
    val irWhen = block.statements[1] as? IrWhen ?: return
    if (nested != null) {
      problem = problem ?: "has a `when` over an enum in $nested"
      return
    }
    for (branch in irWhen.branches) {
      val condition = branch.condition as? IrCall ?: continue
      if (condition.symbol != irBuiltIns.eqeqSymbol) {
        problem = problem ?: "has a `when` over an enum with a condition other than `==`"
        return
      }
      if (other(condition, subject) is IrCall) {
        problem = problem ?: "has a `when` over an enum that compares its subject with a call"
        return
      }
    }
    recordBranches(irWhen, subject, subjectClass)
  }

  private fun recordBranches(irWhen: IrWhen, subject: IrVariable, subjectClass: IrClass) {
    for (branch in irWhen.branches) {
      recordSubexpression(branch.condition, subject, subjectClass)
      recordSubexpression(branch.result, subject, subjectClass)
    }
  }

  private fun recordSubexpression(
      expression: IrExpression,
      subject: IrVariable,
      subjectClass: IrClass,
  ) {
    when (expression) {
      is IrCall -> recordEquals(expression, subject, subjectClass)
      is IrWhen -> recordBranches(expression, subject, subjectClass)
      else -> {}
    }
  }

  private fun recordEquals(call: IrCall, subject: IrVariable, subjectClass: IrClass) {
    if (call.symbol != irBuiltIns.eqeqSymbol) return
    val other = other(call, subject) ?: return
    when {
      other is IrGetEnumValue &&
          subject.type.classifierOrNull?.owner == other.symbol.owner.parent ->
          uses += EnumMappingUse(other.symbol.owner.parentAsClass, other.symbol.owner)
      other.isNullConst() -> uses += EnumMappingUse(subjectClass, null)
      else -> {}
    }
  }

  @Suppress("OPT_IN_USAGE_ERROR")
  private fun other(call: IrCall, subject: IrVariable): IrExpression? {
    val lhs = call.getValueArgumentCompat(0) ?: return null
    val rhs = call.getValueArgumentCompat(1) ?: return null
    return when {
      lhs is IrGetValue && lhs.symbol.owner == subject -> rhs
      rhs is IrGetValue && rhs.symbol.owner == subject -> lhs
      else -> null
    }
  }
}

/**
 * Whether [e] means that the compiler internals k2-jvm-abi-gen reaches by reflection do not exist
 * in this Kotlin compiler (a renamed or changed member, or a value of an unexpected type), as
 * opposed to a failure while converting one particular body. A Kotlin upgrade that breaks them
 * would otherwise leave every kept body empty, so this fails the compilation instead of skipping
 * the body.
 */
fun isKosabiCompilerInternalsFailure(e: Throwable): Boolean {
  if (e is InvocationTargetException) return e.targetException is LinkageError
  return e is ReflectiveOperationException || e is LinkageError || e is ClassCastException
}

internal fun reportCompilerInternalsFailure(messageCollector: MessageCollector, cause: Throwable) {
  messageCollector.report(
      CompilerMessageSeverity.ERROR,
      "Kosabi inline bodies: the Kotlin compiler internals that k2-jvm-abi-gen uses to keep inline " +
          "function bodies are missing in Kotlin ${KotlinCompilerVersion.VERSION} ($cause). " +
          "k2-jvm-abi-gen must be updated for this compiler.",
  )
}

/**
 * Runs [block], a reflective use of compiler internals that differ across compiler versions: null
 * when this version lacks or reshapes what [block] uses (a missing class or member, a member of the
 * same arity with other parameter types or another result type, or a member that links against what
 * is missing). Any other error that a member [block] invokes throws is rethrown: it is a real
 * failure, not a version difference.
 */
inline fun <T> reflectiveOrNull(block: () -> T): T? =
    try {
      block()
    } catch (e: InvocationTargetException) {
      if (e.targetException is LinkageError) null else throw e.targetException
    } catch (_: ReflectiveOperationException) {
      null
    } catch (_: LinkageError) {
      null
    } catch (_: IllegalArgumentException) {
      null
    } catch (_: ClassCastException) {
      null
    }

internal class KeptInlineBodyDependencies(
    val privateFileMembers: Set<IrDeclaration>,
    val copyCallsWithOmittedArguments: Set<IrSimpleFunction>,
)

/**
 * Declarations the backend needs to lower kept inline bodies and their parameter defaults. Keep
 * reached private file members for synthetic accessors, and restore data-class copy defaults only
 * where an omitted argument requires the backend to emit a default bridge.
 */
internal fun dependenciesOfKeptInlineBodies(
    keptBodies: Collection<IrSimpleFunction>,
): KeptInlineBodyDependencies {
  val reached: MutableSet<IrDeclaration> = Collections.newSetFromMap(IdentityHashMap())
  val copyCalls: MutableSet<IrSimpleFunction> = Collections.newSetFromMap(IdentityHashMap())
  fun add(declaration: IrDeclaration?) {
    if (
        declaration is IrDeclarationWithVisibility &&
            declaration.visibility == DescriptorVisibilities.PRIVATE &&
            declaration.parent is IrFile
    ) {
      reached += declaration
    }
  }
  val visitor =
      object : IrElementVisitorVoidCompat() {
        override fun visitElement(element: IrElement) {
          // An unbound owner (a fake override, which 2.4 binds lazily) is never a top-level one.
          when (element) {
            is IrCall -> {
              val callee = runCatching { element.symbol.owner }.getOrNull()
              if (callee != null) {
                runCatching { callee.correspondingPropertySymbol?.owner ?: callee }
                    .getOrNull()
                    ?.let(::add)
                if (
                    callee.origin == IrDeclarationOrigin.GENERATED_DATA_CLASS_MEMBER &&
                        callee.name.asString() == "copy" &&
                        callee.compatValueParameters.indices.any {
                          element.getValueArgumentCompat(it) == null
                        }
                ) {
                  copyCalls += callee
                }
              }
            }
            is IrFieldAccessExpression ->
                runCatching {
                      element.symbol.owner.let { it.correspondingPropertySymbol?.owner ?: it }
                    }
                    .getOrNull()
                    ?.let(::add)
          }
          element.acceptChildren(this, null)
        }
      }
  for (function in keptBodies) {
    function.body?.accept(visitor, null)
    function.compatValueParameters.forEach { it.defaultValue?.accept(visitor, null) }
  }
  return KeptInlineBodyDependencies(reached, copyCalls)
}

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
@file:OptIn(org.jetbrains.kotlin.ir.symbols.UnsafeDuringIrConstructionAPI::class)

package com.facebook

import java.io.File
import java.util.Collections
import java.util.IdentityHashMap
import java.util.jar.JarFile
import org.jetbrains.kotlin.backend.common.extensions.IrGenerationExtension
import org.jetbrains.kotlin.backend.common.extensions.IrPluginContext
import org.jetbrains.kotlin.ir.IrElement
import org.jetbrains.kotlin.ir.declarations.IrClass
import org.jetbrains.kotlin.ir.declarations.IrDeclaration
import org.jetbrains.kotlin.ir.declarations.IrDeclarationContainer
import org.jetbrains.kotlin.ir.declarations.IrDeclarationOrigin
import org.jetbrains.kotlin.ir.declarations.IrDeclarationParent
import org.jetbrains.kotlin.ir.declarations.IrDeclarationWithName
import org.jetbrains.kotlin.ir.declarations.IrField
import org.jetbrains.kotlin.ir.declarations.IrFile
import org.jetbrains.kotlin.ir.declarations.IrFunction
import org.jetbrains.kotlin.ir.declarations.IrMemberWithContainerSource
import org.jetbrains.kotlin.ir.declarations.IrMetadataSourceOwner
import org.jetbrains.kotlin.ir.declarations.IrModuleFragment
import org.jetbrains.kotlin.ir.declarations.IrProperty
import org.jetbrains.kotlin.ir.declarations.IrSimpleFunction
import org.jetbrains.kotlin.ir.declarations.IrSymbolOwner
import org.jetbrains.kotlin.ir.declarations.IrTypeParameter
import org.jetbrains.kotlin.ir.declarations.IrTypeParametersContainer
import org.jetbrains.kotlin.ir.declarations.IrValueDeclaration
import org.jetbrains.kotlin.ir.declarations.IrValueParameter
import org.jetbrains.kotlin.ir.declarations.IrVariable
import org.jetbrains.kotlin.ir.expressions.IrBody
import org.jetbrains.kotlin.ir.expressions.IrCall
import org.jetbrains.kotlin.ir.expressions.IrCallableReference
import org.jetbrains.kotlin.ir.expressions.IrClassReference
import org.jetbrains.kotlin.ir.expressions.IrComposite
import org.jetbrains.kotlin.ir.expressions.IrConstructorCall
import org.jetbrains.kotlin.ir.expressions.IrDeclarationReference
import org.jetbrains.kotlin.ir.expressions.IrExpression
import org.jetbrains.kotlin.ir.expressions.IrExpressionBody
import org.jetbrains.kotlin.ir.expressions.IrFunctionExpression
import org.jetbrains.kotlin.ir.expressions.IrGetObjectValue
import org.jetbrains.kotlin.ir.expressions.IrGetValue
import org.jetbrains.kotlin.ir.expressions.IrMemberAccessExpression
import org.jetbrains.kotlin.ir.expressions.IrStatementOrigin
import org.jetbrains.kotlin.ir.expressions.IrTypeOperator
import org.jetbrains.kotlin.ir.expressions.IrTypeOperatorCall
import org.jetbrains.kotlin.ir.expressions.IrVararg
import org.jetbrains.kotlin.ir.symbols.IrSymbol
import org.jetbrains.kotlin.ir.types.IrSimpleType
import org.jetbrains.kotlin.ir.types.IrType
import org.jetbrains.kotlin.ir.types.IrTypeProjection
import org.jetbrains.kotlin.ir.types.classFqName
import org.jetbrains.kotlin.ir.types.isMarkedNullable
import org.jetbrains.kotlin.ir.util.classId
import org.jetbrains.kotlin.ir.util.deepCopyWithSymbols
import org.jetbrains.kotlin.ir.util.file
import org.jetbrains.kotlin.ir.util.fileOrNull
import org.jetbrains.kotlin.ir.util.fqNameWhenAvailable
import org.jetbrains.kotlin.ir.util.getPackageFragment
import org.jetbrains.kotlin.ir.util.hasAnnotation
import org.jetbrains.kotlin.ir.util.isEnumClass
import org.jetbrains.kotlin.ir.util.isEnumEntry
import org.jetbrains.kotlin.ir.util.isInterface
import org.jetbrains.kotlin.ir.util.isObject
import org.jetbrains.kotlin.ir.util.kotlinFqName
import org.jetbrains.kotlin.ir.util.parentClassOrNull
import org.jetbrains.kotlin.ir.util.render
import org.jetbrains.kotlin.load.kotlin.JvmPackagePartSource
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name

/** The Compose compiler's IR extension, which [ComposableInlineBodies] runs on scratch copies. */
internal const val COMPOSE_IR_GENERATION_EXTENSION =
    "androidx.compose.compiler.plugins.kotlin.ComposeIrGenerationExtension"

/**
 * Keeps the bodies of inline `@Composable` functions, which k2-jvm-abi-gen's
 * `composableInlineBodies` option turns on (off by default).
 *
 * A caller inlines the body it finds in the ABI jar, and in the full compile the Compose plugin has
 * lowered that body: groups or source-information markers, `sourceInformation` strings, `$changed`
 * arithmetic, intrinsic `remember`, composable lambdas, and the bodies of the library inline
 * composables it calls. The Compose ABI emulation rewrites signatures only. So [lower] runs the
 * compilation's own Compose IR extension, configured as in the full compile, on a scratch copy of
 * each file that declares such a function, before the emulation; [graft] then copies each lowered
 * body into the function the emulation transformed. Nothing else of the scratch copy is used.
 *
 * The lowering reads the stability of the types the body uses, and of the fields of the classes of
 * the same file, which the Compose plugin analyses structurally (other classes get runtime
 * stability, read from `$stable`). Those inputs equal the full compile's only when none of them is
 * a Kosabi stub or a stand-in source. A target fails the compilation (see
 * `InlineBodyStage.skipBody`) when:
 * - a type the lowering can read the stability of comes from a Kosabi stub or a stand-in source;
 * - the lowered body names a declaration the Compose plugin generated, such as a
 *   `ComposableSingletons$…` or `LiveLiterals$…` class, which the source-only ABI never emits;
 * - the Compose runtime is not on the classpath, or the lowering left the body unlowered;
 * - the signature the emulation gives the function differs from the one the lowering gives it;
 * - the lowering would change a declaration that the rest of the source-only ABI reads: a
 *   composable function of another file of the module (the emulation transforms it on its own), or
 *   an external function that a declaration of the module overrides;
 * - live literals or Compose compiler reports are on (the lowering would write their classes or
 *   files). The compiler bucket gates the whole option (`COMPOSABLE_INLINE_BODIES_SUPPORTED`).
 */
internal class ComposableInlineBodies(
    private val composeExtension: IrGenerationExtension?,
    // The own-module source files that are not the module's own: Kosabi stubs and stand-ins.
    private val nonOwnSourcePaths: Set<String>,
    stubClasspathRoots: List<File>,
) {
  private class Lowered(
      val scratch: IrSimpleFunction,
      // The symbols of the scratch copies' declarations, outside function bodies, to the originals.
      val toMain: Map<IrSymbol, IrSymbol>,
      val scratchFiles: Set<IrFile>,
      val module: IrModuleFragment,
      // The external functions the lowering changed in place.
      val changedExternals: Set<IrSimpleFunction>,
  )

  private val lowered: MutableMap<IrSimpleFunction, Lowered> = IdentityHashMap()

  /** JVM internal names of the classes the Kosabi stub classpath declares; null if unreadable. */
  private val stubClassNames: Set<String>? by lazy {
    try {
      HashSet<String>().also { names -> stubClasspathRoots.forEach { addClassNames(it, names) } }
    } catch (e: Exception) {
      null
    }
  }

  /**
   * Why the Compose plugin failed on the scratch copy, if it did. It may have changed external
   * declarations before failing, so the compilation fails even for a draft ABI.
   */
  var pluginFailure: String? = null
    private set

  /** The same for a graft: a plugin IR extension added an override of a changed external. */
  var graftFailure: String? = null
    private set

  /**
   * Lowers [targets], main-module functions whose kept bodies are restored and that the emulation
   * has not transformed yet. Returns the reason for each target it cannot lower.
   */
  fun lower(
      module: IrModuleFragment,
      targets: Collection<IrSimpleFunction>,
      context: IrPluginContext,
  ): Map<IrSimpleFunction, String> {
    if (targets.isEmpty()) return emptyMap()
    configurationProblem(context)?.let { reason ->
      return targets.associateWith { reason }
    }
    val extension = composeExtension!!
    val scratchModule = scratchModuleCompat(module)
    val toMain = HashMap<IrSymbol, IrSymbol>()
    val toScratch = IdentityHashMap<IrDeclaration, IrDeclaration>()
    val scratchFiles: MutableSet<IrFile> = Collections.newSetFromMap(IdentityHashMap())
    val mainFiles = IdentityHashMap<IrFile, IrFile>()
    for (file in targets.map { it.file }.distinct()) {
      val copy = file.deepCopyWithSymbols()
      copy.module = scratchModule
      scratchModule.files += copy
      scratchFiles += copy
      mainFiles[copy] = file
      val originals = declarationsOutsideBodies(file)
      val copies = declarationsOutsideBodies(copy)
      check(originals.size == copies.size) { "scratch copy of ${file.fileEntry.name} differs" }
      for ((original, copied) in originals.zip(copies)) {
        toMain[copied.symbol] = original.symbol
        if (original is IrDeclaration) toScratch[original] = copied as IrDeclaration
      }
    }
    val reasons = IdentityHashMap<IrSimpleFunction, String>()
    val scratchTargets = IdentityHashMap<IrSimpleFunction, IrSimpleFunction>()
    for (target in targets) {
      val scratch = toScratch[target] as IrSimpleFunction
      scratchTargets[target] = scratch
      // Only the lambdas and local classes of the body and of the default values, which the
      // lowering moves into the body: the declarations of the file keep their own metadata
      // sources, which the backend serializes from the main module alone.
      copyMetadata(target.body!!, scratch.body!!)
      for ((original, copied) in target.parameters.zip(scratch.parameters)) {
        val default = original.defaultValue ?: continue
        copyMetadata(default, copied.defaultValue!!)
      }
      (otherFileComposableCallee(scratch, module) ?: stabilityInputProblem(scratch, scratchFiles))
          ?.let { reasons[target] = it }
    }
    // The lowering transforms the composable functions a scratch declaration overrides in place.
    for (file in scratchFiles) {
      val problem = overriddenOwnComposable(file, module) ?: continue
      for (target in targets) if (target.file === mainFiles[file])
          reasons.putIfAbsent(target, problem)
    }
    if (reasons.size == targets.size) return reasons
    try {
      extension.generate(scratchModule, context)
    } catch (e: VirtualMachineError) {
      throw e
    } catch (e: Throwable) {
      val reason = "the Compose compiler plugin failed on its file: $e"
      pluginFailure = reason
      return targets.associateWith { reasons[it] ?: reason }
    }
    // The plugin has changed external declarations by now: a failure of the checks below fails
    // the compilation even for a draft ABI, as a failure of the plugin does.
    try {
      checkLowered(module, targets, scratchModule, scratchFiles, scratchTargets, toMain, reasons)
    } catch (e: VirtualMachineError) {
      throw e
    } catch (e: Throwable) {
      val reason = "checking the Compose lowering failed: $e"
      pluginFailure = reason
      targets.forEach { lowered.remove(it) }
      return targets.associateWith { reasons[it] ?: reason }
    }
    return reasons
  }

  private fun checkLowered(
      module: IrModuleFragment,
      targets: Collection<IrSimpleFunction>,
      scratchModule: IrModuleFragment,
      scratchFiles: Set<IrFile>,
      scratchTargets: Map<IrSimpleFunction, IrSimpleFunction>,
      toMain: Map<IrSymbol, IrSymbol>,
      reasons: MutableMap<IrSimpleFunction, String>,
  ) {
    val changedExternals = changedExternalFunctions(scratchModule, scratchFiles, module)
    // In-place changes of the lowering that reach other declarations of the module: no ABI,
    // draft or not, is written from this IR.
    externalOverrideProblem(module, changedExternals.external)?.let { reason ->
      pluginFailure = reason
      targets.forEach { reasons.putIfAbsent(it, reason) }
      return
    }
    changedExternals.ownOtherFile.firstOrNull()?.let { changed ->
      val reason = "the Compose lowering changed `${changed.displayName()}` of another file"
      pluginFailure = reason
      targets.forEach { reasons.putIfAbsent(it, reason) }
      return
    }
    for (target in targets) {
      if (target in reasons) continue
      val scratch = scratchTargets.getValue(target)
      val problem =
          // A target that is not composable itself only holds composable lambdas.
          if (target.isComposable() && scratch.parameters.none { it.name == COMPOSER_PARAMETER }) {
            "the Compose lowering left it unlowered"
          } else {
            generatedDeclarationProblem(scratch, toMain, scratchFiles)
          }
      if (problem != null) {
        reasons[target] = problem
      } else {
        lowered[target] = Lowered(scratch, toMain, scratchFiles, module, changedExternals.external)
      }
    }
  }

  /** Whether [lower] lowered [function], which [graft] then takes. */
  fun isLowered(function: IrSimpleFunction): Boolean = function in lowered

  /**
   * Copies the lowered body of [function] into it, after the emulation transformed its signature.
   * Returns the reason when it cannot.
   */
  fun graft(function: IrSimpleFunction): String? {
    val lowered = lowered.remove(function) ?: return "it was not lowered"
    val scratch = lowered.scratch
    val scratchBody = scratch.body ?: return "the Compose lowering removed it"
    signatureProblem(function, scratch, lowered)?.let {
      return it
    }
    calleeSignatureProblem(scratchBody, lowered)?.let {
      return it
    }
    // The plugin IR extensions ran after the lowering: they may have added overrides of the
    // external functions it changed, or replaced declarations the lowered body names.
    externalOverrideProblem(lowered.module, lowered.changedExternals)?.let {
      graftFailure = it
      return it
    }
    detachedOwnerProblem(scratchBody, lowered)?.let {
      return it
    }
    val referenced = HashMap<IrSymbol, IrSymbol>(lowered.toMain)
    referenced[scratch.symbol] = function.symbol
    for ((s, f) in scratch.parameters.zip(function.parameters)) referenced[s.symbol] = f.symbol
    for ((s, f) in scratch.typeParameters.zip(function.typeParameters)) {
      referenced[s.symbol] = f.symbol
    }
    val body = copyBodyCompat(scratchBody, function, referenced)
    referencedOwners(body)
        .firstOrNull { it.isInScratchFile(lowered.scratchFiles) }
        ?.let {
          return "its lowered body still names the scratch copy of `${it.displayName()}`"
        }
    copyMetadata(scratchBody, body)
    for ((s, f) in scratch.parameters.zip(function.parameters)) {
      // The backend reads these where it generates the body: a `$default` mask
      // (MASK_FOR_DEFAULT_FUNCTION) gets no local variable entry, and the lowered body assigns the
      // parameters whose defaults it evaluates.
      f.origin = s.origin
      f.isAssignable = s.isAssignable
    }
    function.body = body
    return null
  }

  /** A declaration of the main module that the lowered body names and that is no longer in it. */
  private fun detachedOwnerProblem(body: IrBody, lowered: Lowered): String? {
    for (owner in referencedOwners(body)) {
      if (owner !is IrDeclaration) continue
      val main =
          if (owner.isInScratchFile(lowered.scratchFiles)) {
            lowered.toMain[(owner as? IrSymbolOwner)?.symbol]?.owner as? IrDeclaration ?: continue
          } else if (owner.fileOrNull?.module === lowered.module) {
            owner
          } else {
            continue
          }
      if (!main.isAttached(lowered.module)) {
        return "its lowered body names `${main.displayName()}`, which a plugin removed or replaced"
      }
    }
    return null
  }

  /**
   * Whether this declaration is still in [module]: in its container, up to a file of the module.
   */
  private fun IrDeclaration.isAttached(module: IrModuleFragment): Boolean {
    if (this is IrValueParameter) return true
    if (this is IrTypeParameter) {
      val owner = parent as? IrTypeParametersContainer ?: return true
      return owner.typeParameters.any { it === this } && owner.isAttached(module)
    }
    return when (val container = parent) {
      is IrFile -> isIn(container) && module.files.any { it === container }
      is IrClass -> isIn(container) && container.isAttached(module)
      // Local declarations, which live in bodies.
      else -> true
    }
  }

  /** Whether this declaration is among [container]'s, directly or as a part of a property. */
  private fun IrDeclaration.isIn(container: IrDeclarationContainer): Boolean {
    if (container.declarations.any { it === this }) return true
    val property =
        when (this) {
          is IrSimpleFunction -> correspondingPropertySymbol?.owner
          is IrField -> correspondingPropertySymbol?.owner
          else -> null
        } ?: return false
    return container.declarations.any { it === property } &&
        (property.getter === this || property.setter === this || property.backingField === this)
  }

  /**
   * A composable function of the same file that the lowered body calls, whose emulated signature
   * differs from the one the lowering gave its scratch copy: the call would not match it.
   */
  private fun calleeSignatureProblem(body: IrBody, lowered: Lowered): String? {
    for (owner in referencedOwners(body)) {
      if (owner !is IrSimpleFunction || !owner.isInScratchFile(lowered.scratchFiles)) continue
      val main = lowered.toMain[owner.symbol]?.owner as? IrSimpleFunction ?: continue
      if (!main.isComposable()) continue
      signatureProblem(main, owner, lowered)?.let {
        return "for its callee `${main.displayName()}`, $it"
      }
    }
    return null
  }

  /**
   * Gives the lambdas and local classes of [copy] the metadata sources of those of [original],
   * which IR copies do not carry. The backend writes their `kotlin.Metadata` from it, and a caller
   * copies that into the class it regenerates. A lambda that the Compose plugin itself copies has
   * none, in the full compile as here.
   */
  private fun copyMetadata(original: IrElement, copy: IrElement) {
    val originals = metadataOwners(original)
    val copies = metadataOwners(copy)
    check(originals.size == copies.size) { "copy of ${original.render()} differs" }
    for ((from, to) in originals.zip(copies)) to.metadata = from.metadata
  }

  private fun configurationProblem(context: IrPluginContext): String? {
    val extension =
        composeExtension ?: return "the Compose compiler plugin is not on this compilation"
    if (context.referenceClass(COMPOSER) == null) {
      return "the Compose runtime is not on the classpath of the source-only ABI"
    }
    if (stubClassNames == null) return "the Kosabi stub classpath cannot be read"
    return try {
      when {
        extension.field("liveLiteralsEnabled") == true ||
            extension.field("liveLiteralsV2Enabled") == true -> "Compose live literals are on"
        extension.field("metricsDestination") != null ||
            extension.field("reportsDestination") != null -> "Compose compiler reports are on"
        else -> null
      }
    } catch (e: ReflectiveOperationException) {
      "the Compose compiler plugin's configuration cannot be read: $e"
    }
  }

  private fun Any.field(name: String): Any? =
      javaClass.getDeclaredField(name).apply { isAccessible = true }.get(this)

  /** A composable function of another file of the module that [function]'s body calls. */
  private fun otherFileComposableCallee(
      function: IrSimpleFunction,
      module: IrModuleFragment,
  ): String? {
    for (owner in referencedOwners(function.body ?: return null)) {
      if (owner !is IrSimpleFunction || !owner.isComposable()) continue
      val file = owner.fileOrNull ?: continue
      if (file.module === module) {
        return "it calls `${owner.displayName()}`, a composable function of another file"
      }
    }
    return null
  }

  /** A composable function of another file of the module that a declaration of [file] overrides. */
  private fun overriddenOwnComposable(file: IrFile, module: IrModuleFragment): String? {
    var problem: String? = null
    file.acceptChildren(
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            if (problem != null || element is IrBody) return
            if (element is IrSimpleFunction) {
              for (overridden in allOverridden(element)) {
                if (overridden.isComposable() && overridden.fileOrNull?.module === module) {
                  problem =
                      "`${element.displayName()}` overrides `${overridden.displayName()}`, a " +
                          "composable function of another file"
                }
              }
            }
            element.acceptChildren(this, null)
          }
        },
        null,
    )
    return problem
  }

  /**
   * A type whose stability the Compose lowering of [function] can read that comes from a Kosabi
   * stub or a stand-in source: a type in the signature or the body, a type argument of one, or a
   * field or superclass type of a class of the same file, which the Compose plugin analyses
   * structurally.
   */
  /**
   * Why the lowering of [function] may decide a stability from a Kosabi stub or a stand-in, which
   * can differ from the full compile's; null when it cannot. It follows where the Compose plugin
   * reads stability (`StabilityInferencer` callers, Compose 2.4.21 and 2.5.0) and the order in
   * which it decides a class:
   * - read sites: the arguments, receivers included, of composable calls (`isComposableCall`), with
   *   their sub-expressions and the initializers of the immutable variables they read (`isStatic`,
   *   `stabilityOf(IrExpression)`); the result of a `remember` call; the values a lambda captures
   *   (memoization); the parameters of the function and of its lambdas;
   * - a class with a stable marker, on itself or on a supertype, is stable before anything else is
   *   read; so are objects, enum classes and primitives; only a class of the same file is analysed
   *   by its fields and superclass; otherwise its type arguments may count.
   */
  private fun stabilityInputProblem(
      function: IrSimpleFunction,
      scratchFiles: Set<IrFile>,
  ): String? {
    val fieldsChecked: MutableSet<IrClass> = Collections.newSetFromMap(IdentityHashMap())
    val targetFile = function.fileOrNull
    fun stubProblem(irClass: IrClass): String =
        "its Compose lowering reads the stability of " +
            "`${irClass.fqNameWhenAvailable}`, which a Kosabi stub or stand-in provides"

    // A marker among the class's own annotations, as `hasStableMarker` reads it.
    fun ownMarkerOf(irClass: IrClass): Marker {
      var unknown: Marker.Unknown? = null
      for (annotation in irClass.annotations) {
        val annotationClass = annotation.symbol.owner.parentClassOrNull ?: continue
        if (annotationClass.classId in KNOWN_STABLE_MARKERS) return Marker.Stable
        if (isStubOrStandIn(annotationClass)) {
          unknown = unknown ?: Marker.Unknown(annotationClass)
          continue
        }
        if (annotationClass.hasAnnotation(STABLE_MARKER)) return Marker.Stable
      }
      return unknown ?: Marker.None
    }

    // Compose's `hasStableMarkedDescendant`: a marker on the class, its annotation classes and its
    // supertypes. A marker reached without a stub decides both compiles; a stub on the way could
    // hide one.
    fun markerOf(irClass: IrClass, visiting: MutableSet<IrClass>): Marker {
      if (!visiting.add(irClass)) return Marker.None
      if (isStubOrStandIn(irClass)) return Marker.Unknown(irClass)
      var unknown: Marker.Unknown? =
          when (val own = ownMarkerOf(irClass)) {
            Marker.Stable -> return Marker.Stable
            is Marker.Unknown -> own
            Marker.None -> null
          }
      for (superType in irClass.superTypes) {
        val superClass = (superType as? IrSimpleType)?.classifier?.owner as? IrClass ?: continue
        if (superClass.classId == ANY) continue
        when (val marker = markerOf(superClass, visiting)) {
          Marker.Stable -> return Marker.Stable
          is Marker.Unknown -> unknown = unknown ?: marker
          Marker.None -> {}
        }
      }
      return unknown ?: Marker.None
    }

    fun checkType(type: IrType): String? {
      val simple = type as? IrSimpleType ?: return null
      val irClass = simple.classifier.owner as? IrClass ?: return null
      if (isStubOrStandIn(irClass)) return stubProblem(irClass)
      // Function types, composable ones included, are stable without their type arguments.
      if (irClass.isFunctionType()) return null
      // A value class: by its marker (including supertypes from Compose 2.5, own annotations only
      // on earlier compilers), else by its underlying values (any class, of any module).
      if (irClass.isValue) {
        val marker =
            if (COMPOSE_VALUE_CLASS_MARKERS_INCLUDE_SUPERTYPES) {
              markerOf(irClass, Collections.newSetFromMap(IdentityHashMap()))
            } else {
              ownMarkerOf(irClass)
            }
        when (marker) {
          Marker.Stable -> return null
          is Marker.Unknown -> return stubProblem(marker.irClass)
          Marker.None -> {}
        }
        val underlying = irClass.valueClassRepresentation?.underlyingPropertyNamesToTypes
        for ((_, underlyingType) in underlying.orEmpty()) {
          checkType(underlyingType)?.let {
            return it
          }
        }
        for (argument in simple.arguments) {
          (argument as? IrTypeProjection)?.type?.let(::checkType)?.let {
            return it
          }
        }
        return null
      }
      when (val marker = markerOf(irClass, Collections.newSetFromMap(IdentityHashMap()))) {
        Marker.Stable -> return null
        is Marker.Unknown -> return stubProblem(marker.irClass)
        Marker.None -> {}
      }
      if (irClass.isObject || irClass.isEnumClass || irClass.isEnumEntry) return null
      for (argument in simple.arguments) {
        (argument as? IrTypeProjection)?.type?.let(::checkType)?.let {
          return it
        }
      }
      // Fields count only for a class of the file that reads the stability (Compose's
      // `analysisEntryFile`); a public or internal class of another file gets runtime stability.
      if (irClass.fileOrNull !== targetFile || irClass.isInterface) return null
      if (!fieldsChecked.add(irClass)) return null
      for (member in irClass.declarations) {
        val fieldType =
            when (member) {
              is IrProperty -> member.backingField?.type
              is IrField -> member.type
              else -> null
            } ?: continue
        checkType(fieldType)?.let {
          return it
        }
      }
      for (superType in irClass.superTypes) {
        val superClass = (superType as? IrSimpleType)?.classifier?.owner as? IrClass ?: continue
        if (superClass.isInterface) continue
        checkType(superType)?.let {
          return it
        }
      }
      return null
    }

    var problem: String? = null
    fun read(type: IrType?) {
      if (problem == null && type != null) problem = checkType(type)
    }

    // Whether Compose surely finds [type] stable (`knownStable`), deciding without a stub. A type
    // it may find stable but this does not stays "not surely stable", which only reads more.
    fun surelyStable(type: IrType): Boolean {
      val simple = type as? IrSimpleType ?: return false
      val irClass = simple.classifier.owner as? IrClass ?: return false
      if (isStubOrStandIn(irClass)) return false
      if (irClass.classId in SURELY_STABLE_CLASSES || irClass.isFunctionType()) return true
      if (irClass.isValue) {
        val marker =
            if (COMPOSE_VALUE_CLASS_MARKERS_INCLUDE_SUPERTYPES) {
              markerOf(irClass, Collections.newSetFromMap(IdentityHashMap()))
            } else {
              ownMarkerOf(irClass)
            }
        if (marker == Marker.Stable) return true
        val underlying = irClass.valueClassRepresentation?.underlyingPropertyNamesToTypes
        return simple.arguments.isEmpty() &&
            underlying != null &&
            underlying.all { (_, underlyingType) -> surelyStable(underlyingType) }
      }
      if (markerOf(irClass, Collections.newSetFromMap(IdentityHashMap())) == Marker.Stable) {
        return true
      }
      return irClass.isObject || irClass.isEnumClass || irClass.isEnumEntry
    }

    // `StabilityInferencer.stabilityOf(IrExpression)`: the type, and only when that is not known
    // stable, what the expression is.
    val stabilityVisited: MutableSet<IrExpression> = Collections.newSetFromMap(IdentityHashMap())
    fun stabilityOf(expression: IrExpression) {
      if (problem != null || !stabilityVisited.add(expression)) return
      read(expression.type)
      if (problem != null || surelyStable(expression.type)) return
      when (expression) {
        is IrCall ->
            if (expression.symbol.owner.fqName() in STABLE_FUNCTIONS) {
              expression.typeArguments.forEach(::read)
            }
        is IrGetValue ->
            (expression.symbol.owner as? IrVariable)
                ?.takeIf { !it.isVar }
                ?.initializer
                ?.let(::stabilityOf)
        is IrComposite ->
            expression.statements.forEach { (it as? IrExpression)?.let(::stabilityOf) }
        else -> {}
      }
    }

    // `AbstractComposeLowering.isStatic`: a stability that cannot change its answer is not read.
    // Its answer also rests on declarations' own attributes (`@Stable`, `@Immutable`, `const`, a
    // value or object class), which a stub or stand-in does not carry as the real declaration does.
    val staticVisited: MutableSet<IrExpression> = Collections.newSetFromMap(IdentityHashMap())
    lateinit var allArgumentsStatic: (IrMemberAccessExpression<*>) -> Unit
    fun stubAttributes(declaration: IrDeclaration): Boolean {
      val owner = stubOwnerName(declaration) ?: return false
      problem =
          problem
              ?: ("its Compose lowering reads whether `$owner` declares `@Stable`, `@Immutable`, " +
                  "`const` or a value class, which a Kosabi stub or stand-in provides")
      return true
    }
    fun isStatic(expression: IrExpression) {
      if (problem != null || !staticVisited.add(expression)) return
      when (expression) {
        is IrGetObjectValue -> {
          if (stubAttributes(expression.symbol.owner)) return
          if (!expression.symbol.owner.isObject) read(expression.type)
        }
        is IrConstructorCall -> {
          val irClass = expression.symbol.owner.parentClassOrNull ?: return
          if (stubAttributes(irClass)) return
          if (irClass.isValue) {
            irClass.valueClassRepresentation?.underlyingPropertyNamesToTypes?.forEach { (_, type) ->
              read(type)
            }
            expression.arguments.firstOrNull()?.let(::isStatic)
          } else if (irClass.hasAnnotation(IMMUTABLE)) {
            allArgumentsStatic(expression)
          }
        }
        is IrCall -> {
          val callee = expression.symbol.owner
          val fqName = callee.fqName()
          when (expression.origin) {
            IrStatementOrigin.GET_PROPERTY -> {
              val property = callee.correspondingPropertySymbol?.owner ?: return
              if (stubAttributes(callee)) return
              if (property.isConst) return
              val ownDefaultVal =
                  property.fileOrNull === targetFile &&
                      !property.isVar &&
                      property.getter?.origin == IrDeclarationOrigin.DEFAULT_PROPERTY_ACCESSOR
              val stableGetter = property.hasAnnotation(STABLE) || callee.hasAnnotation(STABLE)
              if (!ownDefaultVal && !stableGetter) return
              read(expression.type)
              expression.arguments.forEach { it?.let(::isStatic) }
            }
            in MATH_OPERATORS -> {
              if (fqName?.substringBefore('.') != "kotlin") {
                if (stubAttributes(callee) || !callee.hasAnnotation(STABLE)) return
              }
              read(expression.type)
              allArgumentsStatic(expression)
            }
            null -> {
              when (fqName) {
                REMEMBER -> read(expression.type)
                COMPOSABLE_LAMBDA,
                REMEMBER_COMPOSABLE_LAMBDA -> {}
                in STABLE_FUNCTIONS -> allArgumentsStatic(expression)
                else ->
                    if (!stubAttributes(callee) && callee.hasAnnotation(STABLE)) {
                      read(expression.type)
                      allArgumentsStatic(expression)
                    }
              }
            }
            else -> {}
          }
        }
        is IrGetValue ->
            (expression.symbol.owner as? IrVariable)
                ?.takeIf { !it.isVar }
                ?.initializer
                ?.let(::isStatic)
        is IrTypeOperatorCall ->
            if (
                COMPOSE_IS_STATIC_FOLLOWS_IMPLICIT_CAST &&
                    expression.operator == IrTypeOperator.IMPLICIT_CAST
            ) {
              isStatic(expression.argument)
            }
        else -> {}
      }
    }
    allArgumentsStatic = { access ->
      access.arguments.forEach { argument ->
        when (argument) {
          null -> {}
          is IrVararg -> argument.elements.forEach { (it as? IrExpression)?.let(::isStatic) }
          else -> isStatic(argument)
        }
      }
    }

    // `ComposableFunctionBodyTransformer.populateArgumentMeta`, for each argument of a composable
    // call (receivers included) and of `remember`.
    fun argumentMeta(argument: IrExpression) {
      if (problem != null) return
      stabilityOf(argument)
      isStatic(argument)
      when (argument) {
        is IrGetValue ->
            (argument.symbol.owner as? IrVariable)
                ?.takeIf { !it.isConst && !it.isVar }
                ?.initializer
                ?.let(::argumentMeta)
        is IrTypeOperatorCall ->
            if (
                argument.operator == IrTypeOperator.CAST ||
                    argument.operator == IrTypeOperator.IMPLICIT_CAST
            ) {
              argumentMeta(argument.argument)
            }
        is IrVararg -> read(argument.varargElementType)
        else -> {}
      }
    }

    val visitor =
        object : IrElementVisitorVoidCompat() {
          val lambdas = ArrayDeque<IrFunction>()

          override fun visitElement(element: IrElement) {
            if (problem != null) return
            when (element) {
              is IrCall ->
                  if (element.isComposableCall()) {
                    element.arguments.forEach { it?.let(::argumentMeta) }
                    // The intrinsic `remember`: static by its result type.
                    if (element.symbol.owner.fqName() == REMEMBER) read(element.type)
                  }
              // `ComposerLambdaMemoization.isNullOrStable`.
              is IrCallableReference<*> -> element.arguments.forEach { it?.let(::stabilityOf) }
              is IrGetValue ->
                  // A value a lambda captures: memoization reads its stability.
                  lambdas.lastOrNull()?.let { lambda ->
                    val declaration = element.symbol.owner
                    if (!declaration.isInside(lambda)) {
                      read(declaration.type)
                      stabilityOf(element)
                    }
                  }
              else -> {}
            }
            if (element is IrFunctionExpression) {
              // A composable lambda's parameters get `$changed` bits.
              if (element.isComposableLambda())
                  element.function.parameters.forEach { read(it.type) }
              lambdas.addLast(element.function)
              element.acceptChildren(this, null)
              lambdas.removeLast()
              return
            }
            element.acceptChildren(this, null)
          }
        }
    // A composable function's parameters get `$changed` bits, and the static-ness of their
    // default values is read; a function that is not composable is not transformed itself.
    val composableTarget = function.hasAnnotation(COMPOSABLE)
    for (parameter in function.parameters) {
      if (composableTarget) read(parameter.type)
      parameter.defaultValue?.let { default ->
        if (composableTarget) isStatic(default.expression)
        default.acceptChildren(visitor, null)
      }
    }
    function.body?.acceptChildren(visitor, null)
    return problem
  }

  /**
   * The name of the class that a use of [declaration] names in bytecode, when a Kosabi stub or
   * stand-in provides it: a member's class, or a top-level declaration's file facade. A top-level
   * declaration whose facade is unknown counts as a stub, unless it is Kotlin's own.
   */
  private fun stubOwnerName(declaration: IrDeclaration): String? {
    val property = (declaration as? IrSimpleFunction)?.correspondingPropertySymbol?.owner
    val member = property ?: declaration
    member.parentClassOrNull?.let { irClass ->
      return if (isStubOrStandIn(irClass)) irClass.fqNameWhenAvailable?.asString() else null
    }
    (declaration as? IrClass)?.let {
      return if (isStubOrStandIn(it)) it.fqNameWhenAvailable?.asString() else null
    }
    member.fileOrNull?.let { file ->
      return if (file.fileEntry.name in nonOwnSourcePaths) file.fileEntry.name else null
    }
    val source =
        ((declaration as? IrMemberWithContainerSource)?.containerSource
            ?: (property as? IrMemberWithContainerSource)?.containerSource)
            as? JvmPackagePartSource
    val facade = source?.let { (it.facadeClassName ?: it.className).internalName }
    if (facade == null) {
      val packageName = member.getPackageFragment().packageFqName.asString()
      return if (packageName == "kotlin" || packageName.startsWith("kotlin.")) null
      else "$packageName.${member.nameForStubCheck()}"
    }
    return if (facade in stubClassNames!!) facade.replace('/', '.') else null
  }

  private fun IrDeclaration.nameForStubCheck(): String =
      (this as? IrDeclarationWithName)?.name?.asString() ?: "?"

  private fun IrFunction.fqName(): String? =
      (parent as? IrDeclarationParent)?.let { kotlinFqName.asString() }

  private fun IrFunctionExpression.isComposableLambda(): Boolean {
    if (function.hasAnnotation(COMPOSABLE)) return true
    val simple = type as? IrSimpleType ?: return false
    if (simple.annotations.any { it.type.classFqName == COMPOSABLE }) return true
    val classId = (simple.classifier.owner as? IrClass)?.classId ?: return false
    return classId.packageFqName == COMPOSE_INTERNAL &&
        classId.shortClassName.asString().contains("ComposableFunction")
  }

  private sealed interface Marker {
    data object Stable : Marker

    data object None : Marker

    class Unknown(val irClass: IrClass) : Marker
  }

  /** Compose's `isComposableCall`: a `@Composable` callee, or `invoke` on a composable type. */
  private fun IrCall.isComposableCall(): Boolean {
    val callee = symbol.owner
    if (callee.hasAnnotation(COMPOSABLE)) return true
    if (callee.name.asString() != "invoke") return false
    val receiverType = dispatchReceiver?.type as? IrSimpleType ?: return false
    if (receiverType.annotations.any { it.type.classFqName == COMPOSABLE }) return true
    val classId = (receiverType.classifier.owner as? IrClass)?.classId ?: return false
    return classId.packageFqName == COMPOSE_INTERNAL &&
        classId.shortClassName.asString().contains("ComposableFunction")
  }

  private fun IrClass.isFunctionType(): Boolean {
    val classId = classId ?: return false
    val name = classId.shortClassName.asString()
    return when (classId.packageFqName.asString()) {
      "kotlin",
      "kotlin.jvm.functions" -> FUNCTION_TYPE_NAME.matches(name)
      "kotlin.reflect" -> K_FUNCTION_TYPE_NAME.matches(name)
      COMPOSE_INTERNAL.asString() -> name.contains("ComposableFunction")
      else -> false
    }
  }

  private fun IrValueDeclaration.isInside(function: IrFunction): Boolean {
    var parent: Any? = (this as? IrDeclaration)?.parent
    while (parent is IrDeclaration) {
      if (parent === function) return true
      parent = parent.parent
    }
    return parent === function
  }

  private fun isStubOrStandIn(irClass: IrClass): Boolean {
    irClass.fileOrNull?.let {
      return it.fileEntry.name in nonOwnSourcePaths
    }
    val internalName = irClass.classId?.jvmInternalName() ?: return false
    return internalName in stubClassNames!!
  }

  private class ChangedFunctions(
      val external: Set<IrSimpleFunction>,
      val ownOtherFile: List<IrSimpleFunction>,
  )

  /**
   * The functions outside the scratch files that the lowering gave a `$composer` parameter: the
   * external ones, and those of the module (which the emulation would transform again).
   */
  private fun changedExternalFunctions(
      scratchModule: IrModuleFragment,
      scratchFiles: Set<IrFile>,
      module: IrModuleFragment,
  ): ChangedFunctions {
    val external: MutableSet<IrSimpleFunction> = Collections.newSetFromMap(IdentityHashMap())
    val own = mutableListOf<IrSimpleFunction>()
    fun consider(function: IrSimpleFunction) {
      if (function.isInScratchFile(scratchFiles)) return
      if (function.parameters.none { it.name == COMPOSER_PARAMETER }) return
      if (function.fileOrNull?.module === module) own += function else external += function
    }
    scratchModule.acceptChildren(
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            if (element is IrSimpleFunction) allOverridden(element).forEach(::consider)
            if (element is IrDeclarationReference) {
              (element.symbol.owner as? IrSimpleFunction)?.let(::consider)
            }
            element.acceptChildren(this, null)
          }
        },
        null,
    )
    return ChangedFunctions(external, own)
  }

  /**
   * A function of the module that overrides one of [changed], whose signature the lowering changed.
   */
  private fun externalOverrideProblem(
      module: IrModuleFragment,
      changed: Set<IrSimpleFunction>,
  ): String? {
    if (changed.isEmpty()) return null
    var problem: String? = null
    module.acceptChildren(
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            if (problem != null || element is IrBody || element is IrExpressionBody) return
            if (element is IrSimpleFunction) {
              allOverridden(element)
                  .firstOrNull { it in changed }
                  ?.let {
                    problem =
                        "`${element.displayName()}` overrides `${it.displayName()}`, which the " +
                            "Compose lowering of the kept bodies changes"
                  }
            }
            element.acceptChildren(this, null)
          }
        },
        null,
    )
    return problem
  }

  /**
   * A declaration that the lowered body of [function] names and that only the scratch copy has: one
   * the Compose plugin generated, such as a `ComposableSingletons$…` or `LiveLiterals$…` class.
   */
  private fun generatedDeclarationProblem(
      function: IrSimpleFunction,
      toMain: Map<IrSymbol, IrSymbol>,
      scratchFiles: Set<IrFile>,
  ): String? {
    val body = function.body ?: return "the Compose lowering removed it"
    val local: MutableSet<IrSymbol> = Collections.newSetFromMap(IdentityHashMap())
    local += function.symbol
    function.parameters.forEach { local += it.symbol }
    function.typeParameters.forEach { local += it.symbol }
    body.acceptChildren(
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            if (element is IrSymbolOwner) local += element.symbol
            element.acceptChildren(this, null)
          }
        },
        null,
    )
    for (owner in referencedOwners(body)) {
      val name = (owner as? IrClass)?.name?.asString()
      if (
          name != null && (name.startsWith(SINGLETONS_PREFIX) || name.startsWith(LITERALS_PREFIX))
      ) {
        return "its lowered body names `${owner.displayName()}`, which the source-only ABI " +
            "does not emit"
      }
      val symbol = (owner as? IrSymbolOwner)?.symbol ?: continue
      if (symbol in local || symbol in toMain) continue
      if (owner.isInScratchFile(scratchFiles)) {
        return "its lowered body names `${owner.displayName()}`, which the Compose plugin " +
            "generated and the source-only ABI does not emit"
      }
    }
    return null
  }

  private fun signatureProblem(
      function: IrSimpleFunction,
      scratch: IrSimpleFunction,
      lowered: Lowered,
  ): String? {
    val emulated = function.parameters.map { "${it.name}: ${typeKey(it.type, lowered)}" }
    val real = scratch.parameters.map { "${it.name}: ${typeKey(it.type, lowered)}" }
    val emulatedReturn = typeKey(function.returnType, lowered)
    val realReturn = typeKey(scratch.returnType, lowered)
    if (emulated == real && emulatedReturn == realReturn) return null
    return "the Compose ABI emulation gives it (${emulated.joinToString()}): $emulatedReturn, the " +
        "Compose lowering (${real.joinToString()}): $realReturn"
  }

  /**
   * The JVM shape of [type]: its erased class, with scratch classes named by their originals, and
   * whether it is nullable. The lowered body reads its parameters through exactly that; type
   * arguments reach only generic signatures and Kotlin metadata, which the emulation writes.
   */
  private fun typeKey(type: IrType, lowered: Lowered): String {
    val simple = type as? IrSimpleType ?: return type.toString()
    val classifier =
        when (val owner = simple.classifier.owner) {
          is IrClass ->
              ((lowered.toMain[owner.symbol]?.owner ?: owner) as IrClass)
                  .fqNameWhenAvailable
                  .toString()
          is IrTypeParameter -> "T${owner.index}"
          else -> owner.toString()
        }
    return classifier + if (simple.isMarkedNullable()) "?" else ""
  }

  private fun IrSimpleFunction.isComposable(): Boolean =
      hasAnnotation(COMPOSABLE) ||
          correspondingPropertySymbol?.owner?.hasAnnotation(COMPOSABLE) == true

  private fun IrElement.isInScratchFile(scratchFiles: Set<IrFile>): Boolean =
      (this as? IrDeclaration)?.fileOrNull?.let { it in scratchFiles } == true

  private fun IrElement.displayName(): String =
      ((this as? IrDeclaration)?.let { declaration ->
            (declaration as? IrClass)?.fqNameWhenAvailable
                ?: (declaration as? IrSimpleFunction)?.let {
                  it.fqNameWhenAvailable ?: FqName(it.name.asString())
                }
          })
          ?.asString() ?: toString()

  private companion object {
    val COMPOSABLE = FqName("androidx.compose.runtime.Composable")
    val STABLE_MARKER = FqName("androidx.compose.runtime.StableMarker")
    val COMPOSE_INTERNAL = FqName("androidx.compose.runtime.internal")
    val ANY = ClassId(FqName("kotlin"), Name.identifier("Any"))
    val STABLE = FqName("androidx.compose.runtime.Stable")
    val IMMUTABLE = FqName("androidx.compose.runtime.Immutable")
    const val REMEMBER = "androidx.compose.runtime.remember"
    const val COMPOSABLE_LAMBDA = "androidx.compose.runtime.internal.composableLambda"
    const val REMEMBER_COMPOSABLE_LAMBDA =
        "androidx.compose.runtime.internal.rememberComposableLambda"
    // Compose's `KnownStableConstructs.stableFunctions`.
    val STABLE_FUNCTIONS = setOf(
        "kotlin.collections.emptyList",
        "kotlin.collections.listOf",
        "kotlin.collections.listOfNotNull",
        "kotlin.collections.mapOf",
        "kotlin.collections.emptyMap",
        "kotlin.collections.setOf",
        "kotlin.collections.emptySet",
        "kotlin.to",
        "kotlinx.collections.immutable.immutableListOf",
        "kotlinx.collections.immutable.immutableSetOf",
        "kotlinx.collections.immutable.immutableMapOf",
        "kotlinx.collections.immutable.persistentListOf",
        "kotlinx.collections.immutable.persistentSetOf",
        "kotlinx.collections.immutable.persistentMapOf",
    )
    // `isSpecialCaseMathOp`.
    val MATH_OPERATORS = setOf(
        IrStatementOrigin.PLUS,
        IrStatementOrigin.MUL,
        IrStatementOrigin.MINUS,
        IrStatementOrigin.ANDAND,
        IrStatementOrigin.OROR,
        IrStatementOrigin.DIV,
        IrStatementOrigin.EQ,
        IrStatementOrigin.EQEQ,
        IrStatementOrigin.EQEQEQ,
        IrStatementOrigin.GT,
        IrStatementOrigin.GTEQ,
        IrStatementOrigin.LT,
        IrStatementOrigin.LTEQ,
    )
    // Stable in `stabilityOf(IrType)` before anything else is read.
    val SURELY_STABLE_CLASSES = listOf(
        "Unit",
        "String",
        "Boolean",
        "Char",
        "Byte",
        "Short",
        "Int",
        "Long",
        "Float",
        "Double",
    )
        .map { ClassId(FqName("kotlin"), Name.identifier(it)) }
        .toSet()
    val FUNCTION_TYPE_NAME = Regex("(Suspend)?Function\\d+")
    val K_FUNCTION_TYPE_NAME = Regex("K(Suspend)?Function\\d+")
    // Compose's `KnownStableConstructs.stableMarkers`, besides annotations marked `@StableMarker`.
    val KNOWN_STABLE_MARKERS =
        setOf(ClassId(FqName("com.google.errorprone.annotations"), Name.identifier("Immutable")))
    val COMPOSER = ClassId(FqName("androidx.compose.runtime"), Name.identifier("Composer"))
    val COMPOSER_PARAMETER: Name = Name.identifier("\$composer")
    const val SINGLETONS_PREFIX = "ComposableSingletons$"
    const val LITERALS_PREFIX = "LiveLiterals$"

    /** The declarations of [file], in order, without those inside function bodies and defaults. */
    fun declarationsOutsideBodies(file: IrFile): List<IrSymbolOwner> {
      val declarations = mutableListOf<IrSymbolOwner>()
      file.acceptChildren(
          object : IrElementVisitorVoidCompat() {
            override fun visitElement(element: IrElement) {
              if (element is IrBody || element is IrExpressionBody) return
              if (element is IrSymbolOwner) declarations += element
              element.acceptChildren(this, null)
            }
          },
          null,
      )
      return declarations
    }

    /** The declarations under [element] that carry a metadata source, in order. */
    fun metadataOwners(element: IrElement): List<IrMetadataSourceOwner> {
      val owners = mutableListOf<IrMetadataSourceOwner>()
      element.acceptChildren(
          object : IrElementVisitorVoidCompat() {
            override fun visitElement(element: IrElement) {
              if (element is IrMetadataSourceOwner) owners += element
              element.acceptChildren(this, null)
            }
          },
          null,
      )
      return owners
    }

    /** Every function [function] overrides, transitively. */
    fun allOverridden(function: IrSimpleFunction): Set<IrSimpleFunction> {
      val result: MutableSet<IrSimpleFunction> = Collections.newSetFromMap(IdentityHashMap())
      val queue = ArrayDeque(function.overriddenSymbols.map { it.owner })
      while (queue.isNotEmpty()) {
        val next = queue.removeFirst()
        if (result.add(next)) queue += next.overriddenSymbols.map { it.owner }
      }
      return result
    }

    /** The owners of the symbols that [element] references: callees, fields, values and classes. */
    fun referencedOwners(element: IrElement): List<IrElement> {
      val owners = mutableListOf<IrElement>()
      fun addType(type: IrType?) {
        val simple = type as? IrSimpleType ?: return
        owners += simple.classifier.owner
        simple.arguments.forEach { (it as? IrTypeProjection)?.type?.let(::addType) }
      }
      element.acceptChildren(
          object : IrElementVisitorVoidCompat() {
            override fun visitElement(element: IrElement) {
              if (element is IrDeclarationReference) owners += element.symbol.owner
              if (element is IrExpression) addType(element.type)
              if (element is IrValueDeclaration) addType(element.type)
              if (element is IrClassReference) addType(element.classType)
              if (element is IrTypeOperatorCall) addType(element.typeOperand)
              if (element is IrMemberAccessExpression<*>) element.typeArguments.forEach(::addType)
              element.acceptChildren(this, null)
            }
          },
          null,
      )
      return owners
    }

    fun ClassId.jvmInternalName(): String {
      val packagePath = packageFqName.asString().replace('.', '/')
      val className = relativeClassName.asString().replace('.', '$')
      return if (packagePath.isEmpty()) className else "$packagePath/$className"
    }

    fun addClassNames(root: File, into: MutableSet<String>) {
      when {
        root.isDirectory ->
            root
                .walkTopDown()
                .onFail { _, e -> throw e }
                .filter { it.isFile && it.extension == "class" }
                .forEach {
                  into += it.relativeTo(root).invariantSeparatorsPath.removeSuffix(".class")
                }
        root.isFile ->
            JarFile(root).use { jar ->
              jar.entries()
                  .asSequence()
                  .filter { !it.isDirectory && it.name.endsWith(".class") }
                  .forEach { into += it.name.removeSuffix(".class") }
            }
        else -> {}
      }
    }
  }
}

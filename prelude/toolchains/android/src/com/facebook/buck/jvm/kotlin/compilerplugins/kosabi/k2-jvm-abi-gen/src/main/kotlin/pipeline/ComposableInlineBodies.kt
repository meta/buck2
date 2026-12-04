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
import org.jetbrains.kotlin.ir.declarations.IrField
import org.jetbrains.kotlin.ir.declarations.IrFile
import org.jetbrains.kotlin.ir.declarations.IrFunction
import org.jetbrains.kotlin.ir.declarations.IrMetadataSourceOwner
import org.jetbrains.kotlin.ir.declarations.IrModuleFragment
import org.jetbrains.kotlin.ir.declarations.IrProperty
import org.jetbrains.kotlin.ir.declarations.IrSimpleFunction
import org.jetbrains.kotlin.ir.declarations.IrSymbolOwner
import org.jetbrains.kotlin.ir.declarations.IrTypeParameter
import org.jetbrains.kotlin.ir.declarations.IrTypeParametersContainer
import org.jetbrains.kotlin.ir.declarations.IrValueDeclaration
import org.jetbrains.kotlin.ir.declarations.IrValueParameter
import org.jetbrains.kotlin.ir.expressions.IrBody
import org.jetbrains.kotlin.ir.expressions.IrClassReference
import org.jetbrains.kotlin.ir.expressions.IrDeclarationReference
import org.jetbrains.kotlin.ir.expressions.IrExpression
import org.jetbrains.kotlin.ir.expressions.IrExpressionBody
import org.jetbrains.kotlin.ir.expressions.IrMemberAccessExpression
import org.jetbrains.kotlin.ir.expressions.IrTypeOperatorCall
import org.jetbrains.kotlin.ir.symbols.IrSymbol
import org.jetbrains.kotlin.ir.types.IrSimpleType
import org.jetbrains.kotlin.ir.types.IrType
import org.jetbrains.kotlin.ir.types.IrTypeProjection
import org.jetbrains.kotlin.ir.types.isMarkedNullable
import org.jetbrains.kotlin.ir.util.classId
import org.jetbrains.kotlin.ir.util.deepCopyWithSymbols
import org.jetbrains.kotlin.ir.util.file
import org.jetbrains.kotlin.ir.util.fileOrNull
import org.jetbrains.kotlin.ir.util.fqNameWhenAvailable
import org.jetbrains.kotlin.ir.util.hasAnnotation
import org.jetbrains.kotlin.ir.util.isInterface
import org.jetbrains.kotlin.ir.util.render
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
  private fun stabilityInputProblem(
      function: IrSimpleFunction,
      scratchFiles: Set<IrFile>,
  ): String? {
    val seen: MutableSet<IrClass> = Collections.newSetFromMap(IdentityHashMap())
    fun checkClass(irClass: IrClass): String? {
      if (!seen.add(irClass)) return null
      if (isStubOrStandIn(irClass)) {
        return "its Compose lowering reads the stability of " +
            "`${irClass.fqNameWhenAvailable}`, which a Kosabi stub or stand-in provides"
      }
      if (irClass.fileOrNull?.let { it in scratchFiles } != true) return null
      for (member in irClass.declarations) {
        val type =
            when (member) {
              is IrProperty -> member.backingField?.type
              is IrField -> member.type
              else -> null
            } ?: continue
        checkType(type, ::checkClass)?.let {
          return it
        }
      }
      for (superType in irClass.superTypes) {
        val superClass = (superType as? IrSimpleType)?.classifier?.owner as? IrClass ?: continue
        if (superClass.isInterface) continue
        checkClass(superClass)?.let {
          return it
        }
      }
      return null
    }
    var problem: String? = null
    val check = { type: IrType -> if (problem == null) problem = checkType(type, ::checkClass) }
    function.parameters.forEach { check(it.type) }
    check(function.returnType)
    function.body?.acceptChildren(
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            if (problem != null) return
            when (element) {
              is IrExpression -> check(element.type)
              is IrValueDeclaration -> check(element.type)
              is IrFunction -> check(element.returnType)
              else -> {}
            }
            if (element is IrClassReference) check(element.classType)
            if (element is IrTypeOperatorCall) check(element.typeOperand)
            if (element is IrMemberAccessExpression<*>)
                element.typeArguments.forEach { it?.let(check) }
            element.acceptChildren(this, null)
          }
        },
        null,
    )
    return problem
  }

  private fun checkType(type: IrType, checkClass: (IrClass) -> String?): String? {
    val simple = type as? IrSimpleType ?: return null
    for (argument in simple.arguments) {
      (argument as? IrTypeProjection)
          ?.type
          ?.let { checkType(it, checkClass) }
          ?.let {
            return it
          }
    }
    return (simple.classifier.owner as? IrClass)?.let(checkClass)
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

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

import java.io.File
import java.lang.reflect.Field
import org.jetbrains.kotlin.backend.common.extensions.IrGenerationExtension
import org.jetbrains.kotlin.backend.common.extensions.IrPluginContext
import org.jetbrains.kotlin.backend.common.lower.createIrBuilder
import org.jetbrains.kotlin.backend.common.output.OutputFile
import org.jetbrains.kotlin.backend.jvm.classNameOverride
import org.jetbrains.kotlin.descriptors.ClassKind
import org.jetbrains.kotlin.descriptors.Modality
import org.jetbrains.kotlin.descriptors.SourceElement
import org.jetbrains.kotlin.descriptors.Visibilities
import org.jetbrains.kotlin.fileClasses.JvmFileClassInfo
import org.jetbrains.kotlin.fileClasses.JvmFileClassUtil
import org.jetbrains.kotlin.fileClasses.JvmMultifileClassPartInfo
import org.jetbrains.kotlin.fileClasses.JvmSimpleFileClassInfo
import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.declarations.DirectDeclarationsAccess
import org.jetbrains.kotlin.fir.declarations.FirCallableDeclaration
import org.jetbrains.kotlin.fir.declarations.FirDeclaration
import org.jetbrains.kotlin.fir.declarations.FirDeclarationOrigin
import org.jetbrains.kotlin.fir.declarations.FirFile
import org.jetbrains.kotlin.fir.declarations.FirNamedFunction
import org.jetbrains.kotlin.fir.declarations.FirProperty
import org.jetbrains.kotlin.fir.declarations.FirPropertyAccessor
import org.jetbrains.kotlin.fir.declarations.FirRegularClass
import org.jetbrains.kotlin.fir.declarations.FirTypeAlias
import org.jetbrains.kotlin.fir.declarations.utils.isCompanion
import org.jetbrains.kotlin.fir.declarations.utils.isData
import org.jetbrains.kotlin.fir.declarations.utils.isInline
import org.jetbrains.kotlin.fir.declarations.utils.visibility
import org.jetbrains.kotlin.fir.expressions.FirAnnotation
import org.jetbrains.kotlin.fir.expressions.FirAnnotationCall
import org.jetbrains.kotlin.fir.expressions.FirLiteralExpression
import org.jetbrains.kotlin.fir.isNewPlaceForBodyGeneration
import org.jetbrains.kotlin.fir.lazy.AbstractFir2IrLazyDeclaration
import org.jetbrains.kotlin.fir.psi
import org.jetbrains.kotlin.fir.resolve.ScopeSession
import org.jetbrains.kotlin.fir.resolve.providers.firProvider
import org.jetbrains.kotlin.fir.scopes.unsubstitutedScope
import org.jetbrains.kotlin.fir.symbols.SymbolInternals
import org.jetbrains.kotlin.fir.types.FirUserTypeRef
import org.jetbrains.kotlin.fir.types.classId
import org.jetbrains.kotlin.fir.types.coneTypeOrNull
import org.jetbrains.kotlin.ir.IrElement
import org.jetbrains.kotlin.ir.declarations.IrClass
import org.jetbrains.kotlin.ir.declarations.IrDeclarationOrigin
import org.jetbrains.kotlin.ir.declarations.IrExternalPackageFragment
import org.jetbrains.kotlin.ir.declarations.IrMemberWithContainerSource
import org.jetbrains.kotlin.ir.declarations.IrModuleFragment
import org.jetbrains.kotlin.ir.declarations.IrMutableAnnotationContainer
import org.jetbrains.kotlin.ir.declarations.IrProperty
import org.jetbrains.kotlin.ir.declarations.IrSimpleFunction
import org.jetbrains.kotlin.ir.expressions.IrMemberAccessExpression
import org.jetbrains.kotlin.ir.util.constructors
import org.jetbrains.kotlin.ir.util.createThisReceiverParameter
import org.jetbrains.kotlin.ir.util.isInterface
import org.jetbrains.kotlin.lexer.KtTokens
import org.jetbrains.kotlin.load.kotlin.PackagePartClassUtils
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name
import org.jetbrains.kotlin.psi.KtClassOrObject
import org.jetbrains.kotlin.psi.KtDeclaration
import org.jetbrains.kotlin.psi.KtFile
import org.jetbrains.kotlin.psi.KtNamedDeclaration
import org.jetbrains.kotlin.psi.KtNamedFunction
import org.jetbrains.kotlin.psi.KtObjectDeclaration
import org.jetbrains.kotlin.psi.KtProperty
import org.jetbrains.kotlin.resolve.jvm.JvmClassName
import org.jetbrains.kotlin.util.OperatorNameConventions

/**
 * The Kotlin sources of dependencies that stand in for their ABIs (`standInSources`).
 *
 * They are compiled with the module's own sources, so the module's declarations and kept inline
 * bodies resolve against the real declarations, and a kept body inlines a kept stand-in inline body
 * as the full compile inlines it from the dependency's jar. Like Kosabi stubs, they contribute
 * nothing to the output: their class files and package parts are dropped. Unlike stubs, their
 * inline bodies are kept when they can be; one that cannot is not an error, and their declarations
 * are not validated.
 *
 * Only the stand-in files that declare a kept inline body are converted to IR ([forIr]): the
 * backend inlines a same-module callee from its lowered IR. The module's references to the
 * declarations of the other stand-in files become lazy IR declarations, as references to a
 * dependency's jar do, so their classes are neither built nor generated, and nothing in them that
 * the module does not reach can fail it.
 */
internal class StandInSources(
    initialFiles: List<KtFile>,
    /** The module's own sources: a callable name they also declare is not the stand-ins' alone. */
    private val ownFiles: List<KtFile> = emptyList(),
) {
  private val _files: MutableList<KtFile> = initialFiles.toMutableList()

  /** Eager stand-in Kotlin PSI files (for `standInSources` mode). */
  val files: List<KtFile>
    get() = _files

  /** Lazily loaded LightTree stand-in FIR files (no PSI tree allocated). */
  private val _lazyFirFiles: MutableList<FirFile> = ArrayList()

  private val _paths: MutableSet<String> =
      initialFiles.mapTo(HashSet()) { it.viewProvider.virtualFile.path }

  /**
   * The paths of all eager and lazy stand-ins, as `VirtualFile.path` and `IrFileEntry.name` spell
   * them.
   */
  val paths: Set<String>
    get() = _paths

  private val ownDeclarationNames: Set<String> by lazy { namesDeclaredIn(ownFiles) }

  private var cachedDeclarationNames: MutableSet<String>? = null

  /**
   * The dot-separated names of the classes and top-level callables that stand-ins declare and the
   * module's own sources do not: a repair-log owner names a callable without its signature, so an
   * own overload of a stand-in function (`app.format(String)` beside the stand-in
   * `app.format(Int)`) has the same owner, and its repairs must stay checked.
   */
  private val declarationNames: Set<String>
    get() =
        cachedDeclarationNames
            ?: ((namesDeclaredIn(_files) + namesDeclaredInFir(_lazyFirFiles)) - ownDeclarationNames)
                .toMutableSet()
                .also { cachedDeclarationNames = it }

  /** Registers a LightTree skeleton file lazily loaded by [LazySkeletonSymbolProvider]. */
  fun addLoaded(
      firFile: FirFile,
      rawPath: String,
      defaultJvmDefault: Boolean,
      jvmDefaultRules: List<Pair<String, Boolean>>,
  ) {
    val path = firFile.sourceFile?.path ?: rawPath
    if (!_paths.add(path)) return
    _lazyFirFiles += firFile
    cachedDeclarationNames?.let { names ->
      for (n in namesDeclaredInFir(listOf(firFile))) {
        if (n !in ownDeclarationNames) names += n
      }
    }
    val enabled =
        jvmDefaultRules.firstOrNull { isUnder(rawPath, it.first) }?.second ?: defaultJvmDefault
    recordJvmDefaultModeForFile(firFile, enabled)
  }

  @OptIn(DirectDeclarationsAccess::class)
  private fun namesDeclaredInFir(firFiles: List<FirFile>): Set<String> {
    if (firFiles.isEmpty()) return emptySet()
    val names = HashSet<String>()
    fun collect(declarations: List<FirDeclaration>, pkgPrefix: String) {
      for (decl in declarations) {
        when (decl) {
          is FirRegularClass -> {
            names += decl.symbol.classId.asSingleFqName().asString()
            collect(decl.declarations, pkgPrefix)
          }
          is FirTypeAlias -> names += decl.symbol.classId.asSingleFqName().asString()
          is FirNamedFunction -> names += pkgPrefix + decl.name.asString()
          is FirProperty -> names += pkgPrefix + decl.name.asString()
          else -> {}
        }
      }
    }
    for (file in firFiles) {
      val pkg = file.packageDirective.packageFqName.asString()
      val prefix = if (pkg.isEmpty()) "" else "$pkg."
      collect(file.declarations, prefix)
    }
    return names
  }

  @OptIn(DirectDeclarationsAccess::class)
  private fun recordJvmDefaultModeForFile(firFile: FirFile, enabled: Boolean) {
    forEachClass(firFile.declarations) { firClass ->
      if (firClass.classKind == ClassKind.INTERFACE) {
        firClass.isNewPlaceForBodyGeneration = enabled
      }
    }
  }

  private fun namesDeclaredIn(sources: List<KtFile>): Set<String> {
    val names = HashSet<String>()
    fun collect(declarations: List<KtDeclaration>) {
      for (declaration in declarations) {
        when (declaration) {
          is KtClassOrObject -> {
            declaration.getClassId()?.let { names += it.asSingleFqName().asString() }
            collect(declaration.declarations)
          }
          is KtNamedDeclaration -> declaration.fqName?.let { names += it.asString() }
          else -> {}
        }
      }
    }
    sources.forEach { collect(it.declarations) }
    return names
  }

  fun isEmpty(): Boolean = _files.isEmpty() && _lazyFirFiles.isEmpty()

  /**
   * Binary names (`pkg.Outer$Inner` and file facades such as `pkg.FooKt` or `@file:JvmName` /
   * multifile facades) declared by stand-ins. Lazy stand-in files that [forIr] leaves out of IR are
   * not present in `standInOutputs`, yet the dependency's jar provides their classes and facades at
   * runtime.
   */
  @OptIn(DirectDeclarationsAccess::class)
  fun providedClassNames(): Set<String> {
    if (isEmpty()) return emptySet()
    val names = HashSet<String>()
    fun collectClasses(declarations: List<KtDeclaration>, prefix: String, sep: Char) {
      for (declaration in declarations) {
        if (declaration is KtClassOrObject) {
          val simpleName =
              declaration.name
                  ?: if (declaration is KtObjectDeclaration && declaration.isCompanion()) {
                    "Companion"
                  } else {
                    continue
                  }
          val binary = if (prefix.isEmpty()) simpleName else "$prefix$sep$simpleName"
          names += binary
          collectClasses(declaration.declarations, binary, '$')
        }
      }
    }
    for (file in _files) {
      val pkg = file.packageFqName.asString()
      collectClasses(file.declarations, pkg, '.')
      val hasNonPrivateTopLevelCallable =
          file.declarations.any { decl ->
            (decl is KtNamedFunction || decl is KtProperty) &&
                !decl.hasModifier(KtTokens.PRIVATE_KEYWORD)
          }
      if (hasNonPrivateTopLevelCallable) {
        val info = JvmFileClassUtil.getFileClassInfoNoResolve(file)
        names += info.fileClassFqName.asString()
        if (info.withJvmMultifileClass) {
          names += info.facadeClassFqName.asString()
        }
      }
    }
    fun collectFirClasses(declarations: List<FirDeclaration>, prefix: String, sep: Char) {
      for (decl in declarations) {
        if (decl is FirRegularClass) {
          val simpleName =
              if (decl.isCompanion && decl.name.isSpecial) "Companion" else decl.name.asString()
          val binary = if (prefix.isEmpty()) simpleName else "$prefix$sep$simpleName"
          names += binary
          collectFirClasses(decl.declarations, binary, '$')
        }
      }
    }
    for (firFile in _lazyFirFiles) {
      val pkg = firFile.packageDirective.packageFqName.asString()
      collectFirClasses(firFile.declarations, pkg, '.')
      val hasNonPrivateTopLevelCallable =
          firFile.declarations.any { decl ->
            (decl is FirNamedFunction || decl is FirProperty) &&
                (decl as FirCallableDeclaration).visibility != Visibilities.Private
          }
      if (hasNonPrivateTopLevelCallable) {
        val info = fileClassInfoOf(firFile)
        names += info.fileClassFqName.asString()
        if (info.withJvmMultifileClass) {
          names += info.facadeClassFqName.asString()
        }
      }
    }
    return names
  }

  /** Whether every source of [output] is a stand-in source. */
  fun produced(output: OutputFile): Boolean =
      !isEmpty() && output.sourceFiles.isNotEmpty() && output.sourceFiles.all { it.path in paths }

  /**
   * Whether a repair-log owner (a class id, a callable id or a member of either, with `/` or `.`
   * package separators) names a declaration of the stand-in sources.
   */
  private fun owns(owner: String): Boolean {
    var name = owner.replace('/', '.')
    while (true) {
      if (name in declarationNames) return true
      val dot = name.lastIndexOf('.')
      if (dot < 0) return false
      name = name.substring(0, dot)
    }
  }

  /**
   * Drops what [log] recorded for the declarations of the stand-in sources: they are not checked.
   */
  fun dropRepairsOf(log: AbiGenRepairLog) {
    if (isEmpty()) return
    log.clearedPropertyInitializers.removeAll { owns(it.owner) }
    log.replacedFieldInitializers.removeAll { owns(it.owner) }
    log.strippedSupertypes.removeAll { owns(it.owner) }
    log.failedRepairs.removeAll { owns(it.owner) }
    log.unknownReturnValueStatuses.removeAll { owns(it.owner) }
    log.errorTypedApiMembers.removeAll { owns(it.owner) }
    log.uncomputedAppliers.removeAll { owns(it.declaration) }
  }

  /**
   * The stand-in files whose classes a javac step of the module may read (`standInClassesDir`): a
   * file that declares a top-level class or a facade class whose simple name a Java source of
   * [javaRoots] (files or directories: the module's own Java sources and the Java stand-ins that
   * javac reads from its source path) spells, and the files declaring the stand-in supertypes of
   * those classes and of the module's own classes, transitively. A name-based over-approximation; a
   * Java reference that it misses fails that javac step, not this compilation.
   */
  @OptIn(DirectDeclarationsAccess::class)
  fun javaReferencedPaths(
      analysisResults: FrontendOutputCompat,
      javaRoots: Collection<String>,
  ): Set<String> {
    if (isEmpty()) return emptySet()
    val words = HashSet<String>()
    val identifier = Regex("[A-Za-z_$][A-Za-z0-9_$]*")
    for (root in javaRoots) {
      File(root)
          .walk()
          .filter { it.isFile && it.name.endsWith(".java") }
          .forEach { file ->
            identifier.findAll(file.readText()).forEach { words += it.value }
          }
    }
    val result = HashSet<String>()
    val pending = ArrayDeque<FirFile>()
    for (output in analysisResults.outputs) {
      for (firFile in output.fir.toList()) {
        val path = firFile.sourceFile?.path ?: continue
        if (path !in paths) {
          pending += firFile
          continue
        }
        val ktFile = firFile.psi as? KtFile
        val facade =
            ktFile?.let { JvmFileClassUtil.getFileClassInfoNoResolve(it) }
                ?: fileClassInfoOf(firFile)
        val names =
            firFile.declarations.filterIsInstance<FirRegularClass>().map { it.name.asString() } +
                listOfNotNull(
                    facade.fileClassFqName.shortName().asString(),
                    facade.facadeClassFqName.shortName().asString(),
                )
        if (names.any { it in words } && result.add(path)) pending += firFile
      }
      while (pending.isNotEmpty()) {
        val firFile = pending.removeFirst()
        forEachClass(firFile.declarations) { firClass ->
          for (superTypeRef in firClass.superTypeRefs) {
            val classId = superTypeRef.coneTypeOrNull?.classId ?: continue
            val superFile =
                output.session.firProvider.getFirClassifierContainerFileIfAny(classId) ?: continue
            val superPath = superFile.sourceFile?.path ?: continue
            if (superPath in paths && result.add(superPath)) pending += superFile
          }
        }
      }
    }
    return result
  }

  /**
   * Records on the interfaces of the stand-in files whether their non-abstract members are compiled
   * to JVM default methods: [jvmDefaultEnabled], the `-jvm-default` mode of the stand-ins' own
   * modules (`standInJvmDefault`; by default the module's own mode). The JVM backend reads this for
   * a lazy IR interface (`IrLazyClassBase.isNewPlaceForBodyGeneration`) to decide whether a class
   * that inherits a member body delegates to `DefaultImpls`. A dependency's class file carries it
   * in its metadata; for a stand-in's source FIR it is unset, which the backend reads as "not JVM
   * default", so every implementing class got delegations (and bridges) that the class compiled
   * against the dependency's jar does not have. A stand-in under a prefix of [byPathPrefix]
   * (`standInJvmDefaultPaths`, the longest prefix first) follows that prefix's mode instead: the
   * stand-ins can come from modules compiled in different modes.
   */
  @OptIn(DirectDeclarationsAccess::class)
  fun recordJvmDefaultMode(
      firFiles: List<FirFile>,
      jvmDefaultEnabled: Boolean,
      byPathPrefix: List<Pair<String, Boolean>> = emptyList(),
  ) {
    val longestFirst = byPathPrefix.sortedByDescending { it.first.length }
    for (firFile in firFiles) {
      val path = firFile.sourceFile?.path
      if (path !in paths) continue
      val enabled =
          longestFirst.firstOrNull { isUnder(path!!, it.first) }?.second ?: jvmDefaultEnabled
      forEachClass(firFile.declarations) { firClass ->
        if (firClass.classKind == ClassKind.INTERFACE) {
          firClass.isNewPlaceForBodyGeneration = enabled
        }
      }
    }
  }

  /**
   * Marks the member bodies of the stand-in interfaces that fir2ir converts from source (the files
   * that [forIr] keeps) as JVM default methods. For an interface compiled from source the JVM
   * backend reads the module's own `-jvm-default` mode (`isCompiledToJvmDefault`), not
   * [recordJvmDefaultMode]; the legacy `@kotlin.jvm.JvmDefault` it checks first marks one member.
   * For stand-ins compiled with JVM default methods in a module compiled without them
   * (`standInJvmDefault`).
   */
  fun createJvmDefaultExtension(): IrGenerationExtension =
      object : IrGenerationExtension {
        override fun generate(moduleFragment: IrModuleFragment, pluginContext: IrPluginContext) {
          // Resolved at the first member to mark: without it the stand-ins' `DefaultImpls`
          // forwarders come back, so it fails loud rather than marking nothing.
          val constructor by lazy {
            pluginContext.referenceClass(JVM_DEFAULT_CLASS_ID)?.constructors?.firstOrNull()
                ?: error(
                    "standInJvmDefault: `kotlin.jvm.JvmDefault` does not resolve on this " +
                        "compilation's classpath, so the stand-in interfaces cannot be marked as " +
                        "compiled to JVM default methods.",
                )
          }
          fun visit(irClass: IrClass) {
            irClass.declarations.filterIsInstance<IrClass>().forEach(::visit)
            if (!irClass.isInterface) return
            for (member in irClass.declarations) {
              val hasBody =
                  when (member) {
                    is IrSimpleFunction ->
                        !member.isFakeOverride && member.modality != Modality.ABSTRACT
                    is IrProperty ->
                        !member.isFakeOverride &&
                            listOfNotNull(member.getter, member.setter).any {
                              it.modality != Modality.ABSTRACT
                            }
                    else -> false
                  }
              if (!hasBody) continue
              (member as IrMutableAnnotationContainer).annotations +=
                  pluginContext.irBuiltIns.createIrBuilder(irClass.symbol).run {
                    irAnnotationCompat(constructor, emptyList())
                  }
            }
          }
          moduleFragment.files
              .filter { it.fileEntry.name in paths }
              .forEach { file -> file.declarations.filterIsInstance<IrClass>().forEach(::visit) }
        }
      }

  /** Whether [path] is [prefix] or lies under it: `/src/a` does not cover `/src/a.jvm/B.kt`. */
  private fun isUnder(path: String, prefix: String): Boolean {
    val dir = prefix.trimEnd('/')
    return path == dir || path.startsWith("$dir/")
  }

  @OptIn(DirectDeclarationsAccess::class)
  private fun forEachClass(declarations: List<FirDeclaration>, action: (FirRegularClass) -> Unit) {
    for (declaration in declarations) {
      if (declaration is FirRegularClass) {
        action(declaration)
        forEachClass(declaration.declarations, action)
      }
    }
  }

  /**
   * [analysisResults] without the stand-in files that declare no kept inline body
   * ([keptStandInPaths]) and that are not in [alsoKeptPaths]. The generated `equals`, `hashCode`
   * and `toString` of the data and value classes in the files left out get the origin of a
   * dependency's members ([detachGeneratedAnyMembers]).
   */
  fun forIr(
      analysisResults: FrontendOutputCompat,
      keptStandInPaths: Set<String>,
      alsoKeptPaths: Set<String> = emptySet(),
  ): FrontendOutputCompat {
    if (isEmpty()) return analysisResults
    return frontendOutputCompat(
        analysisResults.outputs.map { output ->
          val (kept, lazy) =
              output.fir.toList().partition { file ->
                val path = file.sourceFile?.path
                path !in paths || path in keptStandInPaths || path in alsoKeptPaths
              }
          lazy.forEach { detachGeneratedAnyMembers(it, output.session, output.scopeSession) }
          moduleFrontendOutputCompat(output.session, output.scopeSession, kept)
        },
    )
  }

  /**
   * Gives the `equals`, `hashCode` and `toString` that the frontend synthesizes for the data and
   * value classes of [firFile] (in their use-site member scopes) the origin of a dependency's
   * members, as a dependency's class file declares them. fir2ir generates the IR of these members
   * only for a class that it converts from source; for a lazy class (a stand-in file left out of
   * IR) it creates them as lazy functions, and its declaration storage rejects a lazy function with
   * a synthesized-member origin unless it is a `componentN` or `copy` ("Only componentN functions
   * should be cached this way"). So a call to the `equals` of a stand-in data class, or anything
   * that listed the members of its lazy class, failed the module.
   */
  @OptIn(DirectDeclarationsAccess::class)
  private fun detachGeneratedAnyMembers(
      firFile: FirFile,
      session: FirSession,
      scopeSession: ScopeSession,
  ) {
    forEachClass(firFile.declarations) { firClass ->
      if (!firClass.isData && !firClass.status.isValue && !firClass.isInline) return@forEachClass
      val scope =
          firClass.unsubstitutedScope(
              session,
              scopeSession,
              withForcedTypeCalculator = false,
              memberRequiredPhase = null,
          )
      for (name in GENERATED_ANY_MEMBERS) {
        scope.processFunctionsByName(name) { symbol ->
          @OptIn(SymbolInternals::class) val function = symbol.fir
          if (
              function.origin.generatedAnyMethod &&
                  symbol.callableId.classId == firClass.symbol.classId
          ) {
            originField(function.javaClass).set(function, FirDeclarationOrigin.Library)
          }
        }
      }
    }
  }

  private fun originField(implClass: Class<*>): Field =
      generateSequence(implClass) { it.superclass }
          .firstNotNullOf { klass -> klass.declaredFields.firstOrNull { it.name == "origin" } }
          .apply { isAccessible = true }

  /**
   * Gives the lazy top-level functions and properties of the stand-in files that [forIr] left out
   * the file facade class that the JVM backend calls them on. The backend finds the facade of a
   * dependency's declaration in the class file that it was read from
   * (`ExternalPackageParentPatcherLowering`); a stand-in declaration has none, so the facade is
   * named from the stand-in's source file.
   */
  fun createLazyFacadeExtension(): IrGenerationExtension =
      object : IrGenerationExtension {
        override fun generate(moduleFragment: IrModuleFragment, pluginContext: IrPluginContext) {
          val facades = HashMap<String, IrClass>()
          moduleFragment.acceptChildren(
              object : IrElementVisitorVoidCompat() {
                override fun visitElement(element: IrElement) {
                  element.acceptChildren(this, null)
                  if (element is IrMemberAccessExpression<*>) patch(element, facades)
                }
              },
              null,
          )
        }
      }

  @OptIn(SymbolInternals::class)
  private fun patch(expression: IrMemberAccessExpression<*>, facades: MutableMap<String, IrClass>) {
    val callee = expression.symbol.owner as? IrMemberWithContainerSource ?: return
    val parent = callee.parent as? IrExternalPackageFragment ?: return
    if (callee.containerSource != null) return
    val fir =
        ((callee as? AbstractFir2IrLazyDeclaration<*>)?.fir as? FirCallableDeclaration)?.let {
          (it as? FirPropertyAccessor)?.propertySymbol?.fir ?: it
        } ?: return
    val file = fir.moduleData.session.firProvider.getFirCallableContainerFile(fir.symbol) ?: return
    if (file.sourceFile?.path !in paths) return
    val ktFile = file.psi as? KtFile
    val info =
        ktFile?.let { JvmFileClassUtil.getFileClassInfoNoResolve(it) } ?: fileClassInfoOf(file)
    val facadeName =
        JvmClassName.byFqNameWithoutInnerClasses(
            if (info.withJvmMultifileClass) info.facadeClassFqName else info.fileClassFqName,
        )
    val facade =
        facades.getOrPut(facadeName.internalName) {
          createJvmFileFacadeClassCompat(
              if (info.withJvmMultifileClass) IrDeclarationOrigin.JVM_MULTIFILE_CLASS
              else IrDeclarationOrigin.FILE_CLASS,
              facadeName.fqNameForTopLevelClassMaybeWithDollars.shortName(),
              SourceElement.NO_SOURCE,
          )
              .also {
                it.createThisReceiverParameter()
                it.classNameOverride = facadeName
                it.parent = parent
              }
        }
    callee.parent = facade
    val property =
        when (callee) {
          is IrProperty -> callee
          is IrSimpleFunction -> callee.correspondingPropertySymbol?.owner
          else -> null
        }
    if (property != null) {
      property.parent = facade
      property.getter?.parent = facade
      property.setter?.parent = facade
      property.backingField?.parent = facade
    }
  }

  companion object {
    private val GENERATED_ANY_MEMBERS = setOf(
        OperatorNameConventions.EQUALS,
        OperatorNameConventions.HASH_CODE,
        OperatorNameConventions.TO_STRING,
    )

    private val JVM_DEFAULT_CLASS_ID = ClassId(FqName("kotlin.jvm"), Name.identifier("JvmDefault"))

    /** Computes JVM file-class / multifile facade info directly from [FirFile] (no PSI needed). */
    internal fun fileClassInfoOf(firFile: FirFile): JvmFileClassInfo {
      var jvmName: String? = null
      var jvmPackageName: String? = null
      var multifile = false
      for (ann in firFile.annotations) {
        val simpleName = annotationSimpleName(ann) ?: continue
        when (simpleName) {
          "JvmName" -> jvmName = firstStringArg(ann)
          "JvmPackageName" -> jvmPackageName = firstStringArg(ann)
          "JvmMultifileClass" -> multifile = true
        }
      }
      val pkg = jvmPackageName?.let(::FqName) ?: firFile.packageDirective.packageFqName
      val defaultPart = PackagePartClassUtils.getFilePartShortName(firFile.name)
      return if (jvmName != null && Name.isValidIdentifier(jvmName)) {
        val facadeFq = pkg.child(Name.identifier(jvmName))
        if (multifile) {
          val partFq =
              pkg.child(Name.identifier(JvmFileClassUtil.manglePartName(jvmName, defaultPart)))
          JvmMultifileClassPartInfo(partFq, facadeFq)
        } else {
          JvmSimpleFileClassInfo(facadeFq, withJvmName = true)
        }
      } else {
        JvmSimpleFileClassInfo(pkg.child(Name.identifier(defaultPart)), withJvmName = false)
      }
    }

    private fun annotationSimpleName(ann: FirAnnotation): String? =
        ann.annotationTypeRef.coneTypeOrNull?.classId?.shortClassName?.asString()
            ?: (ann.annotationTypeRef as? FirUserTypeRef)?.qualifier?.lastOrNull()?.name?.asString()

    private fun firstStringArg(ann: FirAnnotation): String? {
      val args =
          (ann as? FirAnnotationCall)?.argumentList?.arguments
              ?: ann.argumentMapping.mapping.values.toList()
      return (args.firstOrNull() as? FirLiteralExpression)?.value as? String
    }

    /** Reads a `standInSources` list: one absolute path per line; blank lines are ignored. */
    fun readPaths(listFile: String): List<String> =
        File(listFile).readLines().map { it.trim() }.filter { it.isNotEmpty() }
  }
}

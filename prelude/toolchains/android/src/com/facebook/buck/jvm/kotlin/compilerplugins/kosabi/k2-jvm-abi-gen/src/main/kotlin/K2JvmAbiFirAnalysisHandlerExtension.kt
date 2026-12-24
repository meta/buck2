/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

@file:Suppress("OPT_IN_USAGE_ERROR")
@file:OptIn(
    com.facebook.DeprecatedForRemovalCompilerApiCompat::class,
    com.facebook.DirectDeclarationsAccessCompat::class,
)

package com.facebook

import com.facebook.buck.jvm.kotlin.compilerplugins.common.isStub
import com.facebook.buck.jvm.kotlin.compilerplugins.common.pluginTriggerAnnotations
import com.facebook.kotlin.compilerplugins.kosabi.common.stub.compat.KosabiFirAnalysisHandlerExtension
import java.io.ByteArrayOutputStream
import java.io.DataOutputStream
import java.io.File
import org.jetbrains.kotlin.backend.common.output.OutputFile
import org.jetbrains.kotlin.cli.common.config.KotlinSourceRoot
import org.jetbrains.kotlin.cli.common.config.kotlinSourceRoots
import org.jetbrains.kotlin.cli.common.messages.CompilerMessageLocation
import org.jetbrains.kotlin.cli.common.messages.CompilerMessageSeverity
import org.jetbrains.kotlin.cli.common.messages.MessageCollector
import org.jetbrains.kotlin.cli.jvm.compiler.EnvironmentConfigFiles
import org.jetbrains.kotlin.cli.jvm.compiler.KotlinCoreEnvironment
import org.jetbrains.kotlin.cli.jvm.compiler.VfsBasedProjectEnvironment
import org.jetbrains.kotlin.cli.jvm.config.addJavaSourceRoot
import org.jetbrains.kotlin.cli.jvm.config.addJvmClasspathRoot
import org.jetbrains.kotlin.cli.jvm.config.javaSourceRoots
import org.jetbrains.kotlin.cli.jvm.config.jvmClasspathRoots
import org.jetbrains.kotlin.codegen.PackagePartRegistry
import org.jetbrains.kotlin.com.intellij.openapi.diagnostic.Logger
import org.jetbrains.kotlin.com.intellij.openapi.project.Project
import org.jetbrains.kotlin.com.intellij.openapi.util.Disposer
import org.jetbrains.kotlin.com.intellij.openapi.vfs.StandardFileSystems
import org.jetbrains.kotlin.com.intellij.openapi.vfs.VirtualFile
import org.jetbrains.kotlin.com.intellij.openapi.vfs.VirtualFileManager
import org.jetbrains.kotlin.com.intellij.psi.PsiManager
import org.jetbrains.kotlin.config.CommonConfigurationKeys
import org.jetbrains.kotlin.config.CompilerConfiguration
import org.jetbrains.kotlin.config.JVMConfigurationKeys
import org.jetbrains.kotlin.config.jvmDefaultMode
import org.jetbrains.kotlin.config.languageVersionSettings
import org.jetbrains.kotlin.config.messageCollector
import org.jetbrains.kotlin.descriptors.ClassKind
import org.jetbrains.kotlin.descriptors.EffectiveVisibility
import org.jetbrains.kotlin.descriptors.Modality
import org.jetbrains.kotlin.descriptors.Visibilities
import org.jetbrains.kotlin.fir.FirElement
import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.declarations.FirConstructor
import org.jetbrains.kotlin.fir.declarations.FirEnumEntry
import org.jetbrains.kotlin.fir.declarations.FirFile
import org.jetbrains.kotlin.fir.declarations.FirRegularClass
import org.jetbrains.kotlin.fir.declarations.FirTypeAlias
import org.jetbrains.kotlin.fir.declarations.impl.FirResolvedDeclarationStatusImpl
import org.jetbrains.kotlin.fir.declarations.utils.isConst
import org.jetbrains.kotlin.fir.declarations.utils.isFromLibrary
import org.jetbrains.kotlin.fir.expressions.FirAnonymousObjectExpression
import org.jetbrains.kotlin.fir.expressions.builder.buildLiteralExpression
import org.jetbrains.kotlin.fir.extensions.ExperimentalTopLevelDeclarationsGenerationApi
import org.jetbrains.kotlin.fir.extensions.FirDeclarationGenerationExtension
import org.jetbrains.kotlin.fir.extensions.FirExtensionRegistrar
import org.jetbrains.kotlin.fir.extensions.FirExtensionSessionComponent
import org.jetbrains.kotlin.fir.extensions.MemberGenerationContext
import org.jetbrains.kotlin.fir.pipeline.buildFirFromKtFiles
import org.jetbrains.kotlin.fir.pipeline.runResolution
import org.jetbrains.kotlin.fir.plugin.createMemberFunction
import org.jetbrains.kotlin.fir.plugin.createMemberProperty
import org.jetbrains.kotlin.fir.plugin.createTopLevelClass
import org.jetbrains.kotlin.fir.resolve.ScopeSession
import org.jetbrains.kotlin.fir.resolve.providers.dependenciesSymbolProvider
import org.jetbrains.kotlin.fir.resolve.providers.symbolProvider
import org.jetbrains.kotlin.fir.symbols.SymbolInternals
import org.jetbrains.kotlin.fir.symbols.impl.FirCallableSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirClassLikeSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirClassSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirEnumEntrySymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirNamedFunctionSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirPropertySymbol
import org.jetbrains.kotlin.fir.types.ConeClassLikeType
import org.jetbrains.kotlin.fir.types.ConeKotlinType
import org.jetbrains.kotlin.fir.types.ConeKotlinTypeProjection
import org.jetbrains.kotlin.fir.types.FirResolvedTypeRef
import org.jetbrains.kotlin.fir.types.coneType
import org.jetbrains.kotlin.fir.visitors.FirDefaultVisitorVoid
import org.jetbrains.kotlin.idea.KotlinFileType
import org.jetbrains.kotlin.ir.declarations.IrModuleFragment
import org.jetbrains.kotlin.metadata.jvm.JvmModuleProtoBuf
import org.jetbrains.kotlin.metadata.jvm.deserialization.PackageParts
import org.jetbrains.kotlin.modules.Module
import org.jetbrains.kotlin.modules.TargetId
import org.jetbrains.kotlin.name.CallableId
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name
import org.jetbrains.kotlin.psi.KtAnnotationEntry
import org.jetbrains.kotlin.psi.KtClass
import org.jetbrains.kotlin.psi.KtClassLiteralExpression
import org.jetbrains.kotlin.psi.KtFile
import org.jetbrains.kotlin.psi.KtTreeVisitorVoid
import org.jetbrains.kotlin.types.ConstantValueKind

@SuppressWarnings("PackageLocationMismatch")
class K2JvmAbiFirAnalysisHandlerExtension(
    private val outputPath: String,
    preserveDeclarationOrder: Boolean = true,
) : KosabiFirAnalysisHandlerExtension() {

  private val pipeline =
      AbiGenPipeline(bytecodeSanitizer = BytecodeSanitizerStage(preserveDeclarationOrder))

  /**
   * The classes whose supertypes on missing transitive dependencies were stripped from FIR before
   * IR conversion, each with the supertypes it lost.
   */
  private var strippedSupertypes: Map<ClassId, Set<ClassId>> = emptyMap()

  private var standIns = StandInSources(emptyList())

  /** The `inexactTypesFile` lines of the sessions resolved so far in this analysis. */
  private val inexactTypes = mutableListOf<InexactType>()

  /** Whether a `KOSABI_INEXACT_TYPES_FAILED` error was reported in this analysis. */
  private var inexactTypesFailed = false

  /** The stand-in files whose implicit types and bodies are not resolved yet (`lazyStandIns`). */
  private var deferredStandIns: DeferredResolution? = null

  /**
   * The package parts that the `.kotlin_module` lists, by Kotlin package: see [ownPackageParts].
   */
  private var ownPackageParts: Map<String, PackageParts> = emptyMap()

  /**
   * The Java sources that a javac step of the module reads with the classes in `standInClassesDir`:
   * the module's own Java source roots and the Java stand-ins. Empty without `standInClassesDir`.
   */
  private var javacReadJavaRoots: Collection<String> = emptyList()

  /** [StandInSources.javaReferencedPaths] for [javacReadJavaRoots], computed once. */
  private var javaReferencedStandInPaths: Set<String>? = null

  /**
   * Dot-separated binary names of sibling Java classes provided by [LazyJavaStandInSymbolProvider].
   */
  private var lazyJavaProvidedClassNames: Set<String> = emptySet()

  // Annotations a code-rewriting plugin is configured to read in THIS compilation:
  // allopen's explicit `annotation=` values plus its preset expansions (spring, quarkus,
  // micronaut, jpa). InlineBodyKeepability subtracts these from its allowlist, so a
  // configured trigger is rejected even if its package is allowlisted. NoArg and
  // sam-with-receiver have no jars in third-party and no WA wiring: not read (follow-up
  // if ever adopted).
  //
  // Read reflectively: allopen's key holder is version-skewed (2.3 exposes
  // ANNOTATION/PRESET, 2.4+ exposes ALLOPEN_ANNOTATION/ALLOPEN_PRESET) while the BUCK
  // target floats with the toolchain, so a static reference breaks on every bump.
  // A missing jar (compilers without allopen on the plugin classpath) means its options
  // cannot exist, and yields no triggers.

  override fun isApplicable(configuration: CompilerConfiguration): Boolean {
    return true
  }

  private fun javaReferencedStandIns(analysisResults: FrontendOutputCompat): Set<String> =
      javaReferencedStandInPaths
          ?: standIns.javaReferencedPaths(analysisResults, javacReadJavaRoots).also {
            javaReferencedStandInPaths = it
          }

  /**
   * Whether an override whose return-value status depends on an unreadable member keeps the status
   * this compile resolved (`unknownReturnValueStatus=resolved`) unless the compile sees that the
   * hidden member's module has the checker. Without the option, `resolved` where the checker runs
   * in every module by default, so every consumer reads the status, and `mustUse` elsewhere.
   */
  private fun unknownReturnValueStatusResolved(configuration: CompilerConfiguration): Boolean =
      when (configuration.get(K2JvmAbiConfigurationKeys.UNKNOWN_RETURN_VALUE_STATUS)) {
        "resolved" -> true
        "mustUse" -> false
        else -> returnValueCheckerStableCompat(configuration.languageVersionSettings)
      }

  override fun doKosabiAnalysis(project: Project?, configuration: CompilerConfiguration): Boolean {
    val standInPaths =
        configuration
            .get(K2JvmAbiConfigurationKeys.STAND_IN_SOURCES)
            ?.let(StandInSources::readPaths) ?: emptyList()
    val rawStandInIndex =
        configuration.get(K2JvmAbiConfigurationKeys.STAND_IN_INDEX)?.let(StandInIndex::read)
    val (standInJavaPaths, standInKotlinPaths) = standInPaths.partition { it.endsWith(".java") }
    javacReadJavaRoots =
        if (configuration.get(K2JvmAbiConfigurationKeys.STAND_IN_CLASSES_DIR) != null) {
          configuration.javaSourceRoots + standInJavaPaths
        } else {
          emptyList()
        }
    javaReferencedStandInPaths = null
    deferredStandIns = null
    configuration.get(K2JvmAbiConfigurationKeys.INEXACT_TYPES_FILE)?.let(::deleteInexactTypesReport)
    val inProcessStubsgen = InProcessStubsgen.of(configuration)
    val updatedConfiguration =
        configuration.copy().apply {
          retainOutputInMemoryCompat()
          put(JVMConfigurationKeys.OUTPUT_DIRECTORY, File(outputPath))
          put(JVMConfigurationKeys.VALIDATE_BYTECODE, true)
          put(JVMConfigurationKeys.SKIP_BODIES, true)
          // The Kotlin compiler resolves Java sources and never emits them.
          for (path in standInJavaPaths) addJavaSourceRoot(File(path))
          // Empty until stubgen writes it, before anything reads the classpath.
          inProcessStubsgen?.let { addJvmClasspathRoot(it.classesDir) }
        }
    // the disposable is responsible to dispose the project after the analysis is done
    val disposable = Disposer.newDisposable("K2KosabiSession.project")
    try {
      val projectEnvironment = createProjectEnvironmentCompat(
          updatedConfiguration,
          disposable,
          EnvironmentConfigFiles.JVM_CONFIG_FILES,
          configuration.messageCollector,
      )
      if (updatedConfiguration.messageCollector.hasErrors()) {
        return false
      }
      val messageCollector =
          updatedConfiguration.getNotNull(CommonConfigurationKeys.MESSAGE_COLLECTOR_KEY)
      val module =
          updatedConfiguration[JVMConfigurationKeys.MODULES]?.single()
              ?: error(
                  "Single module expected: ${updatedConfiguration[JVMConfigurationKeys.MODULES]}",
              )

      val ownSourceFiles = createSourceFilesFromSourceRoots(
          updatedConfiguration,
          projectEnvironment.project,
          configuration.kotlinSourceRoots,
      )
      val standInFiles = createSourceFilesFromSourceRoots(
          updatedConfiguration,
          projectEnvironment.project,
          standInKotlinPaths.map { KotlinSourceRoot(it, false, null) },
      )
      val standInIndex = rawStandInIndex?.filterAgainstOwnSources(ownSourceFiles)
      if (inProcessStubsgen != null) {
        // With a lazy standInIndex, transitive supertypes of siblings are loaded on demand by
        // LazySkeletonSymbolProvider so stubsgen runs on own sources only. With eager stand-in
        // files and no index, stand-in headers can still reference un-selected transitive
        // supertypes, so stubsgen includes the stand-in files as before.
        val stubInputs = if (standInIndex != null) ownSourceFiles else ownSourceFiles + standInFiles
        val stubJavaInputs =
            if (standInIndex != null) {
              configuration.javaSourceRoots
            } else {
              configuration.javaSourceRoots + standInJavaPaths
            }
        val stubSources =
            inProcessStubsgen.generate(
                stubInputs,
                stubJavaInputs,
                configuration.jvmClasspathRoots,
                configuration,
                projectEnvironment.project,
                standInKtFiles = if (standInIndex != null) standInFiles else emptyList(),
                standInJavaRoots = if (standInIndex != null) standInJavaPaths else emptyList(),
                extraExternalTypes = standInIndex?.externalTypes.orEmpty(),
                extraDeclaredCallables = standInIndex?.declaredCallables.orEmpty(),
                extraSourcePackages = standInIndex?.packagesAsSegments.orEmpty(),
            )
        ownSourceFiles +=
            createSourceFilesFromSourceRoots(
                updatedConfiguration,
                projectEnvironment.project,
                stubSources.map { KotlinSourceRoot(it.path, false, null) },
            )
      }
      val standIns = StandInSources(standInFiles, ownFiles = ownSourceFiles)
      this.standIns = standIns
      val initialSourceFiles = ownSourceFiles + standIns.files

      // Run FIR frontend to analyze source files
      inexactTypes.clear()
      inexactTypesFailed = false
      val analysisResults = runFrontendForKosabi(
          projectEnvironment,
          updatedConfiguration,
          initialSourceFiles,
          module,
          standInIndex = standInIndex,
      )
      val sourceFiles = ownSourceFiles + standIns.files
      if (inexactTypesFailed) return false
      configuration.get(K2JvmAbiConfigurationKeys.INEXACT_TYPES_FILE)?.let { report ->
        writeInexactTypes(
            File(report),
            inexactTypes,
            directoryRoots =
                configuration.kotlinSourceRoots
                    .map { it.path }
                    .filter {
                      File(it).isDirectory
                    },
            listedRoots =
                configuration.get(K2JvmAbiConfigurationKeys.INEXACT_TYPES_SOURCE_ROOTS).orEmpty(),
        )
      }
      // The stand-in files that the backend reads whole: those of the supertypes of the module's
      // classes (fake overrides), and, for standInClassesDir, those that the Java sources name.
      deferredStandIns?.let { deferred ->
        deferred.resolve(javaReferencedStandIns(analysisResults))
      }

      // A Kotlin constant reading a same-module Java constant whose value is lost here would ship
      // without its value (const val) or crash codegen (annotation argument), so report it first
      // and stop before the backend on an error.
      val unavailableJavaConstants = findUnavailableJavaConstantReads(
          analysisResults.outputs.map { output ->
            output.session to output.fir.toList().filter { it.sourceFile?.path !in standIns.paths }
          },
      )
      if (
          reportUnavailableJavaConstantReads(
              unavailableJavaConstants,
              AbiRepairPolicy.parse(
                  updatedConfiguration.get(K2JvmAbiConfigurationKeys.ABI_VALIDATION_MODE),
              ),
              messageCollector,
          )
      ) {
        return false
      }

      // Reads the supertypes as resolution saw them, so it runs before missing ones are stripped.
      val unknownReturnValueStatusResolved = unknownReturnValueStatusResolved(configuration)
      pipeline.returnValueStatus.repair(
          analysisResults,
          record =
              unknownReturnValueStatusResolved ||
                  AbiRepairPolicy.parse(
                      configuration.get(K2JvmAbiConfigurationKeys.ABI_VALIDATION_MODE),
                  ) != AbiRepairPolicy.OFF,
          resolved = unknownReturnValueStatusResolved,
          standInPaths = standIns.paths,
      )

      // Decide before any FIR cleanup below rewrites declarations.
      pipeline.inlineBodies.draft = updatedConfiguration.get(K2JvmAbiConfigurationKeys.DRAFT, false)
      pipeline.inlineBodies.unreadableShadowing =
          updatedConfiguration
              .get(K2JvmAbiConfigurationKeys.UNREADABLE_DECLARATIONS)
              ?.let(::UnreadableShadowing)
      if (
          COMPOSABLE_INLINE_BODIES_SUPPORTED &&
              updatedConfiguration.get(K2JvmAbiConfigurationKeys.COMPOSABLE_INLINE_BODIES) ==
                  true &&
              updatedConfiguration.get(K2JvmAbiConfigurationKeys.ENABLE_COMPOSE_ABI_EMULATION) ==
                  true
      ) {
        pipeline.inlineBodies.composableInlineBodies =
            ComposableInlineBodies(
                composeExtension =
                    registeredIrGenerationExtensionsCompat(
                        projectEnvironment.project,
                        updatedConfiguration,
                    )
                        .firstOrNull { it.javaClass.name == COMPOSE_IR_GENERATION_EXTENSION },
                nonOwnSourcePaths =
                    sourceFiles
                        .filter { it.isStub() }
                        .map { it.viewProvider.virtualFile.path }
                        .toSet() + standIns.paths,
                stubClasspathRoots =
                    updatedConfiguration.jvmClasspathRoots.filter { it.isStubClasspathRoot() },
            )
      }
      pipeline.inlineBodies.decide(
          analysisResults,
          sourceFiles,
          messageCollector,
          pluginTriggerAnnotations(updatedConfiguration),
          updatedConfiguration.get(JVMConfigurationKeys.LAMBDAS),
          standInPaths = standIns.paths,
          resolveStandIn = { path -> deferredStandIns?.resolve(listOf(path)) },
          resolveImplicitTypesReadBy = { function ->
            deferredStandIns?.resolveImplicitTypesReadBy(function)
          },
      )
      val applierReads = ApplierInferenceReads()
      if (
          updatedConfiguration.get(K2JvmAbiConfigurationKeys.ENABLE_COMPOSE_ABI_EMULATION) == true
      ) {
        pipeline.composeAbi.inferComposableTargets(
            analysisResults,
            sourceFiles,
            pipeline.repairLog,
            shapeDefaults =
                updatedConfiguration.get(K2JvmAbiConfigurationKeys.COMPOSE_SHAPE_DEFAULTS) == true,
            reads = applierReads,
        )
        // The backend looks up the applier annotation classes it writes.
        val session = analysisResults.outputs.lastOrNull()?.session
        if (COMPOSE_APPLIER_INFERENCE_SUPPORTED && session != null) {
          for (classId in ComposableTargetAnnotator.WRITTEN_APPLIER_ANNOTATION_CLASSES) {
            val symbol = session.symbolProvider.getClassLikeSymbolByClassId(classId)
            if (symbol != null) {
              applierReads.declarations += symbol
            } else {
              applierReads.missingClasses += classId
            }
          }
        }
      }

      // Collect class usage from the resolved FIR tree for dep file tracking.
      // The DependencyTracker compiler plugin's FIR checkers don't run in kosabi's
      // inner session (separate project, checkers skipped), so we walk the FIR tree
      // directly to extract classpath class references. It runs before missing supertypes
      // are stripped below, and is written after the backend, which infers the appliers of
      // the members it generates.
      val classUsage = KosabiClassUsageCollector(configuration)
      classUsage.collect(analysisResults)

      // Detect missing transitive dependencies by checking if all supertypes can be resolved.
      // If any are found, strip their supertype references from FIR to prevent crashes
      // during FIR-to-IR fake override building.
      val missingTypes = collectMissingTypesFromFir(analysisResults)
      strippedSupertypes =
          if (missingTypes.isNotEmpty()) {
            stripUnresolvableSupertypesFromFir(analysisResults, missingTypes)
          } else {
            emptyMap()
          }

      runBackendForKosabi(
          messageCollector,
          projectEnvironment,
          updatedConfiguration,
          module,
          analysisResults,
          sourceFiles,
      )
      analysisResults.outputs.lastOrNull()?.let {
        classUsage.recordApplierInferenceReads(applierReads, it.session)
      }
      classUsage.dump()
    } finally {
      Disposer.dispose(disposable)
    }
    return true
  }

  // Collect missing transitive dependencies by checking if supertypes can be resolved.
  // When FIR loads a class from bytecode (e.g., from a stub JAR), it includes references
  // to that class's supertypes. If those supertypes are not on the classpath (because
  // they're transitive dependencies not included in the stub JAR), we detect them here.
  private fun collectMissingTypesFromFir(analysisResults: FrontendOutputCompat): Set<ClassId> {
    val missingTypes = mutableSetOf<ClassId>()

    for (output in analysisResults.outputs) {
      val session = output.session

      for (firFile in output.fir.toList()) {
        // A stand-in file that nothing needed whole is not converted to IR.
        if (deferredStandIns?.isPending(firFile.sourceFile?.path) == true) continue
        firFile.accept(MissingTypeCollectorVisitor(session, missingTypes))
      }
    }

    return missingTypes
  }

  // Visitor that walks FIR and checks if all referenced types can be resolved,
  // including the entire supertype hierarchy of dependency classes
  @OptIn(SymbolInternals::class)
  private class MissingTypeCollectorVisitor(
      private val session: FirSession,
      private val missingTypes: MutableSet<ClassId>,
  ) : FirNamedFunctionVisitorCompat() {

    // Track already-checked classes to avoid infinite recursion
    private val checkedClasses = mutableSetOf<ClassId>()

    override fun visitElement(element: FirElement) {
      // Only visit declarations, not expressions/bodies (avoid deep recursion)
      // We only care about type references in declarations
    }

    override fun visitFile(file: org.jetbrains.kotlin.fir.declarations.FirFile) {
      // Visit top-level declarations
      for (declaration in file.declarations) {
        declaration.accept(this)
      }
    }

    override fun visitRegularClass(regularClass: FirRegularClass) {
      // Check if all supertypes can be resolved, including their supertypes.
      // Use isFromDependencyChain=true because if a source class's supertype can't be
      // resolved anywhere (not in deps, not in sources), it's a missing transitive
      // dependency that will crash FIR-to-IR fake override building.
      for (superTypeRef in regularClass.superTypeRefs) {
        checkTypeResolvableRecursively(superTypeRef.coneType, isFromDependencyChain = true)
      }
      // Visit nested declarations (but not bodies)
      for (declaration in regularClass.declarations) {
        declaration.accept(this)
      }
    }

    override fun visitNamedFunctionCompat(namedFunction: FirNamedFunctionCompat) {
      // Check return type - these are from source, so start with isFromDependencyChain=false
      checkTypeResolvableRecursively(
          namedFunction.returnTypeRef.coneType,
          isFromDependencyChain = false,
      )

      // Check parameter types
      for (valueParameter in namedFunction.valueParameters) {
        checkTypeResolvableRecursively(
            valueParameter.returnTypeRef.coneType,
            isFromDependencyChain = false,
        )
      }
      // Do NOT call super - we don't need to visit function bodies
    }

    override fun visitProperty(property: org.jetbrains.kotlin.fir.declarations.FirProperty) {
      // Check property type
      checkTypeResolvableRecursively(property.returnTypeRef.coneType, isFromDependencyChain = false)
      // Do NOT call super - we don't need to visit property initializers
    }

    override fun visitConstructor(
        constructor: org.jetbrains.kotlin.fir.declarations.FirConstructor,
    ) {
      // Check parameter types
      for (valueParameter in constructor.valueParameters) {
        checkTypeResolvableRecursively(
            valueParameter.returnTypeRef.coneType,
            isFromDependencyChain = false,
        )
      }
      // Do NOT call super - we don't need to visit constructor bodies
    }

    override fun visitTypeAlias(typeAlias: FirTypeAlias) {
      // Check that the expanded type can be resolved - type aliases serialize
      // expandedType into metadata, and if it references a missing transitive
      // dependency the ABI jar will have corrupt TypeAlias protobuf
      checkTypeResolvableRecursively(
          typeAlias.expandedTypeRef.coneType,
          isFromDependencyChain = false,
      )
    }

    // Check if a type can be resolved via the symbol provider, and recursively
    // check all supertypes of resolved classes. This is necessary because stub JARs
    // may contain classes that extend other classes not in the stub JAR.
    // The isFromDependencyChain parameter tracks whether we're checking a type that
    // was found in the supertype chain of a dependency class.
    private fun checkTypeResolvableRecursively(
        type: org.jetbrains.kotlin.fir.types.ConeKotlinType,
        isFromDependencyChain: Boolean = false,
    ) {
      when (type) {
        is org.jetbrains.kotlin.fir.types.ConeErrorType -> {
          // FIR couldn't resolve this type - it represents a missing dependency.
          // ConeErrorType extends ConeClassLikeType, so we must check it first.
          // Extract the original class ID and add to missing types unconditionally,
          // since an error type always indicates something is unresolvable.
          try {
            val classId = type.lookupTag.classId
            if (!classId.isLocal && !isStdlibOrJdkPackage(classId.packageFqName.asString())) {
              missingTypes.add(classId)
            }
          } catch (_: Exception) {
            // If we can't extract the classId from the error type, skip it.
            // The error will surface later during FIR-to-IR conversion.
          }
        }
        is org.jetbrains.kotlin.fir.types.ConeClassLikeType -> {
          val classId = type.lookupTag.classId

          // Skip if already checked
          if (classId in checkedClasses) return
          checkedClasses.add(classId)

          // Skip standard library classes - they're always available
          if (isStdlibOrJdkPackage(classId.packageFqName.asString())) {
            return
          }

          // Skip local classes (anonymous classes, lambdas, object expressions)
          // These are local to the source file and can't be missing transitive dependencies.
          // Also, the symbol provider throws an error when trying to look them up.
          if (classId.isLocal) {
            return
          }

          // Try to resolve the class symbol from dependencies
          val depSymbol = session.dependenciesSymbolProvider.getClassLikeSymbolByClassId(classId)
          if (depSymbol == null) {
            // Not in dependencies - could be a source class (Kotlin or Java)
            // Try to resolve from all symbol providers (includes Java sources)
            val sourceSymbol = session.symbolProvider.getClassLikeSymbolByClassId(classId)
            if (sourceSymbol == null) {
              // Cannot be resolved at all
              if (isFromDependencyChain) {
                // This class is in the supertype chain of a dependency or source class
                // but cannot be resolved - it's a missing transitive dependency.
                // This includes nested/inner classes that FIR's symbol provider cannot
                // resolve by ClassId even when present in dependency JARs. We add ALL
                // unresolvable classes so their supertype references get stripped from
                // FIR before FIR-to-IR conversion (which would also fail to find them).
                missingTypes.add(classId)
              }
              return
            } else {
              // Found in sources (Kotlin or Java) - recursively check its supertypes
              // When checking source class supertypes, we're now in a dependency chain
              // because any supertype not in sources must come from dependencies
              when (val firDecl = sourceSymbol.fir) {
                is FirRegularClass -> {
                  for (superTypeRef in firDecl.superTypeRefs) {
                    checkTypeResolvableRecursively(
                        superTypeRef.coneType,
                        isFromDependencyChain = true,
                    )
                  }
                }
                is FirTypeAlias -> {
                  // Follow the expanded type of the type alias - any expanded type
                  // not in sources must come from dependencies
                  checkTypeResolvableRecursively(
                      firDecl.expandedTypeRef.coneType,
                      isFromDependencyChain = true,
                  )
                }
                else -> {}
              }
            }
          } else {
            // Class IS resolvable from dependencies - now recursively check ITS supertypes
            // These are now definitely from the dependency chain
            when (val firDecl = depSymbol.fir) {
              is FirRegularClass -> {
                for (superTypeRef in firDecl.superTypeRefs) {
                  checkTypeResolvableRecursively(
                      superTypeRef.coneType,
                      isFromDependencyChain = true,
                  )
                }
              }
              is FirTypeAlias -> {
                // Follow the expanded type of the type alias - it may reference
                // a transitive dependency not on the source-only ABI classpath
                checkTypeResolvableRecursively(
                    firDecl.expandedTypeRef.coneType,
                    isFromDependencyChain = true,
                )
              }
              else -> {}
            }
          }
        }
        is org.jetbrains.kotlin.fir.types.ConeTypeParameterType -> {
          // Type parameters are always resolvable
        }
        is org.jetbrains.kotlin.fir.types.ConeFlexibleType -> {
          // Check both bounds
          checkTypeResolvableRecursively(type.lowerBound, isFromDependencyChain)
          checkTypeResolvableRecursively(type.upperBound, isFromDependencyChain)
        }
        else -> {
          // Other types don't need checking
        }
      }
    }
  }

  // Strip supertypes that reference missing transitive dependencies from FIR classes.
  // This walks source FIR classes and follows their supertype chains into dependency
  // classes, removing any supertype reference whose ClassId is in the missing set.
  // This is done BEFORE FIR-to-IR conversion to prevent crashes during fake override
  // building (Fir2IrDeclarationStorage.findContainingIrClassSymbol).
  // Returns the classes that lost supertypes, each with the supertypes it lost.
  @OptIn(SymbolInternals::class)
  private fun stripUnresolvableSupertypesFromFir(
      analysisResults: FrontendOutputCompat,
      missingTypes: Set<ClassId>,
  ): Map<ClassId, Set<ClassId>> {
    val visited = mutableSetOf<ClassId>()
    val stripped = mutableMapOf<ClassId, Set<ClassId>>()

    fun stripFromClassRecursively(firClass: FirRegularClass, session: FirSession) {
      val classId = firClass.symbol.classId
      if (classId in visited) return
      visited.add(classId)

      // Strip supertypes that reference missing types
      val toRemove =
          firClass.superTypeRefs.filter { typeRef ->
            val coneType =
                (typeRef as? FirResolvedTypeRef)?.coneType as? ConeClassLikeType
                    ?: return@filter false
            coneType.lookupTag.classId in missingTypes
          }
      if (toRemove.isNotEmpty()) {
        stripped[classId] =
            toRemove.mapTo(LinkedHashSet()) {
              ((it as FirResolvedTypeRef).coneType as ConeClassLikeType).lookupTag.classId
            }
        val filtered = firClass.superTypeRefs - toRemove.toSet()
        try {
          // Works for standard FirRegularClass (Kotlin classes from bytecode or source)
          firClass.replaceSuperTypeRefs(filtered)
        } catch (_: IllegalStateException) {
          // FirJavaClass doesn't support replaceSuperTypeRefs because superTypeRefs
          // is a lazy delegate. Use reflection to replace the lazy delegate's value.
          try {
            val delegateField = firClass.javaClass.getDeclaredField("superTypeRefs\$delegate")
            delegateField.isAccessible = true
            delegateField.set(firClass, lazyOf(filtered))
          } catch (_: Exception) {
            // If reflection fails, skip - the error will surface during FIR-to-IR
          }
        }
      }

      // Recursively process remaining supertypes' FIR classes (including dependency classes)
      for (superTypeRef in firClass.superTypeRefs) {
        val coneType =
            (superTypeRef as? FirResolvedTypeRef)?.coneType as? ConeClassLikeType ?: continue
        val superClassId = coneType.lookupTag.classId
        if (isStdlibOrJdkPackage(superClassId.packageFqName.asString())) {
          continue
        }
        val superSymbol =
            session.symbolProvider.getClassLikeSymbolByClassId(superClassId) ?: continue
        val superClass = superSymbol.fir as? FirRegularClass ?: continue
        stripFromClassRecursively(superClass, session)
      }
    }

    for (output in analysisResults.outputs) {
      val session = output.session

      for (firFile in output.fir.toList()) {
        firFile.accept(
            object : FirDefaultVisitorVoid() {
              override fun visitElement(element: FirElement) {}

              override fun visitFile(file: org.jetbrains.kotlin.fir.declarations.FirFile) {
                for (declaration in file.declarations) {
                  declaration.accept(this)
                }
              }

              override fun visitRegularClass(regularClass: FirRegularClass) {
                stripFromClassRecursively(regularClass, session)
                for (declaration in regularClass.declarations) {
                  declaration.accept(this)
                }
              }
            },
        )
      }
    }
    return stripped
  }

  fun convertAnalyzedFirToIr(
      configuration: CompilerConfiguration,
      targetId: TargetId,
      analysisResults: FrontendOutputCompat,
      environment: ModuleCompilerEnvironmentCompat,
      sourceFiles: List<KtFile>,
      project: Project,
  ): ModuleCompilerIrBackendInputCompat {
    val extensions = createJvmFir2IrExtensionsCompat(configuration)
    val composeAbiEnabled =
        configuration.get(K2JvmAbiConfigurationKeys.ENABLE_COMPOSE_ABI_EMULATION) == true
    val allIrExtensions = buildList {
      // Plugin extensions run before the emulations and the sanitizer, which read the declarations
      // they add.
      // Lowers the kept @Composable bodies with the Compose plugin, which in the full compile runs
      // before the plugin extensions below change superclasses, and before the emulation transforms
      // their signatures.
      if (pipeline.inlineBodies.composableTargets.isNotEmpty()) {
        add(pipeline.inlineBodies.createComposableLoweringExtension(configuration.messageCollector))
      }
      addAll(
          abiRelevantPluginIrExtensions(
              project,
              configuration,
              sourceFiles,
              configuration.messageCollector,
              strippedSupertypes,
          ),
      )
      // Compose ABI emulation runs before the IR sanitizer so that any emulated
      // declarations are present when non-ABI content is stripped.
      if (composeAbiEnabled) {
        add(pipeline.composeAbi.createExtension())
      }
      ParcelizeAbiEmulationExtension.createIfRegistered(project, configuration)?.let { add(it) }
      // Restores kept inline bodies before the sanitizer, which leaves exactly those bodies alone.
      if (pipeline.inlineBodies.keptFirFunctions.isNotEmpty()) {
        add(
            pipeline.inlineBodies.createExtension(
                configuration.messageCollector,
                inlineDisabled = configuration.getBoolean(CommonConfigurationKeys.DISABLE_INLINE),
            ),
        )
      }
      add(pipeline.irSanitizer.createExtension(sourceFiles))
      // Adds the private methods that replay the `$WhenMappings` order of a class, which the
      // sanitizer would drop.
      if (pipeline.inlineBodies.keptFirFunctions.isNotEmpty()) {
        add(pipeline.inlineBodies.createWhenMappingsOrderExtension(configuration.messageCollector))
      }
      if (pipeline.inlineBodies.draft) add(pipeline.inlineBodies.createDraftThrowingBodyExtension())
      // The calls in the restored inline bodies and in the constructor delegations the sanitizer
      // synthesizes name the remapped Compose signatures.
      if (composeAbiEnabled) {
        add(pipeline.composeAbi.createCallSiteExtension())
      }
      if (!standIns.isEmpty()) add(standIns.createLazyFacadeExtension())
      if (
          !standIns.isEmpty() &&
              configuration.get(K2JvmAbiConfigurationKeys.STAND_IN_JVM_DEFAULT) == true &&
              !configuration.languageVersionSettings.jvmDefaultMode.isEnabled
      ) {
        add(standIns.createJvmDefaultExtension())
      }
    }

    // A mixed module's javac step reads the classes of the Kotlin stand-ins that its Java sources
    // and the Java stand-ins reference (standInClassesDir).
    // forIr reads the member scopes of the stand-in classes left out of IR, not their bodies.
    val forIr = {
      standIns.forIr(
          analysisResults,
          pipeline.inlineBodies.keptStandInPaths,
          alsoKeptPaths =
              if (configuration.get(K2JvmAbiConfigurationKeys.STAND_IN_CLASSES_DIR) == null) {
                emptySet()
              } else {
                javaReferencedStandIns(analysisResults)
              },
      )
    }
    val irInput = deferredStandIns?.withoutWholeReads(forIr) ?: forIr()
    val (moduleFragment, components, pluginContext, irActualizedResult, _, symbolTable) =
        irInput.convertToIrAndActualizeForJvmCompat(
            extensions,
            configuration,
            environment.diagnosticsReporter,
            allIrExtensions,
        )

    return ModuleCompilerIrBackendInputCompat(
        targetId,
        configuration,
        extensions,
        moduleFragment,
        components,
        pluginContext,
        irActualizedResult,
        symbolTable,
    )
  }

  // A backend entry point for Kosabi.
  private fun runBackendForKosabi(
      messageCollector: MessageCollector,
      projectEnvironment: VfsBasedProjectEnvironment,
      configuration: CompilerConfiguration,
      module: Module,
      analysisResults: FrontendOutputCompat,
      sourceFiles: List<KtFile>,
  ): ModuleCompilerOutputCompat {
    val cleanDiagnosticReporter = createPendingReporterCompat(messageCollector)
    val compilerEnvironment =
        ModuleCompilerEnvironmentCompat(projectEnvironment, cleanDiagnosticReporter)

    // Phase 1: FIR pre-IR cleanup. A stand-in file that nothing needed whole is not converted.
    pipeline.firMetadataSanitizer.cleanupFirTree(analysisResults) {
      deferredStandIns?.isPending(it.sourceFile?.path) == true
    }
    deferredStandIns?.let {
      it.resolveWholeOnRead = true
      // A stand-in file that fir2ir reads is resolved then, after the cleanup above: clean it up
      // as it would have been.
      it.onResolvedWhole = pipeline.firMetadataSanitizer::sanitize
    }

    // Phase 2: FIR-to-IR conversion (includes IR sanitizer as extension)

    val irInput = convertAnalyzedFirToIr(
        configuration,
        TargetId(module),
        analysisResults,
        compilerEnvironment,
        sourceFiles,
        projectEnvironment.project,
    )

    // Phase 3: FIR metadata post-IR cleanup
    val firSession = analysisResults.outputs.last().session
    pipeline.firMetadataSanitizer.cleanupFirMetadataSources(
        irInput.irModuleFragment,
        firSession,
        pipeline.irSanitizer.lastMustKeepPrivateClassNames,
    )

    // Phase 4: Code generation
    val keptInlineBodies = pipeline.inlineBodies.restoredIrFunctions
    val result =
        if (keptInlineBodies.isEmpty()) {
          generateCodeFromIrCompat(irInput, compilerEnvironment)
        } else {
          // A kept body inlines the inline functions of these stand-in files.
          val keptStandInPaths = pipeline.inlineBodies.keptStandInPaths
          var standInNodesFailure: String? =
              "the compiler's code generation runs without a step before it"
          val output = generateCodeFromIrWithInlineBodiesCompat(
              irInput,
              compilerEnvironment,
              keptInlineBodies,
              messageCollector,
          ) {
            standInNodesFailure = StandInInlineMethodNodes.replace(it, keptStandInPaths)
          }
          if (keptStandInPaths.isNotEmpty()) {
            standInNodesFailure?.let {
              messageCollector.report(
                  CompilerMessageSeverity.ERROR,
                  "Kosabi inline bodies: the kept bodies that inline the inline functions of " +
                      "stand-in sources cannot be kept: $it, so they would inline those " +
                      "functions as generated in this compilation instead of as the dependency's " +
                      "jar has them. Remove those stand-ins, or set abi_generation_mode = " +
                      "\"class\".",
              )
            }
          }
          output
        }

    // Write bytecode from generationState.factory to disk.
    // Apply bytecode post-processing (see BytecodeSanitizerStage) in-memory before writing to
    // avoid a separate read-back pass.
    // Numbering donors lowered real for their side effect; stub them now that codegen ran.
    pipeline.bytecodeSanitizer.numberingDonors = pipeline.inlineBodies.numberingDonorMethods
    // The classes of stand-in sources are a dependency's, not this module's ABI.
    val (standInOutputs, ownOutputs) =
        result.classFileFactoryCompat.asList().partition { standIns.produced(it) }
    fun List<OutputFile>.sanitized(): List<AbiValidationOutputFile> = map { outputFile ->
      val originalBytes = outputFile.asByteArray()
      val bytes =
          if (outputFile.relativePath.endsWith(".class")) {
            pipeline.bytecodeSanitizer.transform(originalBytes)
          } else {
            originalBytes
          }
      AbiValidationOutputFile(outputFile.relativePath, bytes)
    }
    val outputFiles = ownOutputs.sanitized()
    pipeline.repairLog.unstrippedContractMetadata +=
        pipeline.bytecodeSanitizer.unstrippedContractMetadata()
    ownPackageParts =
        ownPackageParts(result.classFileFactoryCompat.packagePartRegistry, outputFiles)
    val standInClassesDir = configuration.get(K2JvmAbiConfigurationKeys.STAND_IN_CLASSES_DIR)
    // Every recorded donor must have been stubbed: an unstubbed donor ships its real body, and a
    // kept body behind it may be misnumbered. Fail the compilation instead of shipping it.
    for (unmatched in pipeline.bytecodeSanitizer.unmatchedDonors()) {
      messageCollector.report(
          CompilerMessageSeverity.ERROR,
          "Kosabi inline bodies: the numbering donor `${unmatched.owner}.${unmatched.name}" +
              "${unmatched.desc}` was not stubbed post-codegen: its method is missing from the " +
              "bytecode. Remove `inline`, make the function private, or change its body; or set " +
              "abi_generation_mode = \"class\".",
      )
    }
    fun writeOutputs(outputDir: File, outputs: List<AbiValidationOutputFile>) {
      outputs.forEach { outputFile ->
        val file = File(outputDir, outputFile.relativePath)
        file.parentFile?.mkdirs()
        file.writeBytes(outputFile.bytes)
      }
    }
    configuration[JVMConfigurationKeys.OUTPUT_DIRECTORY]?.let { outputDir ->
      // Code generation already wrote every class, the stand-ins' included.
      for (output in standInOutputs) {
        val file = File(outputDir, output.relativePath)
        file.delete()
        var dir = file.parentFile
        while (dir != null && dir != outputDir && dir.list()?.isEmpty() == true) {
          dir.delete()
          dir = dir.parentFile
        }
      }
      writeOutputs(outputDir, outputFiles)
    }
    standInClassesDir?.let { writeOutputs(File(it), standInOutputs.sanitized()) }

    // Phase 5: Validation. Needs the written output files and the classpath, so it runs after
    // code generation rather than before it. Only the module's own declarations are checked; the
    // stand-in classes count as provided, as the dependency's jar provides them.
    standIns.dropRepairsOf(pipeline.repairLog)
    pipeline.validator.validate(
        irInput.irModuleFragment,
        messageCollector,
        AbiRepairPolicy.parse(configuration.get(K2JvmAbiConfigurationKeys.ABI_VALIDATION_MODE)),
        AbiValidationInputs(
            outputFiles,
            configuration.jvmClasspathRoots,
            providedClassNames =
                standInOutputs
                    .filter { it.relativePath.endsWith(".class") }
                    .mapTo(HashSet()) { it.relativePath.removeSuffix(".class").replace('/', '.') } +
                    standIns.providedClassNames() +
                    lazyJavaProvidedClassNames,
            skippedSourcePaths = standIns.paths,
        ),
        keptBodyStubCheck = configuration.get(K2JvmAbiConfigurationKeys.KEPT_BODY_STUB_CHECK, true),
        uncomputedApplierSeverity =
            configuration.get(K2JvmAbiConfigurationKeys.UNCOMPUTED_APPLIER_SEVERITY),
        draft = configuration.get(K2JvmAbiConfigurationKeys.DRAFT, false),
        unknownReturnValueStatusResolved = unknownReturnValueStatusResolved(configuration),
        unknownReturnValueStatusDefaulted =
            configuration.get(K2JvmAbiConfigurationKeys.UNKNOWN_RETURN_VALUE_STATUS) == null,
    )
    if (
        configuration.get(K2JvmAbiConfigurationKeys.DRAFT, false) &&
            pipeline.validator.mentionsLiteralErrorType(outputFiles)
    ) {
      configuration[JVMConfigurationKeys.OUTPUT_DIRECTORY]?.let { outputDir ->
        writeOutputs(outputDir, listOf(nonExistentClassPlaceholder()))
      }
    }

    // Generate .kotlin_module file, in place of the one the compiler wrote
    val compilerModuleFile =
        outputFiles
            .map { it.relativePath }
            .singleOrNull { it.startsWith("META-INF/") && it.endsWith(".kotlin_module") }
    generateKotlinModuleFile(
        irInput.irModuleFragment,
        module.getModuleName(),
        compilerModuleFile,
        configuration,
    )

    return result
  }

  // Generate the .kotlin_module file manually.
  // The standard generateCodeFromIr may not produce a complete .kotlin_module file
  // for source-only ABI generation. We scan the IR for file facade classes (*Kt.class)
  // and build the module metadata ourselves.
  private fun generateKotlinModuleFile(
      moduleFragment: IrModuleFragment,
      moduleName: String,
      compilerModuleFile: String?,
      configuration: CompilerConfiguration,
  ) {
    val outputDir = configuration[JVMConfigurationKeys.OUTPUT_DIRECTORY] ?: return

    // Collect all packages that have Kotlin IR files
    val allKotlinPackages = mutableSetOf<String>()
    for (irFile in moduleFragment.files) {
      if (irFile.fileEntry.name in standIns.paths) continue
      allKotlinPackages.add(irFile.packageFqName.asString())
    }

    // Generate .kotlin_module if there are any Kotlin packages
    // even if they don't have file facades (e.g., files with only objects/classes)
    if (allKotlinPackages.isEmpty()) return

    // Each package lists its parts in [ownPackageParts] as the compiler's module mapping writes
    // them: a `@JvmPackageName` part outside its Kotlin package, a multifile part with its
    // facade. Only actual file facades may be listed: a consumer reads the Class protobuf of a
    // regular class listed here as a Package protobuf, where field 5 (TypeParameter) is misread
    // as TypeAlias, and crashes with "No expandedType in ProtoBuf.TypeAlias".
    val moduleBuilder = JvmModuleProtoBuf.Module.newBuilder()
    for (packageFqName in allKotlinPackages.sorted()) {
      val parts = ownPackageParts[packageFqName]
      if (parts != null && parts.parts.isNotEmpty()) {
        parts.addTo(moduleBuilder)
      } else {
        // A package of classes only: listed without parts.
        moduleBuilder.addPackageParts(
            JvmModuleProtoBuf.PackageParts.newBuilder().setPackageFqName(packageFqName),
        )
      }
    }

    val moduleProto = moduleBuilder.build()

    // Serialize the module
    val versionArray = currentMetadataVersionArray()
    // 4KB initial buffer - aligns with memory page size and is sufficient for most .kotlin_module
    // files
    val baos = ByteArrayOutputStream(4096)
    val out = DataOutputStream(baos)
    out.writeInt(versionArray.size)
    versionArray.forEach { number -> out.writeInt(number) }
    // Write flags for Kotlin 1.4+
    out.writeInt(0)
    moduleProto.writeTo(out)
    out.flush()

    // Write over the compiler's own .kotlin_module, so the ABI has one, named as the compiler names
    // it; without one, name it the way the compiler does.
    val moduleFile = File(outputDir, compilerModuleFile ?: kotlinModuleFileName(moduleName))
    moduleFile.parentFile.mkdirs()
    moduleFile.writeBytes(baos.toByteArray())
  }

  /**
   * `META-INF/<module name>.kotlin_module`, with the characters that are not allowed in Windows
   * file names (and `%`) replaced by `_`, as the compiler names it.
   */
  private fun kotlinModuleFileName(moduleName: String): String =
      "META-INF/" + moduleName.replace(Regex("[<>:\"/\\\\|?*%\\x00-\\x1F]"), "_") + ".kotlin_module"

  // get all the source files from the source roots and allows the caller to process them
  fun List<KotlinSourceRoot>.forAllFiles(
      configuration: CompilerConfiguration,
      project: Project,
      reportLocation: CompilerMessageLocation? = null,
      body: (VirtualFile, Boolean, moduleName: String?) -> Unit,
  ) {
    val localFileSystem =
        VirtualFileManager.getInstance().getFileSystem(StandardFileSystems.FILE_PROTOCOL)

    val processedFiles = mutableSetOf<VirtualFile>()

    val preprocessedFile = preprocessedFileCreatorCompat(project)

    var pluginsConfigured = false
    fun ensurePluginsConfigured() {
      if (!pluginsConfigured) {
        for (extension in compilerConfigurationExtensionsCompat(project, configuration)) {
          extension.updateFileRegistryCompat(project)
        }
        pluginsConfigured = true
      }
    }

    for ((sourceRootPath, isCommon, hmppModuleName) in this) {
      val sourceRoot = File(sourceRootPath)
      val vFile = localFileSystem.findFileByPath(sourceRoot.normalize().path)
      if (vFile == null) {
        val message = "Source file or directory not found: $sourceRootPath"

        val buildFilePath = configuration.get(JVMConfigurationKeys.MODULE_XML_FILE)
        if (buildFilePath != null && Logger.isInitialized()) {
          Logger.getInstance(KotlinCoreEnvironment::class.java)
              .warn(
                  "$message\n\nbuild file path: $buildFilePath\ncontent:\n${buildFilePath.readText()}",
              )
        }

        configuration.messageCollector.report(
            CompilerMessageSeverity.ERROR,
            message,
            reportLocation,
        )
        continue
      }

      if (!vFile.isDirectory && vFile.extension != KotlinFileType.EXTENSION) {
        ensurePluginsConfigured()
        if (vFile.fileType != KotlinFileType.INSTANCE) {
          configuration.messageCollector.report(
              CompilerMessageSeverity.ERROR,
              "Source entry is not a Kotlin file: $sourceRootPath",
              reportLocation,
          )
          continue
        }
      }

      for (file in sourceRoot.walkTopDown()) {
        if (!file.isFile) continue

        val virtualFile: VirtualFile? =
            localFileSystem.findFileByPath(file.absoluteFile.normalize().path)?.let {
              preprocessedFile(it)
            }
        if (virtualFile != null) {
          val hasNotBeenProcessedBefore = processedFiles.add(virtualFile)
          if (!hasNotBeenProcessedBefore) continue
          if (virtualFile.extension != KotlinFileType.EXTENSION) {
            ensurePluginsConfigured()
          }
          if (
              virtualFile.extension == KotlinFileType.EXTENSION ||
                  virtualFile.fileType == KotlinFileType.INSTANCE
          ) {
            body(virtualFile, isCommon, hmppModuleName)
          }
        }
      }
    }
  }

  // get all the source files from the source roots and matches them with corresponding PSI
  fun createSourceFilesFromSourceRoots(
      configuration: CompilerConfiguration,
      project: Project,
      sourceRoots: List<KotlinSourceRoot>,
      reportLocation: CompilerMessageLocation? = null,
  ): MutableList<KtFile> {
    val psiManager = PsiManager.getInstance(project)
    val result = mutableListOf<KtFile>()
    sourceRoots.forAllFiles(configuration, project, reportLocation) {
        virtualFile,
        isCommon,
        moduleName ->
      psiManager.findFile(virtualFile)?.let {
        if (it is KtFile) {
          it.isCommonSourceCompat = isCommon
          if (moduleName != null) {
            it.hmppModuleNameCompat = moduleName
          }
          result.add(it)
        }
      }
    }
    return sortedAsTheCompilerReads(
        result,
        configuration.getBoolean(CommonConfigurationKeys.DONT_SORT_SOURCE_FILES),
    ) {
      it.virtualFile.path
    }
        .toMutableList()
  }

  /**
   * A place where a constant is passed to an annotation parameter.
   *
   * The parameter's declared type is the only remaining evidence of a missing constant's type once
   * the declaring class is off the classpath, so it is captured alongside the expression text.
   */
  private data class ConstUsageSite(
      val expressionText: String,
      val annotationShortName: String?,
      val parameterName: String?,
      val parameterIndex: Int,
  )

  private class MissingConstantsVisitor(
      private val usedConstants: MutableSet<String>,
      private val usageSites: MutableList<ConstUsageSite>,
  ) : KtTreeVisitorVoid() {
    override fun visitAnnotationEntry(annotationEntry: KtAnnotationEntry) {
      val annotationShortName = annotationEntry.shortName?.asString()
      // Use getArgumentExpression()?.text to get just the value, not the parameter name
      // For @Annotation(param = VALUE), we want "VALUE", not "param = VALUE"
      // For array expressions like [A, B], extract individual elements
      annotationEntry.valueArgumentList?.arguments?.forEachIndexed { index, argument ->
        val expression = argument.getArgumentExpression() ?: return@forEachIndexed
        // A class literal names a class, never a constant: synthesising one for `Nested.X::class`
        // declares a top-level class named after the qualifier.
        if (expression is KtClassLiteralExpression) return@forEachIndexed
        val expressionText = expression.text
        val parameterName = argument.getArgumentName()?.asName?.asString()
        fun record(text: String) {
          // Array elements are split from the text below, so their class literals are matched by
          // text.
          if (text.endsWith("::class")) return
          usedConstants.add(text)
          usageSites.add(ConstUsageSite(text, annotationShortName, parameterName, index))
        }
        if (expressionText.startsWith("[") && expressionText.endsWith("]")) {
          // Array expression: parse and extract individual elements
          val arrayContent = expressionText.substring(1, expressionText.length - 1).trim()
          if (arrayContent.isNotEmpty()) {
            // Simple comma split - for annotation arguments, we don't expect complex nesting
            arrayContent.split(",").forEach { element ->
              val trimmed = element.trim()
              if (trimmed.isNotEmpty()) {
                record(trimmed)
              }
            }
          }
        } else {
          // Regular expression: add as-is
          record(expressionText)
        }
      }
      return super.visitAnnotationEntry(annotationEntry)
    }
  }

  /**
   * Resolves the declared type of the annotation parameter [site] is passed to.
   *
   * This runs before `buildFirFromKtFiles`, so annotations declared in the module being compiled
   * are only available as PSI while annotations from dependencies are only available as FIR; both
   * are tried. Returns null whenever the answer is not certain - a wrong type here would be exactly
   * the defect this exists to fix.
   */
  private fun resolveAnnotationParameterType(
      site: ConstUsageSite,
      sourceFile: KtFile,
      sourceFiles: List<KtFile>,
      session: FirSession,
  ): ConstTypeHint? {
    val annotationShortName = site.annotationShortName ?: return null

    val importedFqName =
        sourceFile.importDirectives
            .mapNotNull { it.importedFqName }
            .firstOrNull { it.shortName().asString() == annotationShortName }
    val candidates = listOfNotNull(
        importedFqName,
        sourceFile.packageFqName.child(Name.identifier(annotationShortName)),
    )

    // Recovering the type is best-effort: without it the old assumed-String behaviour still
    // applies. It must therefore never be able to turn a working compilation red, which querying
    // half-resolved declarations at this stage otherwise can.
    return try {
      candidates.firstNotNullOfOrNull { candidate ->
        annotationParameterTypeFromPsi(candidate, site, sourceFiles)
            ?: annotationParameterTypeFromFir(candidate, site, session)
      }
    } catch (e: Exception) {
      pipeline.repairLog.recordFailedRepair(
          annotationShortName,
          "could not read annotation parameter type: ${e.javaClass.simpleName}: ${e.message}",
      )
      null
    }
  }

  private fun annotationParameterTypeFromPsi(
      annotationFqName: FqName,
      site: ConstUsageSite,
      sourceFiles: List<KtFile>,
  ): ConstTypeHint? {
    val ktClass =
        sourceFiles
            .flatMap { it.declarations }
            .filterIsInstance<KtClass>()
            .firstOrNull { it.isAnnotation() && it.fqName == annotationFqName } ?: return null
    val parameters = ktClass.primaryConstructor?.valueParameters ?: return null
    val parameter =
        if (site.parameterName != null) {
          parameters.firstOrNull { it.name == site.parameterName }
        } else {
          parameters.getOrNull(site.parameterIndex)
        } ?: return null
    return constTypeHintFromTypeText(parameter.typeReference?.text)
  }

  /**
   * This runs before source declarations exist in FIR, so it deliberately consults only
   * `dependenciesSymbolProvider` - the same provider the surrounding missing-constant logic uses.
   * Reaching into the full symbol provider here resolves source and Java declarations too early.
   */
  @OptIn(SymbolInternals::class)
  private fun annotationParameterTypeFromFir(
      annotationFqName: FqName,
      site: ConstUsageSite,
      session: FirSession,
  ): ConstTypeHint? {
    val classSymbol =
        session.dependenciesSymbolProvider.getClassLikeSymbolByClassId(
            ClassId.topLevel(annotationFqName),
        ) as? FirClassSymbol<*> ?: return null
    val firClass = classSymbol.fir as? FirRegularClass ?: return null
    if (firClass.classKind != ClassKind.ANNOTATION_CLASS) return null
    val primaryConstructor =
        firClass.declarations.filterIsInstance<FirConstructor>().firstOrNull { it.isPrimary }
            ?: return null
    val parameter =
        if (site.parameterName != null) {
          primaryConstructor.valueParameters.firstOrNull {
            it.name.asString() == site.parameterName
          }
        } else {
          primaryConstructor.valueParameters.getOrNull(site.parameterIndex)
        } ?: return null
    // Java-declared annotations carry a FirJavaTypeRef at this point; asking such a ref for its
    // cone type throws. No type is better than a crash, and better than a guessed one.
    val typeRef = parameter.returnTypeRef as? FirResolvedTypeRef ?: return null
    return constTypeHintFromConeType(typeRef.coneType)
  }

  // Collect missing constants from source files by analyzing imports
  private fun collectMissingConstantsFromSourceFiles(
      sourceFiles: List<KtFile>,
      session: FirSession,
      state: AbiGenState,
      readPackagesFromAst: Boolean,
      extraSourcePackages: Set<FqName> = emptySet(),
      standInIndex: StandInIndex? = null,
  ): Map<ClassId, Set<String>> {
    val missingConstants = mutableMapOf<ClassId, MutableSet<String>>()

    // Collect all packages that are defined in the source files being compiled
    // to exclude constants from those packages (they're not "missing")
    // While a file has no AST, `packageFqName` reads the PSI stub tree, which the core environment
    // then builds for that file. Loading the AST first, which the visitor below needs anyway, makes
    // the property read the package directive instead.
    val sourcePackages =
        sourceFiles
            .map { file ->
              if (readPackagesFromAst) file.node
              file.packageFqName
            }
            .toSet() + extraSourcePackages

    for (sourceFile in sourceFiles) {
      val usedConstants = mutableSetOf<String>()
      val usageSites = mutableListOf<ConstUsageSite>()
      sourceFile.accept(MissingConstantsVisitor(usedConstants, usageSites))

      // Records the annotation-parameter type for a constant we are about to synthesise. Two
      // annotations disagreeing about the type means the evidence is unusable, so the constant is
      // marked ambiguous and falls back rather than picking one arbitrarily.
      fun recordTypeHint(classId: ClassId, propertyName: String, usage: String) {
        val key = constHintKey(classId, propertyName)
        if (key in state.ambiguousConstantTypeHints) return
        val hint =
            usageSites
                .asSequence()
                .filter { it.expressionText == usage }
                .mapNotNull { resolveAnnotationParameterType(it, sourceFile, sourceFiles, session) }
                .firstOrNull() ?: return
        val existing = state.constantTypeHints[key]
        if (existing == null) {
          state.constantTypeHints[key] = hint
        } else if (existing != hint) {
          state.constantTypeHints.remove(key)
          state.ambiguousConstantTypeHints.add(key)
        }
      }

      for (importDirective in sourceFile.importDirectives) {
        val importPath = importDirective.importedFqName ?: continue
        val segments = importPath.pathSegments()
        if (segments.size < 2) continue

        val importedName = importPath.shortNameOrSpecial().asString()

        // Check if this import is used in annotations
        // usedConstants contains things like "THREAD_TAG" or "TestConstants.THREAD_TAG"
        val matchingUsages = usedConstants.filter { it.contains(importedName) }
        if (matchingUsages.isEmpty()) continue

        // Determine if this is a class import or a constant import
        // For class imports like "import pkg.Class", usages will be "Class.PROPERTY"
        // For constant imports like "import pkg.Class.CONSTANT", usages will be "CONSTANT"
        for (usage in matchingUsages) {
          if (usage.startsWith("$importedName.")) {
            // Class import: import pkg.Class, used as Class.PROPERTY
            // Extract the property name from the usage
            val propertyPath = usage.removePrefix("$importedName.")
            // propertyPath could be "PROPERTY" or "Api.PROPERTY" (nested class)
            val pathParts = propertyPath.split(".")
            val propertyName = pathParts.last()

            // Build full segments including nested class parts
            // For import other_package.enums.VersionCodes, used as VersionCodes.Api.O:
            //   segments = [other_package, enums, VersionCodes]
            //   pathParts = [Api, O]
            //   nestedClassParts = [Api] (all except the property name)
            //   fullSegments = [other_package, enums, VersionCodes, Api]
            val nestedClassParts = pathParts.dropLast(1)
            val fullSegments = segments + nestedClassParts.map { Name.identifier(it) }

            // For class imports, the full import path IS the class
            val classId = findClassIdForImportWithProperty(
                fullSegments,
                propertyName,
                session,
                sourcePackages,
                segments.size,
                standInIndex,
            )
            if (classId != null) {
              missingConstants.getOrPut(classId) { mutableSetOf() }.add(propertyName)
              recordTypeHint(classId, propertyName, usage)
            }
          } else if (usage == importedName) {
            // Constant import: import pkg.Class.CONSTANT, used as CONSTANT
            val classSegments = segments.dropLast(1)
            val classId = findClassIdForImportWithProperty(
                classSegments,
                importedName,
                session,
                sourcePackages,
                classSegments.size,
                standInIndex,
            )
            if (classId != null) {
              missingConstants.getOrPut(classId) { mutableSetOf() }.add(importedName)
              recordTypeHint(classId, importedName, usage)
            }
          }
        }
      }
    }

    return missingConstants
  }

  // Find the correct ClassId for an import path
  // For import other_package.constants.TestConstants.THREAD_TAG, segments would be
  // [other_package, constants, TestConstants] and we want ClassId(other_package.constants,
  // TestConstants)
  // Returns null if the class (or any parent class in the path) already exists in dependencies AND
  // has the property or enum entry
  @OptIn(SymbolInternals::class)
  private fun findClassIdForImportWithProperty(
      segments: List<Name>,
      propertyName: String,
      session: FirSession,
      sourcePackages: Set<FqName>,
      originalImportLength: Int,
      standInIndex: StandInIndex? = null,
  ): ClassId? {
    if (segments.size < 2) return null

    // Try different package/class splits to find if any class in the path exists in dependencies
    // For import like androidx.annotation.VisibleForTesting.Companion.PROTECTED (segments =
    // [androidx, annotation, VisibleForTesting, Companion])
    // We need to try:
    // - Package: androidx, Class: annotation (unlikely)
    // - Package: androidx.annotation, Class: VisibleForTesting (likely exists!)
    // - Package: androidx.annotation.VisibleForTesting, Class: Companion (won't exist as top-level)
    // Split 0 (root package + full nested path) finds root-packaged nested classes, and
    // no split is skipped for source packages: the dependencies provider cannot see
    // sources, so a hit always means the constant resolves from dependencies.
    var foundQualifier: ClassId? = null
    for (splitPoint in segments.size - 1 downTo 0) {
      val packageFqName = FqName.fromSegments(segments.take(splitPoint).map { it.asString() })
      val classNameParts = segments.drop(splitPoint)

      // Build the ClassId - for nested classes like VisibleForTesting.Companion,
      // we need to use the proper nested class syntax
      val topLevelClassName = classNameParts.first()
      val classId =
          if (classNameParts.size == 1) {
            ClassId(packageFqName, topLevelClassName)
          } else {
            // For nested classes, create ClassId with nested class path
            ClassId(packageFqName, FqName.fromSegments(classNameParts.map { it.asString() }), false)
          }

      val classSymbol = session.dependenciesSymbolProvider.getClassLikeSymbolByClassId(classId)
      if (classSymbol != null) {
        val firClassSymbol = classSymbol as? FirClassSymbol<*>
        if (firClassSymbol != null) {
          // Check for property with matching name
          // For const vals, also verify the initializer is resolvable (not an error expression)
          // Source-only ABI JARs may have const vals with stripped initializers
          val hasResolvableProperty =
              firClassSymbol.declarationSymbols.filterIsInstance<FirPropertySymbol>().any { prop ->
                if (prop.name.asString() != propertyName) {
                  return@any false
                }

                // If it's not a const, it's usable as-is
                if (!prop.isConst) {
                  return@any true
                }

                // For const vals from library/bytecode dependencies, trust they have valid values
                // even if the initializer is not available in FIR (bytecode doesn't preserve
                // initializer expressions, but the ConstantValue is accessible at runtime)
                if (prop.fir.isFromLibrary) {
                  return@any true
                }

                // For source-compiled const vals, check if we can actually resolve the initializer
                // Const vals from source-only ABI JARs may exist but have no evaluable value
                val initializer = prop.fir.initializer
                initializer != null &&
                    !pipeline.firMetadataSanitizer.hasErrorExpressionRecursive(initializer)
              }

          // Check for any callable with matching name (covers Java static fields)
          // Exclude FirPropertySymbol since those are already handled by hasResolvableProperty
          // above.
          // Properties with non-resolvable initializers (like TODO()) need stubs, so we must not
          // let hasCallable short-circuit the check.
          val hasCallable =
              firClassSymbol.declarationSymbols.filterIsInstance<FirCallableSymbol<*>>().any {
                it.name.asString() == propertyName && it !is FirPropertySymbol
              }

          // Also check for enum entry with matching name
          val firRegularClass = firClassSymbol.fir as? FirRegularClass
          val hasEnumEntry =
              firRegularClass != null &&
                  firRegularClass.classKind == ClassKind.ENUM_CLASS &&
                  firClassSymbol.declarationSymbols.filterIsInstance<FirEnumEntrySymbol>().any {
                    it.name.asString() == propertyName
                  }

          // For annotation classes, constants are Java static fields which may not be
          // represented as FirPropertySymbol. Trust that the constant exists if the
          // annotation class is on the classpath.
          val isAnnotationClass =
              firRegularClass != null && firRegularClass.classKind == ClassKind.ANNOTATION_CLASS

          if (hasResolvableProperty || hasCallable || hasEnumEntry || isAnnotationClass) {
            // Found a class in dependencies that has the member - no stub needed
            return null
          }

          // Check companion object for const vals
          // Companion object const vals are accessible as Class.PROPERTY in Kotlin bytecode,
          // but from source-only ABI JARs, the initializer values may be stripped.
          // We need to check if the companion has the property AND if it's resolvable.
          val companionSymbol =
              firClassSymbol.declarationSymbols.filterIsInstance<FirClassSymbol<*>>().firstOrNull {
                it.name.asString() == "Companion"
              }
          if (companionSymbol != null) {
            val hasResolvableCompanionProperty =
                companionSymbol.declarationSymbols.filterIsInstance<FirPropertySymbol>().any { prop
                  ->
                  if (prop.name.asString() != propertyName) {
                    return@any false
                  }

                  // Non-const properties in companion are usable
                  if (!prop.isConst) {
                    return@any true
                  }

                  // For const vals from library/bytecode dependencies, trust they have valid values
                  if (prop.fir.isFromLibrary) {
                    return@any true
                  }

                  // For source-compiled const vals, check if initializer is resolvable
                  val initializer = prop.fir.initializer
                  initializer != null &&
                      !pipeline.firMetadataSanitizer.hasErrorExpressionRecursive(initializer)
                }
            if (hasResolvableCompanionProperty) {
              // Found resolvable companion property - no stub needed
              return null
            }
          }
        }
        // Class exists but doesn't have the property/entry - continue probing
        if (foundQualifier == null) foundQualifier = classId
      }
    }

    // The qualifier is a class of the classpath. A constant synthesised for it would be a second,
    // top-level declaration of that name, never the member, so nothing is synthesised. The member
    // may still be inherited; the record lets a fleet run count these cases (T299538734).
    foundQualifier?.let {
      session.jvmAbiGenService.state.undeclaredConstantMembers +=
          UndeclaredConstantMember(it.asString(), propertyName)
      return null
    }

    // No class found in dependencies with the property - generate a stub using heuristic
    // Use originalImportLength to determine package/class split
    // For import other_package.enums.VersionCodes (originalImportLength=3), used as
    // VersionCodes.Api.O:
    //   segments = [other_package, enums, VersionCodes, Api] (length=4, originalImportLength=3)
    //   packageFqName should be other_package.enums (first originalImportLength-1 segments)
    //   className should be VersionCodes.Api (remaining segments)
    val packageFqName =
        FqName.fromSegments(segments.take(originalImportLength - 1).map { it.asString() })
    val classNameParts = segments.drop(originalImportLength - 1)

    // Skip if from source package or a class in a source package
    // For self-imports like "import test.PermissionType.Companion.CONST" with package "test",
    // packageFqName would be "test.PermissionType" which starts with source package "test".
    // This indicates the constant is defined in source code, not in dependencies.
    if (
        standInIndex != null &&
            classNameParts.isNotEmpty() &&
            ClassId(packageFqName, classNameParts.first()) in standInIndex.classifiers
    ) {
      return null
    }
    if (
        sourcePackages.any { sourcePackage ->
          packageFqName == sourcePackage ||
              packageFqName.asString().startsWith(sourcePackage.asString() + ".")
        }
    ) {
      return null
    }

    // Build the ClassId with potential nested class path
    val topLevelClassName = classNameParts.first()
    val baseClassId =
        if (classNameParts.size == 1) {
          ClassId(packageFqName, topLevelClassName)
        } else {
          // For nested classes, create ClassId with nested class path
          ClassId(packageFqName, FqName.fromSegments(classNameParts.map { it.asString() }), false)
        }

    // The heuristic split reads the qualifier's first `originalImportLength - 1` names as the
    // package. If those names are a class of the classpath (an imported nested class whose own
    // name the classpath lacks), the synthesised class would put a package of that name next to
    // the class, and kotlinc would bind the import to it. Refuse instead.
    val classAtPackage = classNamed(packageFqName, session)
    if (classAtPackage != null) {
      session.jvmAbiGenService.state.refusedConstants +=
          "Kosabi source-only ABI: the constant `${baseClassId.asSingleFqName()}.$propertyName` " +
              "is not available: `$packageFqName` is a class on the source-only ABI classpath " +
              "(`${classAtPackage.asString()}`), and it does not declare " +
              "`${baseClassId.relativeClassName}`. To fix, add the target that declares " +
              "`${baseClassId.asSingleFqName()}` to THIS target's `source_only_abi_deps`."
      return null
    }

    return baseClassId
  }

  /**
   * The classpath class whose qualified name is [fqName], read under every split. Only the
   * dependencies provider is asked: the session's provider includes this plugin's generated
   * classes, whose set is computed on first use and must not be read before it is filled.
   */
  private fun classNamed(fqName: FqName, session: FirSession): ClassId? {
    val segments = fqName.pathSegments()
    for (splitPoint in segments.size - 1 downTo 0) {
      val classId = ClassId(
          FqName.fromSegments(segments.take(splitPoint).map { it.asString() }),
          FqName.fromSegments(segments.drop(splitPoint).map { it.asString() }),
          false,
      )
      if (session.dependenciesSymbolProvider.getClassLikeSymbolByClassId(classId) != null) {
        return classId
      }
    }
    return null
  }

  // A frontend entry point for Kosabi.
  // Generates FIR for all the sources in the module.
  fun runFrontendForKosabi(
      environment: VfsBasedProjectEnvironment,
      configuration: CompilerConfiguration,
      sources: List<KtFile>,
      module: Module,
  ): FrontendOutputCompat = runFrontendForKosabi(environment, configuration, sources, module, null)

  internal fun runFrontendForKosabi(
      environment: VfsBasedProjectEnvironment,
      configuration: CompilerConfiguration,
      sources: List<KtFile>,
      module: Module,
      standInIndex: StandInIndex? = null,
  ): FrontendOutputCompat {
    return compileSourceFilesToAnalyzedFirViaPsi(
        sources,
        module.getModuleName(),
        module.getFriendPaths(),
        true,
        environment,
        configuration,
        standInIndex = standInIndex,
    )!!
  }

  private fun compileSourceFilesToAnalyzedFirViaPsi(
      ktFiles: List<KtFile>,
      rootModuleName: String,
      friendPaths: List<String>,
      ignoreErrors: Boolean = false,
      projectEnvironment: VfsBasedProjectEnvironment,
      configuration: CompilerConfiguration,
      standInIndex: StandInIndex? = null,
  ): FrontendOutputCompat? {

    val (librariesScope, providerAndScopeForIncrementalCompilation) =
        prepareLibrariesScopeAndIncrementalContextCompat(
            projectEnvironment,
            configuration,
            ktFiles,
        )
    val sessionsWithSources = prepareJvmSessionsCompat(
        ktFiles,
        rootModuleName,
        friendPaths,
        librariesScope,
        configuration,
        projectEnvironment,
        providerAndScopeForIncrementalCompilation,
    )

    val outputs = sessionsWithSources.map { (session, sources) ->
      val state = session.jvmAbiGenService.state
      // [deferredStandIns] holds the deferred files of one session: with several (common and
      // platform sources), the stand-ins are resolved eagerly.
      val lazyStandIns =
          configuration.get(K2JvmAbiConfigurationKeys.LAZY_STAND_INS) == true &&
              !standIns.isEmpty() &&
              sessionsWithSources.size == 1
      val extraConstantPackages =
          sources.mapNotNullTo(HashSet()) { file ->
            if (file.viewProvider.virtualFile.path in standIns.paths) file.packageFqName else null
          }
      val missingConstants = collectMissingConstantsFromSourceFiles(
          sources.filter { it.viewProvider.virtualFile.path !in standIns.paths },
          session,
          state,
          readPackagesFromAst =
              configuration.get(K2JvmAbiConfigurationKeys.AST_PACKAGE_NAMES) != false,
          extraSourcePackages = extraConstantPackages,
          standInIndex = standInIndex,
      )
      state.missingConstants.putAll(missingConstants)
      // Skip checkers - ABI generation only needs resolved types, and third-party
      // plugin checkers (like Litho K2) crash on unresolved references from stubs.
      val firFiles = session.buildFirFromKtFiles(sources).toMutableList()
      val defaultJvmDefault =
          configuration.get(K2JvmAbiConfigurationKeys.STAND_IN_JVM_DEFAULT)
              ?: configuration.languageVersionSettings.jvmDefaultMode.isEnabled
      val jvmDefaultRules =
          configuration.get(K2JvmAbiConfigurationKeys.STAND_IN_JVM_DEFAULT_PATHS).orEmpty()
      standIns.recordJvmDefaultMode(firFiles, defaultJvmDefault, jvmDefaultRules)
      val composeEmu =
          configuration.get(K2JvmAbiConfigurationKeys.ENABLE_COMPOSE_ABI_EMULATION) == true
      val skipNonAbiBodies =
          configuration.get(K2JvmAbiConfigurationKeys.SKIP_NON_ABI_BODIES) != false
      val useLazyIndex = standInIndex != null && !standInIndex.isEmpty()
      val (scopeSession, fir) =
          if (skipNonAbiBodies) {
            val scopeSession = ScopeSession()
            val sessionDeferred =
                if (lazyStandIns || useLazyIndex) {
                  DeferredResolution(
                      session,
                      scopeSession,
                      firFiles.filter { it.sourceFile?.path in standIns.paths },
                  )
                      .also { it.install() }
                } else {
                  null
                }
            if (sessionsWithSources.size == 1) {
              deferredStandIns = sessionDeferred
            }
            val lazySkeletons =
                if (useLazyIndex && sessionDeferred != null) {
                  val stubSourcePaths =
                      ktFiles
                          .filter { it.isStub() }
                          .mapTo(HashSet()) { it.viewProvider.virtualFile.path }
                  LazySkeletonSymbolProvider(
                      session = session,
                      scopeSession = scopeSession,
                      project = projectEnvironment.project,
                      fileSystems = projectEnvironment.knownFileSystems,
                      index = standInIndex!!,
                      standIns = standIns,
                      deferred = sessionDeferred,
                      firFiles = firFiles,
                      defaultJvmDefault = defaultJvmDefault,
                      jvmDefaultRules = jvmDefaultRules,
                      stubSourcePaths = stubSourcePaths,
                  )
                      .also {
                        it.markAlreadyLoaded(standIns.paths)
                        it.install()
                        sessionDeferred.onLazyPhaseRequested = { file, phase ->
                          it.advanceFileToPhase(file, phase)
                        }
                      }
                } else {
                  null
                }
            val result =
                try {
                  val resolved =
                      session.runResolutionSkippingNonAbiBodies(
                          firFiles,
                          deferred = if (sessionDeferred != null) standIns.paths else emptySet(),
                          scopeSession = scopeSession,
                          bodyReturnTypeCalculator = sessionDeferred?.returnTypeCalculator,
                          keepComposableBodies = composeEmu && COMPOSE_APPLIER_INFERENCE_SUPPORTED,
                          lazySkeletons = lazySkeletons,
                      )
                  if (lazySkeletons != null && javacReadJavaRoots.isNotEmpty()) {
                    val extraJava = lazySkeletons.loadForOwnJavaRoots(javacReadJavaRoots)
                    if (extraJava.isNotEmpty()) {
                      javacReadJavaRoots = javacReadJavaRoots + extraJava
                    }
                  }
                  if (sessionsWithSources.size > 1 && sessionDeferred != null) {
                    sessionDeferred.resolve(standIns.paths.toList())
                  }
                  if (lazySkeletons != null) {
                    lazyJavaProvidedClassNames =
                        lazyJavaProvidedClassNames + lazySkeletons.providedJavaClassNames()
                    configuration.messageCollector.report(
                        CompilerMessageSeverity.INFO,
                        "KOSABI_LAZY_SKELETONS loaded=${lazySkeletons.loadedCount} " +
                            "indexed=${lazySkeletons.indexedFileCount} " +
                            "java_loaded=${lazySkeletons.loadedJavaCount} " +
                            "java_indexed=${standInIndex!!.javaClassifiers.size} " +
                            "java_hooked=${lazySkeletons.isJavaFileManagerHooked}",
                    )
                  }
                  resolved
                } finally {
                  lazySkeletons?.close()
                }
            result
          } else {
            session.runResolution(firFiles)
          }
      // Constants are synthesised lazily during resolution, so this is the earliest point at
      // which the full set is known. Reporting here rather than in ValidationStage keeps the
      // signal even when a later phase fails.
      reportFabricatedConstants(state, configuration)
      recordStubInferredTypes(session, fir, configuration)
      reportStubbedValueClasses(session, fir, configuration)
      if (configuration.get(K2JvmAbiConfigurationKeys.INEXACT_TYPES_FILE) != null) {
        val found = findInexactTypes(session, fir, standIns.paths)
        inexactTypes += found.types
        for (failure in found.failures) {
          configuration.messageCollector.report(CompilerMessageSeverity.ERROR, failure)
          inexactTypesFailed = true
        }
      }
      moduleFrontendOutputCompat(session, scopeSession, fir)
    }

    return frontendOutputCompat(outputs)
  }

  // Only a resolved tree shows what an inferred type read, so the stage records it here and
  // ValidationStage reports it.
  private fun recordStubInferredTypes(
      session: FirSession,
      files: List<FirFile>,
      configuration: CompilerConfiguration,
  ) {
    val checkStubs = configuration.get(K2JvmAbiConfigurationKeys.STUB_INFERRED_TYPE_CHECK, false)
    val shadowing =
        if (configuration.get(K2JvmAbiConfigurationKeys.UNREADABLE_IMPLICIT_TYPES, false)) {
          configuration
              .get(K2JvmAbiConfigurationKeys.UNREADABLE_DECLARATIONS)
              ?.let(::UnreadableShadowing)
        } else {
          null
        }
    if (!checkStubs && shadowing == null) return
    pipeline.repairLog.stubInferredTypes +=
        findStubInferredTypes(session, files, standIns.paths, checkStubs, shadowing)
  }

  // Unconditional once the build lists its siblings' value classes: a stub in place of a value
  // class changes JVM names and descriptors, so no validation mode may let it through.
  private fun reportStubbedValueClasses(
      session: FirSession,
      files: List<FirFile>,
      configuration: CompilerConfiguration,
  ) {
    val valueClasses = configuration.get(K2JvmAbiConfigurationKeys.STUBBED_VALUE_CLASSES) ?: return
    // Stand-in sources declare siblings' classes; nothing of theirs reaches this module's ABI.
    val normalizedStandIns =
        standIns.paths.mapTo(HashSet()) { java.io.File(it).absoluteFile.normalize().path }
    val own = files.filter { f ->
      val path = f.sourceFile?.path ?: return@filter true
      java.io.File(path).absoluteFile.normalize().path !in normalizedStandIns
    }
    for (message in findStubbedValueClasses(session, own, valueClasses)) {
      configuration.messageCollector.report(CompilerMessageSeverity.ERROR, message)
    }
  }

  private fun reportFabricatedConstants(state: AbiGenState, configuration: CompilerConfiguration) {
    for (message in state.refusedConstants) {
      configuration.messageCollector.report(CompilerMessageSeverity.ERROR, message)
    }
    pipeline.repairLog.undeclaredConstantMembers.addAll(state.undeclaredConstantMembers)
    // INFO never fails a build under `-Werror`; the KOSABI_ prefix keeps the lines greppable.
    for (member in state.undeclaredConstantMembers) {
      configuration.messageCollector.report(
          CompilerMessageSeverity.INFO,
          "KOSABI_UNDECLARED_CONSTANT_MEMBER class=`${member.classId}` member=`${member.name}`: " +
              "the class is on the source-only ABI classpath and declares no such property, " +
              "field or enum entry, so no constant was synthesised.",
      )
    }
    if (state.fabricatedConstants.isEmpty()) return
    pipeline.repairLog.fabricatedConstants.addAll(state.fabricatedConstants)

    // A fabricated constant is never correct under any policy: the placeholder cannot match the
    // real declaration, so this runs unconditionally rather than behind `abiValidationMode`.
    // A draft ABI only serves consumers' signature resolution; see `ValidationStage.validate`.
    val severity =
        if (configuration.get(K2JvmAbiConfigurationKeys.DRAFT, false)) {
          CompilerMessageSeverity.WARNING
        } else {
          CompilerMessageSeverity.ERROR
        }
    for (constant in state.fabricatedConstants) {
      configuration.messageCollector.report(
          severity,
          "Kosabi source-only ABI: the value of constant `${constant.classId}.${constant.name}` " +
              "is not available, because no target on the source-only ABI classpath declares it. " +
              "A placeholder of type `${constant.emittedType}` " +
              "(${if (constant.typeSource == ConstTypeSource.ANNOTATION_PARAMETER)
                  "type taken from the annotation parameter it is passed to"
                else "type unknown, assumed String"}) " +
              "was emitted instead, so this ABI does not match a class-ABI build. " +
              "To fix, add the target that declares the constant to THIS target's " +
              "`source_only_abi_deps`.",
      )
    }
  }
}

class AbiGenFirExtensionRegistrar() : FirExtensionRegistrar() {
  override fun ExtensionRegistrarContext.configurePlugin() {
    +{ session: FirSession -> MissingConstantDeclarationGenerationExtension(session) }
    +JvmAbiGenService.getFactory()
  }
}

@OptIn(ExperimentalTopLevelDeclarationsGenerationApi::class)
class MissingConstantDeclarationGenerationExtension(
    session: FirSession,
) : FirDeclarationGenerationExtension(session) {

  override fun getTopLevelClassIds(): Set<ClassId> {
    val missingConstants = session.jvmAbiGenService.state.missingConstants
    return missingConstants.keys.toSet()
  }

  override fun getTopLevelCallableIds(): Set<CallableId> {
    val missingConstants = session.jvmAbiGenService.state.missingConstants
    return missingConstants
        .flatMap { (classId, constants) ->
          constants.map { constantName -> CallableId(classId, Name.identifier(constantName)) }
        }
        .toSet()
  }

  override fun generateTopLevelClassLikeDeclaration(classId: ClassId): FirClassLikeSymbol<*>? {
    val missingConstants = session.jvmAbiGenService.state.missingConstants

    if (classId !in missingConstants) {
      return null
    }

    val createdClass = createTopLevelClass(classId, JvmAbiGenPlugin, ClassKind.OBJECT)
    createdClass.replaceStatus(
        FirResolvedDeclarationStatusImpl(
            Visibilities.Public,
            Modality.FINAL,
            EffectiveVisibility.Public,
        )
            .apply { isStatic = true },
    )
    return createdClass.symbol
  }

  @OptIn(SymbolInternals::class)
  override fun getCallableNamesForClass(
      classSymbol: FirClassSymbol<*>,
      context: MemberGenerationContext,
  ): Set<Name> {
    val classId = classSymbol.classId
    val state = session.jvmAbiGenService.state

    // Existing code for missing constants
    val missingConstants = state.missingConstants
    val constantNames =
        (missingConstants[classId] ?: emptySet()).map { Name.identifier(it) }.toSet()

    // Detect methods from internal interfaces
    val internalMethodNames = mutableSetOf<Name>()
    val classDecl = classSymbol.fir as? FirRegularClass

    if (classDecl != null) {
      // Check if this class is public
      val classVisibility = classDecl.status.visibility
      if (classVisibility == Visibilities.Public || classVisibility == Visibilities.Protected) {
        // Members the class already inherits need no generated forwarder: the fake
        // override carries them into the ABI (materialized when the supertype is
        // stripped). Generating a second declaration lists the signature twice in
        // metadata and makes consumer overload resolution ambiguous. Keyed by
        // erased signature, not (name, arity): overloads that differ only in
        // parameter types are distinct members, and suppressing one for the
        // other drops a genuinely distinct signature from the ABI.
        fun erasedSignatureKey(
            member: FirNamedFunctionCompat,
        ): Triple<String, Int, List<String>>? {
          val params = mutableListOf<String>()
          for (param in member.valueParameters) {
            val cone = (param.returnTypeRef as? FirResolvedTypeRef)?.coneType ?: return null
            params.add(
                if (cone is ConeClassLikeType) cone.lookupTag.classId.asString()
                else cone.toString(),
            )
          }
          return Triple(member.name.asString(), member.valueParameters.size, params)
        }
        val inheritedMembers = mutableSetOf<Triple<String, Int, List<String>>>()
        for (superTypeRef in classDecl.superTypeRefs) {
          val superCone =
              (superTypeRef as? FirResolvedTypeRef)?.coneType as? ConeClassLikeType ?: continue
          val superSymbol =
              session.symbolProvider.getClassLikeSymbolByClassId(superCone.lookupTag.classId)
                  as? FirClassSymbol<*> ?: continue
          val superDecl = superSymbol.fir as? FirRegularClass ?: continue
          // Only direct supertypes: a member inherited transitively through a
          // stripped intermediate is NOT materialized into the class (the
          // stripper only materializes fake overrides matching a direct
          // stripped supertype's declared signatures), so suppressing its
          // forwarder leaves a hole the consumer cannot resolve. The forwarder
          // stays load-bearing there.
          for (member in superDecl.declarations) {
            if (member is FirNamedFunctionCompat) {
              val visibility = member.status.visibility
              if (visibility == Visibilities.Public || visibility == Visibilities.Protected) {
                erasedSignatureKey(member)?.let(inheritedMembers::add)
              }
            }
          }
        }
        // Find internal interface supertypes
        val interfaceMethodInfos = mutableListOf<InterfaceMethodInfo>()

        for (superTypeRef in classDecl.superTypeRefs) {
          val coneType =
              (superTypeRef as? FirResolvedTypeRef)?.coneType as? ConeClassLikeType ?: continue
          val superClassId = coneType.lookupTag.classId
          val superSymbol =
              session.symbolProvider.getClassLikeSymbolByClassId(superClassId) as? FirClassSymbol<*>
                  ?: continue
          val superClass = superSymbol.fir as? FirRegularClass ?: continue

          // Check if interface is internal/private
          val superVisibility = superClass.status.visibility
          val isInternal =
              superVisibility != Visibilities.Public && superVisibility != Visibilities.Protected

          if (isInternal && superClass.classKind == ClassKind.INTERFACE) {
            // Collect methods from this internal interface
            for (decl in superClass.declarations) {
              if (decl is FirNamedFunctionCompat) {
                val visibility = decl.status.visibility
                if (visibility == Visibilities.Public || visibility == Visibilities.Protected) {
                  // Check if method is not already declared in the class
                  val declKey = erasedSignatureKey(decl)
                  val alreadyDeclaredInClass =
                      declKey != null &&
                          classDecl.declarations.any {
                            it is FirNamedFunctionCompat && erasedSignatureKey(it) == declKey
                          }

                  // For enums, also check if method is overridden in any enum entry
                  val alreadyDeclaredInEnumEntry =
                      declKey != null &&
                          classDecl.classKind == ClassKind.ENUM_CLASS &&
                          classDecl.declarations.any { entry ->
                            if (entry is FirEnumEntry) {
                              val entryInit = entry.initializer as? FirAnonymousObjectExpression
                              entryInit?.anonymousObject?.declarations?.any {
                                it is FirNamedFunctionCompat && erasedSignatureKey(it) == declKey
                              } ?: false
                            } else {
                              false
                            }
                          }

                  val alreadyDeclared = alreadyDeclaredInClass || alreadyDeclaredInEnumEntry
                  val alreadyInherited = declKey != null && declKey in inheritedMembers
                  if (!alreadyDeclared && !alreadyInherited) {
                    // Java-loaded members carry FirJavaTypeRef, whose cone type throws;
                    // without readable types no forwarder can be synthesised, so skip.
                    val returnType =
                        (decl.returnTypeRef as? FirResolvedTypeRef)?.coneType ?: continue
                    val valueParameters = mutableListOf<Pair<Name, ConeKotlinType>>()
                    var typesReadable = true
                    for (param in decl.valueParameters) {
                      val paramType =
                          (param.returnTypeRef as? FirResolvedTypeRef)?.coneType
                              ?: run {
                                typesReadable = false
                                break
                              }
                      valueParameters.add(param.name to paramType)
                    }
                    if (!typesReadable) continue
                    internalMethodNames.add(decl.name)
                    interfaceMethodInfos.add(
                        InterfaceMethodInfo(
                            name = decl.name,
                            returnType = returnType,
                            valueParameters = valueParameters,
                            modality = decl.status.modality ?: Modality.OPEN,
                        ),
                    )
                  }
                }
              }
            }
          }
        }

        // Store for later generation
        if (interfaceMethodInfos.isNotEmpty()) {
          state.internalInterfaceMethods[classId] = interfaceMethodInfos.toMutableList()
        }
      }
    }

    return constantNames + internalMethodNames
  }

  override fun generateProperties(
      callableId: CallableId,
      context: MemberGenerationContext?,
  ): List<FirPropertySymbol> {
    val owner = context?.owner ?: return emptyList()
    val classId = callableId.classId ?: return emptyList()

    val missingConstants = session.jvmAbiGenService.state.missingConstants
    val constantsForClass = missingConstants[classId] ?: return emptyList()

    val constantName = callableId.callableName.asString()
    if (constantName !in constantsForClass) {
      return emptyList()
    }

    return listOf(generateConstantProperty(constantName, owner))
  }

  override fun generateFunctions(
      callableId: CallableId,
      context: MemberGenerationContext?,
  ): List<FirNamedFunctionSymbol> {
    val owner = context?.owner ?: return emptyList()
    val classId = callableId.classId ?: return emptyList()

    val state = session.jvmAbiGenService.state
    val methodInfos = state.internalInterfaceMethods[classId] ?: return emptyList()

    val methodName = callableId.callableName
    val methodInfo = methodInfos.find { it.name == methodName } ?: return emptyList()

    // Generate the function using the plugin utility
    val function = createMemberFunction(
        owner,
        JvmAbiGenPlugin,
        methodName,
        methodInfo.returnType,
    ) {
      // Add value parameters
      for ((paramName, paramType) in methodInfo.valueParameters) {
        valueParameter(paramName, paramType)
      }
    }

    // Set status: public; final only for enum implementations (which cannot be
    // overridden), otherwise the interface member's modality so overridable
    // forwarders stay non-final like the class ABI. An abstract interface member
    // becomes an OPEN implementation.
    val isEnumOwner = (owner as? FirRegularClass)?.classKind == ClassKind.ENUM_CLASS
    val modality =
        when {
          isEnumOwner -> Modality.FINAL
          methodInfo.modality == Modality.ABSTRACT -> Modality.OPEN
          else -> methodInfo.modality
        }
    function.replaceStatus(
        FirResolvedDeclarationStatusImpl(
            Visibilities.Public,
            modality,
            EffectiveVisibility.Public,
        ),
    )

    return listOf(function.symbol)
  }

  override fun hasPackage(packageFqName: FqName): Boolean {
    val missingConstants = session.jvmAbiGenService.state.missingConstants

    // Return true for any package that contains classes we're generating
    return missingConstants.keys.any { classId -> classId.packageFqName == packageFqName }
  }

  /**
   * Synthesises a constant whose declaring class is not on the source-only ABI classpath.
   *
   * The real value is unrecoverable here by construction: the constant is being synthesised
   * precisely because nothing on the classpath declares it, and Kosabi never reads the provider's
   * sources. Only a placeholder can be emitted, so any constant reaching this function makes the
   * resulting ABI differ from a class-ABI build. The correct repair is to put the declaring target
   * on the consuming target's source-only ABI classpath, by adding it to that target's
   * `source_only_abi_deps`; this function only limits the damage in the meantime and records it for
   * [AbiGenRepairLog].
   *
   * The type, unlike the value, is often recoverable - see [resolveAnnotationParameterType]. Using
   * it matters: emitting `String` for an `Int` constant makes constant evaluation fail outright
   * (`ClassCastException` in `IrConstAnnotationTransformer`) rather than merely produce a wrong
   * number.
   */
  private fun generateConstantProperty(
      constantName: String,
      owner: FirClassSymbol<*>,
  ): FirPropertySymbol {
    val state = session.jvmAbiGenService.state
    val key = constHintKey(owner.classId, constantName)
    val hint = state.constantTypeHints[key]

    val property = createMemberProperty(
        owner,
        JvmAbiGenPlugin,
        Name.identifier(constantName),
        hint?.coneType(session) ?: session.builtinTypes.stringType.coneType,
    )
    property.replaceStatus(
        FirResolvedDeclarationStatusImpl(
            Visibilities.Public,
            Modality.FINAL,
            EffectiveVisibility.Public,
        )
            .apply { isConst = true },
    )
    property.replaceInitializer(
        buildLiteralExpression(
            source = null,
            kind = hint?.constantValueKind ?: ConstantValueKind.String,
            value = hint?.placeholderValue ?: "",
            setType = true,
        ),
    )

    state.fabricatedConstants.add(
        FabricatedConstant(
            classId = owner.classId.asString(),
            name = constantName,
            emittedType = hint?.typeName ?: "String",
            typeSource =
                if (hint != null) ConstTypeSource.ANNOTATION_PARAMETER
                else ConstTypeSource.ASSUMED_STRING,
        ),
    )
    return property.symbol
  }
}

/** A constant type Kosabi is able to synthesise a placeholder literal for. */
enum class ConstTypeHint(
    val typeName: String,
    val constantValueKind: ConstantValueKind,
    val placeholderValue: Any,
) {
  BOOLEAN("Boolean", ConstantValueKind.Boolean, false),
  BYTE("Byte", ConstantValueKind.Byte, 0.toByte()),
  SHORT("Short", ConstantValueKind.Short, 0.toShort()),
  INT("Int", ConstantValueKind.Int, 0),
  LONG("Long", ConstantValueKind.Long, 0L),
  FLOAT("Float", ConstantValueKind.Float, 0.0f),
  DOUBLE("Double", ConstantValueKind.Double, 0.0),
  CHAR("Char", ConstantValueKind.Char, '\u0000'),
  STRING("String", ConstantValueKind.String, "");

  fun coneType(session: FirSession): ConeKotlinType =
      when (this) {
        BOOLEAN -> session.builtinTypes.booleanType.coneType
        BYTE -> session.builtinTypes.byteType.coneType
        SHORT -> session.builtinTypes.shortType.coneType
        INT -> session.builtinTypes.intType.coneType
        LONG -> session.builtinTypes.longType.coneType
        FLOAT -> session.builtinTypes.floatType.coneType
        DOUBLE -> session.builtinTypes.doubleType.coneType
        CHAR -> session.builtinTypes.charType.coneType
        STRING -> session.builtinTypes.stringType.coneType
      }

  companion object {
    fun bySimpleName(name: String): ConstTypeHint? = entries.firstOrNull { it.typeName == name }
  }
}

/**
 * [items] in the order the compiler analyzes its source files: sorted by path, whatever order the
 * arguments list them in, unless [dontSortSourceFiles] (`-Xdont-sort-source-files`). Resolution can
 * depend on that order: the status of an `actual` built-in class of the stdlib (`jvm/builtins`)
 * must be resolved before a class inheriting it through a Java class is (`ListBuilder` through
 * `java.util.AbstractList`).
 */
internal fun <T> sortedAsTheCompilerReads(
    items: List<T>,
    dontSortSourceFiles: Boolean,
    path: (T) -> String,
): List<T> = if (dontSortSourceFiles) items else items.sortedBy(path)

internal fun constHintKey(classId: ClassId, constantName: String): String =
    "${classId.asString()}.$constantName"

/**
 * Maps a type as written in source to a constant kind.
 *
 * Array types are unwrapped once because no constant can itself be an array - an array-typed
 * annotation parameter is always fed element-wise. Anything not recognised (a typealias, an enum, a
 * generic) yields null so the caller falls back instead of guessing.
 */
internal fun constTypeHintFromTypeText(typeText: String?): ConstTypeHint? {
  var text = typeText?.trim()?.removeSuffix("?")?.trim() ?: return null
  if (text.endsWith(">")) {
    val open = text.indexOf('<')
    if (open <= 0) return null
    if (text.take(open).substringAfterLast('.') != "Array") return null
    text = text.substring(open + 1, text.length - 1).removePrefix("out ").trim()
  }
  val simpleName = text.substringAfterLast('.').removeSuffix("?").trim()
  ConstTypeHint.bySimpleName(simpleName)?.let {
    return it
  }
  return when (simpleName) {
    "BooleanArray" -> ConstTypeHint.BOOLEAN
    "ByteArray" -> ConstTypeHint.BYTE
    "ShortArray" -> ConstTypeHint.SHORT
    "IntArray" -> ConstTypeHint.INT
    "LongArray" -> ConstTypeHint.LONG
    "FloatArray" -> ConstTypeHint.FLOAT
    "DoubleArray" -> ConstTypeHint.DOUBLE
    "CharArray" -> ConstTypeHint.CHAR
    else -> null
  }
}

/** FIR counterpart of [constTypeHintFromTypeText], for annotations coming from dependencies. */
internal fun constTypeHintFromConeType(type: ConeKotlinType): ConstTypeHint? {
  val classId = (type as? ConeClassLikeType)?.lookupTag?.classId ?: return null
  val fqName = classId.asFqNameString()
  if (fqName == "kotlin.Array") {
    val elementType =
        (type.typeArguments.firstOrNull() as? ConeKotlinTypeProjection)?.type ?: return null
    return constTypeHintFromConeType(elementType)
  }
  return constTypeHintFromTypeText(fqName.takeIf { it.startsWith("kotlin.") })
}

class JvmAbiGenService(session: FirSession, state: AbiGenState) :
    FirExtensionSessionComponent(session) {
  companion object {
    fun getFactory(): Factory {
      return Factory { JvmAbiGenService(it, AbiGenState()) }
    }
  }

  val state: AbiGenState = state
}

class AbiGenState {
  val missingConstants: MutableMap<ClassId, Set<String>> = mutableMapOf()

  /**
   * Declared type of each synthesised constant, keyed by [constHintKey], recovered from the
   * annotation parameter it is passed to. Absent means the type could not be established.
   */
  val constantTypeHints: MutableMap<String, ConstTypeHint> = mutableMapOf()

  /** Constants whose usages disagreed about the type; treated the same as having no hint. */
  val ambiguousConstantTypeHints: MutableSet<String> = mutableSetOf()

  /** Errors for constants that cannot be synthesised without a wrong class name. */
  val refusedConstants: MutableSet<String> = linkedSetOf()

  /** Constants whose qualifier is a classpath class that does not declare them. */
  val undeclaredConstantMembers: MutableSet<UndeclaredConstantMember> = linkedSetOf()

  /** Every constant synthesised during this compilation. See [AbiGenRepairLog]. */
  val fabricatedConstants: MutableList<FabricatedConstant> = mutableListOf()
  // Track methods from internal interfaces that need to be generated for classes
  // Key: owning class's ClassId, Value: List of interface method details
  val internalInterfaceMethods: MutableMap<ClassId, MutableList<InterfaceMethodInfo>> =
      mutableMapOf()
}

/**
 * The package parts that the backend registered (`FileClassLowering`, for the compiler's own module
 * mapping), restricted to the classes of [outputs]: the parts of the stand-in sources and of the
 * classes the ABI drops are not the module's.
 */
private fun ownPackageParts(
    registry: PackagePartRegistry,
    outputs: List<AbiValidationOutputFile>,
): Map<String, PackageParts> {
  val classes =
      outputs
          .filter { it.relativePath.endsWith(".class") }
          .mapTo(HashSet()) { it.relativePath.removeSuffix(".class") }
  return registry.parts.values.associate { registered ->
    registered.packageFqName to
        PackageParts(registered.packageFqName).apply {
          for (part in registered.parts) {
            if (part in classes) addPart(part, registered.getMultifileFacadeName(part))
          }
        }
  }
}

val FirSession.jvmAbiGenService: JvmAbiGenService by FirSession.sessionComponentAccessor()

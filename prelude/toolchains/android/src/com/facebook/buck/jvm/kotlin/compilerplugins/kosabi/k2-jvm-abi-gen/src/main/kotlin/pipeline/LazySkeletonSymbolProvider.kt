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
import java.nio.ByteBuffer
import java.nio.channels.FileChannel
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardOpenOption
import java.util.ArrayDeque
import java.util.Collections
import java.util.EnumMap
import java.util.IdentityHashMap
import org.jetbrains.kotlin.KtInMemoryTextSourceFile
import org.jetbrains.kotlin.com.intellij.openapi.project.Project
import org.jetbrains.kotlin.com.intellij.openapi.vfs.VirtualFileSystem
import org.jetbrains.kotlin.descriptors.ClassKind
import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.SessionConfiguration
import org.jetbrains.kotlin.fir.declarations.DirectDeclarationsAccess
import org.jetbrains.kotlin.fir.declarations.FirDeclaration
import org.jetbrains.kotlin.fir.declarations.FirFile
import org.jetbrains.kotlin.fir.declarations.FirRegularClass
import org.jetbrains.kotlin.fir.declarations.FirResolvePhase
import org.jetbrains.kotlin.fir.lightTree.LightTree2Fir
import org.jetbrains.kotlin.fir.moduleData
import org.jetbrains.kotlin.fir.resolve.ScopeSession
import org.jetbrains.kotlin.fir.resolve.providers.FirSymbolNamesProvider
import org.jetbrains.kotlin.fir.resolve.providers.FirSymbolProvider
import org.jetbrains.kotlin.fir.resolve.providers.FirSymbolProviderInternals
import org.jetbrains.kotlin.fir.resolve.providers.firProvider
import org.jetbrains.kotlin.fir.resolve.providers.impl.FirCachingCompositeSymbolProvider
import org.jetbrains.kotlin.fir.resolve.providers.impl.FirProviderImpl
import org.jetbrains.kotlin.fir.resolve.providers.symbolProvider
import org.jetbrains.kotlin.fir.resolve.transformers.FirGlobalResolveProcessor
import org.jetbrains.kotlin.fir.resolve.transformers.FirTransformerBasedResolveProcessor
import org.jetbrains.kotlin.fir.resolve.transformers.createCompilerProcessorByPhase
import org.jetbrains.kotlin.fir.session.sourcesToPathsMapper
import org.jetbrains.kotlin.fir.symbols.impl.FirCallableSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirClassLikeSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirClassSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirNamedFunctionSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirPropertySymbol
import org.jetbrains.kotlin.fir.withFileAnalysisExceptionWrapping
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name
import org.jetbrains.kotlin.toSourceLinesMapping

/**
 * FIR-driven lazy [FirSymbolProvider] over body-stripped dependency API skeletons ([StandInIndex]).
 *
 * Installed at index 0 of the session's [FirCachingCompositeSymbolProvider], immediately ahead of
 * `FirProviderImpl$SymbolProvider`. When FIR looks up a `ClassId` or top-level `(package, name)`
 * that is neither already in `FirProviderImpl` nor provided by a real (non-stub) classpath
 * provider, this provider lazily parses only the matching skeleton `.kt` file(s), builds their
 * `FirFile` (which records them in `FirProviderImpl`), catches them up in lockstep wavefront order
 * through the current FIR phase (skipping `IMPLICIT_TYPES_BODY_RESOLVE` and `BODY_RESOLVE`, which
 * stay deferred to [DeferredResolution]), and returns `null` / adds nothing so
 * `FirProviderImpl$SymbolProvider` serves the freshly recorded symbols as the single source of
 * truth.
 *
 * `hasPackage` and `symbolNamesProvider` answer in O(1) directly from [StandInIndex] without
 * parsing or loading any skeleton file, so unused or body-only imports load zero files.
 */
internal class LazySkeletonSymbolProvider(
    session: FirSession,
    private val scopeSession: ScopeSession,
    private val project: Project,
    private val fileSystems: List<VirtualFileSystem>,
    private val index: StandInIndex,
    private val standIns: StandInSources,
    private val deferred: DeferredResolution,
    private val firFiles: MutableList<FirFile>,
    private val defaultJvmDefault: Boolean,
    private val jvmDefaultRules: List<Pair<String, Boolean>>,
    private val stubSourcePaths: Set<String> = emptySet(),
) : FirSymbolProvider(session) {

  private val firProvider: FirProviderImpl? = session.firProvider as? FirProviderImpl
  private val lightTree2Fir: LightTree2Fir? = firProvider?.let {
    LightTree2Fir(session, it.kotlinScopeProvider, diagnosticsReporter = null)
  }

  /** Real (non-source) providers from the original composite; checked so real jars always win. */
  private var realClasspathProviders: List<FirSymbolProvider> = emptyList()

  /**
   * Per-package subset of [realClasspathProviders] whose `hasPackage(pkg)` is true, avoiding
   * repeated bypass/reflection probes for sibling packages absent from the real classpath.
   */
  private val realProvidersByPackage = HashMap<FqName, List<FirSymbolProvider>>()

  /**
   * Re-entrancy-safe pool of reusable stateless [FirTransformerBasedResolveProcessor]s per phase.
   */
  private val processorPools = EnumMap<
      FirResolvePhase,
      ArrayDeque<FirTransformerBasedResolveProcessor>,
  >(
      FirResolvePhase::class.java,
  )

  private val sortedJvmDefaultRules: List<Pair<String, Boolean>> =
      jvmDefaultRules.sortedByDescending {
        it.first.length
      }

  /** Lazy sibling `.java` provider installed alongside this provider when Java entries exist. */
  private var lazyJavaProvider: LazyJavaStandInSymbolProvider? = null

  private val loadedPaths = HashSet<String>()
  private val resolvedOuterClasses = HashSet<ClassId>()
  private val resolvedFunctions = HashSet<Pair<FqName, Name>>()
  private val resolvedProperties = HashSet<Pair<FqName, Name>>()
  private val allLoadedFiles = ArrayList<FirFile>()
  private val eagerTypeFiles = Collections.newSetFromMap(IdentityHashMap<FirFile, Boolean>())
  private val pendingEagerTypeFiles = ArrayDeque<FirFile>()
  private val completedPhase = IdentityHashMap<FirFile, FirResolvePhase>()
  private val inProgressPhase = IdentityHashMap<FirFile, FirResolvePhase>()
  private val pendingByPhase =
      java.util.EnumMap<FirResolvePhase, ArrayList<FirFile>>(FirResolvePhase::class.java).apply {
        for (phase in EAGER_CATCH_UP_PHASES) put(phase, ArrayList())
      }

  /** Outer phase currently running in `runResolutionSkippingNonAbiBodies`. */
  var currentPhase: FirResolvePhase = FirResolvePhase.RAW_FIR

  /** Active catch-up phase when recursively loading dependencies of a skeleton file. */
  private var catchingUpPhase: FirResolvePhase? = null

  /** Nesting depth of active [catchUpLoadedFiles] frames. */
  private var catchUpDepth: Int = 0

  /** Number of skeleton files actually parsed and loaded into FIR during this compilation. */
  val loadedCount: Int
    get() = allLoadedFiles.size

  val indexedFileCount: Int
    get() = index.indexedFileCount

  /** Number of sibling `.java` files actually parsed on demand during FIR analysis. */
  val loadedJavaCount: Int
    get() = lazyJavaProvider?.loadedCount ?: 0

  /** Whether the sibling `.java` file-manager hook is active for cross-Java PSI resolution. */
  val isJavaFileManagerHooked: Boolean
    get() = lazyJavaProvider?.isFileManagerHooked ?: false

  /** Dot-separated binary names of sibling Java classes provided lazily. */
  fun providedJavaClassNames(): Set<String> = lazyJavaProvider?.providedClassNames().orEmpty()

  private val packChannels = HashMap<String, FileChannel>()

  /** Closes any open `skeletons.pack` channels opened during lazy skeleton loading. */
  fun close() {
    for (ch in packChannels.values) {
      runCatching { ch.close() }
    }
    packChannels.clear()
  }

  /** Pre-populates [loadedPaths] with any eager stand-ins already present in the compilation. */
  fun markAlreadyLoaded(paths: Collection<String>) {
    loadedPaths.addAll(paths)
  }

  /** Whether [file] was loaded lazily by this provider. */
  fun isLazySkeleton(file: FirFile): Boolean = file in completedPhase

  /**
   * Whether [file] contains an `annotation class` or `value`/`inline` class that CLI readers
   * (`computeIsTypeUseAnnotationClass`, `computeValueClassRepresentation`) inspect directly without
   * calling `lazyResolveToPhase`, so it must not defer `TYPES`..`ANNOTATION_ARGUMENTS`.
   */
  fun needsEagerTypeResolution(file: FirFile): Boolean = file in eagerTypeFiles

  /** Whether [file] has already completed [phase] (either via catch-up or the outer loop). */
  fun hasCompletedPhase(file: FirFile, phase: FirResolvePhase): Boolean {
    val done = completedPhase[file] ?: return false
    return done >= phase
  }

  /**
   * Advances a single lazily loaded skeleton [file] on demand up through [targetPhase] (capped at
   * `ANNOTATION_ARGUMENTS`). Any new skeleton files loaded re-entrantly while resolving [file]
   * still stop at [EAGER_CATCH_UP_MAX], preventing depth-∞ transitive `TYPES` cascades.
   */
  fun advanceFileToPhase(file: FirFile, targetPhase: FirResolvePhase) {
    val done = completedPhase[file] ?: return
    val effectiveTarget = minOf(targetPhase, FirResolvePhase.ANNOTATION_ARGUMENTS)
    if (done >= effectiveTarget) return
    if (file in inProgressPhase) return
    val prevCatchingUp = catchingUpPhase
    val skipExpectActual = session.moduleData.dependsOnDependencies.isEmpty()
    try {
      for (phase in ALL_CATCH_UP_PHASES) {
        if (phase > effectiveTarget) break
        val currentDone = completedPhase[file] ?: FirResolvePhase.RAW_FIR
        if (phase <= currentDone) continue
        if (file in inProgressPhase) break
        if (skipExpectActual && phase == FirResolvePhase.EXPECT_ACTUAL_MATCHING) {
          completedPhase[file] = phase
          continue
        }
        inProgressPhase[file] = phase
        catchingUpPhase = minOf(phase, EAGER_CATCH_UP_MAX)
        try {
          runPhase(listOf(file), phase)
          completedPhase[file] = phase
        } finally {
          inProgressPhase.remove(file)
        }
      }
    } finally {
      catchingUpPhase = prevCatchingUp
    }
    if (catchUpDepth == 0 && currentPhase > EAGER_CATCH_UP_MAX) {
      drainPendingEagerTypeFiles()
    }
  }

  fun drainPendingEagerTypeFiles() {
    val eagerTarget = minOf(currentPhase, FirResolvePhase.ANNOTATION_ARGUMENTS)
    while (pendingEagerTypeFiles.isNotEmpty()) {
      val f = pendingEagerTypeFiles.removeFirst()
      advanceFileToPhase(f, eagerTarget)
    }
  }

  /**
   * Synthesizes a minimal Java stub source for a sibling Kotlin class [outer] so IntelliJ Java PSI
   * (`PsiClassType.resolveGenerics`) inside sibling `.java` files resolves the exact `ClassId` and
   * generic type parameter arity before `JavaTypeConversion` hands it back to Kotlin FIR.
   */
  @OptIn(DirectDeclarationsAccess::class)
  private fun describeClassForJavaPsi(outer: ClassId): String? {
    val entries = index.classifiers[outer] ?: return null
    if (outer !in resolvedOuterClasses) {
      resolvedOuterClasses += outer
      ensureLoaded(entries)
    }
    val decl = firProvider?.getFirClassifierByFqName(outer) as? FirRegularClass ?: return null
    val sb = StringBuilder(128)
    val pkg = outer.packageFqName.asString()
    if (pkg.isNotEmpty()) {
      sb.append("package ").append(pkg).append(";\n")
    }
    appendJavaStubClass(sb, decl, isTopLevel = true)
    return sb.toString()
  }

  @OptIn(DirectDeclarationsAccess::class)
  private fun appendJavaStubClass(
      sb: StringBuilder,
      cls: FirRegularClass,
      isTopLevel: Boolean,
  ) {
    val name = cls.name.asString()
    if (name.isEmpty() || !Character.isJavaIdentifierStart(name[0])) return
    sb.append(if (isTopLevel) "public " else "public static ")
    val kind = cls.classKind
    when (kind) {
      ClassKind.INTERFACE -> sb.append("interface ")
      ClassKind.ENUM_CLASS -> sb.append("enum ")
      ClassKind.ANNOTATION_CLASS -> sb.append("@interface ")
      else -> sb.append("class ")
    }
    sb.append(name)
    val tpCount = cls.typeParameters.size
    if (tpCount > 0 && kind != ClassKind.ENUM_CLASS && kind != ClassKind.ANNOTATION_CLASS) {
      sb.append('<')
      for (i in 0 until tpCount) {
        if (i > 0) sb.append(", ")
        sb.append('T').append(i)
      }
      sb.append('>')
    }
    sb.append(" {\n")
    if (kind == ClassKind.ENUM_CLASS) {
      sb.append("  ;\n")
    }
    if (kind == ClassKind.OBJECT) {
      sb.append("  public static final ").append(name).append(" INSTANCE = null;\n")
    }
    for (member in cls.declarations) {
      if (member is FirRegularClass) {
        appendJavaStubClass(sb, member, isTopLevel = false)
      }
    }
    sb.append("}\n")
  }

  /**
   * Loads sibling Kotlin skeletons referenced by the module's own `.java` files (and the transitive
   * closure of sibling `.java` files they import) so `StandInSources.javaReferencedPaths` emits
   * their `.class` files into `standInClassesDir` for `javac`. Returns all sibling `.java` paths
   * visited in that closure.
   */
  fun loadForOwnJavaRoots(javaRoots: Collection<String>): List<String> {
    if (javaRoots.isEmpty()) return emptyList()
    val toLoad = LinkedHashMap<String, StandInIndex.Entry>()
    val visitedJava = HashSet<String>()
    val siblingJava = ArrayList<String>()
    val javaQueue = ArrayDeque<File>()
    fun queueKt(entries: List<StandInIndex.Entry>?) {
      if (entries == null) return
      for (e in entries) toLoad.putIfAbsent(e.skeletonPath, e)
    }
    fun enqueueSiblingJava(classId: ClassId) {
      val path = index.javaClassifiers[classId] ?: return
      if (visitedJava.add(path)) {
        siblingJava += path
        val f = File(path)
        if (f.isFile) javaQueue.add(f)
      }
    }
    for (root in javaRoots) {
      File(root)
          .walk()
          .filter { it.isFile && it.name.endsWith(".java") }
          .forEach { f ->
            if (visitedJava.add(f.absolutePath)) javaQueue.add(f)
          }
    }
    val ktBySimpleName = HashMap<String, MutableList<Pair<String, List<StandInIndex.Entry>>>>()
    for ((cid, entries) in index.classifiers) {
      ktBySimpleName
          .getOrPut(cid.shortClassName.asString()) { ArrayList() }
          .add(cid.packageFqName.asString() to entries)
    }
    for ((key, entries) in index.defaultFacades) {
      ktBySimpleName.getOrPut(key.second) { ArrayList() }.add(key.first.asString() to entries)
    }
    val javaBySimpleName = HashMap<String, MutableList<Pair<String, ClassId>>>()
    for (cid in index.javaClassifiers.keys) {
      javaBySimpleName
          .getOrPut(cid.shortClassName.asString()) { ArrayList() }
          .add(cid.packageFqName.asString() to cid)
    }
    while (javaQueue.isNotEmpty()) {
      val file = javaQueue.removeFirst()
      val text = runCatching { file.readText() }.getOrNull() ?: continue
      val pkgMatch = JAVA_PKG_REGEX.find(text)
      val ownPkg = pkgMatch?.groupValues?.get(1)?.let(::FqName) ?: FqName.ROOT
      val starPackages = HashSet<FqName>()
      starPackages += ownPkg
      for (m in JAVA_IMPORT_REGEX.findAll(text)) {
        val isStatic = m.groupValues[1].isNotEmpty()
        val target = m.groupValues[2]
        if (target.endsWith(".*")) {
          val prefix = target.removeSuffix(".*")
          val prefixFq = FqName(prefix)
          if (isStatic) {
            val parentPkg = prefixFq.parent()
            val holder = prefixFq.shortName().asString()
            if (Name.isValidIdentifier(holder)) {
              val cid = ClassId(parentPkg, Name.identifier(holder))
              queueKt(index.classifiers[cid])
              enqueueSiblingJava(cid)
            }
            queueKt(index.defaultFacades[parentPkg to holder])
          } else {
            starPackages += prefixFq
          }
        } else {
          val fq = FqName(target)
          val parent = fq.parent()
          val shortName = fq.shortName().asString()
          if (isStatic && !parent.isRoot) {
            val ownerPkg = parent.parent()
            val holder = parent.shortName().asString()
            if (Name.isValidIdentifier(holder)) {
              val cid = ClassId(ownerPkg, Name.identifier(holder))
              queueKt(index.classifiers[cid])
              enqueueSiblingJava(cid)
            }
            queueKt(index.defaultFacades[ownerPkg to holder])
            queueKt(index.callableEntriesInPackage(ownerPkg, shortName))
          } else {
            if (Name.isValidIdentifier(shortName)) {
              val cid = ClassId(parent, Name.identifier(shortName))
              queueKt(index.classifiers[cid])
              enqueueSiblingJava(cid)
            }
            queueKt(index.defaultFacades[parent to shortName])
            if (!parent.isRoot) {
              val outerName = parent.shortName().asString()
              if (Name.isValidIdentifier(outerName)) {
                val outerCid = ClassId(parent.parent(), Name.identifier(outerName))
                queueKt(index.classifiers[outerCid])
                enqueueSiblingJava(outerCid)
              }
            }
          }
        }
      }
      val words = HashSet<String>()
      for (wm in JAVA_IDENT_REGEX.findAll(text)) words += wm.value
      for (pkg in starPackages) {
        for (w in words) {
          if (Name.isValidIdentifier(w)) {
            val cid = ClassId(pkg, Name.identifier(w))
            queueKt(index.classifiers[cid])
            enqueueSiblingJava(cid)
          }
          queueKt(index.defaultFacades[pkg to w])
        }
      }
      for (w in words) {
        ktBySimpleName[w]?.forEach { (pkg, entries) ->
          if (pkg.isNotEmpty() && text.contains(pkg)) queueKt(entries)
        }
        javaBySimpleName[w]?.forEach { (pkg, cid) ->
          if (pkg.isNotEmpty() && text.contains(pkg)) enqueueSiblingJava(cid)
        }
      }
    }
    if (toLoad.isNotEmpty()) {
      ensureLoaded(toLoad.values.toList())
    }
    return siblingJava
  }

  /** Records that [files] are being processed for [phase] in the outer resolution loop. */
  /** Marks lazy skeleton [file] as actively running [phase] in the outer resolution loop. */
  fun beginOuterPhase(file: FirFile, phase: FirResolvePhase) {
    if (file in completedPhase) {
      inProgressPhase[file] = phase
    }
  }

  /** Records that [file] finished [phase] in the outer loop and queues its next eager phase. */
  fun finishOuterPhase(file: FirFile, phase: FirResolvePhase) {
    if (file !in completedPhase) return
    val prev = completedPhase[file]
    if (prev == null || prev < phase) {
      completedPhase[file] = phase
    }
    val idx = EAGER_CATCH_UP_PHASES.indexOf(phase)
    if (idx >= 0 && idx + 1 < EAGER_CATCH_UP_PHASES.size) {
      pendingByPhase.getValue(EAGER_CATCH_UP_PHASES[idx + 1]) += file
    }
  }

  /** Clears [inProgressPhase] for [file] after the outer loop finishes or unwinds. */
  fun endOuterPhase(file: FirFile) {
    inProgressPhase.remove(file)
  }

  @OptIn(SessionConfiguration::class)
  fun install() {
    val existing = session.symbolProvider as? FirCachingCompositeSymbolProvider ?: return
    val originalProviders = existing.providers
    val sourceProvider = session.firProvider.symbolProvider
    realClasspathProviders = originalProviders.filter { it !== sourceProvider }
    val javaProvider =
        if (index.javaClassifiers.isNotEmpty()) {
          LazyJavaStandInSymbolProvider(
              session = session,
              project = project,
              fileSystems = fileSystems,
              index = index,
              firProvider = firProvider,
              realClasspathProviders = realClasspathProviders,
              stubSourcePaths = stubSourcePaths,
              kotlinJavaBridge = ::describeClassForJavaPsi,
          )
              .also { it.installFileManagerHook() }
        } else {
          null
        }
    lazyJavaProvider = javaProvider
    val composite = FirCachingCompositeSymbolProvider(
        session,
        listOfNotNull(this, javaProvider) + originalProviders,
        expectedCachesToBeCleanedOnce = true,
    )
    session.register(FirSymbolProvider::class, composite)
  }

  override val symbolNamesProvider: FirSymbolNamesProvider =
      object : FirSymbolNamesProvider() {
        override val hasSpecificClassifierPackageNamesComputation: Boolean = true
        override val hasSpecificCallablePackageNamesComputation: Boolean = true

        override fun getPackageNames(): Set<String> = index.allPackageNames

        override fun getPackageNamesWithTopLevelClassifiers(): Set<String> =
            index.classifierPackageNames

        override fun getPackageNamesWithTopLevelCallables(): Set<String> =
            index.callablePackageNames

        override fun getTopLevelClassifierNamesInPackage(packageFqName: FqName): Set<Name> =
            index.classifierNamesByPackage[packageFqName] ?: emptySet()

        override fun getTopLevelCallableNamesInPackage(packageFqName: FqName): Set<Name> =
            index.callableNamesByPackage[packageFqName] ?: emptySet()
      }

  override fun hasPackage(fqName: FqName): Boolean = fqName in index.packages

  @OptIn(org.jetbrains.kotlin.fir.symbols.SymbolInternals::class)
  private fun isStubSourceClassifier(
      decl: org.jetbrains.kotlin.fir.declarations.FirClassLikeDeclaration,
  ): Boolean {
    if ((decl.symbol as? FirClassSymbol<*>)?.isFabricatedStub() == true) return true
    if (stubSourcePaths.isEmpty()) return false
    val path = firProvider?.getFirClassifierContainerFileIfAny(decl.symbol)?.sourceFile?.path
    return path != null && path in stubSourcePaths
  }

  override fun getClassLikeSymbolByClassId(classId: ClassId): FirClassLikeSymbol<*>? {
    val outer = classId.outermostClassId
    if (outer in resolvedOuterClasses) return null
    val entries = index.classifiers[outer] ?: return null
    val existingFir = firProvider?.getFirClassifierByFqName(classId)
    if (existingFir != null && !isStubSourceClassifier(existingFir)) {
      resolvedOuterClasses += outer
      return null
    }
    if (hasRealClasspathClassifier(classId)) {
      resolvedOuterClasses += outer
      return null
    }
    resolvedOuterClasses += outer
    ensureLoaded(entries)
    return null
  }

  @FirSymbolProviderInternals
  override fun getTopLevelCallableSymbolsTo(
      destination: MutableList<FirCallableSymbol<*>>,
      packageFqName: FqName,
      name: Name,
  ) {
    val key = packageFqName to name
    if (resolvedFunctions.add(key)) {
      index.functions[key]?.let(::ensureLoaded)
    }
    if (resolvedProperties.add(key)) {
      index.properties[key]?.let(::ensureLoaded)
    }
  }

  @FirSymbolProviderInternals
  override fun getTopLevelFunctionSymbolsTo(
      destination: MutableList<FirNamedFunctionSymbol>,
      packageFqName: FqName,
      name: Name,
  ) {
    val key = packageFqName to name
    if (!resolvedFunctions.add(key)) return
    val fns = index.functions[key] ?: return
    ensureLoaded(fns)
  }

  @FirSymbolProviderInternals
  override fun getTopLevelPropertySymbolsTo(
      destination: MutableList<FirPropertySymbol>,
      packageFqName: FqName,
      name: Name,
  ) {
    val key = packageFqName to name
    if (!resolvedProperties.add(key)) return
    val props = index.properties[key] ?: return
    ensureLoaded(props)
  }

  private fun hasRealClasspathClassifier(classId: ClassId): Boolean {
    val pkg = classId.packageFqName
    val providersForPkg =
        realProvidersByPackage.computeIfAbsent(pkg) {
          val matching = ArrayList<FirSymbolProvider>(2)
          val probe: () -> Boolean = {
            for (provider in realClasspathProviders) {
              if (provider.hasPackage(pkg)) matching += provider
            }
            matching.isNotEmpty()
          }
          lazyJavaProvider?.withBypassStandIn(classId, probe) ?: probe()
          matching
        }
    if (providersForPkg.isEmpty()) return false
    val check: () -> Boolean = {
      var hit = false
      for (provider in providersForPkg) {
        val sym = provider.getClassLikeSymbolByClassId(classId) ?: continue
        if ((sym as? FirClassSymbol<*>)?.isFabricatedStub() != true) {
          hit = true
          break
        }
      }
      hit
    }
    return lazyJavaProvider?.withBypassStandIn(classId, check) ?: check()
  }

  @OptIn(DirectDeclarationsAccess::class)
  private fun ensureLoaded(entries: List<StandInIndex.Entry>) {
    var addedAny = false
    for (entry in entries) {
      if (!loadedPaths.add(entry.rawPath)) continue
      val firFile = buildSkeletonFir(entry) ?: continue
      standIns.addLoaded(firFile, entry.rawPath, defaultJvmDefault, sortedJvmDefaultRules)
      deferred.register(firFile)
      allLoadedFiles += firFile
      firFiles += firFile
      completedPhase[firFile] = FirResolvePhase.RAW_FIR
      if (containsAnnotationOrValueClass(firFile.declarations)) {
        eagerTypeFiles += firFile
        pendingEagerTypeFiles.addLast(firFile)
      }
      pendingByPhase.getValue(EAGER_CATCH_UP_PHASES[0]) += firFile
      addedAny = true
    }
    if (!addedAny) return
    val target = targetCatchUpPhase()
    if (target > FirResolvePhase.RAW_FIR) {
      catchUpLoadedFiles(target)
    }
    if (catchUpDepth == 0 && currentPhase > EAGER_CATCH_UP_MAX) {
      drainPendingEagerTypeFiles()
    }
  }

  @OptIn(DirectDeclarationsAccess::class)
  private fun containsAnnotationOrValueClass(declarations: List<FirDeclaration>): Boolean {
    for (d in declarations) {
      if (d is FirRegularClass) {
        if (d.classKind == ClassKind.ANNOTATION_CLASS || d.status.isInline || d.status.isValue) {
          return true
        }
        if (containsAnnotationOrValueClass(d.declarations)) return true
      }
    }
    return false
  }

  private fun buildSkeletonFir(entry: StandInIndex.Entry): FirFile? {
    val provider = firProvider ?: return null
    val builder = lightTree2Fir ?: return null
    val path = entry.skeletonPath
    val fileName = File(entry.rawPath).name
    val text =
        when {
          path.startsWith("@") -> readPackedSlice(path) ?: return null
          path == entry.rawPath -> SkeletonBodyStripper.stripFile(entry.rawPath) ?: return null
          else -> runCatching { Files.readString(Path.of(path)) }.getOrNull() ?: return null
        }
    val sourceFile = KtInMemoryTextSourceFile(fileName, entry.rawPath, text)
    val firFile = builder.buildFirFile(text, sourceFile, text.toSourceLinesMapping())
    provider.recordFile(firFile)
    firFile.source?.let { session.sourcesToPathsMapper.registerFileSource(it, entry.rawPath) }
    return firFile
  }

  private fun readPackedSlice(spec: String): String? {
    val c2 = spec.lastIndexOf(':')
    if (c2 <= 1) return null
    val c1 = spec.lastIndexOf(':', c2 - 1)
    if (c1 <= 1) return null
    val packPath = spec.substring(1, c1)
    val offset = spec.substring(c1 + 1, c2).toLongOrNull() ?: return null
    val length = spec.substring(c2 + 1).toIntOrNull() ?: return null
    if (offset < 0L || length < 0) return null
    val channel =
        packChannels.getOrPut(packPath) {
          runCatching { FileChannel.open(Path.of(packPath), StandardOpenOption.READ) }.getOrNull()
              ?: return null
        }
    val bytes = ByteArray(length)
    val buf = ByteBuffer.wrap(bytes)
    var pos = offset
    while (buf.hasRemaining()) {
      val n = runCatching { channel.read(buf, pos) }.getOrDefault(-1)
      if (n <= 0) return null
      pos += n
    }
    return String(bytes, Charsets.UTF_8)
  }

  private fun targetCatchUpPhase(): FirResolvePhase {
    val outer = minOf(currentPhase, EAGER_CATCH_UP_MAX)
    val active = catchingUpPhase
    return if (active != null && active < outer) active else outer
  }

  /**
   * Advances every newly loaded skeleton file through [EAGER_CATCH_UP_PHASES] up to [target] in
   * strict monotonic phase order. Each file enters the next phase's queue only after its previous
   * phase completes (and is skipped while in [inProgressPhase]), so re-entrant loads during
   * `SUPER_TYPES` can never run `SEALED_CLASS_INHERITORS` on an outer file whose supertypes are
   * still unresolved.
   */
  private fun catchUpLoadedFiles(target: FirResolvePhase) {
    val prevCatchingUp = catchingUpPhase
    catchUpDepth++
    try {
      for (idx in EAGER_CATCH_UP_PHASES.indices) {
        val phase = EAGER_CATCH_UP_PHASES[idx]
        if (phase > target) break
        val nextPhase = EAGER_CATCH_UP_PHASES.getOrNull(idx + 1)
        catchingUpPhase = phase
        val queue = pendingByPhase.getValue(phase)
        while (queue.isNotEmpty()) {
          val batch = ArrayList<FirFile>(queue.size)
          var deferredBack: ArrayList<FirFile>? = null
          for (file in queue) {
            if ((completedPhase[file] ?: FirResolvePhase.RAW_FIR) >= phase) continue
            if (file in inProgressPhase) {
              if (deferredBack == null) deferredBack = ArrayList()
              deferredBack += file
              continue
            }
            inProgressPhase[file] = phase
            batch += file
          }
          queue.clear()
          if (deferredBack != null) queue.addAll(deferredBack)
          if (batch.isEmpty()) break
          try {
            runPhase(batch, phase)
            for (file in batch) {
              completedPhase[file] = phase
              if (nextPhase != null) pendingByPhase.getValue(nextPhase) += file
            }
          } finally {
            for (file in batch) inProgressPhase.remove(file)
          }
        }
      }
    } finally {
      catchUpDepth--
      catchingUpPhase = prevCatchingUp
    }
    if (catchUpDepth == 0 && currentPhase > EAGER_CATCH_UP_MAX) {
      drainPendingEagerTypeFiles()
    }
  }

  private fun runPhase(files: List<FirFile>, phase: FirResolvePhase) {
    val poolable = phase in POOLABLE_PHASES
    val pool = if (poolable) processorPools.computeIfAbsent(phase) { ArrayDeque(2) } else null
    val processor = pool?.pollFirst() ?: phase.createCompilerProcessorByPhase(session, scopeSession)
    // The outer resolution loop owns COMPILER_REQUIRED_ANNOTATIONS's session-wide switchable
    // provider toggle and one-time symbol-provider cache reset; running beforePhase/afterPhase
    // again during catch-up either disables generatedDeclarationsSymbolProvider after the cache
    // reset or triggers a second IllegalArgumentException("Unexpected caches clearing").
    val skipPhaseHooks = poolable || phase == FirResolvePhase.COMPILER_REQUIRED_ANNOTATIONS
    if (!skipPhaseHooks) {
      processor.beforePhase()
    }
    try {
      deferred.withoutWholeReads {
        when (processor) {
          is FirTransformerBasedResolveProcessor ->
              for (file in files) {
                withFileAnalysisExceptionWrapping(file) { processor.processFile(file) }
              }
          is FirGlobalResolveProcessor -> processor.process(files)
        }
      }
    } finally {
      if (!skipPhaseHooks) {
        processor.afterPhase()
      }
      if (pool != null && processor is FirTransformerBasedResolveProcessor) {
        pool.addFirst(processor)
      }
    }
  }

  companion object {
    /** Highest phase run eagerly on newly loaded skeletons; later phases run on demand per file. */
    val EAGER_CATCH_UP_MAX: FirResolvePhase = FirResolvePhase.SEALED_CLASS_INHERITORS

    private val POOLABLE_PHASES = setOf(
        FirResolvePhase.IMPORTS,
        FirResolvePhase.COMPANION_GENERATION,
        FirResolvePhase.SUPER_TYPES,
        FirResolvePhase.TYPES,
        FirResolvePhase.STATUS,
        FirResolvePhase.CONTRACTS,
        FirResolvePhase.CONSTANT_EVALUATION,
        FirResolvePhase.ANNOTATION_ARGUMENTS,
    )

    private val EAGER_CATCH_UP_PHASES = listOf(
        FirResolvePhase.IMPORTS,
        FirResolvePhase.COMPILER_REQUIRED_ANNOTATIONS,
        FirResolvePhase.COMPANION_GENERATION,
        FirResolvePhase.SUPER_TYPES,
        FirResolvePhase.SEALED_CLASS_INHERITORS,
    )

    private val ALL_CATCH_UP_PHASES =
        EAGER_CATCH_UP_PHASES +
            listOf(
                FirResolvePhase.TYPES,
                FirResolvePhase.STATUS,
                FirResolvePhase.EXPECT_ACTUAL_MATCHING,
                FirResolvePhase.CONTRACTS,
                FirResolvePhase.CONSTANT_EVALUATION,
                FirResolvePhase.ANNOTATION_ARGUMENTS,
            )

    private val JAVA_PKG_REGEX = Regex("^\\s*package\\s+([\\w.]+)\\s*;", RegexOption.MULTILINE)
    private val JAVA_IMPORT_REGEX =
        Regex("^\\s*import\\s+(static\\s+)?([\\w.*]+)\\s*;", RegexOption.MULTILINE)
    private val JAVA_IDENT_REGEX = Regex("[A-Za-z_$][A-Za-z0-9_$]*")
  }
}

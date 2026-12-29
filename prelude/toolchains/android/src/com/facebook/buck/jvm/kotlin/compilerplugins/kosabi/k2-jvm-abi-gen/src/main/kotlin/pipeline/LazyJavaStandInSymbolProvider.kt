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

import java.lang.reflect.Constructor
import java.lang.reflect.Field
import java.lang.reflect.InvocationHandler
import java.lang.reflect.InvocationTargetException
import java.lang.reflect.Method
import java.lang.reflect.Proxy
import org.jetbrains.kotlin.cli.jvm.compiler.KotlinCliJavaFileManagerImpl
import org.jetbrains.kotlin.cli.jvm.index.JavaRoot
import org.jetbrains.kotlin.cli.jvm.index.JvmDependenciesIndex
import org.jetbrains.kotlin.com.intellij.core.CoreJavaFileManager
import org.jetbrains.kotlin.com.intellij.ide.highlighter.JavaFileType
import org.jetbrains.kotlin.com.intellij.openapi.project.Project
import org.jetbrains.kotlin.com.intellij.openapi.vfs.VirtualFile
import org.jetbrains.kotlin.com.intellij.openapi.vfs.VirtualFileSystem
import org.jetbrains.kotlin.com.intellij.psi.PsiClass
import org.jetbrains.kotlin.com.intellij.psi.PsiJavaFile
import org.jetbrains.kotlin.com.intellij.psi.PsiManager
import org.jetbrains.kotlin.com.intellij.psi.impl.file.impl.JavaFileManager
import org.jetbrains.kotlin.com.intellij.testFramework.LightVirtualFile
import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.java.FirJavaFacade
import org.jetbrains.kotlin.fir.java.JavaSymbolProvider
import org.jetbrains.kotlin.fir.moduleData
import org.jetbrains.kotlin.fir.resolve.providers.FirSymbolNamesProvider
import org.jetbrains.kotlin.fir.resolve.providers.FirSymbolProvider
import org.jetbrains.kotlin.fir.resolve.providers.FirSymbolProviderInternals
import org.jetbrains.kotlin.fir.resolve.providers.impl.FirProviderImpl
import org.jetbrains.kotlin.fir.symbols.SymbolInternals
import org.jetbrains.kotlin.fir.symbols.impl.FirCallableSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirClassLikeSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirClassSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirNamedFunctionSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirPropertySymbol
import org.jetbrains.kotlin.load.java.JavaClassFinder
import org.jetbrains.kotlin.load.java.structure.JavaAnnotation
import org.jetbrains.kotlin.load.java.structure.JavaClass
import org.jetbrains.kotlin.load.java.structure.JavaPackage
import org.jetbrains.kotlin.load.java.structure.impl.JavaClassImpl
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name

/**
 * FIR-driven lazy [FirSymbolProvider] over sibling `.java` files listed in [StandInIndex].
 *
 * Installed immediately after [LazySkeletonSymbolProvider] and ahead of `FirProviderImpl` and
 * `JvmClassFileBasedSymbolProvider`. Real (non-stub) classpath classes and the module's own `.kt`/
 * `.java` sources always win; Kosabi stubs (both `.kt` source stubs in `FirProviderImpl` and
 * `.class` bytecode stubs in `stubsClassDir`) stay intact for `javac` and fallback while FIR
 * resolves referenced sibling Java classes lazily from their real `.java` sources.
 */
internal class LazyJavaStandInSymbolProvider(
    session: FirSession,
    private val project: Project,
    fileSystems: List<VirtualFileSystem>,
    private val index: StandInIndex,
    private val firProvider: FirProviderImpl?,
    private val realClasspathProviders: List<FirSymbolProvider>,
    private val stubSourcePaths: Set<String>,
    private val kotlinJavaBridge: (ClassId) -> String? = { null },
) : FirSymbolProvider(session) {

  private val psiManager: PsiManager = PsiManager.getInstance(project)
  private val localFs: VirtualFileSystem? = fileSystems.firstOrNull { it.protocol == "file" }

  private val javaFileCache = HashMap<String, PsiJavaFile?>()
  private val loadedJavaPaths = HashSet<String>()
  private val loadedBinaryNames = HashSet<String>()
  private val nonStubClasspathHit = HashSet<ClassId>()
  private var installedDependenciesIndex: LazyStandInJvmDependenciesIndexHandler? = null
  private var hookedFileManager: KotlinCliJavaFileManagerImpl? = null

  private val classFinder: JavaClassFinder =
      object : JavaClassFinder {
        override fun findClass(request: JavaClassFinder.Request): JavaClass? {
          val classId = request.classId
          val outer = classId.outermostClassId
          val javaPath = index.javaClassifiers[outer] ?: return null
          val psiFile = parseJavaFile(javaPath) ?: return null
          val segments = classId.relativeClassName.pathSegments()
          if (segments.isEmpty()) return null
          var cur: PsiClass =
              psiFile.classes.firstOrNull { it.name == segments[0].asString() } ?: return null
          for (i in 1 until segments.size) {
            cur = cur.findInnerClassByName(segments[i].asString(), false) ?: return null
          }
          loadedJavaPaths += javaPath
          loadedBinaryNames += binaryNameOf(classId)
          return JavaClassImpl(cur)
        }

        override fun findClasses(request: JavaClassFinder.Request): List<JavaClass> =
            listOfNotNull(findClass(request))

        override fun findPackage(fqName: FqName, mayHaveAnnotations: Boolean): JavaPackage? =
            if (fqName in index.javaPackages) LazyJavaPackage(fqName) else null

        override fun knownClassNamesInPackage(packageFqName: FqName): Set<String> =
            index.javaClassifierSimpleNamesByPackage[packageFqName] ?: emptySet()

        override fun canComputeKnownClassNamesInPackage(): Boolean = true
      }

  private val delegateJavaProvider: JavaSymbolProvider = JavaSymbolProvider(
      session,
      object : FirJavaFacade(session, classFinder) {
        override fun getModuleDataForClass(javaClass: JavaClass) = session.moduleData
      },
  )

  /** Number of sibling `.java` files actually parsed on demand during FIR analysis. */
  val loadedCount: Int
    get() = loadedJavaPaths.size

  /**
   * Dot-separated JVM binary names of sibling Java classes provided lazily (top-level entries from
   * [StandInIndex] plus any nested classes loaded during FIR resolution), used by
   * `findKeptInlineBodyStubReferences` so kept inline bodies referencing them are not treated as
   * stub-only.
   */
  fun providedClassNames(): Set<String> =
      if (loadedBinaryNames.isEmpty()) {
        index.javaBinaryNames
      } else {
        HashSet<String>(index.javaBinaryNames.size + loadedBinaryNames.size).apply {
          addAll(index.javaBinaryNames)
          addAll(loadedBinaryNames)
        }
      }

  /** Whether [installFileManagerHook] successfully wrapped `KotlinCliJavaFileManagerImpl.index`. */
  val isFileManagerHooked: Boolean
    get() = installedDependenciesIndex != null

  /**
   * Wraps `KotlinCliJavaFileManagerImpl.index` so IntelliJ PSI type resolution inside lazily parsed
   * `.java` files (`PsiClassType.resolve()`) resolves cross-file sibling `.java` references and
   * packages in O(1) without registering sibling files as eager `JavaSourceRoot`s.
   */
  fun installFileManagerHook() {
    val fs = localFs ?: return
    val fm =
        (JavaFileManager.getInstance(project) as? KotlinCliJavaFileManagerImpl)
            ?: (project.getService(CoreJavaFileManager::class.java)
                as? KotlinCliJavaFileManagerImpl)
            ?: return
    val indexField = javaFileManagerIndexField ?: return
    val current = runCatching { indexField.get(fm) as? JvmDependenciesIndex }.getOrNull() ?: return
    if (
        Proxy.isProxyClass(current.javaClass) &&
            Proxy.getInvocationHandler(current) is LazyStandInJvmDependenciesIndexHandler
    ) {
      return
    }
    val handler =
        LazyStandInJvmDependenciesIndexHandler(current, index, fs, kotlinJavaBridge) { path, classId
          ->
          loadedJavaPaths += path
          loadedBinaryNames += binaryNameOf(classId)
        }
    val wrapped =
        Proxy.newProxyInstance(
            JvmDependenciesIndex::class.java.classLoader,
            arrayOf(JvmDependenciesIndex::class.java),
            handler,
        ) as JvmDependenciesIndex
    runCatching {
      indexField.set(fm, wrapped)
      (javaFileManagerTopLevelCacheField?.get(fm) as? MutableMap<*, *>)?.clear()
      installedDependenciesIndex = handler
      hookedFileManager = fm
    }
  }

  override val symbolNamesProvider: FirSymbolNamesProvider =
      object : FirSymbolNamesProvider() {
        override val hasSpecificClassifierPackageNamesComputation: Boolean = true
        override val hasSpecificCallablePackageNamesComputation: Boolean = true

        override fun getPackageNames(): Set<String> = index.javaPackageNames

        override fun getPackageNamesWithTopLevelClassifiers(): Set<String> = index.javaPackageNames

        override fun getPackageNamesWithTopLevelCallables(): Set<String> = emptySet()

        override fun getTopLevelClassifierNamesInPackage(packageFqName: FqName): Set<Name> =
            index.javaClassifierNamesByPackage[packageFqName] ?: emptySet()

        override fun getTopLevelCallableNamesInPackage(packageFqName: FqName): Set<Name> =
            emptySet()
      }

  override fun hasPackage(fqName: FqName): Boolean = fqName in index.javaPackages

  @OptIn(SymbolInternals::class)
  override fun getClassLikeSymbolByClassId(classId: ClassId): FirClassLikeSymbol<*>? {
    val outer = classId.outermostClassId
    if (outer !in index.javaClassifiers) return null
    if (classId in nonStubClasspathHit) return null
    val existingFir = firProvider?.getFirClassifierByFqName(classId)
    if (existingFir != null && !isStubSourceClassifier(existingFir)) {
      nonStubClasspathHit += classId
      return null
    }
    if (hasRealClasspathClassifier(classId)) {
      nonStubClasspathHit += classId
      return null
    }
    return delegateJavaProvider.getClassLikeSymbolByClassId(classId)
  }

  @FirSymbolProviderInternals
  override fun getTopLevelCallableSymbolsTo(
      destination: MutableList<FirCallableSymbol<*>>,
      packageFqName: FqName,
      name: Name,
  ) {}

  @FirSymbolProviderInternals
  override fun getTopLevelFunctionSymbolsTo(
      destination: MutableList<FirNamedFunctionSymbol>,
      packageFqName: FqName,
      name: Name,
  ) {}

  @FirSymbolProviderInternals
  override fun getTopLevelPropertySymbolsTo(
      destination: MutableList<FirPropertySymbol>,
      packageFqName: FqName,
      name: Name,
  ) {}

  @OptIn(SymbolInternals::class)
  private fun isStubSourceClassifier(
      decl: org.jetbrains.kotlin.fir.declarations.FirClassLikeDeclaration,
  ): Boolean {
    if ((decl.symbol as? FirClassSymbol<*>)?.isFabricatedStub() == true) return true
    if (stubSourcePaths.isEmpty()) return false
    val path = firProvider?.getFirClassifierContainerFileIfAny(decl.symbol)?.sourceFile?.path
    return path != null && path in stubSourcePaths
  }

  /**
   * Runs [block] with stand-in interception disabled on `KotlinCliJavaFileManagerImpl` so real
   * classpath probes never synthesize or observe lazy stand-in Java/Kotlin bridges, and evicts any
   * negative or stub entry cached in `topLevelClassesCache` during the bypassed probe.
   */
  fun withBypassStandIn(classId: ClassId, block: () -> Boolean): Boolean {
    val idx = installedDependenciesIndex
    val prevBypass = idx?.bypassStandIn ?: false
    if (idx != null) idx.bypassStandIn = true
    var found = false
    return try {
      found = block()
      found
    } finally {
      if (idx != null) idx.bypassStandIn = prevBypass
      val fm = hookedFileManager
      val touched = idx?.drainBypassedLookups()
      if (fm != null && (!found || touched != null)) {
        runCatching {
          val cache = javaFileManagerTopLevelCacheField?.get(fm) as? MutableMap<*, *>
          if (cache != null) {
            val outerFq = classId.outermostClassId.asSingleFqName()
            if (!found) cache.remove(outerFq)
            if (touched != null) {
              for (fq in touched) {
                if (!found || fq != outerFq) cache.remove(fq)
              }
            }
          }
        }
      }
    }
  }

  private fun hasRealClasspathClassifier(classId: ClassId): Boolean =
      withBypassStandIn(classId) {
        for (provider in realClasspathProviders) {
          val sym = provider.getClassLikeSymbolByClassId(classId) ?: continue
          if ((sym as? FirClassSymbol<*>)?.isFabricatedStub() != true) return@withBypassStandIn true
        }
        false
      }

  private fun parseJavaFile(path: String): PsiJavaFile? {
    if (javaFileCache.containsKey(path)) return javaFileCache[path]
    val parsed =
        localFs?.findFileByPath(path)?.let { vf -> psiManager.findFile(vf) as? PsiJavaFile }
    javaFileCache[path] = parsed
    return parsed
  }

  @Suppress("OPT_IN_USAGE", "OPT_IN_OVERRIDE_ERROR")
  private class LazyJavaPackage(override val fqName: FqName) : JavaPackage {
    override val annotations: Collection<JavaAnnotation> = emptyList()
    override val isDeprecatedInJavaDoc: Boolean = false
    override val subPackages: Collection<JavaPackage> = emptyList()

    override fun findAnnotation(fqName: FqName): JavaAnnotation? = null

    override fun getClasses(nameFilter: (Name) -> Boolean): Collection<JavaClass> = emptyList()
  }

  private class LazyStandInJvmDependenciesIndexHandler(
      private val delegate: JvmDependenciesIndex,
      private val standInIndex: StandInIndex,
      private val localFs: VirtualFileSystem,
      private val kotlinJavaBridge: (ClassId) -> String?,
      private val onStandInHit: (String, ClassId) -> Unit,
  ) : InvocationHandler {
    private val vfCache = HashMap<String, VirtualFile?>()
    private val kotlinBridgeCache = HashMap<ClassId, VirtualFile?>()
    private val bypassedLookups = ArrayList<FqName>()
    var bypassStandIn: Boolean = false

    fun drainBypassedLookups(): List<FqName>? {
      if (bypassedLookups.isEmpty()) return null
      val copy = ArrayList(bypassedLookups)
      bypassedLookups.clear()
      return copy
    }

    private fun lookupVf(path: String): VirtualFile? {
      if (vfCache.containsKey(path)) return vfCache[path]
      val vf = localFs.findFileByPath(path)
      vfCache[path] = vf
      return vf
    }

    private fun resolveStandInVirtualFile(classId: ClassId): Pair<VirtualFile, VirtualFile>? {
      val outer = classId.outermostClassId
      val javaPath = standInIndex.javaClassifiers[outer]
      if (javaPath != null) {
        val vf = lookupVf(javaPath) ?: return null
        onStandInHit(javaPath, classId)
        return vf to (vf.parent ?: vf)
      }
      if (outer in standInIndex.classifiers) {
        val lightVf =
            if (kotlinBridgeCache.containsKey(outer)) {
              kotlinBridgeCache[outer]
            } else {
              val src = kotlinJavaBridge(outer)
              val created = src?.let {
                LightVirtualFile(
                    "${outer.shortClassName.asString()}.java",
                    JavaFileType.INSTANCE,
                    it,
                )
              }
              kotlinBridgeCache[outer] = created
              created
            }
        if (lightVf != null) {
          val rootVf = standInIndex.kotlinDirectoryForPackage(outer.packageFqName)?.let(::lookupVf)
          return lightVf to (rootVf ?: lightVf)
        }
      }
      return null
    }

    private fun invokeDelegate(method: Method, args: Array<Any?>?): Any? =
        try {
          if (args == null) method.invoke(delegate) else method.invoke(delegate, *args)
        } catch (e: InvocationTargetException) {
          throw e.targetException
        }

    @Suppress("UNCHECKED_CAST")
    override fun invoke(proxy: Any, method: Method, args: Array<Any?>?): Any? {
      when (method.name) {
        "equals" -> {
          if (args != null && args.size == 1 && args[0] === proxy) return true
          return invokeDelegate(method, args)
        }
        "findClassVirtualFiles" -> {
          if (args != null && args.size == 2) {
            val classId = args[0] as ClassId
            val acceptedExtensions = args[1]!!
            val fromDelegate = invokeDelegate(method, args) as Collection<VirtualFile>
            if (bypassStandIn) {
              bypassedLookups += classId.outermostClassId.asSingleFqName()
              return fromDelegate
            }
            if (!acceptsJavaExtension(acceptedExtensions)) return fromDelegate
            if (fromDelegate.any { !isStubClassFileLocation(it.path) }) return fromDelegate
            val resolved = resolveStandInVirtualFile(classId) ?: return fromDelegate
            return listOf(resolved.first)
          }
        }
        "findClassFiles" -> {
          if (args != null && args.size >= 2) {
            val classId = args[0] as ClassId
            val acceptedExtensions = args[1]!!
            val filter = if (args.size >= 3) args[2] else null
            val fromDelegate = invokeDelegate(method, args) as Collection<Any?>
            if (bypassStandIn) {
              bypassedLookups += classId.outermostClassId.asSingleFqName()
              return fromDelegate
            }
            if (!acceptsJavaExtension(acceptedExtensions)) return fromDelegate
            val getFile = indexedClassFileGetFile
            if (
                getFile != null &&
                    fromDelegate.any { item ->
                      val vf = item?.let {
                        runCatching { getFile.invoke(it) as? VirtualFile }.getOrNull()
                      }
                      vf != null && !isStubClassFileLocation(vf.path)
                    }
            ) {
              return fromDelegate
            }
            val ctor = indexedClassFileCtor ?: return fromDelegate
            val (vf, rootVf) = resolveStandInVirtualFile(classId) ?: return fromDelegate
            val indexed =
                runCatching { ctor.newInstance(vf, standInSourceRootCompat(rootVf)) }.getOrNull()
                    ?: return fromDelegate
            if (filter != null && !matchesClassFileFilter(filter, indexed)) return fromDelegate
            return listOf(indexed)
          }
        }
        "traverseDirectoriesInPackage" -> {
          if (args != null && args.size == 3) {
            val packageFqName = args[0] as FqName
            val acceptedRootTypes = args[1] as Set<JavaRoot.RootType>
            val continueSearch = args[2] as (VirtualFile, JavaRoot.RootType) -> Boolean
            var keepGoing = true
            val tracking: (VirtualFile, JavaRoot.RootType) -> Boolean = { vf, rootType ->
              keepGoing = continueSearch(vf, rootType)
              keepGoing
            }
            invokeDelegate(method, arrayOf(packageFqName, acceptedRootTypes, tracking))
            if (!keepGoing || bypassStandIn) return Unit
            if (JavaRoot.RootType.SOURCE !in acceptedRootTypes) return Unit
            val dirPath =
                standInIndex.javaDirectoryForPackage(packageFqName)
                    ?: standInIndex.kotlinDirectoryForPackage(packageFqName)
                    ?: return Unit
            val dirVf = lookupVf(dirPath) ?: return Unit
            continueSearch(dirVf, JavaRoot.RootType.SOURCE)
            return Unit
          }
        }
        // Kotlin 2.5.20's file manager asks this instead of traversing package directories.
        "hasPackage" -> {
          if (args != null && args.size == 2) {
            if (invokeDelegate(method, args) == true) return true
            if (bypassStandIn) return false
            val packageFqName = args[0] as FqName
            val acceptedRootTypes = args[1] as Set<JavaRoot.RootType>
            if (JavaRoot.RootType.SOURCE !in acceptedRootTypes) return false
            val dirPath =
                standInIndex.javaDirectoryForPackage(packageFqName)
                    ?: standInIndex.kotlinDirectoryForPackage(packageFqName)
                    ?: return false
            return lookupVf(dirPath) != null
          }
        }
      }
      return invokeDelegate(method, args)
    }
  }

  companion object {
    private val javaFileManagerIndexField: Field? by lazy {
      runCatching {
        KotlinCliJavaFileManagerImpl::class.java.getDeclaredField("index").apply {
          isAccessible = true
        }
      }
          .getOrNull()
    }

    private val javaFileManagerTopLevelCacheField: Field? by lazy {
      runCatching {
        KotlinCliJavaFileManagerImpl::class.java.getDeclaredField("topLevelClassesCache").apply {
          isAccessible = true
        }
      }
          .getOrNull()
    }

    private val javaFileExtensionsContainsMethod: Method? by lazy {
      try {
        Class.forName(
                "org.jetbrains.kotlin.cli.jvm.index.JavaFileExtensions",
                false,
                JvmDependenciesIndex::class.java.classLoader,
            )
            .getMethod("contains", String::class.java)
      } catch (_: ClassNotFoundException) {
        null
      } catch (_: NoSuchMethodException) {
        null
      }
    }

    internal fun acceptsJavaExtension(acceptedExtensions: Any): Boolean {
      val method =
          javaFileExtensionsContainsMethod?.takeIf {
            it.declaringClass.isInstance(acceptedExtensions)
          } ?: acceptedExtensions.javaClass.getMethod("contains", String::class.java)
      return try {
        method.invoke(acceptedExtensions, "java") as Boolean
      } catch (e: InvocationTargetException) {
        throw e.targetException
      }
    }

    // The index's entry for a file and its root: `IndexedClassFile` before Kotlin 2.5.20,
    // `VfsClassFileHandle` from 2.5.20 on.
    private val indexedClassFileClass: Class<*>? by lazy {
      listOf(
          "org.jetbrains.kotlin.cli.jvm.index.IndexedClassFile",
          "org.jetbrains.kotlin.cli.jvm.index.VfsClassFileHandle",
      )
          .firstNotNullOfOrNull { name ->
            runCatching { Class.forName(name, false, JvmDependenciesIndex::class.java.classLoader) }
                .getOrNull()
          }
    }

    private val indexedClassFileCtor: Constructor<*>? by lazy {
      indexedClassFileClass?.let { cls ->
        runCatching { cls.getConstructor(VirtualFile::class.java, JavaRoot::class.java) }
            .getOrNull()
      }
    }

    private val indexedClassFileGetFile: Method? by lazy {
      indexedClassFileClass?.let { cls ->
        runCatching { cls.getMethod("getFile") }.getOrNull()
            ?: runCatching { cls.getMethod("getVirtualFile") }.getOrNull()
      }
    }

    @Suppress("UNCHECKED_CAST")
    internal fun matchesClassFileFilter(filter: Any, indexed: Any): Boolean {
      if (filter is Function1<*, *>) {
        return runCatching { (filter as Function1<Any?, Any?>).invoke(indexed) as? Boolean }
            .getOrNull() ?: true
      }
      val cls = indexed.javaClass
      val m =
          filter.javaClass.methods.firstOrNull { method ->
            method.parameterCount == 1 &&
                method.name != "equals" &&
                (method.returnType == Boolean::class.javaPrimitiveType ||
                    method.returnType == java.lang.Boolean::class.java) &&
                method.parameterTypes[0].isAssignableFrom(cls)
          } ?: return true
      return runCatching {
            m.isAccessible = true
            (m.invoke(filter, indexed) as? Boolean) ?: true
          }
          .getOrDefault(true)
    }

    private fun binaryNameOf(classId: ClassId): String {
      val pkg = classId.packageFqName.asString()
      val rel = classId.relativeClassName.pathSegments().joinToString("$") { it.asString() }
      return if (pkg.isEmpty()) rel else "$pkg.$rel"
    }
  }
}

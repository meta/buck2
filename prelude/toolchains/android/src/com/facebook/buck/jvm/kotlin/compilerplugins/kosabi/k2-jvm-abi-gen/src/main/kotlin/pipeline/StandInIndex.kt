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

import com.facebook.buck.jvm.kotlin.compilerplugins.common.isStub
import com.facebook.kotlin.compilerplugins.kosabi.common.FullTypeQualifier
import java.io.File
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name
import org.jetbrains.kotlin.psi.KtClassOrObject
import org.jetbrains.kotlin.psi.KtFile
import org.jetbrains.kotlin.psi.KtTypeAlias

/**
 * Symbol index of dependency API skeletons (`standInIndex`), consumed by
 * [LazySkeletonSymbolProvider] to load only the skeleton files FIR actually resolves.
 *
 * Each non-blank line in the index file is tab-separated:
 * - `C\t<pkg>\t<SimpleName>\t<skeletonPath>\t<rawPath>` — top-level Kotlin
 *   class/interface/object/typealias
 * - `F\t<pkg>\t<name>\t<skeletonPath>\t<rawPath>` — top-level Kotlin function
 * - `P\t<pkg>\t<name>\t<skeletonPath>\t<rawPath>` — top-level Kotlin property
 * - `J\t<pkg>\t<SimpleName>\t<javaPath>` — top-level Java class/interface/enum/record
 *
 * `<rawPath>` is optional and defaults to `<skeletonPath>`.
 */
internal class StandInIndex
private constructor(
    val classifiers: Map<ClassId, List<Entry>>,
    val functions: Map<Pair<FqName, Name>, List<Entry>>,
    val properties: Map<Pair<FqName, Name>, List<Entry>>,
    val javaClassifiers: Map<ClassId, String>,
    val javaPaths: List<String>,
    private val privateClassifiersByPackage: Map<FqName, Set<Name>>,
    private val privateCallablesByPackage: Map<FqName, Set<Name>>,
) {
  data class Entry(
      val skeletonPath: String,
      val rawPath: String,
  )

  val classifierNamesByPackage: Map<FqName, Set<Name>> = buildMap {
    val tmp = HashMap<FqName, MutableSet<Name>>()
    for (classId in classifiers.keys) {
      tmp.getOrPut(classId.packageFqName) { HashSet() }.add(classId.shortClassName)
    }
    for ((pkg, names) in privateClassifiersByPackage) {
      tmp.getOrPut(pkg) { HashSet() }.addAll(names)
    }
    putAll(tmp)
  }

  val callableNamesByPackage: Map<FqName, Set<Name>> = buildMap {
    val tmp = HashMap<FqName, MutableSet<Name>>()
    for ((pkg, name) in functions.keys) {
      tmp.getOrPut(pkg) { HashSet() }.add(name)
    }
    for ((pkg, name) in properties.keys) {
      tmp.getOrPut(pkg) { HashSet() }.add(name)
    }
    for ((pkg, names) in privateCallablesByPackage) {
      tmp.getOrPut(pkg) { HashSet() }.addAll(names)
    }
    putAll(tmp)
  }

  val classifierPackageNames: Set<String> =
      classifierNamesByPackage.keys.mapTo(HashSet()) { it.asString() }

  val callablePackageNames: Set<String> =
      callableNamesByPackage.keys.mapTo(HashSet()) { it.asString() }

  val allPackageNames: Set<String> = classifierPackageNames + callablePackageNames

  /** All indexed packages and their ancestor prefixes (for O(1) `hasPackage`). */
  val packages: Set<FqName> = buildSet {
    fun addWithAncestors(pkg: FqName) {
      var cur = pkg
      while (!cur.isRoot) {
        if (!add(cur)) break
        cur = cur.parent()
      }
      add(FqName.ROOT)
    }
    classifierNamesByPackage.keys.forEach(::addWithAncestors)
    callableNamesByPackage.keys.forEach(::addWithAncestors)
  }

  /** Distinct Kotlin skeleton paths present in the index (for diagnostics/metrics). */
  val indexedFileCount: Int by lazy {
    val paths = HashSet<String>()
    classifiers.values.forEach { list -> list.forEach { paths += it.skeletonPath } }
    functions.values.forEach { list -> list.forEach { paths += it.skeletonPath } }
    properties.values.forEach { list -> list.forEach { paths += it.skeletonPath } }
    paths.size
  }

  /**
   * All indexed Kotlin top-level classifiers as a zero-copy [Set] view for `stubsgen` exclusion.
   */
  val externalTypes: Set<FullTypeQualifier> =
      object : AbstractSet<FullTypeQualifier>() {
        override val size: Int
          get() = classifiers.size

        override fun contains(element: FullTypeQualifier): Boolean {
          if (element.names.size != 1) return false
          val pkg =
              if (element.pkg.isEmpty()) FqName.ROOT else FqName(element.pkg.joinToString("."))
          val nameStr = element.names[0]
          if (nameStr.isEmpty()) return false
          return ClassId(pkg, Name.identifier(nameStr)) in classifiers
        }

        override fun iterator(): Iterator<FullTypeQualifier> =
            classifiers.keys.asSequence().map(::classIdToQualifier).iterator()
      }

  /** All Kotlin top-level functions and properties as a zero-copy [Set] view for `stubsgen`. */
  val declaredCallables: Set<List<String>> =
      object : AbstractSet<List<String>>() {
        override val size: Int
          get() = functions.size + properties.size

        override fun contains(element: List<String>): Boolean {
          if (element.isEmpty()) return false
          val nameStr = element.last()
          if (nameStr.isEmpty()) return false
          val pkg =
              if (element.size == 1) FqName.ROOT
              else FqName(element.subList(0, element.size - 1).joinToString("."))
          val key = pkg to Name.identifier(nameStr)
          return key in functions || key in properties
        }

        override fun iterator(): Iterator<List<String>> =
            (functions.keys.asSequence() + properties.keys.asSequence())
                .map { (pkg, name) -> pkg.pathSegments().map { it.asString() } + name.asString() }
                .iterator()
      }

  /** Top-level sibling Java classifier names per package (for [LazyJavaStandInSymbolProvider]). */
  val javaClassifierNamesByPackage: Map<FqName, Set<Name>> by lazy {
    val tmp = HashMap<FqName, MutableSet<Name>>()
    for (classId in javaClassifiers.keys) {
      tmp.getOrPut(classId.packageFqName) { HashSet() }.add(classId.shortClassName)
    }
    tmp
  }

  val javaClassifierSimpleNamesByPackage: Map<FqName, Set<String>> by lazy {
    val tmp = HashMap<FqName, MutableSet<String>>()
    for (classId in javaClassifiers.keys) {
      tmp.getOrPut(classId.packageFqName) { HashSet() }.add(classId.shortClassName.asString())
    }
    tmp
  }

  val javaPackageNames: Set<String> by lazy {
    javaClassifierNamesByPackage.keys.mapTo(HashSet()) { it.asString() }
  }

  val javaPackages: Set<FqName> by lazy {
    buildSet {
      for (pkg in javaClassifierNamesByPackage.keys) {
        var cur = pkg
        while (!cur.isRoot) {
          if (!add(cur)) break
          cur = cur.parent()
        }
        add(FqName.ROOT)
      }
    }
  }

  val javaBinaryNames: Set<String> by lazy {
    javaClassifiers.keys.mapTo(HashSet(javaClassifiers.size)) { it.asSingleFqName().asString() }
  }

  private val javaDirByPackage: Map<FqName, String> by lazy {
    val out = HashMap<FqName, String>()
    for ((classId, path) in javaClassifiers) {
      val dir = File(path).parent ?: continue
      out.putIfAbsent(classId.packageFqName, dir)
      var cur = classId.packageFqName
      var curDir: File? = File(dir)
      while (!cur.isRoot && curDir != null) {
        cur = cur.parent()
        curDir = curDir.parentFile
        if (curDir != null) out.putIfAbsent(cur, curDir.path)
      }
    }
    out
  }

  fun javaDirectoryForPackage(pkg: FqName): String? = javaDirByPackage[pkg]

  private val kotlinDirByPackage: Map<FqName, String> by lazy {
    val out = HashMap<FqName, String>()
    fun record(pkg: FqName, path: String) {
      val dir = File(path).parent ?: return
      out.putIfAbsent(pkg, dir)
      var cur = pkg
      var curDir: File? = File(dir)
      while (!cur.isRoot && curDir != null) {
        cur = cur.parent()
        curDir = curDir.parentFile
        if (curDir != null) out.putIfAbsent(cur, curDir.path)
      }
    }
    for ((classId, entries) in classifiers) {
      if (entries.isNotEmpty()) record(classId.packageFqName, entries[0].rawPath)
    }
    for ((key, entries) in functions) {
      if (entries.isNotEmpty()) record(key.first, entries[0].rawPath)
    }
    for ((key, entries) in properties) {
      if (entries.isNotEmpty()) record(key.first, entries[0].rawPath)
    }
    out
  }

  fun kotlinDirectoryForPackage(pkg: FqName): String? = kotlinDirByPackage[pkg]

  /**
   * Maps `(package, DefaultFacadeSimpleName)` (e.g. `ExceptionUtil.kt` -> `ExceptionUtilKt`) to the
   * indexed top-level callable skeleton entries in that file, for own-Java `javac` facade loading.
   */
  val defaultFacades: Map<Pair<FqName, String>, List<Entry>> by lazy {
    val tmp = HashMap<Pair<FqName, String>, LinkedHashMap<String, Entry>>()
    fun recordAll(source: Map<Pair<FqName, Name>, List<Entry>>) {
      for ((key, entries) in source) {
        val pkg = key.first
        for (entry in entries) {
          val fileName = fileNameOf(entry.rawPath)
          if (!fileName.endsWith(".kt")) continue
          val base = fileName.substring(0, fileName.length - 3)
          if (base.isEmpty()) continue
          val facadeName = base.replaceFirstChar { it.uppercaseChar() } + "Kt"
          tmp.getOrPut(pkg to facadeName) { LinkedHashMap() }.putIfAbsent(entry.skeletonPath, entry)
        }
      }
    }
    recordAll(functions)
    recordAll(properties)
    tmp.mapValues { (_, m) -> m.values.toList() }
  }

  /** All indexed callable entries in [pkg], keyed by simple name (for Java `import static`). */
  fun callableEntriesInPackage(pkg: FqName, name: String): List<Entry> {
    if (!Name.isValidIdentifier(name)) return emptyList()
    val key = pkg to Name.identifier(name)
    val fns = functions[key]
    val props = properties[key]
    return when {
      fns == null && props == null -> emptyList()
      fns == null -> props!!
      props == null -> fns
      else -> fns + props
    }
  }

  /** Exact package segment lists containing indexed Kotlin declarations (for `StubShadowGuard`). */
  val packagesAsSegments: Set<List<String>> by lazy {
    val out = HashSet<List<String>>()
    for (p in allPackageNames) {
      if (p.isNotEmpty()) out += p.split('.')
    }
    out
  }

  fun isEmpty(): Boolean =
      classifiers.isEmpty() && functions.isEmpty() && properties.isEmpty() && javaPaths.isEmpty()

  /**
   * Filters out entries that would collide with the module's own sources:
   * - any skeleton whose `(package, fileName)` matches an own Kotlin file (avoids `*Kt` facade
   *   redeclarations), and
   * - any classifier whose top-level [ClassId] is already declared by an own Kotlin file.
   */
  fun filterAgainstOwnSources(ownFiles: List<KtFile>): StandInIndex {
    if (ownFiles.isEmpty()) return this
    val ownPackages = HashSet<FqName>()
    val ownFileKeys = HashSet<Pair<FqName, String>>(ownFiles.size)
    val ownTopLevelClasses = HashSet<ClassId>()
    for (file in ownFiles) {
      if (file.isStub()) continue
      val pkg = file.packageFqName
      if (pkg !in packages && pkg !in javaPackages) continue
      ownPackages += pkg
      ownFileKeys += pkg to fileNameOf(file.viewProvider.virtualFile.path)
      for (decl in file.declarations) {
        when (decl) {
          is KtClassOrObject ->
              decl.name?.let { ownTopLevelClasses += ClassId(pkg, Name.identifier(it)) }
          is KtTypeAlias ->
              decl.name?.let { ownTopLevelClasses += ClassId(pkg, Name.identifier(it)) }
        }
      }
    }
    if (ownPackages.isEmpty()) return this

    fun keepEntry(pkg: FqName, entry: Entry): Boolean =
        pkg !in ownPackages || (pkg to fileNameOf(entry.rawPath)) !in ownFileKeys

    var anyCollision = false
    for ((classId, entries) in classifiers) {
      if (classId.packageFqName !in ownPackages) continue
      if (classId in ownTopLevelClasses || entries.any { !keepEntry(classId.packageFqName, it) }) {
        anyCollision = true
        break
      }
    }
    if (!anyCollision) {
      for ((key, entries) in functions) {
        if (key.first !in ownPackages) continue
        if (entries.any { !keepEntry(key.first, it) }) {
          anyCollision = true
          break
        }
      }
    }
    if (!anyCollision) {
      for ((key, entries) in properties) {
        if (key.first !in ownPackages) continue
        if (entries.any { !keepEntry(key.first, it) }) {
          anyCollision = true
          break
        }
      }
    }
    if (!anyCollision) {
      for (classId in javaClassifiers.keys) {
        if (classId in ownTopLevelClasses) {
          anyCollision = true
          break
        }
      }
    }
    if (!anyCollision) return this

    val filteredClassifiers = LinkedHashMap<ClassId, List<Entry>>(classifiers.size)
    for ((classId, entries) in classifiers) {
      if (classId.packageFqName !in ownPackages) {
        filteredClassifiers[classId] = entries
        continue
      }
      if (classId in ownTopLevelClasses) continue
      val kept = entries.filter { keepEntry(classId.packageFqName, it) }
      if (kept.isNotEmpty()) filteredClassifiers[classId] = kept
    }
    val filteredFunctions = LinkedHashMap<Pair<FqName, Name>, List<Entry>>(functions.size)
    for ((key, entries) in functions) {
      if (key.first !in ownPackages) {
        filteredFunctions[key] = entries
        continue
      }
      val kept = entries.filter { keepEntry(key.first, it) }
      if (kept.isNotEmpty()) filteredFunctions[key] = kept
    }
    val filteredProperties = LinkedHashMap<Pair<FqName, Name>, List<Entry>>(properties.size)
    for ((key, entries) in properties) {
      if (key.first !in ownPackages) {
        filteredProperties[key] = entries
        continue
      }
      val kept = entries.filter { keepEntry(key.first, it) }
      if (kept.isNotEmpty()) filteredProperties[key] = kept
    }
    val filteredJavaClassifiers = LinkedHashMap<ClassId, String>(javaClassifiers.size)
    for ((classId, path) in javaClassifiers) {
      if (classId !in ownTopLevelClasses) filteredJavaClassifiers[classId] = path
    }
    return StandInIndex(
        filteredClassifiers,
        filteredFunctions,
        filteredProperties,
        filteredJavaClassifiers,
        javaPaths,
        privateClassifiersByPackage,
        privateCallablesByPackage,
    )
  }

  companion object {
    fun read(path: String): StandInIndex {
      val classifiers = LinkedHashMap<ClassId, MutableList<Entry>>()
      val functions = LinkedHashMap<Pair<FqName, Name>, MutableList<Entry>>()
      val properties = LinkedHashMap<Pair<FqName, Name>, MutableList<Entry>>()
      val javaClassifiers = LinkedHashMap<ClassId, String>()
      val javaPaths = LinkedHashSet<String>()
      val privateClassifiersByPackage = HashMap<FqName, MutableSet<Name>>()
      val privateCallablesByPackage = HashMap<FqName, MutableSet<Name>>()
      val pkgCache = HashMap<String, FqName>()
      val nameCache = HashMap<String, Name>()
      val samePathEntries = HashMap<String, Entry>()

      fun addEntry(list: MutableList<Entry>, skPath: String, rawPath: String) {
        for (i in 0 until list.size) {
          if (list[i].skeletonPath == skPath) return
        }
        val entry =
            if (skPath == rawPath) {
              samePathEntries.computeIfAbsent(skPath) { Entry(it, it) }
            } else {
              Entry(skPath, rawPath)
            }
        list.add(entry)
      }

      File(path).bufferedReader().useLines { lines ->
        for (rawLine in lines) {
          val line = rawLine.trim()
          if (line.isEmpty() || line[0] == '#') continue
          val t1 = line.indexOf('\t')
          if (t1 < 0) continue
          val t2 = line.indexOf('\t', t1 + 1)
          if (t2 < 0) continue
          val kind = line.substring(0, t1)
          val pkgStr = line.substring(t1 + 1, t2)
          val pkg =
              if (pkgStr.isEmpty()) FqName.ROOT else pkgCache.computeIfAbsent(pkgStr, ::FqName)
          val t3 = line.indexOf('\t', t2 + 1)
          val nameStr = if (t3 < 0) line.substring(t2 + 1) else line.substring(t2 + 1, t3)
          if (nameStr.isEmpty()) continue
          val name = nameCache.computeIfAbsent(nameStr, Name::identifier)
          if (kind == "c") {
            privateClassifiersByPackage.getOrPut(pkg) { HashSet() }.add(name)
            continue
          }
          if (kind == "f") {
            privateCallablesByPackage.getOrPut(pkg) { HashSet() }.add(name)
            continue
          }
          if (t3 < 0) continue
          val t4 = line.indexOf('\t', t3 + 1)
          val skRaw = if (t4 < 0) line.substring(t3 + 1) else line.substring(t3 + 1, t4)
          val skPath = normalizePath(skRaw)
          val rawPath =
              if (t4 >= 0 && t4 + 1 < line.length) {
                val rRaw = line.substring(t4 + 1)
                if (rRaw == skRaw) skPath else normalizePath(rRaw)
              } else {
                skPath
              }
          when (kind) {
            "C" -> {
              val classId = ClassId(pkg, name)
              addEntry(classifiers.getOrPut(classId) { ArrayList(1) }, skPath, rawPath)
            }
            "F" -> {
              val key = pkg to name
              addEntry(functions.getOrPut(key) { ArrayList(1) }, skPath, rawPath)
            }
            "P" -> {
              val key = pkg to name
              addEntry(properties.getOrPut(key) { ArrayList(1) }, skPath, rawPath)
            }
            "J" -> {
              val classId = ClassId(pkg, name)
              javaClassifiers.putIfAbsent(classId, skPath)
              javaPaths += skPath
            }
          }
        }
      }
      return StandInIndex(
          classifiers,
          functions,
          properties,
          javaClassifiers,
          javaPaths.toList(),
          privateClassifiersByPackage,
          privateCallablesByPackage,
      )
    }

    private fun fileNameOf(path: String): String {
      val slash = maxOf(path.lastIndexOf('/'), path.lastIndexOf('\\'))
      return if (slash >= 0) path.substring(slash + 1) else path
    }

    private fun normalizePath(p: String): String =
        if (
            p.startsWith("@") ||
                (p.startsWith("/") &&
                    !p.contains("/./") &&
                    !p.contains("/../") &&
                    !p.endsWith("/."))
        ) {
          p
        } else {
          File(p).absoluteFile.normalize().path
        }

    private fun classIdToQualifier(classId: ClassId): FullTypeQualifier {
      val pkgSegments = classId.packageFqName.pathSegments().map { it.asString() }
      val clsSegments = classId.relativeClassName.pathSegments().map { it.asString() }
      return FullTypeQualifier.unsafeBuildQualifier(
          segments = pkgSegments + clsSegments,
          pkg = pkgSegments,
          names = clsSegments,
      )
    }
  }
}

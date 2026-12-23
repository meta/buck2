/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kotlin.compilerplugins.kosabi.stubsgen.util

import com.facebook.kotlin.compilerplugins.kosabi.common.CachedJarIndex
import com.facebook.kotlin.compilerplugins.kosabi.common.ClasspathJarIndex
import java.io.ByteArrayInputStream
import java.io.DataInputStream
import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.jar.JarFile
import org.jetbrains.kotlin.metadata.jvm.deserialization.JvmProtoBufUtil
import org.jetbrains.org.objectweb.asm.ClassReader
import org.jetbrains.org.objectweb.asm.ClassVisitor
import org.jetbrains.org.objectweb.asm.Opcodes

/**
 * Answers whether a `pkg.Name` the sources import is already provided by the stubsgen classpath, so
 * stub generation does not fabricate a class that shadows it.
 *
 * Two classpath shapes defeat the entry-name scan in `parseClasspathFileClassesAndPackages`: jars
 * on its skip list (e.g. kotlinx-coroutines-core-jvm, whose real classes would otherwise gain empty
 * same-FQN phantom stubs), and Kotlin typealiases, which have no class file at all (e.g.
 * `kotlinx.coroutines.Runnable` -> `java.lang.Runnable`; a phantom class stub carries a descriptor
 * no consumer can link against). Both checks read from the jars directly and cache per instance;
 * jars are never modified. Opening a jar reads its whole central directory, so a jar stays open
 * across reads until it is not among the [maxOpenJars] most recently read jars, or until [close].
 * [openJarFile] opens a jar.
 */
class KotlinClasspathDeclarations(
    private val classpath: List<File>,
    private val maxOpenJars: Int = DEFAULT_MAX_OPEN_JARS,
    private val openJarFile: (File) -> JarFile = DEFAULT_OPEN_JAR,
) : AutoCloseable {
  init {
    require(maxOpenJars >= 1) { "maxOpenJars must be at least 1: $maxOpenJars" }
  }

  private val useStaticCache: Boolean = openJarFile === DEFAULT_OPEN_JAR
  private val jarIndexCache = mutableMapOf<String, CachedJarIndex?>()
  private val jarEntriesCache = mutableMapOf<String, Set<String>>()
  private val facadeNamesCache = mutableMapOf<String, Set<String>>()
  private val facadeTypeAliasCache = mutableMapOf<String, Set<String>>()

  /** The open jars by path, least recently read first. */
  private val openJars = LinkedHashMap<String, JarFile>(16, 0.75f, true)
  private var closed = false

  /**
   * [read] applied to [jar]. A failed open is not remembered, so a later read opens the jar again;
   * after [close], each read opens and closes the jar itself.
   */
  private fun <T> readJar(jar: File, read: (JarFile) -> T): T {
    if (closed) return openJarFile(jar).use(read)
    val jarFile =
        openJars[jar.path]
            ?: run {
              if (openJars.size >= maxOpenJars) {
                val eldest = openJars.entries.iterator()
                runCatching { eldest.next().value.close() }
                eldest.remove()
              }
              openJarFile(jar).also { openJars[jar.path] = it }
            }
    return read(jarFile)
  }

  /** Closes every open jar; when closing one throws, the others are still closed. */
  override fun close() {
    closed = true
    val jars = openJars.values.toList()
    openJars.clear()
    var failure: Exception? = null
    for (jarFile in jars) {
      try {
        jarFile.close()
      } catch (e: Exception) {
        failure?.addSuppressed(e) ?: run { failure = e }
      }
    }
    failure?.let { throw it }
  }

  /**
   * True when `pkgSegments.Name` is provided by the classpath: either `pkg/Name.class` exists in
   * some entry (including skip-listed jars), or `Name` is a Kotlin top-level declaration recorded
   * in a file facade of the package. Callers must not fabricate a class stub then.
   */
  fun isProvided(pkgSegments: List<String>, name: String): Boolean {
    if (pkgSegments.isEmpty() || name.isEmpty()) return false
    val pkgPath = pkgSegments.joinToString("/")
    return hasClassEntry(pkgPath, name) || hasKotlinTopLevelName(pkgPath, name)
  }

  /**
   * True when a file facade of package `pkgSegments` on the classpath declares the typealias
   * [name], which has no class file. Unlike [isProvided], the facade's functions and properties do
   * not count.
   */
  fun hasTypeAlias(pkgSegments: List<String>, name: String): Boolean {
    if (pkgSegments.isEmpty() || name.isEmpty()) return false
    val pkgPath = pkgSegments.joinToString("/")
    // A facade declares only names its `d2` holds.
    if (!hasKotlinTopLevelName(pkgPath, name)) return false
    val facades =
        if (useStaticCache) {
          jarsByExactPackage[pkgPath].orEmpty().flatMap { (jar, index) ->
            index.facadesByPackage[pkgPath].orEmpty().map { jar to it }
          }
        } else {
          facadesByPackage[pkgPath].orEmpty()
        }
    return facades.any { (jar, facade) -> name in facadeTypeAliasNames(jar, facade) }
  }

  /**
   * The typealiases a file facade (metadata kind 2) or a multi-file class part (kind 5) declares,
   * read from its `d1` and `d2` metadata.
   */
  private fun facadeTypeAliasNames(jar: File, entry: String): Set<String> =
      facadeTypeAliasCache.getOrPut("${jar.path}!$entry") {
        try {
          val values = readMetadataValues(
              readJar(jar) { jarFile ->
                jarFile.getInputStream(jarFile.getEntry(entry)).use { it.readBytes() }
              },
          )
          val kind = values?.get("k") as? Int
          val d1 = (values?.get("d1") as? List<*>)?.filterIsInstance<String>()
          val d2 = (values?.get("d2") as? List<*>)?.filterIsInstance<String>()
          if ((kind != 2 && kind != 5) || d1 == null || d2 == null) {
            emptySet()
          } else {
            val (resolver, pkg) =
                JvmProtoBufUtil.readPackageDataFrom(d1.toTypedArray(), d2.toTypedArray())
            pkg.typeAliasList.mapTo(HashSet()) { resolver.getString(it.name) }
          }
        } catch (e: Exception) {
          emptySet()
        }
      }

  /**
   * The binary names (`a/b/proto$Event`) of the classpath classes whose qualified name is
   * [qualifiedName] (`a.b.proto.Event`), read from every class entry of every jar (skip-listed jars
   * included), with `/` and `$` both read as name separators. A qualified name does not tell its
   * package from its outer classes; a binary name does, so this answers what a written name can
   * denote whatever the letter case of its segments.
   */
  fun binaryNamesOf(qualifiedName: String): Set<String> =
      qualifiedNameIndex[qualifiedName].orEmpty()

  /**
   * [binaryNamesOf] for one name, looked up in the jars' entry sets instead of an index of every
   * class on the classpath: each split of [qualifiedName] into a package and outer classes is
   * checked as a class entry. For callers that ask about a few names, where building the index
   * would cost more than all their lookups (it reads every class entry of every jar).
   */
  fun binaryNamesOfOneName(qualifiedName: String): Set<String> {
    val segments = qualifiedName.split('.')
    if (segments.any { it.isEmpty() }) return emptySet()
    var result: MutableSet<String>? = null
    val sb = StringBuilder(qualifiedName.length + 6)
    if (useStaticCache) {
      val exactMap = jarsByExactPackage
      for (packageSize in 0 until segments.size) {
        sb.setLength(0)
        for (i in 0 until packageSize) {
          if (i > 0) sb.append('/')
          sb.append(segments[i])
        }
        val pkgPath = sb.toString()
        val candidates = exactMap[pkgPath] ?: continue
        if (packageSize > 0) sb.append('/')
        for (i in packageSize until segments.size) {
          if (i > packageSize) sb.append('$')
          sb.append(segments[i])
        }
        val binaryNameLen = sb.length
        sb.append(".class")
        val entry = sb.toString()
        for (c in candidates) {
          if (c.second.classEntries.contains(entry)) {
            if (result == null) result = sortedSetOf()
            result.add(entry.substring(0, binaryNameLen))
            break
          }
        }
      }
      return result ?: emptySet()
    }
    for (packageSize in 0 until segments.size) {
      sb.setLength(0)
      for (i in segments.indices) {
        if (i > 0) sb.append(if (i <= packageSize) '/' else '$')
        sb.append(segments[i])
      }
      val binaryNameLen = sb.length
      sb.append(".class")
      if (hasClassEntry(sb.toString())) {
        if (result == null) result = sortedSetOf()
        result.add(sb.substring(0, binaryNameLen))
      }
    }
    return result ?: emptySet()
  }

  /**
   * The simple names of the classes nested in the classpath class [binaryName] (`a/b/Outer`) and in
   * its classpath superclasses and interfaces, transitively: the nested classifiers that a subclass
   * body reaches by simple name.
   */
  fun inheritedNestedNamesOf(binaryName: String): Set<String> =
      inheritedNestedNamesCache.getOrPut(binaryName) {
        supertypeClosure(binaryName, skipUnreadable = false).flatMapTo(mutableSetOf()) {
          it.nestedNames
        }
      }

  /** True when a class entry of the classpath lies in package [pkgPath] (`a/b`) or below it. */
  fun hasPackage(pkgPath: String): Boolean =
      if (useStaticCache) {
        pkgPath in staticPackageIndex
      } else {
        pkgPath in packageIndex
      }

  /** True when the class [binaryName] (`a/b/Outer$Inner`) has a class entry on the classpath. */
  fun hasClass(binaryName: String): Boolean = hasClassEntry("$binaryName.class")

  /**
   * The interface bounds of every class type parameter with two or more bounds that the classpath
   * class [binaryName] declares, or its classpath superclasses and interfaces declare,
   * transitively, as the binary names of the bounds mapped to how many type arguments each takes
   * (the largest one when the attributes disagree). The `Signature` attribute tells an interface
   * bound from a class bound whether or not the bound's own class file is on the classpath. A class
   * file that the reader cannot read adds no bounds.
   */
  fun multiBoundInterfaceBoundsOf(binaryName: String): Map<String, Int> =
      multiBoundInterfaceBoundsCache.getOrPut(binaryName) {
        val bounds = linkedMapOf<String, Int>()
        for (header in supertypeClosure(binaryName, skipUnreadable = true)) {
          for (parameter in header.signature?.let(::signatureTypeParameters).orEmpty()) {
            if (parameter.boundCount < 2) continue
            for (bound in parameter.interfaceBounds) {
              bound.binaryName?.let { bounds.merge(it, bound.typeArguments, ::maxOf) }
            }
          }
        }
        bounds
      }

  /**
   * The headers of the classpath class [binaryName] and of its classpath superclasses and
   * interfaces, transitively, `java/lang/Object` excepted. A class file that the reader cannot read
   * is skipped when [skipUnreadable] is true; otherwise the reader's error is thrown.
   */
  private fun supertypeClosure(binaryName: String, skipUnreadable: Boolean): List<ClassHeader> {
    val headers = mutableListOf<ClassHeader>()
    val seen = mutableSetOf<String>()
    val queue = ArrayDeque(listOf(binaryName))
    while (queue.isNotEmpty()) {
      val current = queue.removeFirst()
      if (current == "java/lang/Object" || !seen.add(current)) continue
      val header =
          try {
            classHeader(current)
          } catch (e: RuntimeException) {
            if (!skipUnreadable) throw e
            null
          } ?: continue
      header.superName?.let { queue += it }
      queue += header.interfaces
      headers += header
    }
    return headers
  }

  /**
   * The header of the classpath class [binaryName], read once per class; null when no jar has the
   * class. Throws what the class reader throws for a class file it cannot read.
   */
  private fun classHeader(binaryName: String): ClassHeader? {
    if (classHeaderCache.containsKey(binaryName)) return classHeaderCache[binaryName]
    val header = classBytes(binaryName)?.let { readClassHeader(binaryName, it) }
    classHeaderCache[binaryName] = header
    return header
  }

  private fun readClassHeader(binaryName: String, bytes: ByteArray): ClassHeader {
    var superName: String? = null
    var interfaces: List<String> = emptyList()
    var signature: String? = null
    val nestedNames = mutableListOf<String>()
    ClassReader(bytes)
        .accept(
            object : ClassVisitor(Opcodes.ASM9) {
              override fun visit(
                  version: Int,
                  access: Int,
                  name: String?,
                  classSignature: String?,
                  superClass: String?,
                  superInterfaces: Array<out String>?,
              ) {
                superName = superClass
                interfaces = superInterfaces?.toList().orEmpty()
                signature = classSignature
              }

              // The classes directly nested in the class, as its InnerClasses attribute lists them
              // (a nested class also lists its outer class: `outerName` tells).
              override fun visitInnerClass(
                  name: String?,
                  outerName: String?,
                  innerName: String?,
                  access: Int,
              ) {
                if (outerName == binaryName && innerName != null) nestedNames += innerName
              }
            },
            ClassReader.SKIP_CODE or ClassReader.SKIP_DEBUG or ClassReader.SKIP_FRAMES,
        )
    return ClassHeader(superName, interfaces, signature, nestedNames)
  }

  /**
   * Maps each exact package path (`a/b`, or `""` for the default package) to the classpath jars
   * that contain at least one `.class` entry directly in that package. Built once from
   * [ClasspathJarIndex] so lookups across ~1,000-jar classpaths inspect only 0–2 jars instead of
   * scanning the entire classpath.
   */
  private val jarsByExactPackage: Map<String, List<Pair<File, CachedJarIndex>>> by lazy {
    val map = HashMap<String, MutableList<Pair<File, CachedJarIndex>>>()
    for (jar in classpath) {
      val index = cachedIndexOf(jar) ?: continue
      val pair = Pair(jar, index)
      for (pkg in index.exactPackages) {
        map.getOrPut(pkg) { ArrayList(2) }.add(pair)
      }
    }
    map
  }

  private val staticPackageIndex: Set<String> by lazy {
    val packages = HashSet<String>()
    for (jar in classpath) {
      val index = cachedIndexOf(jar) ?: continue
      packages.addAll(index.packages)
    }
    packages
  }

  private val packageIndex: Set<String> by lazy {
    val packages = mutableSetOf<String>()
    for (jar in classpath) {
      for (entry in entriesOf(jar)) {
        if (!entry.endsWith(".class") || entry.startsWith("META-INF/")) continue
        var dir = entry.substringBeforeLast('/', "")
        while (dir.isNotEmpty() && packages.add(dir)) {
          dir = dir.substringBeforeLast('/', "")
        }
      }
    }
    packages
  }

  private val qualifiedNameIndex: Map<String, Set<String>> by lazy {
    val index = mutableMapOf<String, MutableSet<String>>()
    for (jar in classpath) {
      for (entry in entriesOf(jar)) {
        if (!entry.endsWith(".class") || entry.startsWith("META-INF/")) continue
        val binaryName = entry.removeSuffix(".class")
        index
            .getOrPut(binaryName.replace('/', '.').replace('$', '.')) { sortedSetOf() }
            .add(binaryName)
      }
    }
    index
  }

  private val inheritedNestedNamesCache = mutableMapOf<String, Set<String>>()

  private val multiBoundInterfaceBoundsCache = mutableMapOf<String, Map<String, Int>>()

  private val classHeaderCache = mutableMapOf<String, ClassHeader?>()

  /**
   * What the supertype walks read of a classpath class file: its superclass, its interfaces, its
   * class `Signature` attribute and the simple names of the classes nested directly in it.
   */
  private class ClassHeader(
      val superName: String?,
      val interfaces: List<String>,
      val signature: String?,
      val nestedNames: List<String>,
  )

  private fun classBytes(binaryName: String): ByteArray? {
    val entry = "$binaryName.class"
    val jar =
        if (useStaticCache) {
          val lastSlash = binaryName.lastIndexOf('/')
          val pkg = if (lastSlash > 0) binaryName.substring(0, lastSlash) else ""
          jarsByExactPackage[pkg]?.firstOrNull { it.second.classEntries.contains(entry) }?.first
        } else {
          classpath.firstOrNull { entriesOf(it).contains(entry) }
        } ?: return null
    return try {
      readJar(jar) { jarFile ->
        jarFile.getInputStream(jarFile.getJarEntry(entry)).use { it.readBytes() }
      }
    } catch (e: Exception) {
      null
    }
  }

  private fun cachedIndexOf(jar: File): CachedJarIndex? {
    val key = jar.path
    if (jarIndexCache.containsKey(key)) return jarIndexCache[key]
    val index = ClasspathJarIndex.get(jar)
    jarIndexCache[key] = index
    return index
  }

  private fun entriesOf(jar: File): Set<String> {
    val key = jar.path
    return jarEntriesCache.getOrPut(key) {
      if (useStaticCache) {
        cachedIndexOf(jar)?.classEntries ?: emptySet()
      } else {
        try {
          readJar(jar) { jarFile -> jarFile.entries().asSequence().map { it.name }.toSet() }
        } catch (e: Exception) {
          emptySet()
        }
      }
    }
  }

  private fun hasClassEntry(pkgPath: String, name: String): Boolean {
    val entry = "$pkgPath/$name.class"
    if (useStaticCache) {
      val candidates = jarsByExactPackage[pkgPath] ?: return false
      return candidates.any { it.second.classEntries.contains(entry) }
    }
    return hasClassEntry(entry)
  }

  private fun hasClassEntry(entry: String): Boolean {
    if (useStaticCache) {
      val lastSlash = entry.lastIndexOf('/')
      val pkg = if (lastSlash > 0) entry.substring(0, lastSlash) else ""
      val candidates = jarsByExactPackage[pkg] ?: return false
      return candidates.any { it.second.classEntries.contains(entry) }
    }
    return classpath.any { jar -> entriesOf(jar).contains(entry) }
  }

  private fun hasKotlinTopLevelName(pkgPath: String, name: String): Boolean {
    if (useStaticCache) {
      val candidates = jarsByExactPackage[pkgPath] ?: return false
      for ((jar, index) in candidates) {
        val facades = index.facadesByPackage[pkgPath] ?: continue
        for (facade in facades) {
          val names = index.getOrLoadFacadeD2(facade) { readFacadeD2Uncached(jar, facade) }
          if (names.contains(name)) return true
        }
      }
      return false
    }
    return facadesByPackage[pkgPath].orEmpty().any { (jar, facade) ->
      facadeD2Names(jar, facade).contains(name)
    }
  }

  /**
   * The file facades of every classpath entry, keyed by their exact package path (`a/b`): a facade
   * in a subpackage declares names of another package and must not mark an import provided. Built
   * once, so a lookup does not scan every entry of every jar.
   */
  private val facadesByPackage: Map<String, List<Pair<File, String>>> by lazy {
    val index = mutableMapOf<String, MutableList<Pair<File, String>>>()
    for (jar in classpath) {
      for (entry in entriesOf(jar)) {
        if (isLikelyFileFacade(entry)) {
          index.getOrPut(entry.substringBeforeLast('/')) { mutableListOf() }.add(jar to entry)
        }
      }
    }
    index
  }

  private fun isLikelyFileFacade(entry: String): Boolean {
    if (!entry.endsWith(".class")) return false
    val simple = entry.substringAfterLast('/')
    // File facades (FooKt, including multifile parts FooKt__BarKt). Custom @JvmName facades
    // do not match; they stay stub-eligible, which fails loud rather than wrong.
    return simple.endsWith("Kt.class")
  }

  private fun readFacadeD2Uncached(jar: File, entry: String): Set<String>? =
      try {
        readMetadataD2(
            readJar(jar) { jarFile ->
              jarFile.getInputStream(jarFile.getEntry(entry)).use { it.readBytes() }
            },
        )
      } catch (e: Exception) {
        null
      }

  private fun facadeD2Names(jar: File, entry: String): Set<String> {
    val key = "${jar.path}!$entry"
    facadeNamesCache[key]?.let {
      return it
    }
    val loaded = readFacadeD2Uncached(jar, entry) ?: return emptySet()
    facadeNamesCache[key] = loaded
    return loaded
  }

  /**
   * Minimal class-file reader returning the kotlin.Metadata `d2` string array. Only the constant
   * pool and the class-level Runtime(In)visibleAnnotations are walked; anything unexpected yields
   * an empty set so stub generation keeps its previous behavior.
   */
  internal fun readMetadataD2(classBytes: ByteArray): Set<String> =
      (readMetadataValues(classBytes)?.get("d2") as? List<*>)?.filterIsInstance<String>()?.toSet()
          ?: emptySet()

  /**
   * The element values of the class's kotlin.Metadata annotation (`k` an [Int], `d1` and `d2`
   * string lists), or null without one or on anything unexpected.
   */
  private fun readMetadataValues(classBytes: ByteArray): Map<String, Any>? {
    try {
      val buf = ByteBuffer.wrap(classBytes).order(ByteOrder.BIG_ENDIAN)
      if (buf.int != 0xCAFEBABE.toInt()) return null
      buf.getShort() // minor
      buf.getShort() // major
      val cpCount = buf.getShort().toInt() and 0xFFFF
      val utf8 = arrayOfNulls<String>(cpCount)
      val ints = arrayOfNulls<Int>(cpCount)
      var i = 1
      while (i < cpCount) {
        when (val tag = buf.get().toInt() and 0xFF) {
          1 -> {
            val len = buf.getShort().toInt() and 0xFFFF
            val bytes = ByteArray(len)
            buf.get(bytes)
            // Class-file strings are modified UTF-8; the standard decoder mangles
            // supplementary characters, so decode through readUTF.
            utf8[i] =
                DataInputStream(
                    ByteArrayInputStream(byteArrayOf((len ushr 8).toByte(), len.toByte()) + bytes),
                )
                    .readUTF()
          }
          7,
          8,
          16,
          19,
          20 -> buf.getShort()
          15 -> {
            buf.get()
            buf.getShort()
          }
          9,
          10,
          11,
          12,
          17,
          18 -> buf.int
          3 -> ints[i] = buf.int
          4 -> buf.int
          5,
          6 -> {
            buf.long
            i++
          }
          else -> return null
        }
        i++
      }
      fun utf(idx: Int): String? = if (idx in 1 until cpCount) utf8[idx] else null
      fun int(idx: Int): Int? = if (idx in 1 until cpCount) ints[idx] else null
      buf.getShort() // access_flags
      buf.getShort() // this_class
      buf.getShort() // super_class
      repeat(buf.getShort().toInt() and 0xFFFF) { buf.getShort() } // interfaces
      repeat(buf.getShort().toInt() and 0xFFFF) { // fields
        repeat(3) { buf.getShort() }
        repeat(buf.getShort().toInt() and 0xFFFF) { // attributes
          buf.getShort()
          val len = buf.int
          buf.position(buf.position() + len)
        }
      }
      repeat(buf.getShort().toInt() and 0xFFFF) { // methods
        repeat(3) { buf.getShort() }
        repeat(buf.getShort().toInt() and 0xFFFF) { // attributes
          buf.getShort()
          val len = buf.int
          buf.position(buf.position() + len)
        }
      }
      repeat(buf.getShort().toInt() and 0xFFFF) { // class attributes
        val nameIdx = buf.getShort().toInt() and 0xFFFF
        val len = buf.int
        val end = buf.position() + len
        val attrName = utf(nameIdx)
        if (attrName == "RuntimeInvisibleAnnotations" || attrName == "RuntimeVisibleAnnotations") {
          val numAnnotations = buf.getShort().toInt() and 0xFFFF
          repeat(numAnnotations) {
            val typeName = utf(buf.getShort().toInt() and 0xFFFF)
            val numPairs = buf.getShort().toInt() and 0xFFFF
            val pairs = mutableMapOf<String, Any>()
            repeat(numPairs) {
              val elemName = utf(buf.getShort().toInt() and 0xFFFF) ?: ""
              pairs[elemName] = readElementValue(buf, ::utf, ::int)
            }
            if (typeName == "Lkotlin/Metadata;") return pairs
          }
        }
        buf.position(end)
      }
    } catch (e: Exception) {
      return null
    }
    return null
  }

  private fun readElementValue(buf: ByteBuffer, utf: (Int) -> String?, int: (Int) -> Int?): Any {
    return when (val tag = buf.get().toInt().toChar()) {
      's' -> utf(buf.getShort().toInt() and 0xFFFF) ?: ""
      '[' -> {
        val n = buf.getShort().toInt() and 0xFFFF
        List(n) { readElementValue(buf, utf, int) }
      }
      'I' -> int(buf.getShort().toInt() and 0xFFFF) ?: ""
      'c' -> utf(buf.getShort().toInt() and 0xFFFF) ?: ""
      'e' -> {
        buf.getShort()
        buf.getShort()
        ""
      }
      '@' -> {
        // Nested annotation: skip type + pairs without interpreting them.
        buf.getShort()
        val n = buf.getShort().toInt() and 0xFFFF
        repeat(n) {
          buf.getShort()
          readElementValue(buf, utf, int)
        }
        ""
      }
      else -> {
        // Primitive constant (2-byte index) or anything unexpected: consume the index.
        buf.getShort()
        ""
      }
    }
  }

  companion object {
    /** Well below common per-process file descriptor limits. */
    const val DEFAULT_MAX_OPEN_JARS = 64

    private val DEFAULT_OPEN_JAR: (File) -> JarFile = ::JarFile
  }
}

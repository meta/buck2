/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kotlin.compilerplugins.kosabi.common

import java.io.File
import java.io.IOException
import java.lang.management.ManagementFactory
import java.nio.file.Files
import java.nio.file.attribute.BasicFileAttributes
import java.util.AbstractMap
import java.util.Collections
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
import java.util.jar.JarFile
import javax.management.ObjectName
import javax.management.StandardMBean

/**
 * Per-JAR index shared across [parseClasspathFileClassesAndPackages] and
 * `KotlinClasspathDeclarations`, avoiding repeated ZIP central-directory scans within long-lived
 * daemons and compile workers.
 */
class CachedJarIndex
internal constructor(
    val classEntries: Set<String>,
    val packages: Set<String>,
    val exactPackages: Set<String>,
    val facadesByPackage: Map<String, List<String>>,
    private val facadeD2Cache: ConcurrentHashMap<String, Set<String>>,
    private val outerSpecsHolder: AtomicReference<Array<Any>?>,
) {
  @Volatile private var cachedQualifiers: Pair<Set<FullTypeQualifier>, Set<List<String>>>? = null

  @Suppress("UNCHECKED_CAST")
  fun outerQualifiersAndPackages(): Pair<Set<FullTypeQualifier>, Set<List<String>>> {
    cachedQualifiers?.let {
      return it
    }
    val existingRaw = outerSpecsHolder.get()
    val result =
        if (existingRaw == null) {
          val (computedRaw, computedResult) = computeOuterSpecsAndQualifiers(classEntries)
          outerSpecsHolder.compareAndSet(null, computedRaw)
          computedResult
        } else {
          val specs = existingRaw[0] as Array<Any?>
          val pkgs = existingRaw[1] as Set<List<String>>
          val count = specs.size / 4
          val outerFTQs = HashSet<FullTypeQualifier>(count * 4 / 3 + 1)
          var i = 0
          while (i < specs.size) {
            outerFTQs.add(
                FullTypeQualifier.unsafeBuildQualifier(
                    segments = specs[i] as List<String>,
                    pkg = specs[i + 1] as List<String>,
                    names = specs[i + 2] as List<String>,
                    member = specs[i + 3] as String?,
                ),
            )
            i += 4
          }
          Pair(outerFTQs, pkgs)
        }
    cachedQualifiers = result
    return result
  }

  fun getOrLoadFacadeD2(entry: String, loader: () -> Set<String>?): Set<String> {
    facadeD2Cache[entry]?.let {
      return it
    }
    val loaded = loader() ?: return Collections.emptySet()
    val safe = jdkSet(loaded)
    return facadeD2Cache.putIfAbsent(entry, safe) ?: safe
  }
}

/**
 * Bounded, lock-free-read cache of [CachedJarIndex] keyed by `(absolutePath, size,
 * lastModifiedNanos)`.
 *
 * Raw scan results are anchored on the platform MBean server using bootstrap JDK types only, so
 * per-compilation compiler plugin `URLClassLoader`s share one scan per JAR across a Gradle daemon,
 * compile worker, or persistent Buck2 worker without pinning any plugin classloader. In-place JAR
 * updates change size or mtime and naturally miss.
 */
object ClasspathJarIndex {
  private const val MBEAN_NAME = "com.facebook.kotlin.kosabi:type=ClasspathJarIndex,layout=v2"
  private const val MAX_CACHED_JARS = 2048

  private val localCache = ConcurrentHashMap<String, CachedJarIndex>()
  private val sharedCache: ConcurrentHashMap<String, Array<Any>>
  private val sharedOrder: ConcurrentLinkedQueue<String>

  init {
    val pair = initSharedState()
    sharedCache = pair.first
    sharedOrder = pair.second
  }

  @Suppress("UNCHECKED_CAST")
  private fun initSharedState():
      Pair<ConcurrentHashMap<String, Array<Any>>, ConcurrentLinkedQueue<String>> {
    return try {
      val lock: Any = ClassLoader.getPlatformClassLoader()
      val server = ManagementFactory.getPlatformMBeanServer()
      val name = ObjectName(MBEAN_NAME)
      synchronized(lock) {
        if (!server.isRegistered(name)) {
          val state = arrayOf<Any>(
              ConcurrentHashMap<String, Array<Any>>(),
              ConcurrentLinkedQueue<String>(),
          )
          val entry: Map.Entry<Any, Any> = AbstractMap.SimpleEntry<Any, Any>(MBEAN_NAME, state)
          server.registerMBean(StandardMBean(entry, Map.Entry::class.java), name)
        }
        val state = server.getAttribute(name, "Value") as Array<Any>
        Pair(
            state[0] as ConcurrentHashMap<String, Array<Any>>,
            state[1] as ConcurrentLinkedQueue<String>,
        )
      }
    } catch (_: Throwable) {
      Pair(ConcurrentHashMap(), ConcurrentLinkedQueue())
    }
  }

  @Suppress("UNCHECKED_CAST", "detekt.SwallowedException")
  fun get(file: File): CachedJarIndex? {
    val key = cacheKey(file) ?: return null
    localCache[key]?.let {
      return it
    }
    var raw = sharedCache[key]
    if (raw == null) {
      val scanned = scanJarRaw(file) ?: return null
      val existing = sharedCache.putIfAbsent(key, scanned)
      if (existing != null) {
        raw = existing
      } else {
        raw = scanned
        sharedOrder.add(key)
        while (sharedCache.size > MAX_CACHED_JARS) {
          val oldest = sharedOrder.poll() ?: break
          sharedCache.remove(oldest)
        }
      }
    }
    val wrapped = CachedJarIndex(
        classEntries = raw[0] as Set<String>,
        packages = raw[1] as Set<String>,
        exactPackages = raw[2] as Set<String>,
        facadesByPackage = raw[3] as Map<String, List<String>>,
        facadeD2Cache = raw[4] as ConcurrentHashMap<String, Set<String>>,
        outerSpecsHolder = raw[5] as AtomicReference<Array<Any>?>,
    )
    val prev = localCache.putIfAbsent(key, wrapped)
    if (prev != null) return prev
    if (localCache.size > MAX_CACHED_JARS) {
      localCache.clear()
      localCache[key] = wrapped
    }
    return wrapped
  }

  private fun cacheKey(file: File): String? {
    return try {
      val attrs = Files.readAttributes(file.toPath(), BasicFileAttributes::class.java)
      if (!attrs.isRegularFile) return null
      "${file.absolutePath}|${attrs.size()}|${attrs.lastModifiedTime().to(TimeUnit.NANOSECONDS)}"
    } catch (_: IOException) {
      null
    }
  }

  @Suppress("detekt.SwallowedException")
  private fun scanJarRaw(file: File): Array<Any>? {
    return try {
      JarFile(file).use { jarFile ->
        val approx = jarFile.size()
        val classEntries = HashSet<String>(approx * 4 / 3 + 1)
        val packages = HashSet<String>()
        val exactPackages = HashSet<String>()
        val facades = HashMap<String, MutableList<String>>()
        val entries = jarFile.entries()
        while (entries.hasMoreElements()) {
          val name = entries.nextElement().name
          if (!name.endsWith(".class") || name.startsWith("META-INF/")) continue
          classEntries.add(name)
          val lastSlash = name.lastIndexOf('/')
          if (lastSlash > 0) {
            val exactDir = name.substring(0, lastSlash)
            if (exactPackages.add(exactDir)) {
              var dir = exactDir
              while (dir.isNotEmpty() && packages.add(dir)) {
                val prevSlash = dir.lastIndexOf('/')
                dir = if (prevSlash > 0) dir.substring(0, prevSlash) else ""
              }
            }
            if (name.endsWith("Kt.class")) {
              facades.getOrPut(exactDir) { ArrayList(2) }.add(name)
            }
          } else {
            exactPackages.add("")
          }
        }
        arrayOf<Any>(
            classEntries,
            packages,
            exactPackages,
            facades,
            ConcurrentHashMap<String, Set<String>>(),
            AtomicReference<Array<Any>?>(null),
        )
      }
    } catch (_: IOException) {
      null
    }
  }
}

private fun jdkList(src: List<String>): List<String> =
    if (src.isEmpty()) Collections.emptyList() else ArrayList(src)

private fun jdkSet(src: Set<String>): Set<String> =
    if (src.isEmpty()) Collections.emptySet() else HashSet(src)

private fun computeOuterSpecsAndQualifiers(
    classEntries: Set<String>,
): Pair<Array<Any>, Pair<Set<FullTypeQualifier>, Set<List<String>>>> {
  val specs = ArrayList<Any?>(classEntries.size)
  val outerFTQs = HashSet<FullTypeQualifier>(classEntries.size)
  val pkgs = HashSet<List<String>>()
  for (name in classEntries) {
    val lastSlash = name.lastIndexOf('/')
    val dollar = name.indexOf('$', lastSlash + 1)
    if (dollar >= 0) {
      val afterDollar = if (dollar + 1 < name.length) name[dollar + 1] else '\u0000'
      val isNestedOrSynthetic =
          afterDollar == '$' ||
              afterDollar in '0'..'9' ||
              classEntries.contains(name.substring(0, dollar) + ".class")
      if (isNestedOrSynthetic) {
        if (lastSlash > 0) {
          val dirParts = name.substring(0, lastSlash).split("/")
          val firstUpper = dirParts.indexOfFirst { it.isNotEmpty() && it[0].isUpperCase() }
          pkgs.add(jdkList(if (firstUpper == -1) dirParts else dirParts.subList(0, firstUpper)))
        } else {
          pkgs.add(Collections.emptyList())
        }
        continue
      }
    }
    val qualifier = FullTypeQualifier(name.removeSuffix(".class").split("/"))
    val pkg = jdkList(qualifier.pkg)
    pkgs.add(pkg)
    if (qualifier.outerClassOnlyQualifier() != null) {
      outerFTQs.add(qualifier)
      specs.add(jdkList(qualifier.segments))
      specs.add(pkg)
      specs.add(jdkList(qualifier.names))
      specs.add(qualifier.member)
    }
  }
  return Pair(arrayOf<Any>(specs.toTypedArray(), pkgs), Pair(outerFTQs, pkgs))
}

/**
 * returns a Pair of [1] Set<FullTypeQualifier>: set of outerClass FTQs in classpaths, [2]
 * Set<List<String>>: set of strings of package segments in classpath. [1] used to determine the
 * outerClass FTQ from class name so a/b/c.class -> a.b.C [2] used for ClassLevelFunction, these
 * functions will exist in class [package]/[FileName]Kt.class. Since [FileName] is not known at
 * function check, we are assuming same [package] will be in same classpath when checking
 */
@Suppress("detekt.SwallowedException")
fun parseClasspathFileClassesAndPackages(
    classpath: List<File>,
): Pair<Set<FullTypeQualifier>, Set<List<String>>> {
  val perJar = ArrayList<Pair<Set<FullTypeQualifier>, Set<List<String>>>>(classpath.size)
  var totalOuter = 0
  var totalPkgs = 0
  for (file in classpath) {
    if (shouldSkipLookup(file.path)) {
      continue
    }
    val index = ClasspathJarIndex.get(file)
    if (index == null) {
      Logger.log("[Possible error]: failed to open jar file: ${file.canonicalPath}")
      continue
    }
    val data = index.outerQualifiersAndPackages()
    perJar.add(data)
    totalOuter += data.first.size
    totalPkgs += data.second.size
  }
  val outerFTQs = HashSet<FullTypeQualifier>(totalOuter * 4 / 3 + 1)
  val pkgs = HashSet<List<String>>(totalPkgs * 4 / 3 + 1)
  for ((jarOuter, jarPkgs) in perJar) {
    outerFTQs.addAll(jarOuter)
    pkgs.addAll(jarPkgs)
  }
  return Pair(outerFTQs, pkgs)
}

internal fun shouldSkipLookup(path: String): Boolean {
  // skip lookup in large kotlin/java libraries that doesn't have known CONST val exports used in
  // our codebase
  if (
      // Filtering out at least guava, failaccess, listeneablefuture
      path.contains("/java/com/google/guava/") ||
          path.contains("/com.google.guava/guava/") ||
          // Filtering out at least stdlib, annotations, parcelize
          path.contains("/org/jetbrains/kotlin/") ||
          path.contains("/org.jetbrains.kotlin/kotlin-stdlib") ||
          path.contains("/org/jetbrains/kotlinx/kotlinx-coroutines-android/") ||
          path.contains("/org/jetbrains/kotlinx/kotlinx-coroutines-core-jvm/") ||
          path.contains("/org.jetbrains.kotlinx/kotlinx-coroutines-android/") ||
          path.contains("/org.jetbrains.kotlinx/kotlinx-coroutines-core-jvm/") ||
          path.contains("/third-party/java/kotlin/")
  ) {
    return true
  }

  return false
}

/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle

import java.io.BufferedOutputStream
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.IOException
import java.io.PrintStream
import java.io.UncheckedIOException
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardCopyOption
import java.util.Collections
import java.util.Comparator
import java.util.concurrent.ConcurrentHashMap
import java.util.jar.JarEntry
import java.util.jar.JarOutputStream
import java.util.regex.Pattern
import java.util.zip.CRC32
import java.util.zip.ZipEntry
import java.util.zip.ZipFile
import java.util.zip.ZipInputStream
import java.util.zip.ZipOutputStream
import javax.tools.ToolProvider
import org.gradle.api.GradleException
import org.gradle.api.file.ConfigurableFileCollection
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.logging.Logging
import org.gradle.api.provider.ListProperty
import org.gradle.api.provider.Property
import org.gradle.workers.WorkAction
import org.gradle.workers.WorkParameters

/** Runs the two Kosabi kotlinc invocations in-process, in an isolated compiler classloader. */
abstract class KosabiWorkAction : WorkAction<KosabiWorkAction.Params> {
  interface Params : WorkParameters {
    val sources: ConfigurableFileCollection

    val javaSources: ConfigurableFileCollection

    val javacArgs: ListProperty<String>

    val javaAbi: Property<String>

    /** abi-gen's `unknownReturnValueStatus`; empty passes the option not at all. */
    val unknownReturnValueStatus: Property<String>

    /** abi-gen's `abiValidationMode`; empty passes the option not at all. */
    val abiValidationMode: Property<String>

    /** Pass abi-gen's `unreadableDeclarations`, from [topLevels] minus the stand-ins. */
    val unreadableDeclarations: Property<Boolean>

    /** The [TopLevels] lists of the siblings the ABI stubs. */
    val topLevels: ConfigurableFileCollection

    /** The build's root directory, against which the lists name their sources. */
    val rootDir: DirectoryProperty

    val standIns: Property<Boolean>

    val draft: Property<Boolean>

    val headerModeType: Property<String>

    val draftOption: Property<String>

    /** `-Dkosabi.inProcessStubsgen`: `true`, `false`, or empty for the default. */
    val inProcessStubsgen: Property<String>

    val standInJvmDefault: Property<String>

    val standInJvmDefaultPaths: Property<String>

    val lazyStandIns: Property<String>

    val standInJvmDefaultPathsFile: RegularFileProperty

    val fallbackJar: RegularFileProperty

    val standInList: RegularFileProperty

    val classpath: ConfigurableFileCollection

    val stubsgenPlugin: RegularFileProperty

    val abiGenPlugin: RegularFileProperty

    val compilerArgs: ListProperty<String>

    val jdkHome: Property<String>

    val jdkVersion: Property<String>

    val mode: Property<String>

    val completeClasspath: Property<Boolean>

    val compilerClasspath: ConfigurableFileCollection

    /** Sibling typealias summaries (KosabiAliasesTask outputs); flat mode only. */
    val depAliases: ConfigurableFileCollection

    /** Sibling skeleton indexes and body-stripped skeleton directories ([KosabiAliasesTask]). */
    val depSkeletons: ConfigurableFileCollection

    /** `kosabi.standInSelection` (`lazy` enables FIR-driven lazy skeleton resolution). */
    val standInSelection: Property<String>

    /** `kosabi.skeletonStandIns` (replaces raw `.kt` stand-ins with body-stripped skeletons). */
    val skeletonStandIns: Property<Boolean>

    /** The `<project path>=<jar>` `kosabi.abiClasspathSubstitutions` entries on the classpath. */
    val substitutions: ListProperty<String>

    /** See [KosabiAbiTask.compileSubstitutions]. */
    val compileSubstitutions: ListProperty<String>

    /** See [KosabiAbiTask.fragmentSources]. */
    val fragmentSources: ListProperty<String>

    val defaultFragment: Property<String>

    /** See [KosabiAbiTask.declarationSources]. */
    val declarationSources: ConfigurableFileCollection

    val declarationArgs: ListProperty<String>

    val declarationClasspath: ConfigurableFileCollection

    val declarationJdkHome: Property<String>

    val declarationJdkVersion: Property<String>

    val abiJar: RegularFileProperty

    val abiDir: DirectoryProperty

    /** `kosabi.isolation`: "worker" sends each kotlinc run to a [KosabiCompileWorkers] slot. */
    val isolation: Property<String>

    /** The slots and the `-Xmx` of the "worker" pool. */
    val workerSlots: Property<Int>

    val workerHeap: Property<String>

    val workDir: DirectoryProperty
  }

  companion object {
    private const val STUBSGEN = "plugin:com.facebook.kotlin.compilerplugins.kosabi.stubsgen_k2"
    private const val ABI_GEN = "plugin:com.facebook.k2.jvm.abi.gen"
    private const val ABI_GEN_GRADLE = "plugin:com.facebook.k2.jvm.abi.gen.gradle"
    private const val CORE_PROCESSOR_CLASS = "com.facebook.K2JvmAbiCommandLineProcessor"
    private const val GRADLE_PROCESSOR_CLASS = "com.facebook.K2JvmAbiGradleCommandLineProcessor"
    private const val FIXED_TIME = 315532800000L // 1980-01-01, reproducible jars

    /** The abi-gen option that runs stubgen inside the ABI compile. */
    internal const val STUBSGEN_DIR = "stubsgenDir"

    /** Whether an unset `kosabi.inProcessStubsgen` runs stubgen inside the ABI compile. */
    internal const val IN_PROCESS_STUBSGEN_DEFAULT = true

    private const val CLI_SERVICE =
        "META-INF/services/org.jetbrains.kotlin.compiler.plugin.CommandLineProcessor"

    private val DECLARED = ConcurrentHashMap<String, Boolean>()
    private val REGISTERED_PROCESSORS = ConcurrentHashMap<String, Set<String>>()

    /**
     * Plugin option prefix for Gradle-only `k2-jvm-abi-gen` options on [abiGenJar]: the dedicated
     * `com.facebook.k2.jvm.abi.gen.gradle` plugin ID when the jar registers
     * [GRADLE_PROCESSOR_CLASS], falling back to `com.facebook.k2.jvm.abi.gen` for pre-split jars.
     */
    internal fun gradleAbiGenPlugin(abiGenJar: File): String =
        if (declaresProcessor(abiGenJar, GRADLE_PROCESSOR_CLASS)) ABI_GEN_GRADLE else ABI_GEN

    internal fun declaresProcessor(jar: File, processorClass: String): Boolean =
        registeredProcessors(jar).contains(processorClass)

    private fun registeredProcessors(jar: File): Set<String> =
        REGISTERED_PROCESSORS.computeIfAbsent(
            "${jar.absolutePath}:${jar.length()}:${jar.lastModified()}",
        ) {
          try {
            ZipFile(jar).use { z ->
              val service = z.getEntry(CLI_SERVICE) ?: return@computeIfAbsent emptySet()
              z.getInputStream(service)
                  .readBytes()
                  .decodeToString()
                  .lines()
                  .map { l -> l.substringBefore('#').trim() }
                  .filter { c -> c.isNotEmpty() }
                  .toSet()
            }
          } catch (e: IOException) {
            emptySet()
          }
        }

    /**
     * Formats abi-gen's `abiValidationMode` plugin option for [value] (`off`, `warn`, or `error`),
     * or returns null when unset.
     */
    internal fun abiValidationModeArg(value: String): String? =
        when (value) {
          "" -> null
          "off",
          "warn",
          "error" -> "$ABI_GEN:abiValidationMode=$value"
          else ->
              throw GradleException(
                  "${KosabiPlugin.ABI_VALIDATION_MODE} must be off, warn, or error: $value",
              )
        }

    internal fun decideReuse(
        reuseDisabled: Boolean,
        state: Path,
        abiJar: Path,
        computeKey: () -> String,
        decide: (String) -> AbiReuse.Decision,
    ): Pair<String?, AbiReuse.Decision> {
      if (reuseDisabled) return null to AbiReuse.Decision(false, "disabled")
      // Hash inputs before compiling so recordReuse never stamps a jar built from earlier bytes
      // with a key computed after a mid-build source edit.
      val key = computeKey()
      if (!Files.exists(abiJar)) return key to AbiReuse.Decision(false, "no ABI jar")
      if (!Files.exists(state)) return key to AbiReuse.Decision(false, "no state")
      return key to decide(key)
    }

    internal fun recordReuse(
        reuseDisabled: Boolean,
        existingKey: String?,
        record: (String) -> Unit,
    ) {
      if (reuseDisabled || existingKey == null) return
      record(existingKey)
    }

    /**
     * Whether stubgen runs inside the ABI compile, for the `kosabi.inProcessStubsgen` [value]. Only
     * an abi-gen jar that [supports] the option can; an explicit `true` on one that does not
     * [warn]s and keeps stubgen as its own compile.
     */
    internal fun inProcessStubsgen(
        value: String,
        supports: () -> Boolean,
        warn: () -> Unit,
    ): Boolean {
      val on =
          when (value) {
            "" -> IN_PROCESS_STUBSGEN_DEFAULT
            "true" -> true
            "false" -> false
            else -> throw GradleException("kosabi.inProcessStubsgen must be true or false: $value")
          }
      if (!on) return false
      if (supports()) return true
      if (value == "true") warn()
      return false
    }

    /**
     * Whether a `CommandLineProcessor` of compiler plugin [jar] (restricted to [processorClass]
     * when non-null) declares the option [name], that is, whether one of its classes holds [name]
     * as a whole string constant. Read from the jar without loading it, once per path, size and
     * modification time.
     */
    internal fun declaresOption(
        jar: File,
        name: String,
        processorClass: String? = null,
    ): Boolean =
        DECLARED.computeIfAbsent(
            "${jar.absolutePath}:${jar.length()}:${jar.lastModified()}:${processorClass.orEmpty()}:$name",
        ) {
          readDeclaresOption(jar, name, processorClass)
        }

    private fun readDeclaresOption(
        jar: File,
        name: String,
        processorClass: String? = null,
    ): Boolean {
      val utf = name.toByteArray(StandardCharsets.UTF_8)
      // A CONSTANT_Utf8 entry of the constant pool: tag 1, a two-byte length, the bytes.
      val constant = byteArrayOf(1, (utf.size shr 8).toByte(), utf.size.toByte()) + utf
      val expectedClass = processorClass?.replace('.', '/')
      try {
        ZipFile(jar).use { z ->
          val service = z.getEntry(CLI_SERVICE) ?: return false
          val classes =
              z.getInputStream(service)
                  .readBytes()
                  .decodeToString()
                  .lines()
                  .map { l -> l.substringBefore('#').trim().replace('.', '/') }
                  .filter { c -> !c.isEmpty() && (expectedClass == null || c == expectedClass) }
          for (e in Collections.list(z.entries())) {
            val n = e.name
            val own = classes.any { c ->
              n == "$c.class" || (n.startsWith("$c$") && n.endsWith(".class"))
            }
            if (own && indexOf(z.getInputStream(e).readBytes(), constant) >= 0) return true
          }
        }
      } catch (e: IOException) {
        return false
      }
      return false
    }

    private fun indexOf(bytes: ByteArray, part: ByteArray): Int {
      outer@ for (i in 0..bytes.size - part.size) {
        for (j in part.indices) if (bytes[i + j] != part[j]) continue@outer
        return i
      }
      return -1
    }

    /** Writes a reproducible jar: sorted entries, fixed timestamps, no manifest. */
    private fun isEmpty(dir: Path): Boolean {
      try {
        Files.list(dir).use { s ->
          return s.findAny().isEmpty
        }
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
    }

    private fun unjar(jar: Path, to: Path) {
      try {
        ZipInputStream(Files.newInputStream(jar)).use { input ->
          Files.createDirectories(to)
          while (true) {
            val e = input.nextEntry ?: break
            val dst = to.resolve(e.name).normalize()
            if (!dst.startsWith(to)) throw IOException("entry outside the target: " + e.name)
            if (e.isDirectory) {
              Files.createDirectories(dst)
            } else {
              Files.createDirectories(dst.parent)
              Files.copy(input, dst, StandardCopyOption.REPLACE_EXISTING)
            }
          }
        }
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
    }

    private fun sync(from: Path, to: Path) {
      try {
        if (Files.exists(to)) {
          Files.walk(to).use { s ->
            for (f in s.sorted(Comparator.reverseOrder()).toList()) Files.delete(f)
          }
        }
        Files.walk(from).use { s ->
          for (f in s.toList()) {
            val dst = to.resolve(from.relativize(f).toString())
            if (Files.isDirectory(f)) Files.createDirectories(dst) else Files.copy(f, dst)
          }
        }
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
    }

    /** Copies a jar without the classes (and their nested classes) named in [drop]. */
    private fun filterJar(input: Path, out: Path, drop: Set<String>) {
      try {
        ZipFile(input.toFile()).use { z ->
          ZipOutputStream(Files.newOutputStream(out)).use { o ->
            for (e in Collections.list(z.entries())) {
              val n = e.name
              if (n.endsWith(".class")) {
                val c = n.substring(0, n.length - 6)
                val d = c.indexOf('$', c.lastIndexOf('/') + 1)
                if (drop.contains(c) || (d >= 0 && drop.contains(c.substring(0, d)))) continue
              }
              o.putNextEntry(ZipEntry(n))
              z.getInputStream(e).transferTo(o)
              o.closeEntry()
            }
          }
        }
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
    }

    /** Replaces [to] with [from] by renaming (both live under the module's build dir). */
    private fun move(from: Path, to: Path) {
      try {
        if (Files.exists(to)) {
          Files.walk(to).use { s ->
            for (f in s.sorted(Comparator.reverseOrder()).toList()) Files.delete(f)
          }
        }
        Files.createDirectories(to.parent)
        Files.move(from, to, StandardCopyOption.ATOMIC_MOVE)
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
    }

    private fun jar(dir: Path, out: Path) {
      try {
        Files.createDirectories(out.parent)
        val files =
            Files.walk(dir).use { s ->
              s.filter { f -> Files.isRegularFile(f) }
                  .sorted(Comparator.comparing { f: Path -> dir.relativize(f).toString() })
                  .toList()
            }
        // Stored, not deflated: faster to write here and to read for every dependent compile.
        BufferedOutputStream(Files.newOutputStream(out), 1 shl 16).use { os ->
          JarOutputStream(os).use { jos ->
            for (f in files) {
              val bytes = Files.readAllBytes(f)
              val crc = CRC32()
              crc.update(bytes)
              val e = JarEntry(dir.relativize(f).toString().replace(File.separatorChar, '/'))
              e.time = FIXED_TIME
              e.method = ZipEntry.STORED
              e.size = bytes.size.toLong()
              e.compressedSize = bytes.size.toLong()
              e.crc = crc.value
              jos.putNextEntry(e)
              jos.write(bytes)
              jos.closeEntry()
            }
          }
        }
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
    }

    private fun mkdirs(vararg dirs: Path) {
      try {
        for (d in dirs) Files.createDirectories(d)
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
    }

    private fun deleteIfExists(f: Path) {
      try {
        Files.deleteIfExists(f)
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
    }

    private fun write(f: Path, s: String) {
      try {
        Files.writeString(f, s)
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
    }

    private const val PLUGIN_SERVICES = "META-INF/services/org.jetbrains.kotlin.compiler.plugin."

    /**
     * The stand-in sources of a flat ABI, absolute: the selected list (flatsi), or every sibling
     * source (stand-in mode); none otherwise.
     */
    internal fun standInSources(p: Params): List<String> =
        when {
          p.completeClasspath.get() -> emptyList()
          p.standInList.isPresent ->
              KosabiPlugin.lines(p.standInList.get().asFile).map { it.absolutePath }
          p.standIns.get() ->
              StandIns.collect(p.sources.files, p.javaSources.files, p.depAliases.files)
          else -> emptyList()
        }

    internal data class MergedSkeletonIndex(
        val lines: List<String>,
        val rawToSkeleton: Map<String, String>,
        val rawPaths: Set<String>,
        val javaPaths: List<String>,
        val javaClassifiers: Map<Pair<String, String>, String>,
    ) {
      companion object {
        val EMPTY =
            MergedSkeletonIndex(emptyList(), emptyMap(), emptySet(), emptyList(), emptyMap())
      }
    }

    /** Reads and merges all sibling `skeleton-index.txt` files from [depSkeletons]. */
    internal fun readSkeletonIndexes(depSkeletons: Set<File>): MergedSkeletonIndex {
      if (depSkeletons.isEmpty()) return MergedSkeletonIndex.EMPTY
      val lines = LinkedHashSet<String>()
      val rawToSkeleton = LinkedHashMap<String, String>()
      val rawPaths = LinkedHashSet<String>()
      val javaPaths = LinkedHashSet<String>()
      val javaClassifiers = LinkedHashMap<Pair<String, String>, String>()
      for (file in depSkeletons.sorted()) {
        if (!file.isFile) continue
        Files.newBufferedReader(file.toPath()).use { reader ->
          while (true) {
            val rawLine = reader.readLine() ?: break
            val line = rawLine.trim()
            if (line.isEmpty() || line[0] == '#') continue
            lines.add(line)
            val t1 = line.indexOf('\t')
            if (t1 < 0) continue
            val t2 = line.indexOf('\t', t1 + 1)
            if (t2 < 0) continue
            val t3 = line.indexOf('\t', t2 + 1)
            if (t3 < 0) continue
            val kind = line.substring(0, t1)
            val t4 = line.indexOf('\t', t3 + 1)
            when (kind) {
              "C",
              "F",
              "P" -> {
                val skPath = if (t4 < 0) line.substring(t3 + 1) else line.substring(t3 + 1, t4)
                val rawPath =
                    if (t4 >= 0 && t4 + 1 < line.length) line.substring(t4 + 1) else skPath
                rawToSkeleton.putIfAbsent(rawPath, skPath)
                rawPaths.add(rawPath)
              }
              "J" -> {
                val pkg = line.substring(t1 + 1, t2)
                val name = line.substring(t2 + 1, t3)
                val jPath = if (t4 < 0) line.substring(t3 + 1) else line.substring(t3 + 1, t4)
                javaPaths.add(jPath)
                rawPaths.add(jPath)
                javaClassifiers.putIfAbsent(pkg to name, jPath)
              }
            }
          }
        }
      }
      return MergedSkeletonIndex(
          lines = ArrayList(lines),
          rawToSkeleton = rawToSkeleton,
          rawPaths = rawPaths,
          javaPaths = javaPaths.sorted(),
          javaClassifiers = javaClassifiers,
      )
    }

    private val JAVA_PKG_RE = Regex("^\\s*package\\s+([\\w.]+)\\s*;", RegexOption.MULTILINE)
    private val JAVA_IMPORT_RE =
        Regex("^\\s*import\\s+(static\\s+)?([\\w.*]+)\\s*;", RegexOption.MULTILINE)
    private val JAVA_IDENT_RE = Regex("[A-Za-z_$][A-Za-z0-9_$]*")

    /**
     * Selects the transitive closure of sibling `.java` files referenced by [ownJavaFiles] for
     * `javac -sourcepath` in lazy mode (never passed to `kotlinc`).
     */
    internal fun selectJavaStandInsForJavac(
        ownJavaFiles: Collection<File>,
        javaClassifiers: Map<Pair<String, String>, String>,
    ): List<String> {
      if (ownJavaFiles.isEmpty() || javaClassifiers.isEmpty()) return emptyList()
      val selected = LinkedHashSet<String>()
      val visited = HashSet<String>()
      val queue = ArrayDeque<File>()
      for (f in ownJavaFiles) {
        if (f.isFile && visited.add(f.absolutePath)) queue.add(f)
      }
      fun enqueue(path: String?) {
        if (path == null) return
        if (selected.add(path) && visited.add(path)) {
          val f = File(path)
          if (f.isFile) queue.add(f)
        }
      }
      val bySimpleName = HashMap<String, MutableList<Pair<String, String>>>()
      for ((key, path) in javaClassifiers) {
        bySimpleName.getOrPut(key.second) { ArrayList() }.add(key.first to path)
      }
      while (queue.isNotEmpty()) {
        val f = queue.removeFirst()
        val text =
            try {
              Files.readString(f.toPath())
            } catch (_: IOException) {
              continue
            }
        val ownPkg = JAVA_PKG_RE.find(text)?.groupValues?.get(1) ?: ""
        val starPackages = HashSet<String>()
        starPackages.add(ownPkg)
        for (m in JAVA_IMPORT_RE.findAll(text)) {
          val isStatic = m.groupValues[1].isNotEmpty()
          val target = m.groupValues[2]
          if (target.endsWith(".*")) {
            val prefix = target.removeSuffix(".*")
            if (isStatic) {
              val dot = prefix.lastIndexOf('.')
              val pkg = if (dot >= 0) prefix.substring(0, dot) else ""
              val cls = if (dot >= 0) prefix.substring(dot + 1) else prefix
              enqueue(javaClassifiers[pkg to cls])
            } else {
              starPackages.add(prefix)
            }
          } else {
            val dot = target.lastIndexOf('.')
            if (dot < 0) continue
            val parent = target.substring(0, dot)
            val shortName = target.substring(dot + 1)
            if (isStatic) {
              val dot2 = parent.lastIndexOf('.')
              val pkg = if (dot2 >= 0) parent.substring(0, dot2) else ""
              val cls = if (dot2 >= 0) parent.substring(dot2 + 1) else parent
              enqueue(javaClassifiers[pkg to cls])
            } else {
              enqueue(javaClassifiers[parent to shortName])
              // Nested class import `import a.b.Outer.Inner;`
              val dot2 = parent.lastIndexOf('.')
              if (dot2 >= 0) {
                enqueue(javaClassifiers[parent.substring(0, dot2) to parent.substring(dot2 + 1)])
              }
            }
          }
        }
        val words = HashSet<String>()
        for (wm in JAVA_IDENT_RE.findAll(text)) words.add(wm.value)
        for (pkg in starPackages) {
          for (w in words) {
            enqueue(javaClassifiers[pkg to w])
          }
        }
        // Fully qualified references without imports (e.g. protobuf-generated `pkg.ProtoBuf.Foo`).
        for (w in words) {
          val candidates = bySimpleName[w] ?: continue
          for ((pkg, path) in candidates) {
            if (pkg.isNotEmpty() && text.contains(pkg)) enqueue(path)
          }
        }
      }
      return selected.sorted()
    }

    /**
     * All raw sibling source paths readable by abi-gen (for `unreadableDeclarations` filtering):
     * explicit stand-ins plus, in `lazy` selection mode, every indexed sibling file.
     */
    internal fun readableStandInPaths(p: Params): List<String> {
      val base = standInSources(p)
      if (p.completeClasspath.get() || p.standInSelection.getOrElse("") != "lazy") return base
      val indexed = readSkeletonIndexes(p.depSkeletons.files).rawPaths
      if (indexed.isEmpty()) return base
      val out = LinkedHashSet<String>(base.size + indexed.size)
      out.addAll(base)
      out.addAll(indexed)
      return ArrayList(out)
    }

    /**
     * The `unreadableDeclarations` entries abi-gen reads: the siblings' lists minus the stand-ins.
     */
    internal fun unreadableEntries(p: Params, standIns: Collection<String>): List<String> {
      val lists = p.topLevels.files
      val readable = TopLevels.readable(p.rootDir.get().asFile, standIns.map { File(it) }, lists)
      return TopLevels.unreadable(lists, readable)
    }

    /**
     * A jar holding [plugin]'s compiler-plugin service entries alone, written to [out].
     *
     * kotlinc scans what `-Xplugin` names for service entries on every compilation, and holds it
     * open for the run. With the plugin jar on the compiler classpath those entries are all it
     * needs from the jar -- the loader it builds is parent-first, so the registrar's classes come
     * from the compiler's loader either way -- and the scan reads a kilobyte instead of the whole
     * jar. Returns [plugin] when it declares no such service, or cannot be read.
     */
    /**
     * The value classes of the siblings this flat compile may have only as stubs: the union of
     * their [KosabiAliasesTask.VALUE_CLASSES] files.
     */
    internal fun stubbedValueClasses(depAliases: Set<File>): List<String> {
      val names = java.util.TreeSet<String>()
      for (dir in depAliases) {
        val f = dir.toPath().resolve(KosabiAliasesTask.VALUE_CLASSES)
        if (!Files.isRegularFile(f)) continue
        for (line in Files.readAllLines(f)) if (line.isNotBlank()) names.add(line.trim())
      }
      return ArrayList(names)
    }

    internal fun servicesJar(plugin: Path, out: Path): Path {
      try {
        ZipFile(plugin.toFile()).use { z ->
          val services =
              Collections.list(z.entries()).filter { e -> e.name.startsWith(PLUGIN_SERVICES) }
          if (services.isEmpty()) return plugin
          Files.createDirectories(out.parent)
          // One jar holding the entries alone, written beside the compilation's own work.
          ZipOutputStream(Files.newOutputStream(out)).use { o ->
            for (e in services) {
              o.putNextEntry(ZipEntry(e.name))
              z.getInputStream(e).transferTo(o)
              o.closeEntry()
            }
          }
        }
      } catch (e: IOException) {
        // Let kotlinc report what it makes of the jar.
        return plugin
      }
      return out
    }

    internal fun deleteRecursively(dir: Path) {
      if (!Files.exists(dir)) return
      try {
        Files.walk(dir).use { s ->
          for (f in s.sorted(Comparator.reverseOrder()).toList()) Files.delete(f)
        }
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
    }
  }

  override fun execute() {
    val p = parameters
    try {
      run()
    } catch (e: RuntimeException) {
      // A draft that still fails falls back to the module's previous level, so the next level and
      // the real ABI can go on; the real ABI is checked by CompareABI and byte identity anyway.
      if (!p.draft.getOrElse(false) || !p.fallbackJar.isPresent) throw e
      val fallback = p.fallbackJar.get().asFile.toPath()
      val jarOut = p.abiJar.get().asFile.toPath()
      val dirOut = p.abiDir.get().asFile.toPath()
      try {
        Files.createDirectories(jarOut.parent)
        Files.copy(fallback, jarOut, StandardCopyOption.REPLACE_EXISTING)
        deleteRecursively(dirOut)
        Files.createDirectories(dirOut)
        ZipFile(fallback.toFile()).use { z ->
          for (en in Collections.list(z.entries())) {
            if (en.isDirectory) continue
            val t = dirOut.resolve(en.name)
            Files.createDirectories(t.parent)
            z.getInputStream(en).use { input ->
              Files.copy(input, t)
            }
          }
        }
        write(
            p.workDir.get().asFile.toPath().resolve("fallback.txt"),
            e.message.toString(),
        )
      } catch (io: IOException) {
        throw UncheckedIOException(io)
      }
    }
  }

  private fun run() {
    val p = parameters
    val work = p.workDir.get().asFile.toPath()
    val steps = StringBuilder("start " + System.currentTimeMillis() + "\n")
    var last = System.nanoTime()
    val lap = { label: String ->
      val now = System.nanoTime()
      steps.append(label).append(' ').append((now - last) / 1_000_000).append('\n')
      last = now
    }
    val abiJarPath = p.abiJar.get().asFile.toPath()
    val state = work.resolveSibling(work.fileName.toString() + ".key")
    val reused = work.resolveSibling(work.fileName.toString() + ".reused")
    val useLazySelection = !p.completeClasspath.get() && p.standInSelection.getOrElse("") == "lazy"
    val useSkeletonStandIns =
        !useLazySelection && !p.completeClasspath.get() && p.skeletonStandIns.getOrElse(false)
    val mergedSkeletons =
        if (useLazySelection || useSkeletonStandIns) {
          readSkeletonIndexes(p.depSkeletons.files)
        } else {
          MergedSkeletonIndex.EMPTY
        }
    val useLazyIndex = useLazySelection && mergedSkeletons.lines.isNotEmpty()
    val standInPaths = if (useLazyIndex) emptyList() else standInSources(p)
    val precomputedUnreadable =
        if (p.unreadableDeclarations.getOrElse(false) && !p.completeClasspath.get()) {
          val readablePaths = if (useLazyIndex) mergedSkeletons.rawPaths else standInPaths
          unreadableEntries(p, readablePaths)
        } else {
          null
        }
    val cpFiles = ArrayList(p.classpath.files)
    val reuseDisabled = "false" == System.getenv("KOSABI_REUSE")
    val computeKey = { ReuseKey.src(p, KosabiWorkAction::class.java, precomputedUnreadable) }
    val (key, decision) =
        decideReuse(reuseDisabled, state, abiJarPath, computeKey) { computedKey ->
          AbiReuse.decide(state, abiJarPath, computedKey, cpFiles, p)
        }
    lap("key")
    if (decision.reuse) {
      // Nothing the ABI reads changed: the last ABI jar stands, and dependents stay up to date.
      AbiReuse.record(state, key!!, cpFiles)
      write(reused, decision.why)
      val abiDir = p.abiDir.get().asFile.toPath()
      if (!Files.isDirectory(abiDir) || isEmpty(abiDir)) unjar(abiJarPath, abiDir)
      return
    }
    deleteIfExists(state)
    write(reused.resolveSibling(work.fileName.toString() + ".rebuilt"), decision.why)
    deleteIfExists(reused)
    deleteRecursively(work)
    val stubs = work.resolve("stubs")
    val stubClasses = work.resolve("stub-classes")
    val abi = work.resolve("abi")
    val stubsJar = work.resolve("stubs.jar")
    mkdirs(stubs, stubClasses, abi, work.resolve("tmp"))
    val classpathFiles = ArrayList(p.classpath.files)
    val declarations = compileDeclarations(p, work)
    if (declarations != null) classpathFiles.add(declarations.toFile())
    lap("declarations")

    // Flat: sibling classes reached through star imports get explicit imports (StarImports); the
    // rewritten copies stand in for the sources in both Kosabi passes.
    val sources: MutableList<String> =
        if (p.completeClasspath.get()) {
          ArrayList(p.sources.files.map { f -> f.absolutePath })
        } else {
          StarImports.rewrite(
              p.sources.files,
              p.depAliases.files,
              classpathFiles,
              work.resolve("star-imports"),
          )
        }
    lap("starimports")
    val fragments = Fragments.of(p, p.sources.files, sources)
    if (!useLazyIndex) {
      sources.addAll(
          DepAliases.write(p.sources.files, p.depAliases.files, work.resolve("aliases")),
      )
    }
    val classpath = KosabiPlugin.path(classpathFiles)
    // Stand-in mode (flat only): every sibling's sources stand in for its ABI; no stubs.
    var standIns = !useLazyIndex && p.standIns.get() && !p.completeClasspath.get()
    // flatsi: stubs as in flat mode, plus a selected list of sibling sources as stand-ins.
    val selected = !useLazyIndex && p.standInList.isPresent && !p.completeClasspath.get()
    val standInJava = ArrayList<String>()
    val standInKotlin = ArrayList<String>()
    val standInList = work.resolve("stand-ins.txt")
    val skeletonIndexFile = work.resolve("skeleton-index.txt")
    val standInClasses = work.resolve("stand-in-classes")
    // The stand-ins' declarations are readable: they shadow in this compile as in the full one.
    val effectiveStandInPaths =
        if (useSkeletonStandIns && mergedSkeletons.rawToSkeleton.isNotEmpty()) {
          standInPaths.map { path ->
            if (path.endsWith(".kt")) mergedSkeletons.rawToSkeleton[path] ?: path else path
          }
        } else {
          standInPaths
        }
    if (useLazyIndex) {
      write(skeletonIndexFile, mergedSkeletons.lines.joinToString("\n") + "\n")
    } else if (selected) {
      write(standInList, effectiveStandInPaths.joinToString("\n") + "\n")
      for (f in effectiveStandInPaths) {
        (if (f.endsWith(".java")) standInJava else standInKotlin).add(f)
      }
      standIns = true
    } else if (standIns) {
      write(standInList, effectiveStandInPaths.joinToString("\n") + "\n")
      for (f in effectiveStandInPaths) if (f.endsWith(".java")) standInJava.add(f)
    }
    val javaSources = ArrayList<String>()
    for (f in p.javaSources.files) javaSources.add(f.absolutePath)
    javaSources.sort()
    lap("prepare")

    if (p.mode.get() == "header") {
      val headerArgs = common(p, classpath)
      headerArgs.add("-Xheader-mode")
      headerArgs.add(
          "-Xheader-mode-type=" + p.headerModeType.getOrElse("compilation"),
      )
      headerArgs.add("-d")
      headerArgs.add(abi.toString())
      headerArgs.addAll(fragments.args(sources))
      headerArgs.addAll(sources)
      compile("header", headerArgs, "\u0000never", work)
      jar(abi, p.abiJar.get().asFile.toPath())
      sync(abi, p.abiDir.get().asFile.toPath())
      return
    }

    // With every sibling on the classpath as its ABI, nothing is missing for stubs to stand in
    // for: abi-gen reports any type it cannot resolve.
    val runStubsgen = !p.completeClasspath.get() && (!standIns || selected)
    val stubArgs = common(p, classpath)
    stubArgs.add("-Xplugin=" + plugin(p, p.stubsgenPlugin.get().asFile, work, "stubsgen"))
    stubArgs.add("-P")
    stubArgs.add("$STUBSGEN:stubsgen-dir=$stubs")
    stubArgs.add("-P")
    stubArgs.add("$STUBSGEN:stubs-class-dir=$stubClasses")
    stubArgs.add("-d")
    stubArgs.add(work.resolve("tmp").toString())
    stubArgs.addAll(sources)
    stubArgs.addAll(javaSources)
    // Stubsgen sees the selected stand-ins as sources: it stubs only what neither declares.
    stubArgs.addAll(standInKotlin)
    stubArgs.addAll(fragments.args(sources + standInKotlin))
    stubArgs.addAll(standInJava)
    // In-process: the ABI compile runs stubgen itself, on the sources it parses anyway, and reads
    // the stubs as the separate run's output would be read.
    val abiGenJar = p.abiGenPlugin.get().asFile
    val hasGradleProcessor = declaresProcessor(abiGenJar, GRADLE_PROCESSOR_CLASS)
    val abiGenGradle = if (hasGradleProcessor) ABI_GEN_GRADLE else ABI_GEN
    val gradleProcessorClass =
        if (hasGradleProcessor) GRADLE_PROCESSOR_CLASS else CORE_PROCESSOR_CLASS
    val inProcess =
        runStubsgen &&
            inProcessStubsgen(
                p.inProcessStubsgen.getOrElse(""),
                { declaresOption(abiGenJar, STUBSGEN_DIR, gradleProcessorClass) },
            ) {
              // One warning per jar for every copy of these classes: once per build in the Gradle
              // daemon, which replaces the system properties between builds, and once per worker
              // process under process isolation.
              val warned = "kosabi.warned.$STUBSGEN_DIR:" + abiGenJar.absolutePath
              if (System.getProperties().putIfAbsent(warned, "true") == null) {
                Logging.getLogger(KosabiWorkAction::class.java)
                    .warn(
                        "kosabi: {} has no {} option; stubgen runs as its own compile",
                        abiGenJar,
                        STUBSGEN_DIR,
                    )
              }
            }
    if (runStubsgen && !inProcess) {
      compile("stubsgen", stubArgs, "We're done with Stubgen", work)
    }
    lap("stubsgen")
    if (!inProcess) {
      jar(stubClasses, stubsJar)
      lap("stubsjar")
    }

    val abiCp =
        if (inProcess) classpath
        else if (classpath.isEmpty()) stubsJar.toString()
        else classpath + File.pathSeparator + stubsJar
    val abiArgs = common(p, abiCp)
    abiArgs.add("-Xplugin=" + plugin(p, abiGenJar, work, "abigen"))
    abiArgs.add("-P")
    abiArgs.add("$ABI_GEN:outputDir=$abi")
    // An override whose overridden member is unreadable -- a Kosabi stub stands in for the
    // supertype -- has no status to inherit, so abi-gen writes `MustUse` over the resolved one
    // unless `resolved` is passed. Strict validation goes through `abiValidationMode`.
    val unknownStatus = p.unknownReturnValueStatus.getOrElse("")
    if (!unknownStatus.isEmpty()) {
      abiArgs.add("-P")
      abiArgs.add("$abiGenGradle:unknownReturnValueStatus=$unknownStatus")
    }
    abiValidationModeArg(p.abiValidationMode.getOrElse(""))?.let {
      abiArgs.add("-P")
      abiArgs.add(it)
    }
    if (inProcess) {
      steps.append("stubsgen-in-abigen 1\n")
      abiArgs.add("-P")
      abiArgs.add("$abiGenGradle:$STUBSGEN_DIR=$stubs")
      abiArgs.add("-P")
      abiArgs.add("$abiGenGradle:stubsClassDir=$stubClasses")
    }
    if (!p.completeClasspath.get()) {
      val valueClasses = stubbedValueClasses(p.depAliases.files)
      if (!valueClasses.isEmpty()) {
        val list = work.resolve("value-classes.txt")
        write(list, valueClasses.joinToString("\n") + "\n")
        abiArgs.add("-P")
        abiArgs.add("$abiGenGradle:stubbedValueClasses=$list")
      }
    }
    if (precomputedUnreadable != null) {
      val unreadable = work.resolve("unreadable-declarations.txt")
      write(
          unreadable,
          precomputedUnreadable.joinToString("\n") +
              (if (precomputedUnreadable.isEmpty()) "" else "\n"),
      )
      abiArgs.add("-P")
      abiArgs.add("$abiGenGradle:unreadableDeclarations=$unreadable")
    }
    val draft = p.draft.getOrElse(false)
    if (draft && p.draftOption.getOrElse("true").toBoolean()) {
      abiArgs.add("-P")
      abiArgs.add("$abiGenGradle:draft=true")
    }
    if (standIns || useLazyIndex) {
      if (useLazyIndex) {
        abiArgs.add("-P")
        abiArgs.add("$abiGenGradle:standInIndex=$skeletonIndexFile")
        abiArgs.add("-P")
        abiArgs.add("$abiGenGradle:stubInferredTypeCheck=true")
        if (p.unreadableDeclarations.getOrElse(false)) {
          abiArgs.add("-P")
          abiArgs.add("$abiGenGradle:unreadableImplicitTypes=true")
        }
      } else {
        abiArgs.add("-P")
        abiArgs.add("$abiGenGradle:standInSources=$standInList")
      }
      // the -jvm-default mode the stand-ins' own modules compile with (kosabi.standInJvmDefault)
      val siMode = p.standInJvmDefault.getOrElse("no-compatibility")
      if (!siMode.isEmpty()) {
        abiArgs.add("-P")
        abiArgs.add("$abiGenGradle:standInJvmDefault=$siMode")
      }
      // `<mode> <path prefix>` lines for stand-ins from modules in another mode
      val siModes = p.standInJvmDefaultPaths.getOrElse("")
      if (!siModes.isEmpty()) {
        abiArgs.add("-P")
        abiArgs.add("$abiGenGradle:standInJvmDefaultPaths=$siModes")
      }
      // Lazy stand-ins emit only the classes something resolves; when javac then misses a Kotlin
      // stand-in class, the ABI is redone with every stand-in resolved (below).
      if (standIns && p.lazyStandIns.getOrElse("true").toBoolean()) {
        abiArgs.add("-P")
        abiArgs.add("$abiGenGradle:lazyStandIns=true")
      }
      if (!javaSources.isEmpty()) {
        abiArgs.add("-P")
        abiArgs.add("$abiGenGradle:standInClassesDir=$standInClasses")
      }
    }
    abiArgs.add("-d")
    abiArgs.add(abi.toString())
    abiArgs.addAll(sources)
    abiArgs.addAll(javaSources)
    val abiKotlin = ArrayList(sources)
    if (!inProcess) {
      try {
        Files.walk(stubs).use { s ->
          s.filter { f -> f.toString().endsWith(".kt") }
              .sorted()
              .forEach { f ->
                abiArgs.add(f.toString())
                abiKotlin.add(f.toString())
              }
        }
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
    }
    abiArgs.addAll(fragments.args(abiKotlin))
    lap("abiargs")
    compile("abigen", abiArgs, "We're done with ABI", work)
    lap("abigen")
    if (inProcess && !javaSources.isEmpty()) {
      // javac of a mixed module reads the stubs as a jar, as after a separate stubgen run.
      jar(stubClasses, stubsJar)
      lap("stubsjar")
    }
    if (!javaSources.isEmpty()) {
      var javaCp = classpath
      if ((standIns || useLazyIndex) && Files.isDirectory(standInClasses)) {
        val j = work.resolve("stand-in-classes.jar")
        jar(standInClasses, j)
        javaCp = if (javaCp.isEmpty()) j.toString() else javaCp + File.pathSeparator + j
      }
      val javacStandInJava: List<String> =
          if (useLazyIndex && !javaSources.isEmpty()) {
            selectJavaStandInsForJavac(p.javaSources.files, mergedSkeletons.javaClassifiers)
          } else {
            standInJava
          }
      var javacStubs: Path = stubsJar
      if (
          (selected || useLazyIndex) &&
              (!javacStandInJava.isEmpty() || Files.isDirectory(standInClasses))
      ) {
        // flatsi: the selected Java stand-ins go on the source path; stubs of the classes they or
        // the Kotlin stand-ins declare would shadow them with a guessed shape.
        val declared = HashSet(StandIns.javaTypes(javacStandInJava))
        if (Files.isDirectory(standInClasses)) {
          try {
            Files.walk(standInClasses).use { s ->
              s.filter { f -> f.toString().endsWith(".class") }
                  .forEach { f ->
                    val r = standInClasses.relativize(f).toString().replace(File.separatorChar, '/')
                    declared.add(r.substring(0, r.length - 6))
                  }
            }
          } catch (e: IOException) {
            throw UncheckedIOException(e)
          }
        }
        javacStubs = work.resolve("stubs-for-javac.jar")
        filterJar(stubsJar, javacStubs, declared)
      }
      try {
        javac(p, abi, javaCp, javacStubs, javaSources, javacStandInJava, work)
      } catch (e: RuntimeException) {
        if (draft) {
          // A draft without the module's Java classes still serves most consumers; the ones that
          // need them fail their wave-2 ABI and fall back to the chain.
          steps.append("javac-draft-failed 1\n")
          lap("javac")
          jar(abi, p.abiJar.get().asFile.toPath())
          move(abi, p.abiDir.get().asFile.toPath())
          write(work.resolve("steps.txt"), steps.toString())
          return
        }
        val lazy = abiArgs.indexOf("$abiGenGradle:lazyStandIns=true")
        if (!selected || lazy < 0) throw e
        abiArgs.removeAt(lazy)
        abiArgs.removeAt(lazy - 1)
        deleteRecursively(abi)
        deleteRecursively(standInClasses)
        if (inProcess) {
          // The retry runs stubgen again, into empty directories; javac reads its stubs.
          deleteRecursively(stubs)
          deleteRecursively(stubClasses)
          mkdirs(stubs, stubClasses)
        }
        steps.append("javac-retry-eager 1\n")
        compile("abigen", abiArgs, "We're done with ABI", work)
        if (inProcess) jar(stubClasses, stubsJar)
        javaCp = classpath
        if (Files.isDirectory(standInClasses)) {
          val j = work.resolve("stand-in-classes.jar")
          jar(standInClasses, j)
          javaCp = if (javaCp.isEmpty()) j.toString() else javaCp + File.pathSeparator + j
          val declared = HashSet(StandIns.javaTypes(standInJava))
          try {
            Files.walk(standInClasses).use { st ->
              st.filter { f -> f.toString().endsWith(".class") }
                  .forEach { f ->
                    val r = standInClasses.relativize(f).toString().replace(File.separatorChar, '/')
                    declared.add(r.substring(0, r.length - 6))
                  }
            }
          } catch (io: IOException) {
            throw UncheckedIOException(io)
          }
          javacStubs = work.resolve("stubs-for-javac.jar")
          filterJar(stubsJar, javacStubs, declared)
        }
        javac(p, abi, javaCp, javacStubs, javaSources, standInJava, work)
      }
    }
    lap("javac")
    jar(abi, p.abiJar.get().asFile.toPath())
    lap("abijar")
    // The directory consumers compile against: a rename of the fresh output, not a copy.
    move(abi, p.abiDir.get().asFile.toPath())
    lap("abidir")
    steps.append("end ").append(System.currentTimeMillis()).append('\n')
    recordReuse(reuseDisabled, key) { recordKey ->
      AbiReuse.record(state, recordKey, cpFiles)
    }
    lap("record")
    write(work.resolve("steps.txt"), steps.toString())
  }

  /**
   * Compiles the Java sources of a mixed module against its Kotlin ABI, as compileJava compiles
   * them against the Kotlin classes. The full Java classes stand in for their ABI.
   */
  private fun javac(
      p: Params,
      abi: Path,
      classpath: String,
      stubsJar: Path,
      javaSources: List<String>,
      standInJava: List<String>,
      work: Path,
  ) {
    val t0 = System.nanoTime()
    var sources = javaSources
    if (p.javaAbi.get() == "stripped") {
      // javac on copies without code (JavaBodies): the same declarations, bridges and constants,
      // and no body to attribute.
      val stripped = ArrayList<String>()
      var k = 0
      var kept = 0
      for (f in sources) {
        try {
          val strippedText = strip(Files.readString(Path.of(f)))
          if (strippedText == null) {
            stripped.add(f)
            kept++
            continue
          }
          val dest = work.resolve("java-stripped").resolve("J" + k++).resolve(Path.of(f).fileName)
          Files.createDirectories(dest.parent)
          Files.writeString(dest, strippedText)
          stripped.add(dest.toString())
        } catch (e: IOException) {
          throw UncheckedIOException(e)
        }
      }
      write(work.resolve("java-stripped.txt"), "stripped $k kept $kept")
      sources = stripped
    }
    // Stand-ins: the siblings' Java sources, stripped, on the source path, so javac sees their
    // declarations (and writes the bridges the module's classes need) without compiling them.
    var sourcepath: String? = null
    if (!standInJava.isEmpty()) {
      val root = work.resolve("java-stand-ins")
      val pkg = Pattern.compile("^\\s*package\\s+([\\w.]+)\\s*;", Pattern.MULTILINE)
      for (f in standInJava) {
        try {
          val text = Files.readString(Path.of(f))
          val m = pkg.matcher(text)
          val dir = if (m.find()) root.resolve(m.group(1).replace('.', '/')) else root
          Files.createDirectories(dir)
          val strippedText = strip(text)
          Files.writeString(dir.resolve(Path.of(f).fileName), strippedText ?: text)
        } catch (e: IOException) {
          throw UncheckedIOException(e)
        }
      }
      sourcepath = root.toString()
    }
    val args = ArrayList(listOf("-proc:none", "-implicit:none", "-nowarn"))
    if (sourcepath != null) {
      args.add("-sourcepath")
      args.add(sourcepath)
    }
    args.add("-d")
    args.add(abi.toString())
    args.add("-cp")
    args.add(
        abi.toString() +
            (if (classpath.isEmpty()) "" else File.pathSeparator + classpath) +
            File.pathSeparator +
            stubsJar,
    )
    args.addAll(p.javacArgs.get())
    args.addAll(sources)
    val code: Int
    val log: String
    if (p.isolation.get() == "worker") {
      val r = KosabiCompileWorkers.javac(workerPool(), args)
      if (r.code == CompileProtocol.NOT_RUN) {
        throw GradleException("kosabi: cannot run javac:\n${r.log}")
      }
      code = r.code
      log = r.log
    } else {
      val javac = ToolProvider.getSystemJavaCompiler()
      if (javac == null) {
        throw GradleException("kosabi: no system Java compiler for the Java sources")
      }
      val bytes = ByteArrayOutputStream()
      code = javac.run(null, bytes, bytes, *args.toTypedArray())
      log = bytes.toString(StandardCharsets.UTF_8)
    }
    write(work.resolve("javac.log"), args.joinToString("\n") + "\n---\n" + log)
    write(work.resolve("javac.ms"), ((System.nanoTime() - t0) / 1_000_000).toString())
    if (code != 0) {
      val head = if (log.length > 6000) log.substring(0, 6000) + "\n..." else log
      throw GradleException("kosabi javac failed (exit $code):\n$head")
    }
  }

  /**
   * What `-Xplugin` names for [jar]: its service entries alone when the compiler classpath already
   * carries it, so its classes load once per compiler; else the jar itself.
   */
  private fun plugin(p: Params, jar: File, work: Path, step: String): String {
    val onCompilerClasspath =
        p.compilerClasspath.files.any { f -> f.absolutePath == jar.absolutePath }
    if (!onCompilerClasspath) return jar.absolutePath
    return servicesJar(jar.toPath(), work.resolve("$step-services.jar")).toString()
  }

  /**
   * Compiles the `kosabi.declarationCompilations` sources with their own compile's arguments, as a
   * plain kotlinc run, and returns the classes directory; null when there are none.
   */
  private fun compileDeclarations(p: Params, work: Path): Path? {
    val sources = p.declarationSources.files.map { it.absolutePath }.sorted()
    if (sources.isEmpty()) return null
    val out = work.resolve("declarations")
    mkdirs(out)
    val args = arrayListOf("-no-stdlib", "-no-reflect", "-Xsuppress-version-warnings")
    args.addAll(p.declarationArgs.get())
    val jdkHome = p.declarationJdkHome.getOrElse("")
    if (!jdkHome.isEmpty()) {
      args.add("-jdk-home")
      args.add(jdkHome)
    }
    val classpath = KosabiPlugin.path(p.declarationClasspath.files)
    if (!classpath.isEmpty()) {
      args.add("-cp")
      args.add(classpath)
    }
    args.add("-d")
    args.add(out.toString())
    args.addAll(sources)
    compile("declarations", args, "\u0000never", work)
    return out
  }

  private fun common(p: Params, classpath: String): MutableList<String> {
    val args = ArrayList<String>()
    args.add("-no-stdlib")
    args.add("-no-reflect")
    args.add("-Xsuppress-version-warnings")
    args.addAll(p.compilerArgs.get())
    val jdkHome = p.jdkHome.getOrElse("")
    if (!jdkHome.isEmpty()) {
      args.add("-jdk-home")
      args.add(jdkHome)
    }
    if (!classpath.isEmpty()) {
      args.add("-cp")
      args.add(classpath)
    }
    return args
  }

  private fun workerPool(): KosabiCompileWorkers.Pool =
      KosabiCompileWorkers.pool(parameters.workerSlots.get(), parameters.workerHeap.get())

  private fun writeLoader(work: Path, step: String, fresh: Boolean, count: Int, pid: Long) {
    write(
        work.resolve("$step.loader"),
        (if (fresh) "created" else "reused") + " one of " + count + " in process " + pid + "\n",
    )
  }

  private fun compile(step: String, args: List<String>, doneMarker: String, work: Path) {
    val t0 = System.nanoTime()
    val classpath = ArrayList(parameters.compilerClasspath.files)
    val code: Int
    val log: String
    if (parameters.isolation.get() == "worker") {
      val r = KosabiCompileWorkers.run(workerPool(), classpath, args)
      if (r.code == CompileProtocol.NOT_RUN) {
        throw GradleException("kosabi: cannot run kotlinc for $step:\n${r.log}")
      }
      writeLoader(work, step, r.fresh, r.loaders, r.pid)
      code = r.code
      log = r.log
    } else {
      val loaded = CompilerLoaders.load(classpath)
      writeLoader(work, step, loaded.fresh, loaded.count, ProcessHandle.current().pid())
      val bytes = ByteArrayOutputStream()
      try {
        code =
            PrintStream(bytes, true, StandardCharsets.UTF_8).use { err ->
              Kotlinc.exec(loaded.loader, err, args)
            }
      } catch (e: ReflectiveOperationException) {
        throw GradleException("kosabi: cannot run kotlinc for $step", e)
      }
      log = bytes.toString(StandardCharsets.UTF_8)
    }
    write(work.resolve("$step.log"), args.joinToString("\n") + "\n---\n" + log)
    write(work.resolve("$step.ms"), ((System.nanoTime() - t0) / 1_000_000).toString())
    val ok = code == 0 || (code == 2 && log.contains(doneMarker))
    if (!ok) {
      val head = if (log.length > 6000) log.substring(0, 6000) + "\n..." else log
      val subs = parameters.substitutions.getOrElse(emptyList())
      val hint =
          if (subs.isEmpty() || !log.contains("unresolved", ignoreCase = true)) ""
          else
              "\nThis ABI reads the ${KosabiPlugin.ABI_SUBSTITUTIONS} jars ${subs.joinToString()}. " +
                  "A declaration this module uses may be missing from one of them: build that jar " +
                  "from the project's current sources, or drop its substitution."
      throw GradleException("kosabi $step failed (exit $code):\n$head$hint")
    }
  }
}

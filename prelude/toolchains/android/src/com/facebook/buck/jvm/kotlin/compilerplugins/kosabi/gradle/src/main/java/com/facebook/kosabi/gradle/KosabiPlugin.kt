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

import java.io.File
import java.io.IOException
import java.io.UncheckedIOException
import java.nio.file.Files
import javax.inject.Inject
import org.gradle.api.Action
import org.gradle.api.GradleException
import org.gradle.api.Plugin
import org.gradle.api.Project
import org.gradle.api.artifacts.component.ComponentIdentifier
import org.gradle.api.artifacts.component.ProjectComponentIdentifier
import org.gradle.api.artifacts.result.ResolvedComponentResult
import org.gradle.api.artifacts.result.ResolvedDependencyResult
import org.gradle.api.attributes.LibraryElements
import org.gradle.api.file.Directory
import org.gradle.api.model.ObjectFactory
import org.gradle.api.plugins.JavaPluginExtension
import org.gradle.api.provider.Provider
import org.gradle.api.specs.Spec
import org.gradle.api.tasks.SourceSetContainer
import org.gradle.api.tasks.TaskProvider
import org.gradle.api.tasks.compile.JavaCompile
import org.gradle.jvm.tasks.Jar
import org.jetbrains.kotlin.gradle.dsl.KotlinJvmCompilerOptions
import org.jetbrains.kotlin.gradle.dsl.KotlinJvmProjectExtension
import org.jetbrains.kotlin.gradle.dsl.KotlinMultiplatformExtension
import org.jetbrains.kotlin.gradle.plugin.KotlinPlatformType
import org.jetbrains.kotlin.gradle.plugin.getKotlinPluginVersion
import org.jetbrains.kotlin.gradle.tasks.KotlinJvmCompile

/**
 * PoC: Kosabi (Kotlin source-only ABI) for Gradle.
 *
 * Per Kotlin/JVM module it registers `kosabiAbi`, which builds the module's ABI jar from its
 * sources and external jars only (no sibling-module outputs), and publishes that jar as a secondary
 * variant of `apiElements`. Consumers request that variant on their `compileClasspath` (unless
 * `kosabi.consume=false`), so a consumer's compile waits for the producer's cheap ABI task, not for
 * the producer's full compile. Runtime classpaths are unchanged.
 */
abstract class KosabiPlugin : Plugin<Project> {
  companion object {
    const val KOSABI_ABI = "kosabi-abi"
    const val KOSABI_ALIASES = "kosabi-aliases"

    /** A module's public top-level functions and properties ([TopLevels]). */
    const val KOSABI_TOP_LEVELS = "kosabi-top-levels"

    const val UNREADABLE_DECLARATIONS = "kosabi.unreadableDeclarations"

    /** The ABI as a jar, for Kosabi's own tasks: stubsgen reads sibling declarations from jars. */
    const val KOSABI_ABI_JAR = "kosabi-abi-jar"

    /**
     * Wave 1 of mode "wave": a module's draft ABI, flat and tolerant (Kosabi draft=true). Wave-2
     * ABIs compile against the siblings' drafts, so no ABI waits for another ABI. A module without
     * a draft offers its real ABI here.
     */
    const val KOSABI_DRAFT_JAR = "kosabi-draft-jar"

    /**
     * Mode "wave[N]" publishes levels 1..MAX_LEVEL; level k of a module with N levels is its draft
     * k (k < N) or its ABI.
     */
    const val MAX_LEVEL = 3

    const val ABI_SUBSTITUTIONS = "kosabi.abiClasspathSubstitutions"

    internal fun level(k: Int): String {
      return "kosabi-level-$k"
    }

    internal fun lines(f: File): List<File> {
      try {
        val out = ArrayList<File>()
        if (f.isFile) {
          for (l in Files.readAllLines(f.toPath())) {
            if (!l.isBlank()) out.add(File(l.trim()))
          }
        }
        return out
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
    }

    /**
     * The module's mode from the root's kosabi-modes.properties
     * ("path=flat[:deps]|chained|header|class").
     */
    private fun moduleMode(project: Project): String {
      val modes = modesFile(project)
      if (modes == null) return "flat"
      // Properties treats ':' as a separator, so keys are written without the leading ':'.
      return modes.getProperty(project.path.substring(1), "flat").trim()
    }

    /** The root's kosabi-modes.properties, or null when there is none. */
    private fun modesFile(project: Project): java.util.Properties? {
      val f =
          project.rootProject.file(
              project.providers
                  .gradleProperty("kosabi.modesFile")
                  .getOrElse("kosabi-modes.properties"),
          )
      if (!f.isFile) return null
      val modes = java.util.Properties()
      try {
        Files.newBufferedReader(f.toPath()).use { r ->
          modes.load(r)
        }
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
      return modes
    }

    /**
     * Whether a sibling (project path with the leading ':', e.g. ":core") publishes a Kosabi ABI:
     * it has a modes-file entry with a mode other than "class". Siblings absent from the modes file
     * (e.g. multiplatform modules the Kosabi plugin never sees) and "class" siblings do not; flat
     * consumers keep their real class jars instead of stubbing them.
     */
    internal fun hasKosabiAbi(modes: java.util.Properties?, projectPath: String): Boolean {
      if (modes == null) return false
      val m = modes.getProperty(projectPath.substring(1))
      return m != null && m.trim() != "class"
    }

    private fun collectProjects(
        component: ResolvedComponentResult,
        projects: MutableSet<String>,
        seen: MutableSet<ComponentIdentifier>,
    ) {
      if (!seen.add(component.id)) return
      val id = component.id
      if (id is ProjectComponentIdentifier) {
        projects.add(id.projectPath)
      }
      for (dep in component.dependencies) {
        if (dep is ResolvedDependencyResult) {
          collectProjects(dep.selected, projects, seen)
        }
      }
    }

    /** The subset of the module's Java options that shapes its classes. */
    internal fun javacArgs(t: JavaCompile): List<String> {
      val args = ArrayList<String>()
      val o = t.options
      if (o.release.isPresent) {
        args.add("--release")
        args.add(o.release.get().toString())
      } else {
        args.add("-source")
        args.add(t.sourceCompatibility)
        args.add("-target")
        args.add(t.targetCompatibility)
      }
      if (o.encoding != null) {
        args.add("-encoding")
        args.add(o.encoding!!)
      }
      args.addAll(o.compilerArgs)
      return args
    }

    /** The subset of the module's Kotlin options that shapes its ABI. */
    internal fun compilerArgs(o: KotlinJvmCompilerOptions): List<String> {
      val args = ArrayList<String>()
      args.add("-module-name")
      // Verbatim: the compiler sanitizes the META-INF/<module>.kotlin_module file name itself,
      // while metadata d2 records this name as is. (A sanitized name here changed d2 and the
      // classes regenerated from kept inline bodies away from stock.)
      args.add(o.moduleName.get())
      if (o.jvmTarget.isPresent) {
        args.add("-jvm-target")
        args.add(o.jvmTarget.get().target)
      }
      if (o.languageVersion.isPresent) {
        args.add("-language-version")
        args.add(o.languageVersion.get().version)
      }
      if (o.apiVersion.isPresent) {
        args.add("-api-version")
        args.add(o.apiVersion.get().version)
      }
      if (o.jvmDefault.isPresent) {
        args.add("-jvm-default=" + o.jvmDefault.get().compilerArgument)
      }
      for (optIn in o.optIn.get()) {
        args.add("-opt-in=$optIn")
      }
      if (o.javaParameters.getOrElse(false)) {
        args.add("-java-parameters")
      }
      if (o.noJdk.getOrElse(false)) {
        args.add("-no-jdk")
      }
      args.addAll(o.freeCompilerArgs.get())
      return args
    }

    /**
     * The JDK that [compile]'s kotlinc resolves against, as a `-jdk-home` value: its Kotlin
     * toolchain's JDK, or "" when the task sets `-no-jdk` or its own `-jdk-home` (KGP passes the
     * toolchain's too, but kotlinc takes the last value, the task's own). Without it, Kosabi's
     * in-process kotlinc runs resolve against the JDK that runs them, and a call such as
     * `list.removeLast()` binds to a different declaration in a kept inline body than in the real
     * one.
     */
    internal fun jdkHome(compile: KotlinJvmCompile): String {
      val o = compile.compilerOptions
      if (o.noJdk.getOrElse(false)) return ""
      if (o.freeCompilerArgs.get().any { a -> a == "-jdk-home" || a.startsWith("-jdk-home=") }) {
        return ""
      }
      // KGP passes `buildJvm`'s home (KotlinCompile.callCompilerAsync); it is internal to KGP.
      val toolchain: Any = compile.kotlinJavaToolchainProvider.get()
      val cannot = "kosabi: cannot read the JDK of ${compile.path} from ${toolchain.javaClass.name}"
      val getter =
          generateSequence<Class<*>>(toolchain.javaClass) { c -> c.superclass }
              .flatMap { c -> c.declaredMethods.asSequence() }
              .firstOrNull { m ->
                m.parameterCount == 0 &&
                    (m.name == "getBuildJvm" || m.name.startsWith("getBuildJvm$"))
              } ?: throw GradleException("$cannot: this Kotlin Gradle plugin has no buildJvm")
      try {
        val jvm = (getter.invoke(toolchain) as Provider<*>).get()
        return (jvm.javaClass.getMethod("getJavaHome").invoke(jvm) as File).absolutePath
      } catch (e: ReflectiveOperationException) {
        throw GradleException(cannot, e)
      } catch (e: ClassCastException) {
        throw GradleException(cannot, e)
      }
    }

    /**
     * The kotlin-compiler-embeddable version Kosabi's kotlinc runs use: -Pkosabi.compilerClasspath
     * when set (a KGP bootstrap or dev version has no published compiler), else the project's KGP
     * version.
     */
    internal fun compilerVersion(kgpVersion: String?, overrideVersion: String?): String? {
      return if (overrideVersion == null || overrideVersion.isBlank()) {
        kgpVersion
      } else {
        overrideVersion.trim()
      }
    }

    /** Jar directories per compiler line: "<version prefix>=<directory>", comma-separated. */
    const val PLUGIN_DIRS = "kosabi.pluginDirs"

    /** abi-gen's handling of an override whose inherited return-value status it cannot read. */
    const val UNKNOWN_RETURN_VALUE_STATUS = "kosabi.unknownReturnValueStatus"

    /** abi-gen's `abiValidationMode` (`off`, `warn`, or `error`; unset leaves it off). */
    const val ABI_VALIDATION_MODE = "kosabi.abiValidationMode"

    /**
     * The Kotlin version a module's own compile runs when that is not the build's: KGP's
     * `compilerVersion`, the version its Build Tools API compilation uses, when it differs from the
     * version KGP itself carries. Null when the module compiles on KGP's own compiler.
     */
    internal fun ownCompilerVersion(kgpVersion: String?, moduleVersion: String?): String? {
      val own = moduleVersion?.trim()
      if (own.isNullOrEmpty() || own == kgpVersion?.trim()) return null
      return own
    }

    /** The compiler line of a version: major.minor of its release part ("2.4.20-RC2" -> "2.4"). */
    internal fun compilerLine(version: String): String {
      val release = version.substringBefore('-')
      val first = release.indexOf('.')
      if (first < 0) return release
      val second = release.indexOf('.', first + 1)
      return if (second < 0) release else release.substring(0, second)
    }

    /**
     * The jar directory [PLUGIN_DIRS] maps a compiler version to: the entry whose version prefix is
     * the longest one the version starts with, or null when no entry matches.
     */
    internal fun mappedPluginDir(spec: String?, version: String): String? {
      var best: String? = null
      var bestLength = -1
      for (entry in (spec ?: "").split(',')) {
        if (entry.isBlank()) continue
        val separator = entry.indexOf('=')
        val prefix = if (separator < 0) "" else entry.substring(0, separator).trim()
        val dir = if (separator < 0) "" else entry.substring(separator + 1).trim()
        if (prefix.isEmpty() || dir.isEmpty()) {
          throw GradleException(
              "$PLUGIN_DIRS takes <version prefix>=<directory> entries: '${entry.trim()}'",
          )
        }
        if (startsWithVersionPrefix(version, prefix) && prefix.length > bestLength) {
          best = dir
          bestLength = prefix.length
        }
      }
      return best
    }

    /** A prefix matches whole version components: "2.4" matches "2.4.21", never "2.41.0". */
    internal fun startsWithVersionPrefix(version: String, prefix: String): Boolean {
      if (!version.startsWith(prefix)) return false
      if (version.length == prefix.length) return true
      val next = version[prefix.length]
      return next == '.' || next == '-'
    }

    /** A directory holds the Kosabi jars of a compiler line when both plugin jars are in it. */
    internal fun hasKosabiJars(dir: Directory): Boolean {
      return dir.file("stubsgen_k2.jar").asFile.isFile &&
          dir.file("k2-jvm-abi-gen.jar").asFile.isFile
    }

    /**
     * The kotlin-compiler-embeddable version Kosabi's kotlinc runs for a module: its own compiler
     * version, else the build's ([compilerVersion]).
     */
    internal fun abiCompilerVersion(
        ownVersion: String?,
        kgpVersion: String?,
        overrideVersion: String?,
    ): String? {
      return ownVersion ?: compilerVersion(kgpVersion, overrideVersion)
    }

    /** KGP's compilerVersion for this module: the Kotlin version its own compile runs. */
    @OptIn(
        org.jetbrains.kotlin.gradle.ExperimentalKotlinGradlePluginApi::class,
        org.jetbrains.kotlin.buildtools.api.ExperimentalBuildToolsApi::class,
    )
    private fun moduleCompilerVersion(kotlin: KotlinJvmProjectExtension): String? {
      return kotlin.compilerVersion.orNull
    }

    /**
     * `kosabi.abiClasspathSubstitutions=<project path>=<jar>,...`, as a map. The jar may hold `=`,
     * a project path may not, so the first one separates them.
     */
    internal fun abiSubstitutions(spec: String?): Map<String, String> {
      if (spec == null || spec.isBlank()) return emptyMap()
      val out = LinkedHashMap<String, String>()
      for (entry in spec.split(',')) {
        if (entry.isBlank()) continue
        val mark = entry.indexOf('=')
        val projectPath = if (mark < 0) "" else entry.substring(0, mark).trim()
        val jar = if (mark < 0) "" else entry.substring(mark + 1).trim()
        if (projectPath.isEmpty() || jar.isEmpty()) {
          throw GradleException(
              "$ABI_SUBSTITUTIONS takes <project path>=<jar> entries: '${entry.trim()}'",
          )
        }
        if (out.containsKey(projectPath)) {
          throw GradleException("$ABI_SUBSTITUTIONS names '$projectPath' twice")
        }
        out[projectPath] = jar
      }
      return out
    }

    /**
     * The jar of one `kosabi.abiClasspathSubstitutions` entry: a relative path is resolved against
     * [rootDir], the root project's directory, so one property names one jar for every module that
     * reads it. A jar that is not there is a configuration error: an ABI built without it would be
     * wrong rather than missing.
     */
    internal fun substitutionJar(rootDir: File, projectPath: String, jar: String): File {
      val f = File(jar).let { if (it.isAbsolute) it else File(rootDir, jar) }
      if (!f.isFile) {
        throw GradleException(
            "$ABI_SUBSTITUTIONS: $projectPath has no jar at ${f.absolutePath}",
        )
      }
      return f
    }

    /**
     * The project one `kosabi.abiClasspathSubstitutions` key names. A key naming no project of the
     * build cannot be caught later: the project it meant keeps its place on the ABI classpaths and
     * the jar is added to all of them, so the build stays green and slow.
     */
    internal fun substitutedProject(rootProject: Project, projectPath: String): Project {
      val found = rootProject.findProject(projectPath)
      if (found == null || found.path != projectPath) {
        throw GradleException(
            "$ABI_SUBSTITUTIONS: '$projectPath' is no project of this build" +
                if (found == null) "" else "; that project's path is '${found.path}'",
        )
      }
      return found
    }

    /**
     * The classifiers that [projectPath]'s main sources declare and [jar] lacks, read once per
     * build for all modules. A configuration input: it is read again before a configuration cache
     * entry is reused.
     */
    private fun substitutionMissing(
        project: Project,
        projectPath: String,
        jar: File,
    ): Provider<List<String>> {
      val extra = project.rootProject.extensions.extraProperties
      val key = "kosabi.substitutionMissing $projectPath $jar"
      synchronized(extra) {
        if (extra.has(key)) {
          @Suppress("UNCHECKED_CAST")
          return extra.get(key) as Provider<List<String>>
        }
        val substituted = project.rootProject.project(projectPath)
        val missing =
            project.providers.of(Substitutions.Missing::class.java) { s ->
              s.parameters.sources.from(project.provider { mainSources(substituted) })
              s.parameters.jar.set(jar)
            }
        extra.set(key, missing)
        return missing
      }
    }

    /**
     * The source sets of [p]'s JVM main compilation (Kotlin JVM or multiplatform) and its Java main
     * source set. Read when the task graph is built, after every project is configured.
     */
    private fun mainSources(p: Project): List<Any> {
      val out = ArrayList<Any>()
      when (val kotlin = p.extensions.findByName("kotlin")) {
        is KotlinJvmProjectExtension ->
            kotlin.target.compilations.getByName("main").allKotlinSourceSets.mapTo(out) {
              it.kotlin
            }
        is KotlinMultiplatformExtension ->
            for (t in kotlin.targets) {
              if (t.platformType != KotlinPlatformType.jvm) continue
              t.compilations.getByName("main").allKotlinSourceSets.mapTo(out) { it.kotlin }
            }
      }
      val java = p.extensions.findByType(JavaPluginExtension::class.java)
      java?.sourceSets?.findByName("main")?.let { out.add(it.allJava) }
      if (out.isEmpty()) {
        p.logger.warn(
            "kosabi: {} has no Kotlin JVM, Kotlin multiplatform or Java main sources that this " +
                "plugin can read, so its {} jar is not checked",
            p.path,
            ABI_SUBSTITUTIONS,
        )
      }
      return out
    }

    internal fun path(files: Iterable<File>): String {
      val sb = StringBuilder()
      for (f in files) {
        if (sb.isNotEmpty()) sb.append(File.pathSeparatorChar)
        sb.append(f.absolutePath)
      }
      return sb.toString()
    }
  }

  @Inject protected abstract fun getObjects(): ObjectFactory

  override fun apply(project: Project) {
    val ext = project.extensions.create("kosabi", KosabiExtension::class.java)
    ext.enabled.convention(
        project.providers.gradleProperty("kosabi.enabled").map { it.toBoolean() }.orElse(true),
    )
    ext.consume.convention(
        project.providers.gradleProperty("kosabi.consume").map { it.toBoolean() }.orElse(true),
    )
    // Unset: each module's mode comes from kosabi-modes.properties (default "flat").
    ext.mode.convention(project.providers.gradleProperty("kosabi.mode"))
    // Keep the compiler's application environment between in-process compilations; without it
    // every kotlinc call rebuilds it under a global lock.
    if (System.getProperty("kotlin.environment.keepalive") == null) {
      System.setProperty("kotlin.environment.keepalive", "true")
    }
    ext.pluginDir.convention(
        project.layout.projectDirectory.dir(
            project.providers.gradleProperty("kosabi.pluginDir").orElse("."),
        ),
    )
    project.dependencies.attributesSchema.attribute(LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE) { s
      ->
      s.compatibilityRules.add(KosabiCompatibilityRule::class.java)
      s.disambiguationRules.add(KosabiDisambiguationRule::class.java)
    }
    KosabiReturnValueStatus.registerCheckerRecorder(project)
    project.pluginManager.withPlugin("org.jetbrains.kotlin.jvm") {
      project.afterEvaluate { pr -> configure(pr, ext) }
    }
  }

  private fun configure(project: Project, ext: KosabiExtension) {
    if (!ext.enabled.get()) {
      return
    }
    val main = project.extensions.getByType(SourceSetContainer::class.java).getByName("main")
    val hasJava = !main.java.matching { f -> f.include("**/*.java") }.isEmpty
    val kotlin = project.extensions.getByType(KotlinJvmProjectExtension::class.java)
    val kotlinSources =
        kotlin.sourceSets.getByName("main").kotlin.matching { f -> f.include("**/*.kt") }

    // Consumers: compile against Kosabi ABIs of sibling modules (falls back to classes/jar).
    // With kosabi.consume=false the ABI tasks stay registered and publishing, but consumers
    // keep the real classes; the ABI tasks then run only when the graph requests them.
    val compileClasspath = project.configurations.getByName("compileClasspath")
    if (ext.consume.get()) {
      val stock =
          compileClasspath.attributes.getAttribute(LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE)
              ?: getObjects().named(LibraryElements::class.java, LibraryElements.JAR)
      compileClasspath.attributes.attribute(
          LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
          getObjects().named(LibraryElements::class.java, KOSABI_ABI),
      )
      JavaCompileGuard.guard(
          project,
          project.tasks.named("compileJava", JavaCompile::class.java),
          compileClasspath,
          stock,
          main.java,
      )
      ProcessorTaskGuard.guard(project, compileClasspath, stock)
    }

    // Every Kotlin module publishes its public typealiases for flat consumers.
    val aliases =
        project.tasks.register("kosabiAliases", KosabiAliasesTask::class.java) { t ->
          t.sources.from(kotlinSources)
          if (hasJava) {
            t.javaSources.from(main.java.matching { f -> f.include("**/*.java") })
          }
          t.outputDir.set(project.layout.buildDirectory.dir("kosabi/aliases"))
          t.topLevels.set(project.layout.buildDirectory.file("kosabi/top-levels.txt"))
          t.rootDir.set(project.rootDir)
          t.listTopLevels.set(
              project.providers
                  .gradleProperty(UNREADABLE_DECLARATIONS)
                  .map { it.toBoolean() }
                  .orElse(true),
          )
        }
    project.configurations.getByName("apiElements").outgoing.variants.create("kosabiAliases") { v ->
      v.attributes.attribute(
          LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
          getObjects().named(LibraryElements::class.java, KOSABI_ALIASES),
      )
      v.artifact(aliases.flatMap { it.outputDir }) { a -> a.type = "directory" }
    }
    project.configurations.getByName("apiElements").outgoing.variants.create("kosabiTopLevels") { v
      ->
      v.attributes.attribute(
          LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
          getObjects().named(LibraryElements::class.java, KOSABI_TOP_LEVELS),
      )
      v.artifact(aliases.flatMap { it.topLevels }) { a -> a.type = "txt" }
    }

    // flat: Kosabi source-only ABI from sources + external jars (no wait on siblings).
    // header: kotlinc -Xheader-mode against the siblings' ABIs (a chain of cheap steps).
    // class: no ABI task; consumers wait for the full compile (Buck: abi_generation_mode =
    // "class").
    var mode = if (ext.mode.isPresent) ext.mode.get() else moduleMode(project)
    // standin: flat, with the siblings' sources standing in for their ABIs (Kosabi standInSources).
    val standInMode = mode == "standin"
    if (standInMode) mode = "flat"
    // flatsi[:<dep>,<dep>]: flat with stubs, plus the sibling source files listed in
    // kosabi-standins/<project path>.txt as stand-ins (only the declarations the module needs).
    var standInList: File? = null
    if (mode == "flatsi" || mode.startsWith("flatsi:")) {
      standInList =
          project.rootProject.file(
              "kosabi-standins/" + project.path.substring(1).replace(':', '_') + ".txt",
          )
      mode = if (mode == "flatsi") "flat" else "flat:" + mode.substring("flatsi:".length)
    }
    val selectedStandIns = standInList
    // flat:<dep>,<dep>: flat, plus the ABIs of the listed siblings (the ones its kept bodies
    // reference), so it waits for those ABIs only.
    val sourceOnlyAbiDeps = HashSet(ext.sourceOnlyAbiDeps.get())
    if (mode.startsWith("flat:")) {
      for (dep in mode.substring("flat:".length).split(",")) {
        if (!dep.isBlank()) sourceOnlyAbiDeps.add(":" + dep.trim())
      }
      mode = "flat"
    }
    // A module without Kotlin sources has nothing for Kosabi to generate: kosabiAbi would be
    // skipped as NO-SOURCE and its variant would publish an empty ABI, hiding the module's Java
    // classes from every consumer. Its consumers read the class ABI instead.
    if (mode == "class" || kotlinSources.isEmpty) {
      project.logger.info("kosabi: {} keeps the class ABI", project.path)
      return
    }

    // A module that compiles on another Kotlin version (KGP's compilerVersion, which its Build
    // Tools API compilation runs) needs its ABI from that same compiler: another compiler
    // rejects the module's own options (a 2.5 compiler rejects -language-version 2.1) and would
    // write a different metadata version. Kosabi's jars for that compiler line come from
    // kosabi.pluginDirs, else from <kosabi.pluginDir>/<line>.
    val ownVersion =
        ownCompilerVersion(project.getKotlinPluginVersion(), moduleCompilerVersion(kotlin))
    val pluginJars: Provider<Directory>
    if (ownVersion == null) {
      pluginJars = ext.pluginDir
    } else {
      val mapped = mappedPluginDir(project.providers.gradleProperty(PLUGIN_DIRS).orNull, ownVersion)
      val dir =
          if (mapped == null) ext.pluginDir.dir(compilerLine(ownVersion)).get()
          else project.layout.projectDirectory.dir(mapped)
      if (!hasKosabiJars(dir)) {
        if (mapped == null) {
          project.logger.warn(
              "kosabi: {} compiles on Kotlin {} and {} holds no Kosabi jars for that compiler: " +
                  "keeping the class ABI. Map the compiler line to its jars with -P{}.",
              project.path,
              ownVersion,
              dir.asFile,
              PLUGIN_DIRS,
          )
        } else {
          project.logger.warn(
              "kosabi: {} compiles on Kotlin {} and its -P{} directory {} holds no Kosabi jars: " +
                  "keeping the class ABI.",
              project.path,
              ownVersion,
              PLUGIN_DIRS,
              dir.asFile,
          )
        }
        return
      }
      pluginJars = project.provider { dir }
    }

    val headerMode = mode == "header"
    // wave[N] (N = 2..MAX_LEVEL+1, "wave" = 2): N levels. Level 1 is a tolerant flat draft (waits
    // for
    // nothing); level k is chained against the siblings' level k-1; level N is the real ABI.
    val levels =
        if (mode == "wave") 2
        else if (mode.matches("wave[2-9]".toRegex())) mode.substring(4).toInt() else 1
    if (levels > MAX_LEVEL + 1) {
      throw GradleException("kosabi: at most wave" + (MAX_LEVEL + 1))
    }
    val waveMode = levels > 1
    // chained: Kosabi against the siblings' ABIs (Buck: every dep in source_only_abi_deps).
    val fullClasspath = headerMode || mode == "chained" || waveMode
    // Flat modes read each sibling's mode: only siblings with a Kosabi ABI are stubbed; the
    // others stay on the classpath as their real class jars.
    val siblingModes = if (fullClasspath) null else modesFile(project)
    // kosabi.abiClasspathSubstitutions=<project path>=<jar>,...: an ABI compiles against the jar
    // instead of that project's own output, so it waits for neither the project's compile nor its
    // ABI. The real compiles keep reading the project's output.
    val abiSubstitutions =
        abiSubstitutions(project.providers.gradleProperty(ABI_SUBSTITUTIONS).orNull)
    val abiSubstitutionJars: Map<String, File> = abiSubstitutions.mapValues { (projectPath, jar) ->
      substitutedProject(project.rootProject, projectPath)
      substitutionJar(project.rootDir, projectPath, jar)
    }
    // A module whose sources use a classifier that a substitution jar lacks reads that project's
    // own output instead, and waits for it (Substitutions); the other modules keep the jar.
    val missingBySubstitution: Map<String, Provider<List<String>>> =
        abiSubstitutionJars.mapValues { (projectPath, jar) ->
          substitutionMissing(project, projectPath, jar)
        }
    val ownSources = project.files(kotlinSources, main.java)
    // Per substituted project, the missing classifiers this module's sources use; read only for the
    // projects on this module's classpath.
    val usedMissing: Map<String, Lazy<List<String>>> =
        missingBySubstitution.mapValues { (_, missing) ->
          lazy {
            val names = missing.get()
            if (names.isEmpty()) {
              emptyList()
            } else {
              project.providers
                  .of(Substitutions.Used::class.java) { s ->
                    s.parameters.sources.from(ownSources)
                    s.parameters.missing.set(names)
                  }
                  .get()
            }
          }
        }
    val substituted = { projectPath: String ->
      val used = usedMissing[projectPath]
      used != null && used.value.isEmpty()
    }
    val self = project.path
    val siblings: Provider<Set<String>> =
        compileClasspath.incoming.resolutionResult.rootComponent.map { root ->
          val found = HashSet<String>()
          collectProjects(root, found, HashSet())
          found.remove(self)
          found
        }
    // Only the substituted projects this module resolves: a jar of a project it does not depend
    // on has no business on its classpath.
    val substitutionJars =
        if (abiSubstitutionJars.isEmpty()) {
          project.files()
        } else {
          project.files(
              project.provider {
                siblings.get().filter(substituted).mapNotNull { abiSubstitutionJars[it] }
              },
          )
        }
    // The siblings a flat ABI stubs. The listed siblings' ABIs, the class jars of the siblings
    // without a Kosabi ABI and the substitution jars are on its classpath: it reads those.
    val stubbed =
        Spec<ComponentIdentifier> { id ->
          id is ProjectComponentIdentifier &&
              !substituted(id.projectPath) &&
              !sourceOnlyAbiDeps.contains(id.projectPath) &&
              hasKosabiAbi(siblingModes, id.projectPath)
        }
    val depAliases =
        if (fullClasspath) {
          project.files()
        } else {
          compileClasspath.incoming
              .artifactView { v ->
                // Artifact selection among apiElements' secondary variants, as for the ABI.
                v.attributes { a ->
                  a.attribute(
                      LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                      getObjects().named(LibraryElements::class.java, KOSABI_ALIASES),
                  )
                }
                // Only the stubbed siblings need alias summaries: the rest carry their own.
                v.componentFilter(stubbed)
                v.isLenient = true
              }
              .files
        }
    // kosabi.unreadableDeclarations (default true): a flat ABI hands abi-gen the top-level
    // functions and properties of the siblings it stubs, so abi-gen refuses a kept inline body
    // whose
    // call one of them could shadow in the full compile. A full classpath reads every sibling:
    // none.
    val unreadableSetting = project.providers.gradleProperty(UNREADABLE_DECLARATIONS).orNull
    val unreadableDeclarations = !fullClasspath && (unreadableSetting?.toBoolean() ?: true)
    val topLevels =
        if (!unreadableDeclarations) {
          project.files()
        } else {
          compileClasspath.incoming
              .artifactView { v ->
                v.attributes { a ->
                  a.attribute(
                      LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                      getObjects().named(LibraryElements::class.java, KOSABI_TOP_LEVELS),
                  )
                }
                v.componentFilter(stubbed)
                v.isLenient = true
              }
              .files
        }
    val reducedClasspath =
        compileClasspath.incoming
            .artifactView { v ->
              v.attributes { a ->
                a.attribute(
                    LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                    getObjects()
                        .named(
                            LibraryElements::class.java,
                            if (waveMode) level(levels - 1) else KOSABI_ABI_JAR,
                        ),
                )
              }
              v.componentFilter { id ->
                id !is ProjectComponentIdentifier ||
                    (!substituted(id.projectPath) &&
                        (fullClasspath ||
                            sourceOnlyAbiDeps.contains(id.projectPath) ||
                            !hasKosabiAbi(siblingModes, id.projectPath)))
              }
            }
            .files
            .plus(substitutionJars)

    // Complete when the reduced classpath keeps every sibling of the resolved graph: as its
    // ABI when listed, as its class jar when it has no Kosabi ABI, or as its substitution jar.
    val completeClasspath: Provider<Boolean> =
        if (fullClasspath) {
          project.provider { true }
        } else {
          siblings.map { found ->
            found.none { s ->
              !substituted(s) && !sourceOnlyAbiDeps.contains(s) && hasKosabiAbi(siblingModes, s)
            }
          }
        }

    val kotlinVersion = abiCompilerVersion(
        ownVersion,
        project.getKotlinPluginVersion(),
        project.providers.gradleProperty("kosabi.compilerClasspath").orNull,
    )
    val compiler =
        project.configurations.detachedConfiguration(
            project.dependencies.create(
                "org.jetbrains.kotlin:kotlin-compiler-embeddable:" + kotlinVersion,
            ),
        )

    val compileKotlin = project.tasks.named("compileKotlin", KotlinJvmCompile::class.java)
    // Resolved now, in `afterEvaluate`, not in the task's configuration action: realization at
    // execution must not reach into the root project.
    val checkerRecord = KosabiReturnValueStatus.checkerRecordFile(project.rootProject)

    // kosabi.maxParallelAbis=N: at most N Kosabi ABI tasks of the build run at once (unset: no
    // bound).
    val abiSlots =
        KosabiAbiSlots.register(
            project.gradle.sharedServices,
            KosabiAbiSlots.parse(project.providers.gradleProperty(KosabiAbiSlots.PROPERTY).orNull),
        )
    val base =
        Action<KosabiAbiTask> { t ->
          if (abiSlots != null) t.usesService(abiSlots)
          t.group = "kosabi"
          t.sources.from(kotlinSources)
          if (hasJava) {
            t.javaSources.from(main.java.matching { f -> f.include("**/*.java") })
          }
          t.javacArgs.set(
              project.provider {
                if (hasJava) {
                  javacArgs(project.tasks.named("compileJava", JavaCompile::class.java).get())
                } else {
                  emptyList()
                }
              },
          )
          // Plugin jars also on the worker classpath: -Xplugin loaders delegate parent-first,
          // so plugin classes (and the kotlin-reflect they bundle) load and JIT once.
          t.compilerClasspath.from(
              compiler,
              pluginJars.map { it.file("stubsgen_k2.jar") },
              pluginJars.map { it.file("k2-jvm-abi-gen.jar") },
          )
          t.mode.set(if (headerMode) "header" else "kosabi")
          t.javaAbi.set(project.providers.gradleProperty("kosabi.javaAbi").orElse("javac"))
          // The `-D...` override when set, else the build-wide default (`resolved` when no
          // Kotlin compilation passes `-Xreturn-value-checker`, `mustUse` when one does). Read
          // here, not in the work action: a worker in `kosabi.isolation=process` does not
          // inherit the daemon's system properties, and as task inputs, flipping them re-runs
          // the ABI instead of leaving an up-to-date one the check never saw. The default comes
          // from the recorded checker-modules file as plain strings: providers holding task
          // objects neither serialize for the configuration cache nor survive parallel task
          // realization. `header` runs no abi-gen, so its inputs stay fixed and checker flips
          // elsewhere leave header ABIs up to date.
          if (headerMode) {
            t.unknownReturnValueStatus.set("")
            t.unknownReturnValueStatusExplicit.set(false)
            t.abiValidationMode.set("")
          } else {
            val statusOverride =
                project.providers.systemProperty(UNKNOWN_RETURN_VALUE_STATUS).orElse("")
            t.unknownReturnValueStatusExplicit.set(statusOverride.map { it.isNotEmpty() })
            // Read now, not mapped: under an explicit value the record is neither read nor
            // fingerprinted, so checker flips elsewhere leave explicit-mode ABIs up to date.
            // The read is configuration-cache tracked: flipping the override misses the cache
            // and rewires.
            if (statusOverride.get().isNotEmpty()) {
              t.unknownReturnValueStatus.set(statusOverride)
            } else if (checkerRecord == null) {
              // No writable place for the record: the safe value, with one warning per build.
              t.unknownReturnValueStatus.set(KosabiReturnValueStatus.MUST_USE)
            } else {
              t.checkerModulesFile.set(checkerRecord)
              // The path is eager but the content reads when the input resolves: the record
              // is written after this.
              t.unknownReturnValueStatus.set(
                  project.provider { KosabiReturnValueStatus.defaultFromRecord(checkerRecord) },
              )
            }
            t.abiValidationMode.set(
                project.providers
                    .systemProperty(ABI_VALIDATION_MODE)
                    .map { v ->
                      if (v.isNotEmpty() && v != "off" && v != "warn" && v != "error") {
                        throw GradleException(
                            "$ABI_VALIDATION_MODE must be off, warn, or error: $v",
                        )
                      }
                      v
                    }
                    .orElse(""),
            )
          }
          t.isolation.set(project.providers.gradleProperty("kosabi.isolation").orElse("daemon"))
          t.unreadableDeclarations.set(false)
          t.unreadableDeclarationsExplicit.set(false)
          t.rootDir.set(project.rootDir)
          t.stubsgenPlugin.set(pluginJars.map { it.file("stubsgen_k2.jar") })
          t.abiGenPlugin.set(pluginJars.map { it.file("k2-jvm-abi-gen.jar") })
          // project.provider, not compileKotlin.map: a value mapped from the task would
          // make kosabiAbi depend on compileKotlin and serialize the graph again.
          t.compilerArgs.set(project.provider { compilerArgs(compileKotlin.get().compilerOptions) })
          t.jdkHome.set(project.provider { jdkHome(compileKotlin.get()) })
          t.jdkVersion.set(
              project.provider {
                compileKotlin.get().kotlinJavaToolchain.javaVersion.get().majorVersion
              },
          )
          // `-D` flags, read here: a forked worker does not inherit the daemon's system
          // properties, and as task inputs, flipping one re-runs the ABI instead of leaving
          // an up-to-date one the flag never saw.
          val defaultPaths =
              project.providers.systemProperty("kosabi.standInJvmDefaultPaths").orElse("").get()
          // A build-wide `-D` flag holds one value for every module, so a relative path
          // resolves once, against the root project dir: per-module resolution would read a
          // different file in each module, and abi-gen would resolve the raw string against
          // the worker's working dir instead. Both sides carry the same absolute path.
          val defaultPathsFile =
              if (defaultPaths.isEmpty()) null else project.rootProject.file(defaultPaths)
          t.draftOption.set(project.providers.systemProperty("kosabi.draftOption").orElse("true"))
          t.inProcessStubsgen.set(
              project.providers
                  .systemProperty("kosabi.inProcessStubsgen")
                  .map { v ->
                    if (v != "true" && v != "false") {
                      throw GradleException("kosabi.inProcessStubsgen must be true or false: $v")
                    }
                    v
                  }
                  .orElse(""),
          )
          t.standInJvmDefault.set(
              project.providers
                  .systemProperty("kosabi.standInJvmDefault")
                  .orElse("no-compatibility"),
          )
          t.standInJvmDefaultPaths.set(defaultPathsFile?.absolutePath ?: "")
          if (defaultPathsFile != null) {
            t.standInJvmDefaultPathsFile.set(defaultPathsFile)
          }
          t.lazyStandIns.set(project.providers.systemProperty("kosabi.lazyStandIns").orElse("true"))
          // `header` runs no abi-gen but reads the header-mode type; other modes keep the
          // input fixed so header-mode flips elsewhere leave their ABIs up to date.
          if (headerMode) {
            t.headerModeType.set(
                project.providers.systemProperty("kosabi.headerModeType").orElse("compilation"),
            )
          } else {
            t.headerModeType.set("")
          }
        }

    val drafts = ArrayList<TaskProvider<KosabiAbiTask>>()
    if (waveMode) {
      drafts.add(
          project.tasks.register("kosabiDraft1", KosabiAbiTask::class.java) { t ->
            base.execute(t)
            t.description = "Wave 1: this module's draft ABI, flat and tolerant."
            t.classpath.from(
                compileClasspath.incoming
                    .artifactView { v ->
                      v.attributes { a ->
                        a.attribute(
                            LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                            getObjects().named(LibraryElements::class.java, KOSABI_ABI_JAR),
                        )
                      }
                      v.componentFilter { id -> id !is ProjectComponentIdentifier }
                    }
                    .files,
            )
            t.depAliases.from(
                compileClasspath.incoming
                    .artifactView { v ->
                      v.attributes { a ->
                        a.attribute(
                            LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                            getObjects().named(LibraryElements::class.java, KOSABI_ALIASES),
                        )
                      }
                      v.componentFilter { id ->
                        id is ProjectComponentIdentifier && !substituted(id.projectPath)
                      }
                      v.isLenient = true
                    }
                    .files,
            )
            t.completeClasspath.set(false)
            t.standIns.set(false)
            t.draft.set(true)
            t.abiJar.set(project.layout.buildDirectory.file("kosabi/draft.jar"))
            t.abiDir.set(project.layout.buildDirectory.dir("kosabi/draft-classes"))
            t.workDir.set(project.layout.buildDirectory.dir("kosabi/draft-work"))
          },
      )
    }
    for (k in 2 until levels) {
      val prev =
          compileClasspath.incoming
              .artifactView { v ->
                v.attributes { a ->
                  a.attribute(
                      LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                      getObjects().named(LibraryElements::class.java, level(k - 1)),
                  )
                }
                v.componentFilter { id ->
                  id !is ProjectComponentIdentifier || !substituted(id.projectPath)
                }
              }
              .files
              .plus(substitutionJars)
      drafts.add(
          project.tasks.register("kosabiDraft$k", KosabiAbiTask::class.java) { t ->
            base.execute(t)
            t.description = "Level $k: draft ABI against the siblings' level ${k - 1}."
            t.classpath.from(prev)
            t.substitutions.set(
                project.provider {
                  siblings.get().filter(substituted).map {
                    "$it=${abiSubstitutionJars.getValue(it)}"
                  }
                },
            )
            t.completeClasspath.set(true)
            t.standIns.set(false)
            t.draft.set(true)
            t.fallbackJar.set(drafts[k - 2].flatMap { it.abiJar })
            t.abiJar.set(project.layout.buildDirectory.file("kosabi/draft$k.jar"))
            t.abiDir.set(project.layout.buildDirectory.dir("kosabi/draft$k-classes"))
            t.workDir.set(project.layout.buildDirectory.dir("kosabi/draft$k-work"))
          },
      )
    }

    val abiTask =
        project.tasks.register("kosabiAbi", KosabiAbiTask::class.java) { t ->
          base.execute(t)
          t.description = "Builds this module's Kotlin source-only ABI jar with Kosabi."
          t.classpath.from(reducedClasspath)
          t.depAliases.from(depAliases)
          t.substitutionFallbacks.set(
              project.provider {
                siblings
                    .get()
                    .filter { usedMissing[it]?.value?.isNotEmpty() == true }
                    .map { p ->
                      val names = usedMissing.getValue(p).value.joinToString()
                      "$p, because ${abiSubstitutionJars.getValue(p)} lacks $names"
                    }
              },
          )
          t.substitutions.set(
              project.provider {
                siblings.get().filter(substituted).map { "$it=${abiSubstitutionJars.getValue(it)}" }
              },
          )
          t.unreadableDeclarations.set(unreadableDeclarations)
          t.unreadableDeclarationsExplicit.set(unreadableSetting != null)
          t.topLevels.from(topLevels)
          if (selectedStandIns != null) {
            t.standInList.set(selectedStandIns)
            t.standInFiles.from(project.provider { lines(selectedStandIns) })
            if (unreadableDeclarations) {
              val root = project.rootDir
              t.standInProbes.from(
                  project.provider { TopLevels.probes(root, lines(selectedStandIns)) },
              )
            }
          }
          t.completeClasspath.set(completeClasspath)
          t.standIns.set(
              if (standInMode) {
                project.providers.provider { true }
              } else {
                project.providers
                    .gradleProperty("kosabi.standIns")
                    .map { it.toBoolean() }
                    .orElse(false)
              },
          )
          // kosabi.draft=true (diagnostic builds): every ABI is a tolerant draft whose
          // warnings
          // list what keeps the module from a correct flat ABI.
          t.draft.set(
              project.providers.gradleProperty("kosabi.draft").map { it.toBoolean() }.orElse(false),
          )
          t.abiJar.set(project.layout.buildDirectory.file("kosabi/abi.jar"))
          t.abiDir.set(project.layout.buildDirectory.dir("kosabi/abi-classes"))
          t.workDir.set(project.layout.buildDirectory.dir("kosabi/work"))
        }
    for (k in 1..MAX_LEVEL) {
      val source = if (k < levels) drafts[k - 1] else abiTask
      project.configurations.getByName("apiElements").outgoing.variants.create("kosabiLevel$k") { v
        ->
        v.attributes.attribute(
            LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
            getObjects().named(LibraryElements::class.java, level(k)),
        )
        v.artifact(source.flatMap { it.abiJar }) { a -> a.type = "jar" }
      }
    }

    project.configurations.getByName("apiElements").outgoing.variants.create("kosabiAbi") { v ->
      v.attributes.attribute(
          LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
          getObjects().named(LibraryElements::class.java, KOSABI_ABI),
      )
      // Compiles read a directory: a jar's entries are read under one lock per jar,
      // which dozens of parallel compiles in one Kotlin daemon contend on.
      if (System.getProperty("kosabi.abiJarArtifact", "false").toBoolean()) {
        v.artifact(abiTask.flatMap { it.abiJar }) { a -> a.type = "jar" }
      } else {
        v.artifact(abiTask.flatMap { it.abiDir }) { a -> a.type = "directory" }
      }
    }
    project.configurations.getByName("apiElements").outgoing.variants.create("kosabiAbiJar") { v ->
      v.attributes.attribute(
          LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
          getObjects().named(LibraryElements::class.java, KOSABI_ABI_JAR),
      )
      v.artifact(abiTask.flatMap { it.abiJar }) { a -> a.type = "jar" }
    }

    // kosabi.classAbi=true (verification builds only): the module's compile also writes its class
    // ABI with JetBrains' jvm-abi-gen, as Buck's abi_generation_mode = "class" does, and CompareABI
    // compares against that instead of the whole class jar.
    val classAbi =
        project.providers.gradleProperty("kosabi.classAbi").getOrElse("false").toBoolean()
    val classAbiDir = project.layout.buildDirectory.dir("kosabi/class-abi")
    if (classAbi) {
      val abiGen = pluginJars.get().file("jvm-abi-gen.jar").asFile
      if (!abiGen.isFile) {
        // The module's own compile loads it, so it must be the one of that compiler.
        throw GradleException(
            "kosabi.classAbi needs jvm-abi-gen.jar of Kotlin $kotlinVersion in ${abiGen.parentFile}",
        )
      }
      val out = classAbiDir.get().asFile.absolutePath
      compileKotlin.configure { t ->
        t.compilerOptions.freeCompilerArgs.addAll(
            listOf(
                "-Xplugin=" + abiGen.absolutePath,
                "-P",
                "plugin:org.jetbrains.kotlin.jvm.abi:outputDir=$out",
                // As Buck's kotlincd passes it: members in declaration order.
                "-P",
                "plugin:org.jetbrains.kotlin.jvm.abi:preserveDeclarationOrder=true",
            ),
        )
        t.outputs.dir(out)
      }
    }

    val jar = project.tasks.named("jar", Jar::class.java)
    val compare =
        project.tasks.register("kosabiCompareAbi", KosabiCompareAbiTask::class.java) { t ->
          t.group = "kosabi"
          t.description = "Compares the Kosabi ABI with the ABI of the real classes."
          t.sourceOnlyAbi.set(abiTask.flatMap { it.abiJar })
          t.classJar.set(jar.flatMap { it.archiveFile })
          if (classAbi) {
            t.classAbiDir.set(classAbiDir)
            if (hasJava) {
              t.javaClassesDir.set(project.layout.buildDirectory.dir("classes/java/main"))
            }
          }
          t.compareAbiJar.set(ext.pluginDir.file("compareAbi.jar"))
          t.report.set(project.layout.buildDirectory.file("kosabi/compare.txt"))
          t.onlyIf { t.sourceOnlyAbi.get().asFile.isFile }
        }
    project.tasks.named("check").configure { c -> c.dependsOn(compare) }
  }
}

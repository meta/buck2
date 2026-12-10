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
import org.gradle.api.artifacts.Configuration
import org.gradle.api.artifacts.Dependency
import org.gradle.api.artifacts.DependencyConstraint
import org.gradle.api.artifacts.ExternalDependency
import org.gradle.api.artifacts.FileCollectionDependency
import org.gradle.api.artifacts.ModuleDependency
import org.gradle.api.artifacts.ProjectDependency
import org.gradle.api.artifacts.component.ComponentIdentifier
import org.gradle.api.artifacts.component.ProjectComponentIdentifier
import org.gradle.api.artifacts.result.ResolvedComponentResult
import org.gradle.api.artifacts.result.ResolvedDependencyResult
import org.gradle.api.attributes.LibraryElements
import org.gradle.api.file.Directory
import org.gradle.api.file.FileCollection
import org.gradle.api.file.RegularFile
import org.gradle.api.model.ObjectFactory
import org.gradle.api.plugins.JavaPluginExtension
import org.gradle.api.provider.Provider
import org.gradle.api.specs.Spec
import org.gradle.api.tasks.SourceSetContainer
import org.gradle.api.tasks.TaskProvider
import org.gradle.api.tasks.compile.JavaCompile
import org.gradle.internal.component.local.model.OpaqueComponentArtifactIdentifier
import org.gradle.jvm.tasks.Jar
import org.jetbrains.kotlin.gradle.dsl.KotlinJvmCompilerOptions
import org.jetbrains.kotlin.gradle.dsl.KotlinJvmProjectExtension
import org.jetbrains.kotlin.gradle.dsl.KotlinMultiplatformExtension
import org.jetbrains.kotlin.gradle.dsl.KotlinProjectExtension
import org.jetbrains.kotlin.gradle.plugin.KotlinCompilation
import org.jetbrains.kotlin.gradle.plugin.KotlinPlatformType
import org.jetbrains.kotlin.gradle.plugin.getKotlinPluginVersion
import org.jetbrains.kotlin.gradle.plugin.mpp.KotlinJvmCompilation
import org.jetbrains.kotlin.gradle.tasks.K2MultiplatformStructure
import org.jetbrains.kotlin.gradle.tasks.KotlinCompile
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

    /** A module's body-stripped Kotlin API skeleton symbol index ([KotlinSkeletons]). */
    const val KOSABI_SKELETONS = "kosabi-skeletons"

    const val UNREADABLE_DECLARATIONS = "kosabi.unreadableDeclarations"

    const val KSP_USE_ABI = "kosabi.kspUseAbi"

    const val STAND_IN_SELECTION = "kosabi.standInSelection"

    const val SKELETON_STAND_INS = "kosabi.skeletonStandIns"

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

    const val COMPILE_SUBSTITUTIONS = "kosabi.compileClasspathSubstitutions"

    const val DECLARATION_COMPILATIONS = "kosabi.declarationCompilations"

    /**
     * `kosabi.declarationCompilations=<project path>:<compilation>,...`, as project path to
     * compilation name: the name follows the last `:`.
     */
    internal fun declarationCompilations(spec: String?): Map<String, String> {
      if (spec == null || spec.isBlank()) return emptyMap()
      val out = LinkedHashMap<String, String>()
      for (entry in spec.split(',')) {
        val e = entry.trim()
        if (e.isEmpty()) continue
        val mark = e.lastIndexOf(':')
        val name = if (mark < 0) "" else e.substring(mark + 1)
        if (!e.startsWith(":") || name.isEmpty()) {
          throw GradleException(
              "$DECLARATION_COMPILATIONS takes <project path>:<compilation> entries: '$e'",
          )
        }
        val projectPath = e.substring(0, mark).ifEmpty { ":" }
        if (out.containsKey(projectPath)) {
          throw GradleException("$DECLARATION_COMPILATIONS names '$projectPath' twice")
        }
        out[projectPath] = name
      }
      return out
    }

    /** [compilation]'s outputs are on [classpath] as a file dependency. */
    internal fun onClasspath(classpath: Configuration, compilation: KotlinCompilation<*>): Boolean {
      val outputs = compilation.output.allOutputs.files
      return classpath.allDependencies.withType(FileCollectionDependency::class.java).any { d ->
        d.files.files.any { it in outputs }
      }
    }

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

    /** The root's kosabi-modes.properties, or null when there is none. Cached on rootProject. */
    private fun modesFile(project: Project): java.util.Properties? {
      val f =
          project.rootProject.file(
              project.providers
                  .gradleProperty("kosabi.modesFile")
                  .getOrElse("kosabi-modes.properties"),
          )
      if (!f.isFile) return null
      val length = f.length()
      val modified = f.lastModified()
      val extra = project.rootProject.extensions.extraProperties
      val key = "kosabi.modesFileCache:${f.absolutePath}"
      // Store JDK types only so per-project plugin classloaders share the cached entry.
      synchronized(extra) {
        if (extra.has(key)) {
          val cached = extra.get(key) as? Array<*>
          if (
              cached != null &&
                  cached.size == 3 &&
                  cached[0] == length &&
                  cached[1] == modified &&
                  cached[2] is java.util.Properties
          ) {
            return cached[2] as java.util.Properties
          }
        }
        val modes = java.util.Properties()
        try {
          Files.newBufferedReader(f.toPath()).use { r ->
            modes.load(r)
          }
        } catch (e: IOException) {
          throw UncheckedIOException(e)
        }
        extra.set(key, arrayOf<Any>(length, modified, modes))
        return modes
      }
    }

    /**
     * Whether a sibling (project path with the leading ':', e.g. ":core") publishes a Kosabi ABI:
     * it has a modes-file entry with a mode other than "class". Siblings absent from the modes file
     * (e.g. multiplatform modules the Kosabi plugin never sees) and "class" siblings do not; flat
     * consumers keep their real class jars instead of stubbing them.
     */
    internal fun hasKosabiAbi(modes: java.util.Properties?, projectPath: String): Boolean {
      if (modes == null) return false
      val m = modes.getProperty(projectPath.substring(1))?.trim() ?: return false
      return m != "class" && !isAbiDep(m)
    }

    /**
     * Mode "abidep[:<deps>][+<compilations>]": the module's own ABI is built as in "flat", and
     * every consumer reads that ABI whole, as a `source_only_abi_deps` entry, instead of stubbing
     * it.
     */
    internal fun isAbiDep(mode: String): Boolean {
      return mode == "abidep" || mode.startsWith("abidep:") || mode.startsWith("abidep+")
    }

    /**
     * Splits "<mode>+<compilation>,..." into the mode and the further compilations of a
     * multiplatform JVM target whose classes its jar also holds (each gets its own ABI, published
     * beside the main compilation's).
     */
    internal fun splitCompilations(spec: String): Pair<String, List<String>> {
      val plus = spec.indexOf('+')
      if (plus < 0) return Pair(spec, emptyList())
      val names = spec.substring(plus + 1).split(',').map { it.trim() }.filter { it.isNotEmpty() }
      return Pair(spec.substring(0, plus), names)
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
    private fun moduleCompilerVersion(kotlin: KotlinProjectExtension): String? {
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
    internal fun substitutedProject(
        rootProject: Project,
        projectPath: String,
        property: String = ABI_SUBSTITUTIONS,
    ): Project {
      val found = rootProject.findProject(projectPath)
      if (found == null || found.path != projectPath) {
        throw GradleException(
            "$property: '$projectPath' is no project of this build" +
                if (found == null) "" else "; that project's path is '${found.path}'",
        )
      }
      return found
    }

    /**
     * `kosabi.compileClasspathSubstitutions=<shell>=<project>,...`, as a map from each shell
     * project to the project that replaces it. Both are project paths of this build; a shell is
     * named once, never replaces itself, and is no other entry's replacement.
     */
    internal fun compileSubstitutions(rootProject: Project, spec: String?): Map<String, String> {
      if (spec == null || spec.isBlank()) return emptyMap()
      val out = LinkedHashMap<String, String>()
      for (entry in spec.split(',')) {
        if (entry.isBlank()) continue
        val parts = entry.split('=').map { it.trim() }
        if (parts.size != 2 || parts[0].isEmpty() || parts[1].isEmpty()) {
          throw GradleException(
              "$COMPILE_SUBSTITUTIONS takes <project path>=<project path> entries: " +
                  "'${entry.trim()}'",
          )
        }
        val (shell, target) = parts
        substitutedProject(rootProject, shell, COMPILE_SUBSTITUTIONS)
        substitutedProject(rootProject, target, COMPILE_SUBSTITUTIONS)
        if (shell == target) {
          throw GradleException("$COMPILE_SUBSTITUTIONS: '$shell' replaces itself")
        }
        if (out.containsKey(shell)) {
          throw GradleException("$COMPILE_SUBSTITUTIONS names '$shell' twice")
        }
        out[shell] = target
      }
      for ((shell, target) in out) {
        if (out.containsKey(target)) {
          throw GradleException(
              "$COMPILE_SUBSTITUTIONS: '$shell' is replaced by '$target', which is itself replaced; " +
                  "name the last project",
          )
        }
      }
      return out
    }

    /**
     * The `<shell>=<project>` entries of `kosabi.compileClasspathSubstitutions` that apply to
     * [project]'s compile classpaths: all of them, except in the shells and their replacements
     * themselves (a shell's own module-info compile reads the shells it requires).
     */
    internal fun appliedCompileSubstitutions(project: Project): Map<String, String> {
      val subs = compileSubstitutions(
          project.rootProject,
          project.providers.gradleProperty(COMPILE_SUBSTITUTIONS).orNull,
      )
      if (subs.containsKey(project.path) || subs.containsValue(project.path)) return emptyMap()
      return subs
    }

    /** A compile classpath: `compileClasspath` or `<sourceSet or compilation>CompileClasspath`. */
    internal fun isCompileClasspath(name: String): Boolean =
        name == "compileClasspath" || name.endsWith("CompileClasspath")

    /**
     * Fails unless [shellPath] holds no classes or resources and adds nothing to its consumers'
     * compile classpaths but [subs]' replacement for it, so that replacing it hides nothing: a
     * Kotlin JVM or Java project with no main sources or resources that re-exports its replacement,
     * whose api dependencies are plain dependencies on its replacement or on shells with the same
     * replacement, or api dependencies of the replacement too, and whose dependency constraints the
     * replacement declares too. Reads the shell's declarations, so it runs after the shell is
     * evaluated; its sources are a configuration input.
     */
    internal fun checkShell(rootProject: Project, shellPath: String, subs: Map<String, String>) {
      val shell = rootProject.project(shellPath)
      val target = subs.getValue(shellPath)
      val prefix = "$COMPILE_SUBSTITUTIONS: $shellPath"
      if (!shell.state.executed) {
        throw GradleException("$prefix was not configured in this build, so it cannot be checked")
      }
      if (shell.extensions.findByName("kotlin") is KotlinMultiplatformExtension) {
        throw GradleException(
            "$prefix is a multiplatform project; only a JVM shell can be replaced",
        )
      }
      val apiElements =
          shell.configurations.findByName("apiElements")
              ?: throw GradleException(
                  "$prefix has no apiElements: it is no Java or Kotlin JVM project",
              )
      val generated = shell.files(shellSources(shell)).buildDependencies.getDependencies(null)
      if (generated.isNotEmpty()) {
        throw GradleException(
            "$prefix has main sources or resources that tasks generate: " +
                generated.joinToString { it.path },
        )
      }
      val sources =
          shell.providers
              .of(Substitutions.SourceFiles::class.java) { s ->
                s.parameters.sources.from(shellSources(shell))
              }
              .get()
      if (sources.isNotEmpty()) {
        throw GradleException(
            "$prefix has main sources or resources, which its replacement $target lacks: " +
                sources.take(5).joinToString() +
                if (sources.size > 5) ", ..." else "",
        )
      }
      // The replacement's own api dependencies reach the consumers in place of the shell's.
      val targetApi = jvmApiElements(rootProject.project(target))
      val targetDependencies =
          targetApi.flatMapTo(HashSet()) { c -> c.allDependencies.map { coordinates(it) } }
      val targetConstraints =
          targetApi.flatMapTo(HashSet()) { c -> c.allDependencyConstraints.map { constraint(it) } }
      for (d in apiElements.allDependencies) {
        if (
            d is ProjectDependency &&
                coordinates(d) == d.path &&
                (d.path == target || subs[d.path] == target)
        ) {
          continue
        }
        // A file dependency has no identity to compare: it is never the replacement's too.
        if (d is ModuleDependency && coordinates(d) in targetDependencies) continue
        throw GradleException(
            "$prefix: its api dependency ${coordinates(d)} is neither $target, a shell that " +
                "$target replaces, nor an api dependency of $target, so its consumers would lose it",
        )
      }
      // Runtime classpaths keep the shell: without it re-exporting its replacement, consumers would
      // compile against classes that their runtime lacks.
      val reExports =
          apiElements.allDependencies.any { d ->
            d is ProjectDependency &&
                coordinates(d) == d.path &&
                (d.path == target || subs[d.path] == target)
          }
      if (!reExports) {
        throw GradleException(
            "$prefix has no api dependency on $target (or on a shell that $target replaces), so " +
                "consumers would compile against classes their runtime lacks",
        )
      }
      for (c in apiElements.allDependencyConstraints) {
        if (constraint(c) in targetConstraints) continue
        throw GradleException(
            "$prefix: its dependency constraint ${constraint(c)} is no api constraint of " +
                "$target, so its consumers would lose it",
        )
      }
    }

    /** The main source files and resources of a shell: Kotlin, Java and any other language. */
    private fun shellSources(p: Project): List<Any> {
      val out = ArrayList<Any>()
      val kotlin = p.extensions.findByName("kotlin")
      if (kotlin is KotlinJvmProjectExtension) {
        for (s in kotlin.target.compilations.getByName("main").allKotlinSourceSets) {
          out.add(s.kotlin)
          out.add(s.resources)
        }
      }
      val java = p.extensions.findByType(JavaPluginExtension::class.java)
      java?.sourceSets?.findByName("main")?.let { out.add(it.allSource) }
      return out
    }

    /**
     * The api variants a JVM consumer can select from [p]: its JVM targets' in a multiplatform
     * project, its `apiElements` otherwise.
     */
    private fun jvmApiElements(p: Project): List<Configuration> {
      val kotlin = p.extensions.findByName("kotlin")
      if (kotlin is KotlinMultiplatformExtension) {
        return kotlin.targets
            .filter { it.platformType == KotlinPlatformType.jvm }
            .mapNotNull { p.configurations.findByName(it.apiElementsConfigurationName) }
      }
      return listOfNotNull(p.configurations.findByName("apiElements"))
    }

    /**
     * A dependency with all that changes what it resolves to: its version constraint, attributes (a
     * platform), capabilities (test fixtures), artifacts (a classifier), excludes, transitivity and
     * target configuration. A plain project dependency is its path alone.
     */
    private fun coordinates(d: Dependency): String {
      val id = if (d is ProjectDependency) d.path else "${d.group ?: ""}:${d.name}"
      if (d !is ModuleDependency) return "$id:${d.version ?: ""}"
      val extra = ArrayList<String>()
      if (d is ExternalDependency) extra.add("version=${d.versionConstraint}")
      for (k in d.attributes.keySet().sortedBy { it.name }) {
        extra.add("${k.name}=${d.attributes.getAttribute(k)}")
      }
      d.capabilitySelectors.map { "capability=${it.displayName}" }.sorted().let { extra.addAll(it) }
      d.artifacts
          .map { "artifact=${it.name}:${it.classifier ?: ""}@${it.extension}" }
          .sorted()
          .let { extra.addAll(it) }
      d.excludeRules.map { "exclude=${it.group}:${it.module}" }.sorted().let { extra.addAll(it) }
      if (!d.isTransitive) extra.add("intransitive")
      d.targetConfiguration?.let { extra.add("configuration=$it") }
      return if (extra.isEmpty()) id else "$id$extra"
    }

    private fun constraint(c: DependencyConstraint): String {
      val attributes =
          c.attributes.keySet().map { "${it.name}=${c.attributes.getAttribute(it)}" }.sorted()
      return "${c.group}:${c.name}:${c.versionConstraint}" +
          if (attributes.isEmpty()) "" else "$attributes"
    }

    /**
     * Replaces each `kosabi.compileClasspathSubstitutions` shell with its project on [project]'s
     * compile classpaths, never on runtime or packaging ones, so its compiles wait for neither the
     * shell's jar nor what that jar waits for. The shells are checked once per build, after every
     * project is evaluated, and at the latest before any task runs.
     */
    private fun substituteCompileClasspaths(project: Project) {
      val subs = appliedCompileSubstitutions(project)
      if (subs.isEmpty()) return
      val root = project.rootProject
      val extra = root.extensions.extraProperties
      synchronized(extra) {
        if (!extra.has(SHELLS_CHECKED)) {
          extra.set(SHELLS_CHECKED, false)
          val check = {
            val first =
                synchronized(extra) {
                  val todo = extra.get(SHELLS_CHECKED) != true
                  extra.set(SHELLS_CHECKED, true)
                  todo
                }
            if (first) for (s in subs.keys) checkShell(root, s, subs)
          }
          project.gradle.projectsEvaluated { check() }
          project.gradle.taskGraph.whenReady { check() }
        }
      }
      project.configurations
          .matching { isCompileClasspath(it.name) }
          .configureEach { c ->
            c.resolutionStrategy.dependencySubstitution { s ->
              for ((shell, target) in subs) {
                s.substitute(s.project(shell))
                    .using(s.project(target))
                    .because("$COMPILE_SUBSTITUTIONS: $shell holds no classes")
              }
            }
          }
    }

    private const val SHELLS_CHECKED = "kosabi.compileSubstitutionShellsChecked"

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

    /**
     * The multiplatform structure a K2 compile of a multiplatform compilation passes besides its
     * options, as the Kotlin Gradle plugin writes it: its fragments and their refines edges. The
     * sources of each fragment travel separately ([fragmentSources]), because the ABI passes read
     * them under other paths.
     */
    @OptIn(org.jetbrains.kotlin.gradle.InternalKotlinGradlePluginApi::class)
    internal fun multiplatformArgs(task: KotlinJvmCompile): List<String> {
      val structure = structure(task)
      val args = arrayListOf("-Xmulti-platform")
      val fragments = structure.fragments.get()
      if (fragments.isNotEmpty()) {
        args.add("-Xfragments=" + fragments.joinToString(",") { it.fragmentName })
      }
      val refines = structure.refinesEdges.get()
      if (refines.isNotEmpty()) {
        args.add(
            "-Xfragment-refines=" +
                refines.joinToString(",") { it.fromFragmentName + ":" + it.toFragmentName },
        )
      }
      return args
    }

    /** `<fragment>:<absolute path>` per Kotlin source of each fragment of [task]'s compile. */
    @OptIn(org.jetbrains.kotlin.gradle.InternalKotlinGradlePluginApi::class)
    internal fun fragmentSources(task: KotlinJvmCompile): List<String> {
      val out = ArrayList<String>()
      for (f in structure(task).fragments.get()) {
        for (file in f.sources.files) {
          if (file.name.endsWith(".kt")) out.add(f.fragmentName + ":" + file.absolutePath)
        }
      }
      return out
    }

    /** The fragment that the compile assigns the sources no fragment names to. */
    @OptIn(org.jetbrains.kotlin.gradle.InternalKotlinGradlePluginApi::class)
    internal fun defaultFragment(task: KotlinJvmCompile): String {
      return structure(task).defaultFragmentName.get()
    }

    /**
     * The Kotlin Gradle plugin's own record of [task]'s multiplatform structure, from which its
     * compile writes `-Xfragments`, `-Xfragment-refines` and `-Xfragment-sources`. Read rather than
     * rebuilt from the source sets, so the ABI compile cannot disagree with the real one.
     */
    @OptIn(org.jetbrains.kotlin.gradle.InternalKotlinGradlePluginApi::class)
    private fun structure(task: KotlinJvmCompile): K2MultiplatformStructure {
      if (task !is KotlinCompile) {
        throw GradleException(
            "kosabi: ${task.path} is a ${task.javaClass.name}, not the Kotlin Gradle plugin's " +
                "KotlinCompile: its multiplatform structure cannot be read",
        )
      }
      return task.multiplatformStructure
    }

    /** `-Xfriend-paths` naming the ABI jars a further compilation reads in place of its friends. */
    internal fun friendPaths(associated: List<TaskProvider<KosabiAbiTask>>): List<String> {
      if (associated.isEmpty()) return emptyList()
      return listOf(
          "-Xfriend-paths=" +
              associated.joinToString(",") { it.get().abiJar.get().asFile.absolutePath },
      )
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
    project.pluginManager.withPlugin("org.jetbrains.kotlin.multiplatform") {
      project.afterEvaluate { pr -> configureMultiplatform(pr, ext) }
    }
  }

  /**
   * One Kotlin JVM compilation that gets a Kosabi ABI: a Kotlin JVM module's main compilation, or a
   * compilation of a multiplatform module's JVM target.
   */
  private class AbiUnit(
      /**
       * Task name prefix: `kosabi`, or `kosabi<Target>[<Compilation>]` in a multiplatform module.
       */
      val tasks: String,
      /** The build directory subdirectory of the ABI's files. */
      val dir: String,
      val kotlinSources: FileCollection,
      val javaSources: FileCollection,
      val javaCompile: TaskProvider<out JavaCompile>?,
      val compileKotlin: TaskProvider<out KotlinJvmCompile>,
      val compileClasspath: Configuration,
      /** The configuration whose secondary variants publish the ABI. */
      val apiElements: Configuration,
      val multiplatform: Boolean,
      /**
       * The compilations whose ABIs this one reads in place of their classes, which the Kotlin
       * plugin adds to its compile classpath as file dependencies.
       */
      val friends: List<KotlinCompilation<*>>,
      /**
       * The `kosabi.declarationCompilations` compilation on this one's compile classpath, if any:
       * the ABI compiles its sources instead of reading its classes.
       */
      val declarations: List<KotlinCompilation<*>>,
  )

  /**
   * Consumers compile against Kosabi ABIs of sibling modules (falling back to classes/jar).
   * [guards]: makes the tasks that must read the real classes read [compileClasspath] as the given
   * stock library elements.
   */
  private fun consume(
      ext: KosabiExtension,
      compileClasspath: Configuration,
      guards: (LibraryElements) -> Unit = {},
  ) {
    // With kosabi.consume=false the ABI tasks stay registered and publishing, but consumers
    // keep the real classes; the ABI tasks then run only when the graph requests them.
    if (ext.consume.get()) {
      val stock =
          compileClasspath.attributes.getAttribute(LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE)
              ?: getObjects().named(LibraryElements::class.java, LibraryElements.JAR)
      compileClasspath.attributes.attribute(
          LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
          getObjects().named(LibraryElements::class.java, KOSABI_ABI),
      )
      guards(stock)
    }
  }

  private fun configure(project: Project, ext: KosabiExtension) {
    if (!ext.enabled.get()) {
      return
    }
    val main = project.extensions.getByType(SourceSetContainer::class.java).getByName("main")
    val kotlin = project.extensions.getByType(KotlinJvmProjectExtension::class.java)
    val mode = if (ext.mode.isPresent) ext.mode.get() else moduleMode(project)
    if (splitCompilations(mode).second.isNotEmpty()) {
      throw GradleException(
          "kosabi: ${project.path}: '$mode': only a multiplatform JVM target has further " +
              "compilations to add to its ABI",
      )
    }
    val unit = AbiUnit(
        tasks = "kosabi",
        dir = "kosabi",
        kotlinSources =
            kotlin.sourceSets.getByName("main").kotlin.matching { f -> f.include("**/*.kt") },
        javaSources = main.java.matching { f -> f.include("**/*.java") },
        javaCompile = project.tasks.named("compileJava", JavaCompile::class.java),
        compileKotlin = project.tasks.named("compileKotlin", KotlinJvmCompile::class.java),
        compileClasspath = project.configurations.getByName("compileClasspath"),
        apiElements = project.configurations.getByName("apiElements"),
        multiplatform = false,
        friends = emptyList(),
        declarations =
            listOfNotNull(
                declarationCompilation(project, kotlin.target.compilations, emptyList())?.takeIf {
                  onClasspath(project.configurations.getByName("compileClasspath"), it)
                },
            ),
    )
    if (declarationCompilations(project)[project.path] != null && unit.declarations.isEmpty()) {
      throw declarationUnused(project, kotlin.target.compilations)
    }
    val guardKsp =
        !project.providers.gradleProperty(KSP_USE_ABI).map { it.toBoolean() }.getOrElse(false)
    consume(ext, unit.compileClasspath) { stock ->
      JavaCompileGuard.guard(
          project,
          project.tasks.named("compileJava", JavaCompile::class.java),
          unit.compileClasspath,
          stock,
          main.java,
      )
      ProcessorTaskGuard.guard(project, unit.compileClasspath, stock, guardKsp = guardKsp)
    }
    substituteCompileClasspaths(project)
    val abiTask = configureUnit(project, ext, kotlin, unit, mode, emptyList()) ?: return
    registerCompare(
        project,
        ext,
        unit,
        abiTask.flatMap { it.abiJar },
        project.tasks.named("jar", Jar::class.java).flatMap { it.archiveFile },
    )
  }

  /**
   * A multiplatform module's JVM targets. Opt-in: only a module with its own modes-file entry gets
   * Kosabi, so a build that applies this plugin to its multiplatform modules changes nothing until
   * it lists one. Mode "class" makes the target's compilations consume sibling ABIs without
   * publishing one.
   */
  private fun configureMultiplatform(project: Project, ext: KosabiExtension) {
    if (!ext.enabled.get()) {
      return
    }
    val listed = modesFile(project)?.getProperty(project.path.substring(1))?.trim() ?: return
    val (mode, extraNames) = splitCompilations(if (ext.mode.isPresent) ext.mode.get() else listed)
    val classAbi =
        project.providers.gradleProperty("kosabi.classAbi").getOrElse("false").toBoolean()
    val flat = mode == "flat" || mode.startsWith("flat:") || isAbiDep(mode)
    // Stand-ins, stubs and typealias summaries would join the platform fragment, out of sight of
    // common code; the work action fails a flat ABI whose siblings are stubbed for the same reason.
    if (!flat && mode != "chained" && mode != "class") {
      throw GradleException(
          "kosabi: ${project.path}: a multiplatform module takes mode flat, abidep, chained or " +
              "class, not '$mode'",
      )
    }
    if (extraNames.isNotEmpty() && (!flat || classAbi)) {
      throw GradleException(
          "kosabi: ${project.path}: further compilations ('+${extraNames.joinToString(",")}') " +
              "need mode flat or abidep without kosabi.classAbi, not '$mode'",
      )
    }
    substituteCompileClasspaths(project)
    val kotlin = project.extensions.getByType(KotlinMultiplatformExtension::class.java)
    var declarationsUsed = false
    for (target in kotlin.targets) {
      if (target.platformType != KotlinPlatformType.jvm) continue
      val targetName = target.name.replaceFirstChar { it.uppercaseChar() }
      val main = target.compilations.getByName("main")
      val extras = extraNames.map { n ->
        val c = target.compilations.findByName(n)
        if (c == null || n == "main") {
          throw GradleException(
              "kosabi: ${project.path}: target ${target.name} has no further compilation '$n'",
          )
        }
        c
      }
      for ((i, e) in extras.withIndex()) {
        val later = extras.drop(i + 1).filter { e.allAssociatedCompilations.contains(it) }
        if (later.isNotEmpty()) {
          throw GradleException(
              "kosabi: ${project.path}: list '${later.joinToString { it.name }}' before " +
                  "'${e.name}', which reads its ABI",
          )
        }
      }
      val apiElements = project.configurations.getByName(target.apiElementsConfigurationName)
      val abis = ArrayList<Pair<KotlinCompilation<*>, TaskProvider<KosabiAbiTask>>>()
      val declaration = declarationCompilation(project, target.compilations, listOf(main) + extras)
      var mainUnit: AbiUnit? = null
      val guardKsp =
          !project.providers.gradleProperty(KSP_USE_ABI).map { it.toBoolean() }.getOrElse(false)
      for (c in listOf(main) + extras) {
        val compileClasspath =
            project.configurations.getByName(c.compileDependencyConfigurationName)
        consume(ext, compileClasspath) { stock ->
          // The target's Java compile does not read this classpath: it keeps the real classes.
          ProcessorTaskGuard.guard(
              project,
              compileClasspath,
              stock,
              ProcessorTaskGuard.multiplatformTasks(target.name, c.name),
              guardKsp = guardKsp,
          )
        }
        // Without the main compilation's ABI, the others would compile against nothing.
        if (c !== main && abis.isEmpty()) continue
        // A further compilation reads the ABIs of the compilations it is associated with (Kotlin's
        // associateWith) where its compile reads their classes, as friends.
        val friends = abis.filter { c.allAssociatedCompilations.contains(it.first) }
        val javaCompile = (c as? KotlinJvmCompilation)?.compileJavaTaskProvider
        val suffix = if (c === main) "" else c.name.replaceFirstChar { it.uppercaseChar() }
        val unit = AbiUnit(
            tasks = "kosabi$targetName$suffix",
            dir = "kosabi/${target.name}" + if (c === main) "" else "-${c.name}",
            // Read late: the Kotlin plugin completes the source set hierarchy (commonMain)
            // after this plugin's afterEvaluate action runs.
            kotlinSources =
                project.files(project.provider { c.allKotlinSourceSets.map { it.kotlin } }).filter {
                  it.name.endsWith(".kt")
                },
            javaSources =
                if (javaCompile == null) {
                  project.files()
                } else {
                  project
                      .files(project.provider { javaCompile.get().source })
                      .asFileTree
                      .matching { f -> f.include("**/*.java") }
                },
            javaCompile = javaCompile,
            compileKotlin =
                project.tasks.named(c.compileKotlinTaskName, KotlinJvmCompile::class.java),
            compileClasspath = compileClasspath,
            friends = friends.map { it.first },
            declarations = listOfNotNull(declaration?.takeIf { onClasspath(compileClasspath, it) }),
            apiElements = apiElements,
            multiplatform = true,
        )
        if (unit.declarations.isNotEmpty()) declarationsUsed = true
        val associated = friends.map { it.second }
        val abiTask = configureUnit(project, ext, kotlin, unit, mode, associated) ?: continue
        if (c === main) mainUnit = unit
        abis.add(Pair(c, abiTask))
      }
      val unit = mainUnit ?: continue
      warnUnlistedCompilations(project, target, listOf(main) + extras)
      val jar =
          project.tasks.named(target.artifactsTaskName, Jar::class.java).flatMap { it.archiveFile }
      val first = abis[0].second
      if (abis.size == 1) {
        registerCompare(project, ext, unit, first.flatMap { it.abiJar }, jar)
        continue
      }
      // CompareABI reads one jar: the target's ABIs merged, as its jar merges their classes.
      val jars = abis.map { p -> p.second.flatMap { it.abiJar } }
      val merged =
          project.tasks.register("kosabi${targetName}AbiMerged", Jar::class.java) { j ->
            j.group = "kosabi"
            j.dependsOn(abis.map { it.second })
            j.from(project.provider { jars.map { project.zipTree(it.get()) } }) { cs ->
              cs.exclude("META-INF/MANIFEST.MF")
            }
            j.duplicatesStrategy = org.gradle.api.file.DuplicatesStrategy.FAIL
            j.destinationDirectory.set(project.layout.buildDirectory.dir("kosabi/${target.name}"))
            j.archiveFileName.set("abi-merged.jar")
          }
      registerCompare(project, ext, unit, merged.flatMap { it.archiveFile }, jar)
    }
    if (declarationCompilations(project)[project.path] != null && !declarationsUsed) {
      throw declarationUnused(
          project,
          kotlin.targets
              .filter { it.platformType == KotlinPlatformType.jvm }
              .flatMap { it.compilations },
      )
    }
  }

  private fun declarationCompilations(project: Project): Map<String, String> =
      declarationCompilations(project.providers.gradleProperty(DECLARATION_COMPILATIONS).orNull)

  /**
   * [project]'s `kosabi.declarationCompilations` compilation among [compilations], or null when it
   * names none or none of that name. [listed] already have ABIs of their own.
   */
  private fun declarationCompilation(
      project: Project,
      compilations: Iterable<KotlinCompilation<*>>,
      listed: List<KotlinCompilation<*>>,
  ): KotlinCompilation<*>? {
    val name = declarationCompilations(project)[project.path] ?: return null
    val c = compilations.firstOrNull { it.name == name } ?: return null
    if (c in listed || name == "main") {
      throw GradleException(
          "kosabi: ${project.path}: $DECLARATION_COMPILATIONS names '$name', which has its own ABI",
      )
    }
    // The ABI's kotlinc run compiles the Kotlin sources only.
    val java: FileCollection? =
        if (c is KotlinJvmCompilation) {
          c.compileJavaTaskProvider?.get()?.source
        } else {
          project.extensions.findByType(SourceSetContainer::class.java)?.findByName(name)?.java
        }
    if (java != null && !java.filter { it.name.endsWith(".java") }.isEmpty) {
      throw GradleException(
          "kosabi: ${project.path}: $DECLARATION_COMPILATIONS names '$name', which has Java sources",
      )
    }
    return c
  }

  private fun declarationUnused(
      project: Project,
      compilations: Iterable<KotlinCompilation<*>>,
  ): GradleException {
    val name = declarationCompilations(project).getValue(project.path)
    if (compilations.none { it.name == name }) {
      return GradleException(
          "kosabi: ${project.path}: $DECLARATION_COMPILATIONS names '$name', which is no " +
              "compilation of a JVM target",
      )
    }
    return GradleException(
        "kosabi: ${project.path}: $DECLARATION_COMPILATIONS names '$name', whose classes are on " +
            "the compile classpath of no compilation with a Kosabi ABI",
    )
  }

  /**
   * [classpath] without the wait for the compiles of [friends], whose classes it leaves out. The
   * Kotlin plugin puts their classes on the classpath as file dependencies, whose tasks a filtered
   * artifact view still depends on even when it leaves the classes out.
   */
  private fun withoutFriendCompiles(
      project: Project,
      classpath: FileCollection,
      friends: List<KotlinCompilation<*>>,
  ): FileCollection {
    if (friends.isEmpty()) return classpath
    return project
        .files(project.provider { classpath.files })
        .builtBy(
            project.provider {
              val compiles =
                  friends.flatMapTo(HashSet()) {
                    it.output.allOutputs.buildDependencies.getDependencies(null)
                  }
              classpath.buildDependencies.getDependencies(null) - compiles
            },
        )
  }

  /**
   * Warns when [target]'s jar also packs compilations outside [listed]: its ABI then lacks their
   * declarations, which consumers could otherwise resolve to.
   */
  private fun warnUnlistedCompilations(
      project: Project,
      target: org.jetbrains.kotlin.gradle.plugin.KotlinTarget,
      listed: List<KotlinCompilation<*>>,
  ) {
    val jar = project.tasks.getByName(target.artifactsTaskName)
    val deps = jar.taskDependencies.getDependencies(jar).map { it.name }.toSet()
    for (c in target.compilations) {
      if (c in listed || !deps.contains(c.compileKotlinTaskName)) continue
      project.logger.warn(
          "kosabi: {}: {} packs compilation '{}' too, which its ABI leaves out; list it after '+'",
          project.path,
          jar.name,
          c.name,
      )
    }
  }

  /**
   * Registers [unit]'s ABI tasks and publishes the ABI as secondary variants of its `apiElements`.
   * [associated]: the ABIs of the same target's compilations this one reads as friends. Returns the
   * ABI task, or null when the unit keeps the class ABI.
   */
  private fun configureUnit(
      project: Project,
      ext: KosabiExtension,
      kotlin: KotlinProjectExtension,
      unit: AbiUnit,
      moduleMode: String,
      associated: List<TaskProvider<KosabiAbiTask>>,
  ): TaskProvider<KosabiAbiTask>? {
    val kotlinSources = unit.kotlinSources
    val compileClasspath = unit.compileClasspath

    // Every Kotlin module publishes its public typealiases for flat consumers.
    val aliases =
        project.tasks.register(unit.tasks + "Aliases", KosabiAliasesTask::class.java) { t ->
          t.sources.from(kotlinSources)
          t.javaSources.from(unit.javaSources)
          t.outputDir.set(project.layout.buildDirectory.dir(unit.dir + "/aliases"))
          t.topLevels.set(project.layout.buildDirectory.file(unit.dir + "/top-levels.txt"))
          t.skeletonsDir.set(project.layout.buildDirectory.dir(unit.dir + "/skeletons"))
          t.skeletonIndex.set(project.layout.buildDirectory.file(unit.dir + "/skeleton-index.txt"))
          t.rootDir.set(project.rootDir)
          t.listTopLevels.set(
              project.providers
                  .gradleProperty(UNREADABLE_DECLARATIONS)
                  .map { it.toBoolean() }
                  .orElse(true),
          )
          t.emitSkeletons.set(
              project.providers
                  .gradleProperty(STAND_IN_SELECTION)
                  .map { it == "lazy" }
                  .orElse(
                      project.providers
                          .gradleProperty(SKELETON_STAND_INS)
                          .map { it.toBoolean() }
                          .orElse(false),
                  ),
          )
          t.packSkeletons.set(
              project.providers
                  .gradleProperty(STAND_IN_SELECTION)
                  .map { it == "lazy" }
                  .orElse(false),
          )
        }
    unit.apiElements.outgoing.variants.maybeCreate("kosabiAliases").let { v ->
      v.attributes.attribute(
          LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
          getObjects().named(LibraryElements::class.java, KOSABI_ALIASES),
      )
      v.artifact(aliases.flatMap { it.outputDir }) { a -> a.type = "directory" }
    }
    unit.apiElements.outgoing.variants.maybeCreate("kosabiTopLevels").let { v ->
      v.attributes.attribute(
          LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
          getObjects().named(LibraryElements::class.java, KOSABI_TOP_LEVELS),
      )
      v.artifact(aliases.flatMap { it.topLevels }) { a -> a.type = "txt" }
    }
    unit.apiElements.outgoing.variants.maybeCreate("kosabiSkeletons").let { v ->
      v.attributes.attribute(
          LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
          getObjects().named(LibraryElements::class.java, KOSABI_SKELETONS),
      )
      v.artifact(aliases.flatMap { it.skeletonIndex }) { a -> a.type = "txt" }
      v.artifact(aliases.flatMap { it.skeletonsDir }) { a -> a.type = "directory" }
    }

    // flat: Kosabi source-only ABI from sources + external jars (no wait on siblings).
    // header: kotlinc -Xheader-mode against the siblings' ABIs (a chain of cheap steps).
    // class: no ABI task; consumers wait for the full compile (Buck: abi_generation_mode =
    // "class").
    var mode = moduleMode
    // abidep: the module's own ABI is flat; only its consumers treat it differently.
    if (isAbiDep(mode)) mode = "flat" + mode.substring("abidep".length)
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
    // A multiplatform compilation's sources are complete only later.
    if (mode == "class" || (!unit.multiplatform && kotlinSources.isEmpty)) {
      project.logger.info("kosabi: {} keeps the class ABI", project.path)
      return null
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
        return null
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
    val ownSources = project.files(kotlinSources, unit.javaSources)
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
    val standInSelection =
        project.providers.gradleProperty(STAND_IN_SELECTION).orNull?.trim()?.lowercase() ?: ""
    val skeletonStandIns =
        project.providers.gradleProperty(SKELETON_STAND_INS).map { it.toBoolean() }.getOrElse(false)
    val lazyStandInIndex = standInSelection == "lazy"
    val depSkeletons =
        if (fullClasspath || (!lazyStandInIndex && !skeletonStandIns)) {
          project.files()
        } else {
          compileClasspath.incoming
              .artifactView { v ->
                v.attributes { a ->
                  a.attribute(
                      LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                      getObjects().named(LibraryElements::class.java, KOSABI_SKELETONS),
                  )
                }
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
    // The friends' classes, and those of the compilation the ABI compiles itself.
    val replaced = unit.friends + unit.declarations
    val friendOutputs by lazy { replaced.flatMapTo(HashSet()) { it.output.allOutputs.files } }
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
                if (id is OpaqueComponentArtifactIdentifier) {
                  // Leaving out a friend's classes also drops the wait for its compile.
                  return@componentFilter id.file !in friendOutputs
                }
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
    val compiler: Configuration by lazy {
      project.configurations.detachedConfiguration(
          project.dependencies.create(
              "org.jetbrains.kotlin:kotlin-compiler-embeddable:" + kotlinVersion,
          ),
      )
    }
    val kmpFeature =
        when {
          unit.declarations.isNotEmpty() -> DECLARATION_COMPILATIONS
          unit.multiplatform && isAbiDep(moduleMode) -> "mode abidep on a multiplatform module"
          else -> null
        }
    if (kmpFeature != null) {
      KosabiKmpAbi.require(
          project,
          kmpFeature,
          pluginJars.get(),
          compiler,
      )
    }

    val compileKotlin = unit.compileKotlin
    // Resolved now, in `afterEvaluate`, not in the task's configuration action: realization at
    // execution must not reach into the root project.
    val checkerRecord = KosabiReturnValueStatus.checkerRecordFile(project.rootProject)

    // kosabi.maxParallelAbis=N: at most N Kosabi ABI tasks of the build run at once (unset: one
    // per 3 GiB of daemon heap for ABIs in the daemon, no bound for ABIs in worker processes).
    val rootExtra = project.rootProject.extensions.extraProperties
    val daemonMaxHeap =
        synchronized(rootExtra) {
          if (rootExtra.has("kosabi.cachedDaemonMaxHeap")) {
            rootExtra.get("kosabi.cachedDaemonMaxHeap") as Long
          } else {
            project.providers
                .of(DaemonMaxHeap::class.java) {}
                .get()
                .also {
                  rootExtra.set("kosabi.cachedDaemonMaxHeap", it)
                }
          }
        }
    val isolation =
        project.providers
            .gradleProperty("kosabi.isolation")
            .getOrElse(KosabiAbiSlots.defaultIsolation(daemonMaxHeap))
    val outOfDaemon = isolation == "process" || isolation == "worker"
    // Read only outside the daemon: the machine's memory is then a configuration input.
    val physicalMemory =
        if (!outOfDaemon) {
          0L
        } else {
          synchronized(rootExtra) {
            if (rootExtra.has("kosabi.cachedPhysicalMemory")) {
              rootExtra.get("kosabi.cachedPhysicalMemory") as Long
            } else {
              project.providers
                  .of(PhysicalMemory::class.java) {}
                  .get()
                  .also {
                    rootExtra.set("kosabi.cachedPhysicalMemory", it)
                  }
            }
          }
        }
    val boundProperty = project.providers.gradleProperty(KosabiAbiSlots.PROPERTY).orNull
    val maxWorkers = project.gradle.startParameter.maxWorkerCount
    val abiBound =
        if (isolation == "worker" && KosabiAbiSlots.parse(boundProperty) == null) {
          KosabiWorkerHeap.defaultSlots(maxWorkers, physicalMemory)
        } else {
          KosabiAbiSlots.bound(
              boundProperty,
              isolation,
              daemonMaxHeap,
          )
        }
    val abiSlots = KosabiAbiSlots.register(project.gradle.sharedServices, abiBound)
    val workerHeap =
        if (!outOfDaemon) ""
        else
            KosabiWorkerHeap.heap(
                project.providers.gradleProperty(KosabiWorkerHeap.PROPERTY).orNull,
                KosabiWorkerHeap.parallel(abiBound, maxWorkers),
                physicalMemory,
            )
    val base =
        Action<KosabiAbiTask> { t ->
          if (abiSlots != null) t.usesService(abiSlots)
          t.group = "kosabi"
          t.sources.from(kotlinSources)
          t.javaSources.from(unit.javaSources)
          t.javacArgs.set(
              project.provider {
                val javaCompile = unit.javaCompile
                if (javaCompile != null && !unit.javaSources.isEmpty) {
                  javacArgs(javaCompile.get())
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
          t.compileSubstitutions.set(
              appliedCompileSubstitutions(project).map { (shell, target) -> "$shell=$target" },
          )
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
          t.isolation.set(isolation)
          t.workerHeap.set(workerHeap)
          t.workerSlots.set(abiBound ?: maxWorkers)
          t.unreadableDeclarations.set(false)
          t.unreadableDeclarationsExplicit.set(false)
          t.rootDir.set(project.rootDir)
          t.stubsgenPlugin.set(pluginJars.map { it.file("stubsgen_k2.jar") })
          t.abiGenPlugin.set(pluginJars.map { it.file("k2-jvm-abi-gen.jar") })
          // project.provider, not compileKotlin.map: a value mapped from the task would
          // make kosabiAbi depend on compileKotlin and serialize the graph again.
          t.compilerArgs.set(
              project.provider {
                val task = compileKotlin.get()
                compilerArgs(task.compilerOptions) +
                    (if (unit.multiplatform) multiplatformArgs(task) else emptyList()) +
                    friendPaths(associated)
              },
          )
          if (unit.multiplatform) {
            t.fragmentSources.set(project.provider { fragmentSources(compileKotlin.get()) })
            t.defaultFragment.set(
                project.provider {
                  defaultFragment(compileKotlin.get())
                },
            )
          } else {
            t.fragmentSources.set(emptyList())
            t.defaultFragment.set("")
          }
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
          t.standInSelection.set("")
          t.skeletonStandIns.set(false)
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
          t.declarationArgs.set(emptyList())
          t.declarationJdkHome.set("")
          t.declarationJdkVersion.set("")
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
          project.tasks.register(unit.tasks + "Draft1", KosabiAbiTask::class.java) { t ->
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
            t.abiJar.set(project.layout.buildDirectory.file(unit.dir + "/draft.jar"))
            t.abiDir.set(project.layout.buildDirectory.dir(unit.dir + "/draft-classes"))
            t.workDir.set(project.layout.buildDirectory.dir(unit.dir + "/draft-work"))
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
          project.tasks.register(unit.tasks + "Draft$k", KosabiAbiTask::class.java) { t ->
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
            t.abiJar.set(project.layout.buildDirectory.file(unit.dir + "/draft$k.jar"))
            t.abiDir.set(project.layout.buildDirectory.dir(unit.dir + "/draft$k-classes"))
            t.workDir.set(project.layout.buildDirectory.dir(unit.dir + "/draft$k-work"))
          },
      )
    }

    val abiTask =
        project.tasks.register(unit.tasks + "Abi", KosabiAbiTask::class.java) { t ->
          base.execute(t)
          t.description = "Builds this module's Kotlin source-only ABI jar with Kosabi."
          t.classpath.from(withoutFriendCompiles(project, reducedClasspath, replaced))
          for (a in associated) t.classpath.from(a.flatMap { it.abiJar })
          t.depAliases.from(withoutFriendCompiles(project, depAliases, replaced))
          t.depSkeletons.from(withoutFriendCompiles(project, depSkeletons, replaced))
          t.standInSelection.set(standInSelection)
          t.skeletonStandIns.set(skeletonStandIns)
          val declaration = unit.declarations.singleOrNull()
          if (declaration != null) {
            val compile =
                project.tasks.named(declaration.compileKotlinTaskName, KotlinJvmCompile::class.java)
            t.declarationSources.from(
                project
                    .files(project.provider { declaration.allKotlinSourceSets.map { it.kotlin } })
                    .filter { it.name.endsWith(".kt") },
            )
            t.declarationArgs.set(
                project.provider {
                  val task = compile.get()
                  compilerArgs(task.compilerOptions) +
                      if (unit.multiplatform) {
                        val sources = fragmentSources(task)
                        multiplatformArgs(task) +
                            if (sources.isEmpty()) emptyList()
                            else listOf("-Xfragment-sources=" + sources.joinToString(","))
                      } else {
                        emptyList()
                      }
                },
            )
            t.declarationClasspath.from(declaration.compileDependencyFiles)
            t.declarationJdkHome.set(project.provider { jdkHome(compile.get()) })
            t.declarationJdkVersion.set(
                project.provider {
                  compile.get().kotlinJavaToolchain.javaVersion.get().majorVersion
                },
            )
          }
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
          t.topLevels.from(withoutFriendCompiles(project, topLevels, replaced))
          if (selectedStandIns != null && !lazyStandInIndex) {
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
          t.abiJar.set(project.layout.buildDirectory.file(unit.dir + "/abi.jar"))
          t.abiDir.set(project.layout.buildDirectory.dir(unit.dir + "/abi-classes"))
          t.workDir.set(project.layout.buildDirectory.dir(unit.dir + "/work"))
        }
    for (k in 1..MAX_LEVEL) {
      val source = if (k < levels) drafts[k - 1] else abiTask
      unit.apiElements.outgoing.variants.maybeCreate("kosabiLevel$k").let { v ->
        v.attributes.attribute(
            LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
            getObjects().named(LibraryElements::class.java, level(k)),
        )
        v.artifact(source.flatMap { it.abiJar }) { a -> a.type = "jar" }
      }
    }

    unit.apiElements.outgoing.variants.maybeCreate("kosabiAbi").let { v ->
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
    unit.apiElements.outgoing.variants.maybeCreate("kosabiAbiJar").let { v ->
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
    val classAbiDir = project.layout.buildDirectory.dir(unit.dir + "/class-abi")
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

    return abiTask
  }

  /** `kosabiCompareAbi` (run by `check`): CompareABI of [sourceOnlyAbi] against [classJar]. */
  private fun registerCompare(
      project: Project,
      ext: KosabiExtension,
      unit: AbiUnit,
      sourceOnlyAbi: Provider<RegularFile>,
      classJar: Provider<RegularFile>,
  ) {
    val classAbi =
        project.providers.gradleProperty("kosabi.classAbi").getOrElse("false").toBoolean()
    val compare =
        project.tasks.register(unit.tasks + "CompareAbi", KosabiCompareAbiTask::class.java) { t ->
          t.group = "kosabi"
          t.description = "Compares the Kosabi ABI with the ABI of the real classes."
          t.sourceOnlyAbi.set(sourceOnlyAbi)
          t.classJar.set(classJar)
          val javaCompile = unit.javaCompile
          if (classAbi) {
            t.classAbiDir.set(project.layout.buildDirectory.dir(unit.dir + "/class-abi"))
            if (javaCompile != null && !unit.javaSources.isEmpty) {
              t.javaClassesDir.set(javaCompile.flatMap { it.destinationDirectory })
            }
          }
          t.compareAbiJar.set(ext.pluginDir.file("compareAbi.jar"))
          t.report.set(project.layout.buildDirectory.file(unit.dir + "/compare.txt"))
          t.onlyIf { t.sourceOnlyAbi.get().asFile.isFile }
        }
    project.tasks.named("check").configure { c -> c.dependsOn(compare) }
  }
}

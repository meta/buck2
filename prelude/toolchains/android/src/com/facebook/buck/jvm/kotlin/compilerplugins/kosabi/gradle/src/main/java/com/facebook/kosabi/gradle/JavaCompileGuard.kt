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
import org.gradle.api.Project
import org.gradle.api.artifacts.Configuration
import org.gradle.api.attributes.LibraryElements
import org.gradle.api.file.SourceDirectorySet
import org.gradle.api.tasks.TaskProvider
import org.gradle.api.tasks.compile.JavaCompile

/**
 * A Java compile whose classpath reads sibling Kosabi ABIs, and in which javac runs annotation
 * processors or compiles a module, reads the siblings' real classes instead: a processor sees what
 * an ABI leaves out (private members), and generates different code from it without an error.
 */
internal object JavaCompileGuard {
  /**
   * Why [t] reads the real classes, or null when it can read ABIs. [sourceRoots]: the directories a
   * `module-info.java` would sit in. Only those files are read, not the source trees: a walk would
   * make every source file, generated ones included, a configuration cache input.
   */
  fun realClassesReason(t: JavaCompile, sourceRoots: Iterable<File>): String? {
    val o = t.options
    val args = o.compilerArgs + o.compilerArgumentProviders.flatMap { it.asArguments() }
    fun has(vararg flags: String) = args.any { a -> flags.any { a == it || a.startsWith("$it=") } }
    val proc = args.lastOrNull { it.startsWith("-proc:") }
    if (proc != "-proc:none") {
      val processorPath = o.annotationProcessorPath
      if (processorPath == null) return "it looks for annotation processors on its classpath"
      if (!processorPath.isEmpty) return "it runs annotation processors"
      if (has("-processorpath", "--processor-path", "--processor-module-path")) {
        return "it runs annotation processors"
      }
      if (proc != null) return "it runs annotation processors ($proc)"
    }
    if (has("--module-path", "-p", "--module-source-path")) return "it compiles modules"
    if (sourceRoots.any { File(it, "module-info.java").isFile }) {
      return "it compiles a module-info.java"
    }
    return null
  }

  /**
   * Makes [javaCompile] read [compileClasspath], which requests Kosabi ABIs, as [stock] library
   * elements when [realClassesReason] names a reason, with one log line. The rest of its classpath
   * keeps its entries and their order.
   */
  fun guard(
      project: Project,
      javaCompile: TaskProvider<JavaCompile>,
      compileClasspath: Configuration,
      stock: LibraryElements,
      sourceRoots: SourceDirectorySet,
  ) {
    val logger = project.logger
    val path = project.path + ":" + javaCompile.name
    val real =
        compileClasspath.incoming
            .artifactView { v ->
              v.attributes { a -> a.attribute(LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE, stock) }
            }
            .files
    javaCompile.configure { t ->
      val abis = t.classpath
      val reason by lazy {
        realClassesReason(t, sourceRoots.srcDirs)?.also {
          logger.lifecycle("kosabi: {} reads the real classes, not ABIs: {}", path, it)
        }
      }
      t.classpath =
          project.files(
              project.provider {
                if (reason == null) abis else real.plus(abis.minus(compileClasspath))
              },
          )
    }
  }
}

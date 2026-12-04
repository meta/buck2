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

import com.facebook.kotlin.compilerplugins.kosabi.stubsgen.generators.StubsGenAPI // @oss-enable
// @oss-disable: import com.facebook.kotlin.compilerplugins.kosabi.stubsgen.generators.meta_only.StubsGenApiImpl
import com.facebook.kotlin.compilerplugins.kosabi.stubsgen.util.parseJavaDeclarations
import com.facebook.kotlin.compilerplugins.kosabi.stubsgen.util.parseJavaSources
import java.io.File
import org.jetbrains.kotlin.com.intellij.openapi.project.Project
import org.jetbrains.kotlin.config.CompilerConfiguration
import org.jetbrains.kotlin.psi.KtFile

/**
 * Stubgen run by the ABI compile, on the PSI files that the ABI compile parses anyway. As a
 * separate compiler run, stubgen parses every source a second time.
 *
 * It writes what the stubgen plugin writes for the same sources (`stubsgen-dir`,
 * `stubs-class-dir`): the ABI compile reads the stub sources after its own and the stub classes
 * after its classpath, as when the Gradle plugin passes them.
 */
internal class InProcessStubsgen(
    val stubsDir: File,
    val classesDir: File,
    private val skipJavaImports: Boolean,
) {

  /**
   * Generates the stubs of [ktFiles] and [javaSourceRoots] against [classPaths], and returns the
   * stub sources in path order.
   */
  fun generate(
      ktFiles: List<KtFile>,
      javaSourceRoots: Collection<String>,
      classPaths: List<File>,
      configuration: CompilerConfiguration,
      project: Project,
  ): List<File> {
    val javaSources =
        javaSourceRoots
            .map { File(it) }
            .flatMap { root ->
              when {
                root.isFile && root.extension == "java" -> listOf(root)
                root.isDirectory ->
                    root.walkTopDown().filter { it.isFile && it.extension == "java" }.toList()
                else -> emptyList()
              }
            }
            .sortedBy { it.absolutePath }
            .let { if (skipJavaImports) parseJavaDeclarations(it) else parseJavaSources(it) }
    StubsGenAPI( // @oss-enable
    // @oss-disable: StubsGenApiImpl(
        stubsDir,
        classesDir,
        classPaths,
        // @oss-disable: ktFiles,
    )
        .generateStubs(ktFiles, configuration, project, javaSources)
    return stubsDir.listFiles().orEmpty().filter { it.extension == "kt" }.sortedBy { it.path }
  }

  companion object {
    /** The stubgen that [configuration] asks for, or null when it names no stub directories. */
    fun of(configuration: CompilerConfiguration): InProcessStubsgen? {
      val stubsDir = configuration.get(K2JvmAbiConfigurationKeys.STUBSGEN_DIR) ?: return null
      val classesDir =
          configuration.get(K2JvmAbiConfigurationKeys.STUBS_CLASS_DIR)
              ?: error("stubsgenDir needs stubsClassDir")
      val classes = File(classesDir).absoluteFile.apply { mkdirs() }
      inProcessStubClassDirs += classes
      return InProcessStubsgen(
          File(stubsDir).apply { mkdirs() },
          classes,
          configuration.get(K2JvmAbiConfigurationKeys.STUBSGEN_SKIP_JAVA_IMPORTS, false),
      )
    }
  }
}

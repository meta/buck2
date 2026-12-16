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
import com.facebook.kotlin.compilerplugins.kosabi.common.FullTypeQualifier
import com.facebook.kotlin.compilerplugins.kosabi.common.outerClassOnlyQualifier
// @oss-disable: import com.facebook.kotlin.compilerplugins.kosabi.stubsgen.generators.meta_only.StubsGenApiImpl
import com.facebook.kotlin.compilerplugins.kosabi.stubsgen.util.declaredTypes
import com.facebook.kotlin.compilerplugins.kosabi.stubsgen.util.parseJavaDeclarations
import com.facebook.kotlin.compilerplugins.kosabi.stubsgen.util.parseJavaSources
import java.io.File
import org.jetbrains.kotlin.com.intellij.openapi.project.Project
import org.jetbrains.kotlin.config.CompilerConfiguration
import org.jetbrains.kotlin.psi.KtFile
import org.jetbrains.kotlin.psi.KtNamedFunction
import org.jetbrains.kotlin.psi.KtProperty
import org.jetbrains.kotlin.psi.KtTypeAlias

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
   * Generates the stubs of [ktFiles] and [javaSourceRoots] against [classPaths], excluding types
   * and top-level callables declared by [standInKtFiles], [standInJavaRoots], and any external
   * index entries without walking stand-in bodies or imports, and returns the stub sources in path
   * order.
   */
  fun generate(
      ktFiles: List<KtFile>,
      javaSourceRoots: Collection<String>,
      classPaths: List<File>,
      configuration: CompilerConfiguration,
      project: Project,
      standInKtFiles: List<KtFile> = emptyList(),
      standInJavaRoots: Collection<String> = emptyList(),
      extraExternalTypes: Set<FullTypeQualifier> = emptySet(),
      extraDeclaredCallables: Set<List<String>> = emptySet(),
      extraSourcePackages: Collection<List<String>> = emptyList(),
  ): List<File> {
    val javaSources =
        collectJavaFiles(javaSourceRoots).let {
          if (skipJavaImports) parseJavaDeclarations(it) else parseJavaSources(it)
        }
    val standInJavaDecls =
        if (standInJavaRoots.isEmpty()) emptyList()
        else parseJavaDeclarations(collectJavaFiles(standInJavaRoots))

    val externalTypes: Set<FullTypeQualifier>
    val declaredCallables: Set<List<String>>
    val sourcePackages: Collection<List<String>>
    if (standInKtFiles.isEmpty() && standInJavaDecls.isEmpty()) {
      // Lazy stand-in mode: preserve the zero-copy Set views from StandInIndex directly without
      // materializing tens of thousands of FullTypeQualifier / List<String> copies per module.
      externalTypes = extraExternalTypes
      declaredCallables = extraDeclaredCallables
      sourcePackages = extraSourcePackages
    } else {
      val mutableExternalTypes =
          HashSet<FullTypeQualifier>(extraExternalTypes.size + standInKtFiles.size * 2)
      for (type in extraExternalTypes) {
        mutableExternalTypes += type
        type.outerClassOnlyQualifier()?.let { mutableExternalTypes += it }
      }
      val mutableDeclaredCallables = HashSet<List<String>>(extraDeclaredCallables)
      val mutableSourcePackages =
          ArrayList<List<String>>(extraSourcePackages.size + standInKtFiles.size)
      mutableSourcePackages.addAll(extraSourcePackages)

      for (file in standInKtFiles) {
        val pkg = file.packageFqName.pathSegments().map { it.asString() }
        mutableSourcePackages += pkg
        for (type in file.declaredTypes()) {
          mutableExternalTypes += type
          type.outerClassOnlyQualifier()?.let { mutableExternalTypes += it }
        }
        for (decl in file.declarations) {
          when (decl) {
            is KtTypeAlias -> {
              decl.name?.let { name ->
                val qualifier = FullTypeQualifier(pkg + listOf(name)).withMemberAsNestedName()
                mutableExternalTypes += qualifier
                qualifier.outerClassOnlyQualifier()?.let { mutableExternalTypes += it }
              }
            }
            is KtNamedFunction,
            is KtProperty -> decl.name?.let { mutableDeclaredCallables += pkg + it }
          }
        }
      }
      for (java in standInJavaDecls) {
        mutableSourcePackages += java.packageSegments
        for (type in java.declaredTypes) {
          mutableExternalTypes += type
          type.outerClassOnlyQualifier()?.let { mutableExternalTypes += it }
        }
      }
      externalTypes = mutableExternalTypes
      declaredCallables = mutableDeclaredCallables
      sourcePackages = mutableSourcePackages
    }

    StubsGenAPI( // @oss-enable
    // @oss-disable: StubsGenApiImpl(
        stubsDir,
        classesDir,
        classPaths,
        // @oss-disable: ktFiles,
    )
        .generateStubs(
            ktFiles,
            configuration,
            project,
            javaSources,
            extraExternalTypes = externalTypes,
            extraDeclaredCallables = declaredCallables,
            extraSourcePackages = sourcePackages,
        )
    return stubsDir.listFiles().orEmpty().filter { it.extension == "kt" }.sortedBy { it.path }
  }

  private fun collectJavaFiles(roots: Collection<String>): List<File> =
      roots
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

/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

@file:SuppressWarnings("PackageLocationMismatch")

package com.facebook

import com.facebook.buck.jvm.kotlin.compilerplugins.common.isGeneratedFromStub
import java.io.File
import org.jetbrains.kotlin.backend.common.output.OutputFile
import org.jetbrains.kotlin.psi.KtClassOrObject
import org.jetbrains.kotlin.psi.KtDeclaration
import org.jetbrains.kotlin.psi.KtFile
import org.jetbrains.kotlin.psi.KtNamedDeclaration

/**
 * The Kotlin sources of dependencies that stand in for their ABIs (`standInSources`).
 *
 * They are compiled with the module's own sources, so the module's declarations and kept inline
 * bodies resolve against the real declarations, and a kept body inlines a kept stand-in inline body
 * as the full compile inlines it from the dependency's jar. Like Kosabi stubs, they contribute
 * nothing to the output: their class files and package parts are dropped. Unlike stubs, their
 * inline bodies are kept when they can be; one that cannot is not an error, and their declarations
 * are not validated.
 */
internal class StandInSources(
    val files: List<KtFile>,
    /** The module's own sources: a callable name they also declare is not the stand-ins' alone. */
    private val ownFiles: List<KtFile> = emptyList(),
) {
  /** The paths of [files], as `VirtualFile.path` and `IrFileEntry.name` spell them. */
  val paths: Set<String> = files.mapTo(HashSet()) { it.viewProvider.virtualFile.path }

  /**
   * The dot-separated names of the classes and top-level callables that [files] declare and the
   * module's own sources do not: a repair-log owner names a callable without its signature, so an
   * own overload of a stand-in function (`app.format(String)` beside the stand-in
   * `app.format(Int)`) has the same owner, and its repairs must stay checked.
   */
  private val declarationNames: Set<String> by lazy {
    namesDeclaredIn(files) - namesDeclaredIn(ownFiles)
  }

  private fun namesDeclaredIn(sources: List<KtFile>): Set<String> {
    val names = HashSet<String>()
    fun collect(declarations: List<KtDeclaration>) {
      for (declaration in declarations) {
        when (declaration) {
          is KtClassOrObject -> {
            declaration.getClassId()?.let { names += it.asSingleFqName().asString() }
            collect(declaration.declarations)
          }
          is KtNamedDeclaration -> declaration.fqName?.let { names += it.asString() }
          else -> {}
        }
      }
    }
    sources.forEach { collect(it.declarations) }
    return names
  }

  fun isEmpty(): Boolean = files.isEmpty()

  /** Whether every source of [output] is a stand-in source. */
  fun produced(output: OutputFile): Boolean =
      files.isNotEmpty() && output.sourceFiles.isNotEmpty() && output.isGeneratedFromStub(files)

  /**
   * Whether a repair-log owner (a class id, a callable id or a member of either, with `/` or `.`
   * package separators) names a declaration of the stand-in sources.
   */
  private fun owns(owner: String): Boolean {
    var name = owner.replace('/', '.')
    while (true) {
      if (name in declarationNames) return true
      val dot = name.lastIndexOf('.')
      if (dot < 0) return false
      name = name.substring(0, dot)
    }
  }

  /**
   * Drops what [log] recorded for the declarations of the stand-in sources: they are not checked.
   */
  fun dropRepairsOf(log: AbiGenRepairLog) {
    if (files.isEmpty()) return
    log.clearedPropertyInitializers.removeAll { owns(it.owner) }
    log.replacedFieldInitializers.removeAll { owns(it.owner) }
    log.strippedSupertypes.removeAll { owns(it.owner) }
    log.failedRepairs.removeAll { owns(it.owner) }
    log.unknownReturnValueStatuses.removeAll { owns(it.owner) }
    log.errorTypedApiMembers.removeAll { owns(it.owner) }
    log.uncomputedAppliers.removeAll { owns(it.declaration) }
  }

  companion object {
    /** Reads a `standInSources` list: one absolute path per line; blank lines are ignored. */
    fun readPaths(listFile: String): List<String> =
        File(listFile).readLines().map { it.trim() }.filter { it.isNotEmpty() }
  }
}

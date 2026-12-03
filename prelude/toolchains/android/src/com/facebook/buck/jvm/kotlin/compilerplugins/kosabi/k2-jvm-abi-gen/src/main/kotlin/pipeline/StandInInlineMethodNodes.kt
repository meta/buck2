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

import org.jetbrains.kotlin.backend.jvm.JvmIrCodegenFactory
import org.jetbrains.kotlin.backend.jvm.MultifileFacadeFileEntry
import org.jetbrains.kotlin.backend.jvm.codegen.ClassCodegen
import org.jetbrains.kotlin.codegen.inline.SMAPAndMethodNode
import org.jetbrains.kotlin.ir.declarations.IrClass
import org.jetbrains.kotlin.ir.declarations.IrFunction
import org.jetbrains.kotlin.ir.declarations.IrSimpleFunction

/**
 * Makes a kept body inline the inline functions of stand-in sources as the full compile inlines
 * them from the dependency's jar.
 *
 * The backend inlines a same-module callee from the method node it generates for it, before the
 * optimizations that the class writer applies (`OptimizationMethodVisitor`), and a callee from a
 * jar from the optimized method. The two can differ where it shows in the caller: the `NOP` that an
 * inlined lambda's return leaves behind, for one, which the caller keeps once the lambda inlined
 * there gives it a line number. So, before code generation, the cached method node of each inline
 * function of the converted stand-in files ([paths]) is replaced by the method the class writer
 * would write.
 */
internal object StandInInlineMethodNodes {

  // `ClassCodegen.generatedInlineMethods`: the method nodes that `generateMethodNode` caches for
  // inline functions, and that `IrSourceCompilerForInline` inlines.
  private val generatedInlineMethods = runCatching {
    ClassCodegen::class.java.getDeclaredField("generatedInlineMethods").apply {
      isAccessible = true
    }
  }
      .getOrNull()

  /**
   * Replaces the method nodes. Returns null when it did, or why it could not: then a kept body that
   * inlines a stand-in inline function may differ from the full compile's.
   */
  fun replace(input: JvmIrCodegenFactory.CodegenInput, paths: Set<String>): String? {
    val field =
        generatedInlineMethods
            ?: return "the compiler's `ClassCodegen` has no `generatedInlineMethods` cache"
    // All nodes are generated before any is replaced: a stand-in inline function that calls another
    // must inline its unoptimized node, as the dependency's own compile did.
    val generated = mutableListOf<Pair<MutableMap<IrFunction, SMAPAndMethodNode>, IrFunction>>()
    fun generateIn(irClass: IrClass) {
      val inlineFunctions =
          irClass.declarations.filterIsInstance<IrSimpleFunction>().filter {
            // The jar inlines a suspend function's `$$forInline` method, which the class writer
            // does not optimize.
            it.isInline && !it.isFakeOverride && it.body != null && !it.isSuspend
          }
      if (inlineFunctions.isNotEmpty()) {
        val codegen = ClassCodegen.getOrCreate(irClass, input.context, input.intrinsicExtensions)
        @Suppress("UNCHECKED_CAST")
        val cache = field.get(codegen) as MutableMap<IrFunction, SMAPAndMethodNode>
        for (function in inlineFunctions) {
          codegen.generateMethodNode(function)
          generated += cache to function
        }
      }
      irClass.declarations.filterIsInstance<IrClass>().forEach(::generateIn)
    }
    for (file in input.module.files) {
      if (file.fileEntry is MultifileFacadeFileEntry || file.fileEntry.name !in paths) continue
      file.declarations.filterIsInstance<IrClass>().forEach(::generateIn)
    }
    val optimized = generated.map { (cache, function) ->
      val node =
          cache[function]
              ?: return "the compiler did not cache the method node of `${function.name}`"
      Triple(cache, function, node)
    }
    for ((cache, function, node) in optimized) {
      cache[function] =
          SMAPAndMethodNode(optimizeLikeWrittenMethodCompat(node.node, input.state), node.classSMAP)
    }
    return null
  }
}

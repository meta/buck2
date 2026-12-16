/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.java

import com.facebook.buck.core.filesystems.RelPath
import com.facebook.buck.jvm.java.CompileToJarStepFactory.ExtraParams
import com.google.common.collect.ImmutableList

/** Extra params instance used to create Java related compile build steps */
data class JavaExtraParams(
    val resolvedJavacOptions: ResolvedJavacOptions,
    val addAnnotationPath: Boolean,
    /**
     * Only safe where javac does not own the rule's jar, since a skipped invocation writes no
     * output.
     */
    val skipIfNoCompilationUnits: Boolean = false,
    val sourceOnlyAbiClasspath: ImmutableList<RelPath> = ImmutableList.of(),
) : ExtraParams {
  companion object {
    @JvmStatic
    fun of(
        resolvedJavacOptions: ResolvedJavacOptions,
        sourceOnlyAbiClasspath: ImmutableList<RelPath>,
    ): JavaExtraParams {
      return JavaExtraParams(
          resolvedJavacOptions,
          true,
          sourceOnlyAbiClasspath = sourceOnlyAbiClasspath,
      )
    }

    @JvmStatic
    fun of(resolvedJavacOptions: ResolvedJavacOptions): JavaExtraParams {
      return JavaExtraParams(resolvedJavacOptions, true)
    }

    @JvmStatic
    fun of(
        resolvedJavacOptions: ResolvedJavacOptions,
        addAnnotationPath: Boolean,
    ): JavaExtraParams {
      return JavaExtraParams(resolvedJavacOptions, addAnnotationPath)
    }

    @JvmStatic
    fun of(
        resolvedJavacOptions: ResolvedJavacOptions,
        addAnnotationPath: Boolean,
        skipIfNoCompilationUnits: Boolean,
    ): JavaExtraParams {
      return JavaExtraParams(resolvedJavacOptions, addAnnotationPath, skipIfNoCompilationUnits)
    }
  }
}

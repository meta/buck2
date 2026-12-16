/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.java;

import com.facebook.buck.cd.model.java.AbiGenerationMode;
import com.facebook.buck.core.filesystems.RelPath;
import com.facebook.buck.jvm.core.BuildTargetValue;
import com.facebook.buck.jvm.java.abi.source.api.SourceOnlyAbiRuleInfoFactory;
import com.facebook.buck.jvm.java.javax.SynchronizedToolProvider;
import com.facebook.infer.annotation.Nullsafe;
import com.google.common.base.Joiner;
import com.google.common.collect.ImmutableList;
import com.google.common.collect.ImmutableSortedSet;
import javax.tools.JavaCompiler;
import org.jspecify.annotations.Nullable;

/** Runs the JDK's system javac in process through the JSR-199 API. */
@Nullsafe(Nullsafe.Mode.LOCAL)
public final class JdkProvidedInMemoryJavac implements ResolvedJavac {

  private static JavaCompiler createCompiler() {
    JavaCompiler compiler = SynchronizedToolProvider.getSystemJavaCompiler();
    if (compiler == null) {
      throw new RuntimeException(
          "No system compiler found. Did you install the JRE instead of the JDK?");
    }
    return compiler;
  }

  @Override
  public String getDescription(ImmutableList<String> options, RelPath pathToSrcsList) {
    StringBuilder builder = new StringBuilder("javac ");
    Joiner.on(" ").appendTo(builder, options);
    builder.append(" ");
    builder.append("@").append(pathToSrcsList);

    return builder.toString();
  }

  @Override
  public String getShortName() {
    return "javac";
  }

  @Override
  public ResolvedJavac.Invocation newBuildInvocation(
      JavacExecutionContext context,
      BuildTargetValue invokingRule,
      CompilerOutputPathsValue compilerOutputPathsValue,
      ImmutableList<String> options,
      JavacPluginParams annotationProcessorParams,
      JavacPluginParams pluginParams,
      ImmutableSortedSet<RelPath> javaSourceFilePaths,
      RelPath pathToSrcsList,
      RelPath workingDirectory,
      boolean trackClassUsage,
      @Nullable JarParameters abiJarParameters,
      @Nullable JarParameters libraryJarParameters,
      AbiGenerationMode abiGenerationMode,
      AbiGenerationMode abiCompatibilityMode,
      @Nullable SourceOnlyAbiRuleInfoFactory ruleInfoFactory,
      ImmutableList<RelPath> localClassDirectories) {
    return new Jsr199JavacInvocation(
        JdkProvidedInMemoryJavac::createCompiler,
        context,
        invokingRule,
        compilerOutputPathsValue,
        options,
        annotationProcessorParams,
        pluginParams,
        javaSourceFilePaths,
        pathToSrcsList,
        trackClassUsage,
        abiJarParameters,
        libraryJarParameters,
        abiGenerationMode,
        abiCompatibilityMode,
        ruleInfoFactory,
        localClassDirectories);
  }
}

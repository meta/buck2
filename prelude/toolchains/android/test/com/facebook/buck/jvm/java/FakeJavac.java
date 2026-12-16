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
import com.google.common.collect.ImmutableList;
import com.google.common.collect.ImmutableSortedSet;
import org.jspecify.annotations.Nullable;

/** Fake implementation of {@link ResolvedJavac} for tests. */
public class FakeJavac implements ResolvedJavac {
  private final int exitCode;
  private final String stdErr;
  private final boolean foundNoSourceFiles;

  public FakeJavac(int exitCode, String stdErr) {
    this(exitCode, stdErr, false);
  }

  /**
   * @param foundNoSourceFiles whether a successful build ends with javac's "no source files"
   */
  public FakeJavac(int exitCode, String stdErr, boolean foundNoSourceFiles) {
    this.exitCode = exitCode;
    this.stdErr = stdErr;
    this.foundNoSourceFiles = foundNoSourceFiles;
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
    return new ResolvedJavac.Invocation() {
      @Override
      public int buildSourceOnlyAbiJar(boolean isMixedModule) {
        return build();
      }

      @Override
      public int buildSourceAbiJar() {
        return build();
      }

      @Override
      public int buildClasses() {
        return build();
      }

      private int build() {
        if (exitCode != 0) {
          context.getStdErr().print(stdErr);
        }
        return exitCode;
      }

      @Override
      public boolean foundNoSourceFiles() {
        return exitCode == 0 && foundNoSourceFiles;
      }

      @Override
      public void close() {
        // Nothing to do
      }
    };
  }

  @Override
  public String getDescription(ImmutableList<String> options, RelPath pathToSrcsList) {
    return String.format("fakeJavac %s %s", options, pathToSrcsList);
  }

  @Override
  public String getShortName() {
    throw new UnsupportedOperationException();
  }
}

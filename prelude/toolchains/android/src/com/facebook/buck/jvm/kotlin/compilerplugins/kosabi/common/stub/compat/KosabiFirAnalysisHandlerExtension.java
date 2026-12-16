/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kotlin.compilerplugins.kosabi.common.stub.compat;

import java.lang.reflect.Method;
import org.jetbrains.kotlin.com.intellij.openapi.Disposable;
import org.jetbrains.kotlin.com.intellij.openapi.project.Project;
import org.jetbrains.kotlin.config.CompilerConfiguration;
import org.jetbrains.kotlin.fir.extensions.FirAnalysisHandlerExtension;

/**
 * A {@link FirAnalysisHandlerExtension} for every supported compiler. Kotlin 2.5.20 calls {@code
 * doAnalysis(configuration)}; earlier compilers call {@code doAnalysis(project, configuration)}.
 * The class is Java so that both methods compile whether or not the base class declares them.
 */
public abstract class KosabiFirAnalysisHandlerExtension extends FirAnalysisHandlerExtension {

  /**
   * Runs the analysis. {@code project} is null from Kotlin 2.5.20 on, where the compiler no longer
   * passes one; an extension that needs a project gets it from {@link #createProject}.
   */
  protected abstract boolean doKosabiAnalysis(Project project, CompilerConfiguration configuration);

  public boolean doAnalysis(Project project, CompilerConfiguration configuration) {
    return doKosabiAnalysis(project, configuration);
  }

  public boolean doAnalysis(CompilerConfiguration configuration) {
    return doKosabiAnalysis(null, configuration);
  }

  /**
   * Creates a project for {@code configuration} that lives until {@code parentDisposable} is
   * disposed, with {@code JvmFrontendPipelinePhase.createProjectEnvironment(configuration,
   * parentDisposable)}, the Kotlin 2.5.20 signature. Read reflectively: earlier compilers, which
   * pass a project to {@code doAnalysis}, declare it with a third parameter.
   */
  protected static Project createProject(
      CompilerConfiguration configuration, Disposable parentDisposable) {
    try {
      Class<?> phase =
          Class.forName("org.jetbrains.kotlin.cli.pipeline.jvm.JvmFrontendPipelinePhase");
      Object instance = phase.getField("INSTANCE").get(null);
      Method create =
          phase.getMethod(
              "createProjectEnvironment", CompilerConfiguration.class, Disposable.class);
      Object environment = create.invoke(instance, configuration, parentDisposable);
      return (Project) environment.getClass().getMethod("getProject").invoke(environment);
    } catch (ReflectiveOperationException e) {
      throw new IllegalStateException("Cannot create a project for this Kotlin compiler", e);
    }
  }
}

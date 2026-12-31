/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.kotlin.kotlinc;

import com.facebook.buck.core.filesystems.AbsPath;
import com.facebook.buck.jvm.core.BuildTargetValue;
import com.facebook.buck.jvm.kotlin.cd.analytics.StepParam;
import com.google.common.collect.ImmutableList;
import java.util.List;

/** One attempted BTA invocation. Paths and arguments are worker-local, not artifact identities. */
public final class KotlinCompilerInvocation {
  private final BuildTargetValue target;
  private final StepParam step;
  private final ImmutableList<String> arguments;
  private final ImmutableList<AbsPath> kotlinHomeLibraries;

  public KotlinCompilerInvocation(
      BuildTargetValue target,
      StepParam step,
      List<String> arguments,
      ImmutableList<AbsPath> kotlinHomeLibraries) {
    this.target = target;
    this.step = step;
    this.arguments = ImmutableList.copyOf(arguments);
    this.kotlinHomeLibraries = kotlinHomeLibraries;
  }

  public BuildTargetValue getTarget() {
    return target;
  }

  public StepParam getStep() {
    return step;
  }

  public ImmutableList<String> getArguments() {
    return arguments;
  }

  public ImmutableList<AbsPath> getKotlinHomeLibraries() {
    return kotlinHomeLibraries;
  }
}

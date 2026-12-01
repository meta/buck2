/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle;

import org.gradle.api.file.DirectoryProperty;
import org.gradle.api.provider.Property;
import org.gradle.api.provider.SetProperty;

public abstract class KosabiExtension {
  /** Produce and consume Kosabi ABIs for this module (gradle property kosabi.enabled). */
  public abstract Property<Boolean> getEnabled();

  /**
   * Consume Kosabi ABIs on this module's compile classpath (gradle property kosabi.consume). When
   * false, the ABI tasks stay registered and publishing, but consumers compile against the real
   * classes. The ABI tasks then run only when the graph requests them (for example `check`, through
   * `kosabiCompareAbi`).
   */
  public abstract Property<Boolean> getConsume();

  /**
   * "kosabi" (source-only ABI, default) or "header" (upstream kotlinc -Xheader-mode, for
   * comparison).
   */
  public abstract Property<String> getMode();

  /** Directory with stubsgen_k2.jar, k2-jvm-abi-gen.jar and compareAbi.jar. */
  public abstract DirectoryProperty getPluginDir();

  /**
   * Sibling projects (paths like ":core") whose Kosabi ABI must be on this module's ABI classpath,
   * the Gradle counterpart of Buck's source_only_abi_deps.
   */
  public abstract SetProperty<String> getSourceOnlyAbiDeps();
}

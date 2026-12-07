/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.java.abi.source.api;

import com.facebook.infer.annotation.Nullsafe;
import java.nio.file.Path;
import java.util.Collections;
import java.util.List;
import javax.lang.model.element.Element;
import javax.lang.model.util.Elements;
import javax.tools.JavaFileManager;
import org.jspecify.annotations.Nullable;

/** Used to create the SourceOnlyAbiRuleInfo for a target given a JavaFileManager. */
@Nullsafe(Nullsafe.Mode.LOCAL)
public interface SourceOnlyAbiRuleInfoFactory {
  SourceOnlyAbiRuleInfo create(JavaFileManager fileManager);

  /**
   * Opt in only when the actual reduced dependency classpath is available. Enables both the
   * inherited member type check ({@code KOSABI_JASABI_MISSING_SUPERTYPES}) and the constant
   * provider check ({@code SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS}).
   */
  default boolean shouldValidateInheritedMemberTypes() {
    return false;
  }

  /**
   * The generated-source archives ({@code .src.zip}) whose classes no source-only ABI contains,
   * because only annotation processors that do not affect the ABI generated them. The inherited
   * member type check skips their classes.
   */
  default List<Path> getNonAbiGeneratedSourceArchives() {
    return Collections.emptyList();
  }

  /** Provides information related to source-only abi support. */
  interface SourceOnlyAbiRuleInfo {

    @Nullable String getOwningTarget(Elements elements, Element element);

    boolean elementIsAvailableForSourceOnlyAbi(Elements elements, Element element);

    String getRuleName();

    boolean ruleIsRequiredForSourceOnlyAbi();
  }
}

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

import static org.junit.jupiter.api.Assertions.assertNotNull;

import org.gradle.api.Project;
import org.gradle.testfixtures.ProjectBuilder;
import org.junit.jupiter.api.Test;

/**
 * Gradle instantiates attribute rules through its injecting instantiator, which rejects a
 * package-private rule ("has no constructor annotated with @Inject").
 */
class KosabiRulesTest {
  @Test
  void compatibilityRuleInstantiates() {
    Project p = ProjectBuilder.builder().build();
    assertNotNull(p.getObjects().newInstance(KosabiCompatibilityRule.class));
  }

  @Test
  void disambiguationRuleInstantiates() {
    Project p = ProjectBuilder.builder().build();
    assertNotNull(p.getObjects().newInstance(KosabiDisambiguationRule.class));
  }
}

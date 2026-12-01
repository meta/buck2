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

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;

import org.gradle.api.Project;
import org.gradle.api.provider.Provider;
import org.gradle.api.services.BuildServiceRegistration;
import org.gradle.testfixtures.ProjectBuilder;
import org.junit.jupiter.api.Test;

class KosabiAbiSlotsTest {
  @Test
  void unsetOrBlankMeansNoBound() {
    assertNull(KosabiAbiSlots.parse(null));
    assertNull(KosabiAbiSlots.parse(""));
    assertNull(KosabiAbiSlots.parse("  "));
  }

  @Test
  void parsesPositiveIntegers() {
    assertEquals(1, KosabiAbiSlots.parse("1"));
    assertEquals(32, KosabiAbiSlots.parse(" 32 "));
  }

  @Test
  void rejectsZeroNegativeAndNonIntegers() {
    for (String bad : new String[] {"0", "-8", "n/2", "8.5", "1e3"}) {
      assertThrows(IllegalArgumentException.class, () -> KosabiAbiSlots.parse(bad), bad);
    }
  }

  @Test
  void noServiceWhenUnset() {
    Project p = ProjectBuilder.builder().build();
    assertNull(KosabiAbiSlots.register(p.getGradle().getSharedServices(), null));
    assertNull(
        p.getGradle().getSharedServices().getRegistrations().findByName(KosabiAbiSlots.NAME));
  }

  @Test
  void serviceBoundsParallelUsages() {
    Project p = ProjectBuilder.builder().build();
    Provider<KosabiAbiSlots> s = KosabiAbiSlots.register(p.getGradle().getSharedServices(), 24);
    BuildServiceRegistration<?, ?> r =
        p.getGradle().getSharedServices().getRegistrations().getByName(KosabiAbiSlots.NAME);
    assertEquals(24, r.getMaxParallelUsages().get());
    // Every project of the build shares the one service.
    assertEquals(s.get(), KosabiAbiSlots.register(p.getGradle().getSharedServices(), 24).get());
  }
}

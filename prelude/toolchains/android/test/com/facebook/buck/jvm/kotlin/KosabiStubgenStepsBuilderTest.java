/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.kotlin;

import static org.junit.Assert.assertEquals;

import com.facebook.buck.core.filesystems.RelPath;
import com.google.common.collect.ImmutableSortedSet;
import org.junit.Test;

public class KosabiStubgenStepsBuilderTest {

  @Test
  public void leavesNoStubgenArchivesOut() {
    assertEquals(
        sourcesOf("src/A.kt", "src/B.java"),
        KosabiStubgenStepsBuilder.getStubgenSourceFilePaths(
            sourcesOf("src/A.kt", "src/B.java", "gen/mobileconfig.no_stubgen.src.zip")));
  }

  @Test
  public void keepsOtherSourceArchives() {
    ImmutableSortedSet<RelPath> sources = sourcesOf("src/A.kt", "gen/generated.src.zip");

    assertEquals(sources, KosabiStubgenStepsBuilder.getStubgenSourceFilePaths(sources));
  }

  @Test
  public void keepsEverythingWhenNoKotlinWouldBeLeft() {
    ImmutableSortedSet<RelPath> sources =
        sourcesOf("src/B.java", "gen/mobileconfig.no_stubgen.src.zip");

    assertEquals(sources, KosabiStubgenStepsBuilder.getStubgenSourceFilePaths(sources));
  }

  private static ImmutableSortedSet<RelPath> sourcesOf(String... paths) {
    ImmutableSortedSet.Builder<RelPath> sources =
        ImmutableSortedSet.orderedBy(RelPath.comparator());
    for (String path : paths) {
      sources.add(RelPath.get(path));
    }
    return sources.build();
  }
}

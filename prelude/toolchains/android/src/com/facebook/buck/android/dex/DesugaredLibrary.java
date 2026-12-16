/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.android.dex;

import com.facebook.infer.annotation.Nullsafe;
import com.google.common.base.Preconditions;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.Collection;
import java.util.Objects;
import java.util.Optional;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;

/**
 * The jars of core library desugaring, `desugar_jdk_libs` and its configuration, which let apps use
 * `java.*` APIs that are newer than their min SDK.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
public final class DesugaredLibrary {
  private static final String CONFIGURATION = "META-INF/desugar/d8/desugar.json";

  private DesugaredLibrary() {}

  /**
   * Returns the configuration that D8 and L8 rewrite `java.*` APIs with, from the one jar among
   * {@code jars} that has it, or empty when there are no jars.
   */
  public static Optional<String> readConfiguration(Collection<Path> jars) throws IOException {
    Optional<String> configuration = Optional.empty();
    for (Path jar : jars) {
      try (ZipFile zip = new ZipFile(jar.toFile())) {
        ZipEntry entry = zip.getEntry(CONFIGURATION);
        if (entry == null) {
          continue;
        }
        Preconditions.checkState(
            configuration.isEmpty(), "More than one of %s has %s", jars, CONFIGURATION);
        try (InputStream input = Objects.requireNonNull(zip.getInputStream(entry))) {
          configuration = Optional.of(new String(input.readAllBytes(), StandardCharsets.UTF_8));
        }
      }
    }
    Preconditions.checkState(
        jars.isEmpty() || configuration.isPresent(), "None of %s has %s", jars, CONFIGURATION);
    return configuration;
  }
}

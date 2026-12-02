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

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertThrows;

import com.google.common.collect.ImmutableList;
import java.io.IOException;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Optional;
import java.util.zip.ZipEntry;
import java.util.zip.ZipOutputStream;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TemporaryFolder;

public class DesugaredLibraryTest {
  private static final String CONFIGURATION = "META-INF/desugar/d8/desugar.json";

  @Rule public TemporaryFolder tmp = new TemporaryFolder();

  @Test
  public void noJarsHaveNoConfiguration() throws IOException {
    assertEquals(Optional.empty(), DesugaredLibrary.readConfiguration(ImmutableList.of()));
  }

  @Test
  public void readsTheConfigurationFromTheJarThatHasIt() throws IOException {
    Path library = jar("library.jar", "j$/time/LocalDate.class", "");
    Path configuration = jar("configuration.jar", CONFIGURATION, "{\"identifier\": \"x\"}");

    assertEquals(
        Optional.of("{\"identifier\": \"x\"}"),
        DesugaredLibrary.readConfiguration(ImmutableList.of(library, configuration)));
  }

  @Test
  public void failsWithoutAConfiguration() throws IOException {
    Path library = jar("library.jar", "j$/time/LocalDate.class", "");

    assertThrows(
        IllegalStateException.class,
        () -> DesugaredLibrary.readConfiguration(ImmutableList.of(library)));
  }

  @Test
  public void failsWithTwoConfigurations() throws IOException {
    Path first = jar("first.jar", CONFIGURATION, "{}");
    Path second = jar("second.jar", CONFIGURATION, "{}");

    assertThrows(
        IllegalStateException.class,
        () -> DesugaredLibrary.readConfiguration(ImmutableList.of(first, second)));
  }

  private Path jar(String name, String entry, String content) throws IOException {
    Path jar = tmp.getRoot().toPath().resolve(name);
    try (OutputStream file = Files.newOutputStream(jar);
        ZipOutputStream zip = new ZipOutputStream(file)) {
      zip.putNextEntry(new ZipEntry(entry));
      zip.write(content.getBytes(StandardCharsets.UTF_8));
      zip.closeEntry();
    }
    return jar;
  }
}

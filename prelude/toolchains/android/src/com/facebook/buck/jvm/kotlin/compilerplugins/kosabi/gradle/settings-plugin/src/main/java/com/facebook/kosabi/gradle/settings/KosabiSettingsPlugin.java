/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle.settings;

import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.stream.Stream;
import org.gradle.StartParameter;
import org.gradle.api.Plugin;
import org.gradle.api.initialization.ProjectDescriptor;
import org.gradle.api.initialization.Settings;

/**
 * Requests the compiles of the largest Kotlin modules first.
 *
 * <p>With Kosabi most compiles become ready together, once the few ABI jars they read exist, and
 * Gradle starts ready tasks in request order while every worker is busy. The largest compile is
 * then usually the end of the critical path, so it should not queue behind smaller ones. {@code
 * kosabi.firstCompiles} sets how many compiles go first (default 3; 0 turns it off).
 */
public abstract class KosabiSettingsPlugin implements Plugin<Settings> {
  private static final Set<String> COMPILING =
      Set.of("compileKotlin", "classes", "jar", "assemble", "build", "check", "test");

  @Override
  public void apply(Settings settings) {
    settings
        .getGradle()
        .settingsEvaluated(
            s -> {
              int first =
                  Integer.parseInt(
                      s.getProviders().gradleProperty("kosabi.firstCompiles").getOrElse("3"));
              StartParameter start = s.getStartParameter();
              List<String> requested = start.getTaskNames();
              boolean compiles =
                  requested.stream()
                      .anyMatch(t -> COMPILING.contains(t.substring(t.lastIndexOf(':') + 1)));
              if (first <= 0 || !compiles) return;
              Map<String, Long> sizes = new HashMap<>();
              collect(s.getRootProject(), sizes);
              List<String> tasks = new ArrayList<>();
              sizes.entrySet().stream()
                  .sorted(Map.Entry.<String, Long>comparingByValue(Comparator.reverseOrder()))
                  .limit(first)
                  .forEach(e -> tasks.add(e.getKey() + ":compileKotlin"));
              tasks.addAll(requested);
              start.setTaskNames(tasks);
            });
  }

  private static void collect(ProjectDescriptor project, Map<String, Long> sizes) {
    Path src = project.getProjectDir().toPath().resolve("src/main/kotlin");
    if (Files.isDirectory(src)) {
      try (Stream<Path> files = Files.walk(src)) {
        long bytes =
            files
                .filter(f -> f.toString().endsWith(".kt"))
                .mapToLong(
                    f -> {
                      try {
                        return Files.size(f);
                      } catch (IOException e) {
                        throw new UncheckedIOException(e);
                      }
                    })
                .sum();
        if (bytes > 0) sizes.put(project.getPath(), bytes);
      } catch (IOException e) {
        throw new UncheckedIOException(e);
      }
    }
    for (ProjectDescriptor child : project.getChildren()) collect(child, sizes);
  }
}

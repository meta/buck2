/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.android.apkmodule;

import com.facebook.infer.annotation.Nullsafe;
import com.google.common.collect.ImmutableSet;
import java.io.BufferedWriter;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Comparator;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.SortedMap;
import java.util.SortedSet;
import java.util.function.Function;

@Nullsafe(Nullsafe.Mode.LOCAL)
public class APKModuleMetadataUtil {

  public static final String CLASS_SECTION_HEADER = "CLASSES";
  public static final String TARGETS_SECTION_HEADER = "TARGETS";
  public static final String DEPS_SECTION_HEADER = "DEPS";
  public static final String LIBRARIES_SECTION_HEADER = "LIBRARIES";
  public static final String BLACKLIST_SECTION_HEADER = "BLACKLIST";
  public static final String MODULE_INDENTATION = "  ";
  public static final String ITEM_INDENTATION = "    ";

  public static <BuildTarget extends Comparable<BuildTarget>> void writeMetadata(
      Path outputPath,
      APKModuleGraph<BuildTarget> apkModuleGraph,
      Function<BuildTarget, String> getFullyQualifiedName,
      Optional<Map<APKModule, Set<String>>> moduleToClassesMap,
      Optional<Map<APKModule, Set<String>>> apkModuleToNativeLibraryMap)
      throws IOException {
    Comparator<APKModule> moduleOrder = Comparator.comparing(APKModule::getName);
    SortedMap<APKModule, ? extends SortedSet<APKModule>> moduleToDepsMap =
        apkModuleGraph.toOutgoingEdgesMap();

    try (BufferedWriter writer =
        new BufferedWriter(
            Files.newBufferedWriter(outputPath, StandardCharsets.UTF_8), 1024 * 1024)) {
      if (moduleToClassesMap.isPresent()) {
        writer.write(CLASS_SECTION_HEADER);
        writer.newLine();
        writeSortedModuleToStringsMap(moduleToClassesMap.get(), moduleOrder, writer);
      }

      writer.write(TARGETS_SECTION_HEADER);
      writer.newLine();
      List<APKModule> sortedModules = new ArrayList<>(apkModuleGraph.getAPKModules());
      sortedModules.sort(moduleOrder);
      for (APKModule module : sortedModules) {
        ImmutableSet<BuildTarget> targets = apkModuleGraph.getBuildTargets(module);
        if (targets.isEmpty()) {
          continue;
        }
        String[] targetNames = new String[targets.size()];
        int i = 0;
        for (BuildTarget target : targets) {
          targetNames[i++] = getFullyQualifiedName.apply(target);
        }
        Arrays.sort(targetNames);
        writer.write(MODULE_INDENTATION);
        writer.write(module.getName());
        writer.newLine();
        String prev = null;
        for (String name : targetNames) {
          if (!name.equals(prev)) {
            writer.write(ITEM_INDENTATION);
            writer.write(name);
            writer.newLine();
            prev = name;
          }
        }
      }

      if (apkModuleGraph.getDenyListModules().isPresent()) {
        writer.write(BLACKLIST_SECTION_HEADER);
        writer.newLine();
        for (BuildTarget target : apkModuleGraph.getDenyListModules().get()) {
          writer.write(MODULE_INDENTATION);
          writer.write(getFullyQualifiedName.apply(target));
          writer.newLine();
        }
      }

      writer.write(DEPS_SECTION_HEADER);
      writer.newLine();
      for (Map.Entry<APKModule, ? extends SortedSet<APKModule>> entry :
          moduleToDepsMap.entrySet()) {
        writer.write(MODULE_INDENTATION);
        writer.write(entry.getKey().getName());
        writer.newLine();
        for (APKModule dep : entry.getValue()) {
          writer.write(ITEM_INDENTATION);
          writer.write(dep.getName());
          writer.newLine();
        }
      }

      if (apkModuleToNativeLibraryMap.isPresent()) {
        writer.write(LIBRARIES_SECTION_HEADER);
        writer.newLine();
        writeSortedModuleToStringsMap(apkModuleToNativeLibraryMap.get(), moduleOrder, writer);
      }
    }
  }

  private static void writeSortedModuleToStringsMap(
      Map<APKModule, Set<String>> map, Comparator<APKModule> moduleOrder, BufferedWriter writer)
      throws IOException {
    List<APKModule> modules = new ArrayList<>(map.keySet());
    modules.sort(moduleOrder);
    for (APKModule module : modules) {
      Set<String> items = map.get(module);
      if (items == null || items.isEmpty()) {
        continue;
      }
      String[] sorted = items.toArray(new String[0]);
      Arrays.sort(sorted);
      writer.write(MODULE_INDENTATION);
      writer.write(module.getName());
      writer.newLine();
      for (String item : sorted) {
        writer.write(ITEM_INDENTATION);
        writer.write(item);
        writer.newLine();
      }
    }
  }
}

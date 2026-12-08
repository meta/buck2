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

import com.facebook.buck.core.filesystems.AbsPath;
import com.facebook.buck.util.json.ObjectMappers;
import com.facebook.infer.annotation.Nullsafe;
import com.fasterxml.jackson.core.JsonParser;
import com.fasterxml.jackson.core.JsonToken;
import com.fasterxml.jackson.core.type.TypeReference;
import com.google.common.base.Preconditions;
import com.google.common.collect.ImmutableList;
import com.google.common.collect.ImmutableMap;
import com.google.common.collect.ImmutableMultimap;
import com.google.common.collect.ImmutableSet;
import com.google.common.collect.ImmutableSetMultimap;
import java.io.BufferedWriter;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Comparator;
import java.util.Enumeration;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Optional;
import java.util.Set;
import java.util.SortedMap;
import java.util.SortedSet;
import java.util.concurrent.Callable;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.function.Function;
import java.util.stream.Stream;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;
import org.jetbrains.annotations.Nullable;
import org.kohsuke.args4j.CmdLineException;
import org.kohsuke.args4j.CmdLineParser;
import org.kohsuke.args4j.Option;

/** Main entry point for constructing an {@link APKModuleGraph} from an external graph. */
@Nullsafe(Nullsafe.Mode.LOCAL)
public class APKModuleGraphExecutableMain {

  private static final int MAX_IO_THREADS = 4;

  @Option(name = "--root-target", required = true)
  private String rootTarget;

  @Option(name = "--target-graph", required = true)
  private String targetGraphPath;

  @Option(name = "--seed-config-map", required = true)
  private String seedConfigMapPath;

  @Option(name = "--app-module-dependencies-map", required = true)
  private String appModuleDependenciesPath;

  @Option(name = "--output", required = true)
  private String outputPath;

  @Option(name = "--always-in-main-apk-seeds")
  @Nullable
  private String alwaysInMainApkSeedsPath = null;

  @Option(name = "--targets-to-jars")
  @Nullable
  private String targetsToJarsPath = null;

  /**
   * File listing JSON files that map targets to the classes of their library jars ({@code
   * consolidate_class_names --input-jars} batches). Their classes are added to those of the {@code
   * --targets-to-jars} jars; either option may also be given alone.
   */
  @Option(name = "--targets-to-class-names-json")
  @Nullable
  private String targetsToClassNamesJsonPath = null;

  @Option(name = "--targets-to-so-names")
  @Nullable
  private String targetsToSoNamesPath = null;

  @Option(name = "--targets-to-non-asset-prebuilt-native-library-dirs")
  @Nullable
  private String targetsToNonAssetPrebuiltNativeLibraryDirsPath = null;

  @Option(name = "--output-module-info-and-target-to-module-only")
  private boolean outputModuleInfoAndTargetToModuleOnly;

  public static void main(String[] args) throws IOException {
    APKModuleGraphExecutableMain main = new APKModuleGraphExecutableMain();
    CmdLineParser parser = new CmdLineParser(main);
    try {
      parser.parseArgument(args);
      main.run();
      System.exit(0);
    } catch (CmdLineException e) {
      System.err.println(e.toString());
      parser.printUsage(System.err);
      System.exit(1);
    }
  }

  private void run() throws IOException {
    ExternalTargetGraph targetGraph = parseTargetGraph(Paths.get(targetGraphPath));

    Map<String, ImmutableList<String>> rawSeedConfigMap =
        Objects.requireNonNull(
            ObjectMappers.READER.readValue(
                ObjectMappers.createParser(Paths.get(seedConfigMapPath)),
                new TypeReference<Map<String, ImmutableList<String>>>() {}),
            "Expected non-null seed config map from " + seedConfigMapPath);
    ImmutableMap<String, ImmutableList<ExternalTargetGraph.ExternalBuildTarget>> seedConfigMap =
        rawSeedConfigMap.entrySet().stream()
            .collect(
                ImmutableMap.toImmutableMap(
                    Map.Entry::getKey,
                    e ->
                        e.getValue().stream()
                            .map(
                                buildTargetName -> {
                                  ExternalTargetGraph.ExternalBuildTarget buildTarget =
                                      targetGraph.getBuildTarget(buildTargetName);
                                  Preconditions.checkState(
                                      buildTarget != null,
                                      "Expected to find a build target for: " + buildTargetName);
                                  return buildTarget;
                                })
                            .collect(ImmutableList.toImmutableList())));

    ImmutableMap<String, ImmutableList<String>> appModuleDependenciesMap =
        Objects.requireNonNull(
            ObjectMappers.READER.readValue(
                ObjectMappers.createParser(Paths.get(appModuleDependenciesPath)),
                new TypeReference<ImmutableMap<String, ImmutableList<String>>>() {}),
            "Expected non-null app module dependencies map from " + appModuleDependenciesPath);

    Optional<List<ExternalTargetGraph.ExternalBuildTarget>> alwaysInMainApkSeeds =
        alwaysInMainApkSeedsPath == null
            ? Optional.empty()
            : Optional.of(
                Files.readAllLines(Paths.get(alwaysInMainApkSeedsPath)).stream()
                    .map(targetGraph::getBuildTarget)
                    .filter(Objects::nonNull)
                    .collect(ImmutableList.toImmutableList()));

    ExternalTargetGraph.ExternalBuildTarget rootBuildTarget =
        targetGraph.getBuildTarget(rootTarget);
    Preconditions.checkState(
        rootBuildTarget != null, "Expected to find a build target for root: " + rootTarget);

    APKModuleGraph<ExternalTargetGraph.ExternalBuildTarget> apkModuleGraph =
        new APKModuleGraph<>(
            targetGraph,
            rootBuildTarget,
            Optional.of(seedConfigMap),
            Optional.of(appModuleDependenciesMap),
            alwaysInMainApkSeeds);

    if (outputModuleInfoAndTargetToModuleOnly) {
      writeModuleInfoAndTargetToModuleMapping(Paths.get(outputPath), apkModuleGraph);
      return;
    }

    Optional<Map<APKModule, Set<String>>> apkModuleToClassesMap = Optional.empty();
    if (targetsToJarsPath != null || targetsToClassNamesJsonPath != null) {
      Map<APKModule, Set<String>> classesByModule = new HashMap<>();
      if (targetsToJarsPath != null) {
        readClassesFromJars(
            Paths.get(targetsToJarsPath), apkModuleGraph, targetGraph, classesByModule);
      }
      if (targetsToClassNamesJsonPath != null) {
        readClassesFromJsonBatches(
            Paths.get(targetsToClassNamesJsonPath), apkModuleGraph, targetGraph, classesByModule);
      }
      apkModuleToClassesMap = Optional.of(classesByModule);
    }

    Map<APKModule, Set<String>> librariesByModule = new HashMap<>();
    if (targetsToSoNamesPath != null) {
      for (String line : Files.readAllLines(Paths.get(targetsToSoNamesPath))) {
        String[] parts = line.split(" ");
        // First part is the target string, second part is the so name.
        Preconditions.checkState(parts.length == 2);
        APKModule module = findModule(apkModuleGraph, targetGraph, parts[0]);
        librariesByModule.computeIfAbsent(module, k -> new HashSet<>()).add(parts[1]);
      }
    }

    if (targetsToNonAssetPrebuiltNativeLibraryDirsPath != null) {
      for (String line :
          Files.readAllLines(Paths.get(targetsToNonAssetPrebuiltNativeLibraryDirsPath))) {
        String[] parts = line.split(" ");
        // First part is the target string, second part is the prebuilt native library dir.
        Preconditions.checkState(parts.length == 2);
        APKModule module = findModule(apkModuleGraph, targetGraph, parts[0]);
        Path nonAssetPrebuiltNativeLibraryDir = Paths.get(parts[1]);
        try (Stream<Path> paths = Files.walk(nonAssetPrebuiltNativeLibraryDir)) {
          paths.forEach(
              libPath -> {
                if (!libPath.toFile().isFile()) {
                  return;
                }
                librariesByModule
                    .computeIfAbsent(module, k -> new HashSet<>())
                    .add(libPath.getFileName().toString());
              });
        }
      }
    }

    APKModuleMetadataUtil.writeMetadata(
        Paths.get(outputPath),
        apkModuleGraph,
        ExternalTargetGraph.ExternalBuildTarget::getName,
        apkModuleToClassesMap,
        librariesByModule.isEmpty() ? Optional.empty() : Optional.of(librariesByModule));
  }

  private static void readClassesFromJars(
      Path targetsToJarsPath,
      APKModuleGraph<ExternalTargetGraph.ExternalBuildTarget> apkModuleGraph,
      ExternalTargetGraph targetGraph,
      Map<APKModule, Set<String>> dest)
      throws IOException {
    List<String> lines = Files.readAllLines(targetsToJarsPath);
    if (lines.isEmpty()) {
      return;
    }

    List<JarWorkItem> jarItems = new ArrayList<>(lines.size());
    Map<APKModule, Set<Path>> seenJarsByModule = new HashMap<>();

    for (String line : lines) {
      int sep = line.indexOf(' ');
      Preconditions.checkState(
          sep > 0 && sep + 1 < line.length() && line.indexOf(' ', sep + 1) == -1,
          "Expected '<target> <jar>' line, got: %s",
          line);
      APKModule module = findModule(apkModuleGraph, targetGraph, line.substring(0, sep));
      Path jarPath = Paths.get(line.substring(sep + 1));
      if (!seenJarsByModule.computeIfAbsent(module, k -> new HashSet<>()).add(jarPath)) {
        continue;
      }
      jarItems.add(new JarWorkItem(module, jarPath));
    }

    if (jarItems.isEmpty()) {
      return;
    }

    int workers = computeWorkers(jarItems.size(), 32);
    if (workers == 1) {
      readJarRange(jarItems, 0, jarItems.size(), dest);
      return;
    }

    ExecutorService pool = Executors.newFixedThreadPool(workers);
    try {
      int chunkSize = (jarItems.size() + workers - 1) / workers;
      List<Future<Map<APKModule, Set<String>>>> futures = new ArrayList<>(workers);
      for (int start = 0; start < jarItems.size(); start += chunkSize) {
        final int from = start;
        final int to = Math.min(start + chunkSize, jarItems.size());
        futures.add(
            pool.submit(
                () -> {
                  Map<APKModule, Set<String>> local = new HashMap<>();
                  readJarRange(jarItems, from, to, local);
                  return local;
                }));
      }
      mergeFutures(futures, dest);
    } finally {
      pool.shutdownNow();
    }
  }

  private static void readJarRange(
      List<JarWorkItem> items, int from, int to, Map<APKModule, Set<String>> dest)
      throws IOException {
    AbsPath rootPath = null;
    for (int i = from; i < to; i++) {
      JarWorkItem item = items.get(i);
      java.io.File jarFile = item.jarPath.toFile();
      if (!jarFile.exists()) {
        // Match ClasspathTraversal, which skips non-existent classpath entries (e.g. #nullsafex).
        continue;
      }
      String pathStr = item.jarPath.toString();
      boolean isArchiveFile =
          jarFile.isFile() && (pathStr.endsWith(".jar") || pathStr.endsWith(".zip"));
      if (!isArchiveFile) {
        if (rootPath == null) {
          rootPath = AbsPath.of(Paths.get(".").normalize().toAbsolutePath());
        }
        ImmutableSetMultimap.Builder<APKModule, Path> singleEntryBuilder =
            ImmutableSetMultimap.builder();
        singleEntryBuilder.put(item.module, item.jarPath);
        ImmutableMultimap<APKModule, String> fallbackClasses =
            APKModuleGraph.getAPKModuleToClassesMap(
                singleEntryBuilder.build(), Function.identity(), rootPath, ImmutableSet.of());
        java.util.Collection<String> found = fallbackClasses.get(item.module);
        if (!found.isEmpty()) {
          dest.computeIfAbsent(item.module, k -> new HashSet<>()).addAll(found);
        }
        continue;
      }
      Set<String> classes = dest.computeIfAbsent(item.module, k -> new HashSet<>());
      try (ZipFile zip = new ZipFile(jarFile)) {
        Enumeration<? extends ZipEntry> entries = zip.entries();
        while (entries.hasMoreElements()) {
          ZipEntry entry = entries.nextElement();
          if (entry.isDirectory()) {
            continue;
          }
          String name = entry.getName();
          if (name.endsWith(".class")) {
            classes.add(name.substring(0, name.length() - 6));
          }
        }
      } catch (IOException | IllegalArgumentException e) {
        throw new IOException("Failed to read classes from " + item.jarPath, e);
      }
    }
  }

  private static void readClassesFromJsonBatches(
      Path targetsToClassNamesJsonPath,
      APKModuleGraph<ExternalTargetGraph.ExternalBuildTarget> apkModuleGraph,
      ExternalTargetGraph targetGraph,
      Map<APKModule, Set<String>> dest)
      throws IOException {
    List<String> jsonPaths = Files.readAllLines(targetsToClassNamesJsonPath);
    if (jsonPaths.isEmpty()) {
      return;
    }

    int workers = computeWorkers(jsonPaths.size(), 2);
    if (workers == 1) {
      readJsonBatchRange(jsonPaths, 0, jsonPaths.size(), apkModuleGraph, targetGraph, dest);
      return;
    }

    ExecutorService pool = Executors.newFixedThreadPool(workers);
    try {
      int chunkSize = (jsonPaths.size() + workers - 1) / workers;
      List<Future<Map<APKModule, Set<String>>>> futures = new ArrayList<>(workers);
      for (int start = 0; start < jsonPaths.size(); start += chunkSize) {
        final int from = start;
        final int to = Math.min(start + chunkSize, jsonPaths.size());
        futures.add(
            pool.submit(
                (Callable<Map<APKModule, Set<String>>>)
                    () -> {
                      Map<APKModule, Set<String>> local = new HashMap<>();
                      readJsonBatchRange(jsonPaths, from, to, apkModuleGraph, targetGraph, local);
                      return local;
                    }));
      }
      mergeFutures(futures, dest);
    } finally {
      pool.shutdownNow();
    }
  }

  private static void readJsonBatchRange(
      List<String> jsonPaths,
      int from,
      int to,
      APKModuleGraph<ExternalTargetGraph.ExternalBuildTarget> apkModuleGraph,
      ExternalTargetGraph targetGraph,
      Map<APKModule, Set<String>> dest)
      throws IOException {
    TypeReference<Map<String, List<String>>> typeRef =
        new TypeReference<Map<String, List<String>>>() {};
    for (int i = from; i < to; i++) {
      String jsonPath = jsonPaths.get(i);
      Map<String, List<String>> targetToClasses;
      try (JsonParser parser = ObjectMappers.createParser(Paths.get(jsonPath))) {
        targetToClasses =
            Objects.requireNonNull(
                ObjectMappers.READER.readValue(parser, typeRef),
                "Expected non-null class names from " + jsonPath);
      }
      for (Map.Entry<String, List<String>> entry : targetToClasses.entrySet()) {
        APKModule module = findModule(apkModuleGraph, targetGraph, entry.getKey());
        dest.computeIfAbsent(module, k -> new HashSet<>()).addAll(entry.getValue());
      }
    }
  }

  private static int computeWorkers(int itemCount, int minItemsPerWorker) {
    int cores = Runtime.getRuntime().availableProcessors();
    return Math.max(1, Math.min(MAX_IO_THREADS, Math.min(cores, itemCount / minItemsPerWorker)));
  }

  private static void mergeFutures(
      List<Future<Map<APKModule, Set<String>>>> futures, Map<APKModule, Set<String>> dest)
      throws IOException {
    for (Future<Map<APKModule, Set<String>>> future : futures) {
      Map<APKModule, Set<String>> local;
      try {
        local = future.get();
      } catch (InterruptedException e) {
        Thread.currentThread().interrupt();
        throw new IOException("Interrupted while reading APK module classes", e);
      } catch (ExecutionException e) {
        Throwable cause = e.getCause();
        if (cause instanceof IOException) {
          throw (IOException) cause;
        }
        if (cause instanceof RuntimeException) {
          throw (RuntimeException) cause;
        }
        if (cause instanceof Error) {
          throw (Error) cause;
        }
        throw new RuntimeException(cause);
      }
      for (Map.Entry<APKModule, Set<String>> entry : local.entrySet()) {
        Set<String> target = dest.get(entry.getKey());
        if (target == null) {
          dest.put(entry.getKey(), entry.getValue());
        } else {
          target.addAll(entry.getValue());
        }
      }
    }
  }

  private static final class JarWorkItem {
    final APKModule module;
    final Path jarPath;

    JarWorkItem(APKModule module, Path jarPath) {
      this.module = module;
      this.jarPath = jarPath;
    }
  }

  private static APKModule findModule(
      APKModuleGraph<ExternalTargetGraph.ExternalBuildTarget> apkModuleGraph,
      ExternalTargetGraph targetGraph,
      String targetName) {
    ExternalTargetGraph.ExternalBuildTarget target = targetGraph.getBuildTarget(targetName);
    return target != null
        ? apkModuleGraph.findModuleForTarget(target)
        : apkModuleGraph.getRootAPKModule();
  }

  private static ExternalTargetGraph parseTargetGraph(Path targetGraphPath) throws IOException {
    Map<String, ExternalTargetGraph.ExternalBuildTarget> buildTargetMap = new HashMap<>(131072);
    Map<ExternalTargetGraph.ExternalBuildTarget, ExternalTargetGraph.ExternalTargetNode> nodeMap =
        new HashMap<>(131072);

    try (JsonParser parser = ObjectMappers.createParser(targetGraphPath)) {
      JsonToken start = parser.nextToken();
      if (start == null) {
        throw new IllegalStateException("Expected non-null target graph from " + targetGraphPath);
      }
      Preconditions.checkState(
          start == JsonToken.START_OBJECT,
          "Expected JSON object in target graph %s, got %s",
          targetGraphPath,
          start);
      while (parser.nextToken() != JsonToken.END_OBJECT) {
        String key = Objects.requireNonNull(parser.currentName());
        ExternalTargetGraph.ExternalBuildTarget keyTarget =
            buildTargetMap.computeIfAbsent(key, ExternalTargetGraph.ExternalBuildTarget::new);
        JsonToken arrStart = parser.nextToken();
        Preconditions.checkState(
            arrStart == JsonToken.START_ARRAY,
            "Expected JSON array for deps of %s, got %s",
            key,
            arrStart);
        List<ExternalTargetGraph.ExternalBuildTarget> depsList = null;
        JsonToken depToken;
        while ((depToken = parser.nextToken()) != JsonToken.END_ARRAY) {
          Preconditions.checkState(
              depToken == JsonToken.VALUE_STRING,
              "Expected string dep for %s, got %s",
              key,
              depToken);
          String depName = Objects.requireNonNull(parser.getText());
          ExternalTargetGraph.ExternalBuildTarget depTarget =
              buildTargetMap.computeIfAbsent(depName, ExternalTargetGraph.ExternalBuildTarget::new);
          if (depsList == null) {
            depsList = new ArrayList<>(8);
          }
          depsList.add(depTarget);
        }
        Set<ExternalTargetGraph.ExternalBuildTarget> deps =
            depsList == null
                ? ImmutableSet.of()
                : depsList.size() == 1 ? ImmutableSet.of(depsList.get(0)) : new HashSet<>(depsList);
        nodeMap.put(keyTarget, new ExternalTargetGraph.ExternalTargetNode(keyTarget, deps));
      }
    }

    if (nodeMap.size() != buildTargetMap.size()) {
      for (ExternalTargetGraph.ExternalBuildTarget target : buildTargetMap.values()) {
        Preconditions.checkState(
            nodeMap.containsKey(target),
            "Target %s is referenced as a dep in %s but has no top-level entry",
            target.getName(),
            targetGraphPath);
      }
    }

    return new ExternalTargetGraph(nodeMap, buildTargetMap);
  }

  /**
   * API is: first line contains single integer N, the number of modules next N lines contain
   * 'module_name canary_class_name module_dep1 module_dep2 ... module_depN' all other lines contain
   * 'target module_containing_target'
   */
  private static void writeModuleInfoAndTargetToModuleMapping(
      Path outputPath, APKModuleGraph<ExternalTargetGraph.ExternalBuildTarget> apkModuleGraph)
      throws IOException {
    SortedMap<APKModule, ? extends SortedSet<APKModule>> moduleToDepsMap =
        apkModuleGraph.toOutgoingEdgesMap();
    try (BufferedWriter writer =
        new BufferedWriter(
            Files.newBufferedWriter(outputPath, StandardCharsets.UTF_8), 256 * 1024)) {
      writer.write(Integer.toString(moduleToDepsMap.size()));
      writer.newLine();
      for (Map.Entry<APKModule, ? extends SortedSet<APKModule>> entry :
          moduleToDepsMap.entrySet()) {
        APKModule module = entry.getKey();
        writer.write(module.getName());
        writer.write(' ');
        writer.write(module.getCanaryClassName());
        writer.write(' ');
        boolean first = true;
        for (APKModule dep : entry.getValue()) {
          if (!first) {
            writer.write(' ');
          }
          writer.write(dep.getName());
          first = false;
        }
        writer.newLine();
      }

      List<APKModule> sortedModules = new ArrayList<>(apkModuleGraph.getAPKModules());
      sortedModules.sort(Comparator.comparing(APKModule::getName));
      for (APKModule module : sortedModules) {
        ImmutableSet<ExternalTargetGraph.ExternalBuildTarget> targets =
            apkModuleGraph.getBuildTargets(module);
        if (targets.isEmpty()) {
          continue;
        }
        String[] targetNames = new String[targets.size()];
        int i = 0;
        for (ExternalTargetGraph.ExternalBuildTarget target : targets) {
          targetNames[i++] = target.getName();
        }
        Arrays.sort(targetNames);
        String moduleName = module.getName();
        String prev = null;
        for (String targetName : targetNames) {
          if (!targetName.equals(prev)) {
            writer.write(targetName);
            writer.write(' ');
            writer.write(moduleName);
            writer.newLine();
            prev = targetName;
          }
        }
      }
    }
  }
}

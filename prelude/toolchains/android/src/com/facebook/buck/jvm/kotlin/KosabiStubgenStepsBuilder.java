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

import static com.facebook.buck.jvm.java.JavaPaths.SRC_ZIP;
import static com.facebook.buck.jvm.kotlin.AnnotationProcessorUtils.getAnnotationProcessors;
import static com.facebook.buck.jvm.kotlin.DaemonKotlincToJarStepFactory.KOTLIN_PATH_MATCHER;
import static com.facebook.buck.jvm.kotlin.DaemonKotlincToJarStepFactory.SRC_ZIP_MATCHER;

import com.facebook.buck.core.filesystems.AbsPath;
import com.facebook.buck.core.filesystems.RelPath;
import com.facebook.buck.jvm.cd.command.kotlin.KotlinExtraParams;
import com.facebook.buck.jvm.cd.command.kotlin.LanguageVersion;
import com.facebook.buck.jvm.core.BuildTargetValue;
import com.facebook.buck.jvm.core.BuildTargetValueExtraParams;
import com.facebook.buck.jvm.java.CompilerParameters;
import com.facebook.buck.jvm.java.JarParameters;
import com.facebook.buck.jvm.java.JavacPluginParams;
import com.facebook.buck.jvm.java.RemoveClassesPatternsMatcher;
import com.facebook.buck.jvm.java.ResolvedJavacPluginProperties;
import com.facebook.buck.jvm.kotlin.cd.analytics.KotlinCDAnalytics;
import com.facebook.buck.jvm.kotlin.kotlinc.Kotlinc;
import com.facebook.buck.step.isolatedsteps.IsolatedStep;
import com.facebook.buck.step.isolatedsteps.common.MakeCleanDirectoryIsolatedStep;
import com.facebook.buck.step.isolatedsteps.common.ZipIsolatedStep;
import com.facebook.buck.step.isolatedsteps.java.JarDirectoryStep;
import com.facebook.buck.util.zip.ZipCompressionLevel;
import com.facebook.infer.annotation.Nullsafe;
import com.google.common.annotations.VisibleForTesting;
import com.google.common.collect.ImmutableList;
import com.google.common.collect.ImmutableMap;
import com.google.common.collect.ImmutableSet;
import com.google.common.collect.ImmutableSortedSet;
import java.nio.file.Path;
import java.util.Map;
import java.util.Optional;
import java.util.logging.Level;

@Nullsafe(Nullsafe.Mode.LOCAL)
public class KosabiStubgenStepsBuilder {
  private static final String VERBOSE = "-verbose";

  /**
   * Source archives with this suffix are not read by stubgen. Their sources must compile without
   * stubs, against the source-only ABI classpath and the rule's other sources; KSP and kotlinc
   * still read them. A source that does need a stub fails the source-only ABI compile.
   */
  static final String NO_STUBGEN_SRC_ZIP = ".no_stubgen" + SRC_ZIP;

  /**
   * {@code sourceFilePaths} without {@link #NO_STUBGEN_SRC_ZIP} archives, unless that leaves no
   * Kotlin source, which stubgen requires.
   */
  @VisibleForTesting
  static ImmutableSortedSet<RelPath> getStubgenSourceFilePaths(
      ImmutableSortedSet<RelPath> sourceFilePaths) {
    ImmutableSortedSet<RelPath> stubgenSourceFilePaths =
        sourceFilePaths.stream()
            .filter(path -> !path.toString().endsWith(NO_STUBGEN_SRC_ZIP))
            .collect(ImmutableSortedSet.toImmutableSortedSet(RelPath.comparator()));
    boolean hasKotlinSources =
        stubgenSourceFilePaths.stream()
            .anyMatch(path -> KOTLIN_PATH_MATCHER.matches(path) || SRC_ZIP_MATCHER.matches(path));
    return hasKotlinSources ? stubgenSourceFilePaths : sourceFilePaths;
  }

  public static void prepareKosabiStubgenIfNeeded(
      RelPath buckOut,
      AbsPath buildCellRootPath,
      BuildTargetValue invokingRule,
      CompilerParameters parameters,
      ImmutableList.Builder<IsolatedStep> steps,
      KotlinExtraParams extraParams,
      BuildTargetValueExtraParams buildTargetValueExtraParams,
      ImmutableSortedSet.Builder<RelPath> sourceWithStubsOutputBuilder,
      ImmutableSortedSet.Builder<RelPath> sourceWithKSPOutputBuilder,
      RelPath outputDirectory,
      ImmutableSortedSet<RelPath> sourceFilePaths,
      Path pathToSrcsList,
      ImmutableList<AbsPath> allClasspaths,
      RelPath reportsOutput,
      Kotlinc kotlinc,
      ImmutableMap<String, AbsPath> allKosabiPluginOptionPath,
      ImmutableList.Builder<AbsPath> compilationClasspathBuilder,
      ImmutableList.Builder<IsolatedStep> postKotlinCompilationFailureSteps,
      KotlinCDAnalytics kotlinCDAnalytics,
      LanguageVersion languageVersion) {
    ImmutableSortedSet<RelPath> stubsGenOutputPath;
    if (invokingRule.isSourceOnlyAbi()) {

      if (allKosabiPluginOptionPath.isEmpty()) {
        throw new RuntimeException(
            "Building Kotlin SourceOnlyAbi without Kosabi plugins setup, please check if Kosabi is"
                + " turn off (kotlin.enable_source_only_abi == false), or remove"
                + " abi_generation_mode=\"source_only\" from the target.");
      }

      RelPath stubgenOutputDir = buildTargetValueExtraParams.getGenPath("__%s_stubgen_stubs__");
      RelPath stubgenClassOutputDir =
          buildTargetValueExtraParams.getGenPath("__%s_stubgen_stubs_class__");

      RelPath stubsJar = buildTargetValueExtraParams.getGenPath("__%s_stubgen_stubs.jar");
      compilationClasspathBuilder.add(stubsJar.toAbsolutePath());

      RelPath stubsOutputZipDir =
          buildTargetValueExtraParams.getGenPath("__%s_stubgen_stubs_zip__");

      // As we don't know all the files that will be generated by stubgen, we need to have a zip
      // step to archive the stubs to get a deterministic path, so that we can use it as
      // input for further compilation step.
      RelPath stubsZip =
          buildTargetValueExtraParams.getGenPath("__%s_stubgen_stubs_zip__/stubs" + SRC_ZIP);

      ImmutableSortedSet.Builder<RelPath> stubgenSrcPathBuilder = null;
      stubgenSrcPathBuilder = ImmutableSortedSet.orderedBy(RelPath.comparator());
      stubgenSrcPathBuilder.add(stubsZip);
      stubsGenOutputPath = stubgenSrcPathBuilder.build();
      sourceWithStubsOutputBuilder.addAll(stubsGenOutputPath);
      sourceWithKSPOutputBuilder.addAll(stubsGenOutputPath);

      steps.addAll(MakeCleanDirectoryIsolatedStep.of(stubgenOutputDir));
      steps.addAll(MakeCleanDirectoryIsolatedStep.of(stubsOutputZipDir));

      // Java imports feed KSP resolution only; without KSP processors stubgen skips the javac
      // parse and collects Java declarations alone. Same predicate as KspStepsBuilder, for both
      // stubgen engines.
      JavacPluginParams annotationProcessorParams =
          extraParams.getResolvedJavacOptions().getJavaAnnotationProcessorParams();
      ImmutableList<ResolvedJavacPluginProperties> kspAnnotationProcessors =
          KspStepsBuilder.getKspAnnotationProcessors(
              getAnnotationProcessors(annotationProcessorParams));
      boolean skipJavaImports = kspAnnotationProcessors.isEmpty();
      ImmutableSortedSet<RelPath> stubgenSourceFilePaths =
          getStubgenSourceFilePaths(sourceFilePaths);

      AbsPath rokokoStubgenSo =
          allKosabiPluginOptionPath.get(KosabiConfig.PROPERTY_ROKOKO_STUBGEN_SO);
      if (rokokoStubgenSo != null) {
        // Prototype engine: kotlin.stubgen_engine=rokoko. Runs rokoko stubgen
        // in-worker through JNI instead of the kotlinc-based stubgen step;
        // downstream zip/jar steps are unchanged.
        steps.add(
            new RokokoStubgenStep(
                invokingRule,
                rokokoStubgenSo,
                stubgenSourceFilePaths,
                compilationClasspathBuilder.build(),
                stubgenOutputDir,
                stubgenClassOutputDir,
                reportsOutput,
                skipJavaImports));
      } else {
        steps.add(
            new KosabiStubgenStep(
                invokingRule,
                outputDirectory.getPath(),
                stubgenSourceFilePaths,
                pathToSrcsList,
                allClasspaths,
                extraParams.getKotlinHomeLibraries(),
                reportsOutput,
                kotlinc,
                ImmutableList.of(),
                ImmutableList.of(VERBOSE),
                parameters.getOutputPaths(),
                parameters.getShouldTrackClassUsage(),
                buckOut,
                allKosabiPluginOptionPath.entrySet().stream()
                    .filter(
                        entry ->
                            KosabiConfig.PROPERTY_KOSABI_STUBS_GEN_K2_PLUGIN.equals(entry.getKey()))
                    .collect(ImmutableMap.toImmutableMap(Map.Entry::getKey, Map.Entry::getValue)),
                "Terminating compilation. We're done with Stubgen.",
                compilationClasspathBuilder.build(),
                extraParams.getShouldVerifySourceOnlyAbiConstraints(),
                postKotlinCompilationFailureSteps.build(),
                extraParams.getDepTrackerPlugin(),
                stubgenOutputDir,
                stubgenClassOutputDir,
                kotlinCDAnalytics,
                languageVersion,
                skipJavaImports));
      }

      steps.add(
          new ZipIsolatedStep(
              buildCellRootPath,
              stubsZip.getPath(),
              ImmutableSet.of(),
              ImmutableSet.of(),
              false,
              ZipCompressionLevel.DEFAULT,
              stubgenOutputDir.getPath()));

      steps.add(
          new JarDirectoryStep(
              new JarParameters(
                  false,
                  true,
                  stubsJar,
                  RemoveClassesPatternsMatcher.EMPTY,
                  ImmutableSortedSet.orderedBy(RelPath.comparator())
                      .add(stubgenClassOutputDir)
                      .build(),
                  ImmutableSortedSet.of(),
                  Optional.empty(),
                  Optional.empty(),
                  Level.INFO)));
    }
  }
}

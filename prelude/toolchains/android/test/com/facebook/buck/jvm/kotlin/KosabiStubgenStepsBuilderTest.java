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
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.when;

import com.facebook.buck.cd.model.java.BuildTargetValue.Type;
import com.facebook.buck.core.filesystems.AbsPath;
import com.facebook.buck.core.filesystems.RelPath;
import com.facebook.buck.jvm.cd.command.kotlin.KotlinExtraParams;
import com.facebook.buck.jvm.core.BuildTargetValue;
import com.facebook.buck.jvm.core.BuildTargetValueExtraParams;
import com.facebook.buck.jvm.java.CompilerParameters;
import com.facebook.buck.jvm.java.JavacLanguageLevelOptions;
import com.facebook.buck.jvm.java.JavacPluginParams;
import com.facebook.buck.jvm.java.ResolvedJavacOptions;
import com.facebook.buck.jvm.java.ResolvedJavacPluginProperties;
import com.facebook.buck.step.isolatedsteps.IsolatedStep;
import com.facebook.buck.testutil.TemporaryPaths;
import com.google.common.collect.ImmutableList;
import com.google.common.collect.ImmutableMap;
import com.google.common.collect.ImmutableSortedSet;
import java.nio.file.Paths;
import org.junit.Rule;
import org.junit.Test;

public class KosabiStubgenStepsBuilderTest {
  @Rule public TemporaryPaths tmp = new TemporaryPaths();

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

  @Test
  public void rokokoStubgenSkipsJavaImportsWithoutProcessors() {
    assertTrue(rokokoStubgenStep(JavacPluginParams.EMPTY).getSkipJavaImports());
  }

  @Test
  public void rokokoStubgenSkipsJavaImportsWithJavacProcessorsOnly() {
    assertTrue(
        rokokoStubgenStep(processorParams("com.example.JavacProcessor")).getSkipJavaImports());
  }

  @Test
  public void rokokoStubgenReadsJavaImportsWithKspProcessors() {
    assertFalse(
        rokokoStubgenStep(
                processorParams(
                    "com.example.JavacProcessor",
                    AnnotationProcessorUtils.KSP_PROCESSOR_NAME_PREFIX + "com.example.Provider"))
            .getSkipJavaImports());
  }

  /** The stubgen step that the builder adds for a source-only ABI with the rokoko engine. */
  private RokokoStubgenStep rokokoStubgenStep(JavacPluginParams annotationProcessorParams) {
    BuildTargetValue invokingRule = new BuildTargetValue(Type.SOURCE_ONLY_ABI, "//foo:bar");
    RelPath buckOut = RelPath.get("buck-out");
    KotlinExtraParams extraParams = mock(KotlinExtraParams.class);
    when(extraParams.getResolvedJavacOptions())
        .thenReturn(
            new ResolvedJavacOptions(
                ImmutableList.of() /* bootclasspathList */,
                JavacLanguageLevelOptions.DEFAULT,
                false /* debug */,
                false /* verbose */,
                annotationProcessorParams,
                JavacPluginParams.EMPTY /* standardJavacPluginParams */,
                ImmutableList.of() /* extraArguments */,
                null /* systemImage */));
    AbsPath root = tmp.getRoot();
    ImmutableList.Builder<IsolatedStep> steps = ImmutableList.builder();

    KosabiStubgenStepsBuilder.prepareKosabiStubgenIfNeeded(
        buckOut,
        root,
        invokingRule,
        mock(CompilerParameters.class),
        steps,
        extraParams,
        BuildTargetValueExtraParams.of(invokingRule, buckOut),
        ImmutableSortedSet.orderedBy(RelPath.comparator()),
        ImmutableSortedSet.orderedBy(RelPath.comparator()),
        RelPath.get("out"),
        sourcesOf("src/A.kt", "src/B.java"),
        Paths.get("srcs.txt"),
        ImmutableList.of(),
        RelPath.get("reports"),
        null /* kotlinc: the rokoko engine does not run kotlinc */,
        ImmutableMap.of(
            KosabiConfig.PROPERTY_ROKOKO_STUBGEN_SO, root.resolve("librokoko_stubgen_jni.so")),
        ImmutableList.builder(),
        ImmutableList.builder(),
        null /* kotlinCDAnalytics */,
        null /* languageVersion */);

    ImmutableList<RokokoStubgenStep> rokokoSteps =
        steps.build().stream()
            .filter(RokokoStubgenStep.class::isInstance)
            .map(RokokoStubgenStep.class::cast)
            .collect(ImmutableList.toImmutableList());
    assertEquals(1, rokokoSteps.size());
    return rokokoSteps.get(0);
  }

  private static JavacPluginParams processorParams(String... processorNames) {
    ImmutableList.Builder<ResolvedJavacPluginProperties> processors = ImmutableList.builder();
    for (String processorName : processorNames) {
      processors.add(
          new ResolvedJavacPluginProperties(
              true /* canReuseClassLoader */,
              false /* doesNotAffectAbi */,
              true /* supportsAbiGenerationFromSource */,
              false /* runsOnJavaOnly */,
              ImmutableSortedSet.of(processorName),
              ImmutableList.of(RelPath.get("processors/" + processorName + ".jar")),
              ImmutableMap.of() /* pathParams */,
              ImmutableList.of() /* arguments */));
    }
    return new JavacPluginParams(processors.build(), ImmutableSortedSet.of());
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

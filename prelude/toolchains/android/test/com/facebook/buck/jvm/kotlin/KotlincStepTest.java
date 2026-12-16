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
import static org.junit.Assert.assertThrows;
import static org.junit.Assert.assertTrue;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.when;

import com.facebook.buck.core.build.execution.context.IsolatedExecutionContext;
import com.facebook.buck.core.filesystems.AbsPath;
import com.facebook.buck.core.filesystems.RelPath;
import com.facebook.buck.jvm.cd.command.kotlin.LanguageVersion;
import com.facebook.buck.jvm.core.BuildTargetValue;
import com.facebook.buck.jvm.java.CompilerOutputPaths;
import com.facebook.buck.jvm.kotlin.cd.analytics.KotlinCDAnalytics;
import com.facebook.buck.jvm.kotlin.kotlinc.Kotlinc;
import com.facebook.buck.jvm.kotlin.kotlinc.incremental.ClasspathChanges;
import com.facebook.buck.jvm.kotlin.kotlinc.incremental.KotlinSourceChanges;
import com.facebook.buck.jvm.kotlin.kotlinc.incremental.KotlincMode;
import com.facebook.buck.jvm.kotlin.kotlinc.incremental.RebuildReason;
import com.facebook.buck.testutil.TemporaryPaths;
import com.facebook.buck.util.Verbosity;
import com.google.common.collect.ImmutableList;
import com.google.common.collect.ImmutableMap;
import com.google.common.collect.ImmutableSortedSet;
import java.io.File;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Paths;
import java.util.Optional;
import java.util.function.Supplier;
import javax.annotation.Nullable;
import org.junit.Rule;
import org.junit.Test;

public class KotlincStepTest {
  private static final AbsPath TEST_ROOT = AbsPath.of(Paths.get(".").toAbsolutePath().normalize());

  @Rule public TemporaryPaths temporaryPaths = new TemporaryPaths();

  @Test
  public void structuredOptionsIncludeContextAndExplicitEmptyClasspath() {
    ImmutableList<String> options =
        KotlincStep.getKosabiApplicabilityPluginOptions(
            "fbcode//example:target", TEST_ROOT, ImmutableList.of(), Optional.of(path("fbcode")));

    assertEquals(
        ImmutableList.of(
            "-P",
            "plugin:com.facebook.kotlin.compilerplugins.kosabiapplicability:target-label=fbcode//example:target",
            "-P",
            "plugin:com.facebook.kotlin.compilerplugins.kosabiapplicability:source-root="
                + TEST_ROOT.getPath(),
            "-P",
            "plugin:com.facebook.kotlin.compilerplugins.kosabiapplicability:source-root-prefix=fbcode",
            "-P",
            "plugin:com.facebook.kotlin.compilerplugins.kosabiapplicability:source-only-abi-classpath="),
        options);
  }

  @Test
  public void structuredOptionsPassTheTargetsOwnGeneratedClassRoots() {
    ImmutableList<String> options =
        KotlincStep.getKosabiApplicabilityPluginOptions(
            "fbcode//example:target",
            TEST_ROOT,
            ImmutableList.of(path("ksp_classes"), path("abi/a.jar")),
            ImmutableList.of(),
            ImmutableList.of(path("ksp_classes"), path("kapt_classes")),
            Optional.of(path("fbcode")));

    assertEquals(
        ImmutableList.of(
            "-P",
            "plugin:com.facebook.kotlin.compilerplugins.kosabiapplicability:own-generated-class-roots="
                + path("ksp_classes").getPath()
                + File.pathSeparator
                + path("kapt_classes").getPath()),
        options.subList(options.size() - 2, options.size()));
  }

  @Test
  public void structuredOptionsPassClasspathOriginsEntryForEntry() {
    ImmutableList<String> options =
        KotlincStep.getKosabiApplicabilityPluginOptions(
            "fbcode//example:target",
            TEST_ROOT,
            ImmutableList.of(path("availability/0/a.jar"), path("sdk/android.jar")),
            ImmutableList.of(path("abi/a.jar"), path("sdk/android.jar")),
            Optional.of(path("fbcode")));

    assertEquals(
        ImmutableList.of(
            "-P",
            "plugin:com.facebook.kotlin.compilerplugins.kosabiapplicability:source-only-abi-classpath-origins="
                + path("abi/a.jar").getPath()
                + File.pathSeparator
                + path("sdk/android.jar").getPath()),
        options.subList(options.size() - 2, options.size()));
    assertThrows(
        IllegalStateException.class,
        () ->
            KotlincStep.getKosabiApplicabilityPluginOptions(
                "fbcode//example:target",
                TEST_ROOT,
                ImmutableList.of(path("availability/0/a.jar")),
                ImmutableList.of(path("abi/a.jar"), path("abi/b.jar")),
                Optional.of(path("fbcode"))));
  }

  @Test
  public void stepPassesClasspathOriginsAndOwnGeneratedClassRootsToThePlugin() {
    BuildTargetValue rule = mock(BuildTargetValue.class);
    when(rule.isLibraryJar()).thenReturn(true);
    when(rule.getFullyQualifiedName()).thenReturn("fbcode//example:target");
    IsolatedExecutionContext context = mock(IsolatedExecutionContext.class);
    when(context.getRuleCellRoot()).thenReturn(TEST_ROOT);
    when(context.getVerbosity()).thenReturn(Verbosity.STANDARD_INFORMATION);
    KotlincStep step =
        new KotlincStep(
            rule,
            Paths.get("lib"),
            ImmutableSortedSet.orderedBy(RelPath.comparator()).build(),
            Paths.get("sources.list"),
            ImmutableList.of(),
            ImmutableList.of(),
            RelPath.get("reports"),
            mock(Kotlinc.class),
            ImmutableList.of(),
            ImmutableList.of(),
            mock(CompilerOutputPaths.class),
            false,
            RelPath.get("buck-out"),
            ImmutableMap.of(
                KosabiConfig.PROPERTY_KOSABI_APPLICABILITY_PLUGIN,
                path("applicability.jar"),
                KosabiConfig.PROPERTY_KOSABI_APPLICABILITY_CELL_ROOT,
                path("fbcode")),
            null,
            ImmutableList.of(),
            ImmutableList.of(path("availability/0/a.jar"), path("sdk/android.jar")),
            ImmutableList.of(path("abi/a.jar"), path("sdk/android.jar")),
            ImmutableList.of(path("ksp_classes")),
            true,
            ImmutableList.of(),
            Optional.empty(),
            KotlincMode.NonIncremental.INSTANCE,
            mock(KotlinCDAnalytics.class),
            mock(LanguageVersion.class),
            true,
            false,
            "off",
            ImmutableList.of(),
            false);

    ImmutableList<String> options = step.getOptions(context, ImmutableList.of());

    assertTrue(
        options.toString(),
        options.contains(
            "plugin:com.facebook.kotlin.compilerplugins.kosabiapplicability:source-only-abi-classpath-origins="
                + path("abi/a.jar").getPath()
                + File.pathSeparator
                + path("sdk/android.jar").getPath()));
    assertTrue(
        options.toString(),
        options.contains(
            "plugin:com.facebook.kotlin.compilerplugins.kosabiapplicability:own-generated-class-roots="
                + path("ksp_classes").getPath()));
  }

  @Test
  public void structuredOptionsFailClosedWithoutRequiredBuckContext() {
    IllegalStateException missingPlugin =
        assertThrows(
            IllegalStateException.class,
            () -> KotlincStep.getRequiredKosabiApplicabilityPlugin(ImmutableMap.of()));
    assertTrue(missingPlugin.getMessage().contains("plugin path is missing"));

    IllegalStateException missingCellRoot =
        assertThrows(
            IllegalStateException.class,
            () ->
                KotlincStep.getKosabiApplicabilityPluginOptions(
                    "fbcode//example:target", TEST_ROOT, ImmutableList.of(), Optional.empty()));
    assertTrue(missingCellRoot.getMessage().contains("cell root path is missing"));
  }

  @Test
  public void onlyAnIncrementalApplicabilityRoundCanBeCheckedAgainInFull() throws IOException {
    AbsPath workingDir = temporaryPaths.newFolder("kotlinc_working_dir");
    KotlincMode.Incremental incremental = incrementalMode(workingDir, null);

    // No successful earlier round: the incremental compiler compiles in full anyway.
    assertFalse(KotlincStep.isIncrementalApplicabilityRound(true, incremental));

    Files.writeString(workingDir.resolve("shrunk-classpath-snapshot.bin").getPath(), "");
    assertTrue(KotlincStep.isIncrementalApplicabilityRound(true, incremental));
    assertFalse(KotlincStep.isIncrementalApplicabilityRound(false, incremental));
    assertFalse(
        KotlincStep.isIncrementalApplicabilityRound(
            true, incrementalMode(workingDir, RebuildReason.KOTLIN_COMPILER_PLUGIN_CHANGED)));
    assertFalse(
        KotlincStep.isIncrementalApplicabilityRound(true, KotlincMode.NonIncremental.INSTANCE));
  }

  @Test
  public void onlyAnApplicabilityVerdictIsCheckedAgainInFull() {
    String report = "error: KOSABI_APPLICABILITY_REPORT_V2={\"status\":\"BLOCKED\"}";

    assertTrue(KotlincStep.shouldCheckAgainInFull(true, 1, () -> report));
    // Any other compiler error suppresses the report, and fails the round as it is.
    assertFalse(
        KotlincStep.shouldCheckAgainInFull(true, 1, () -> "error: unresolved reference 'x'"));
    // Other rounds do not even read the output.
    Supplier<String> unread =
        () -> {
          throw new AssertionError("The output was read");
        };
    assertFalse(KotlincStep.shouldCheckAgainInFull(true, 0, unread));
    assertFalse(KotlincStep.shouldCheckAgainInFull(false, 1, unread));
  }

  private static final String BLOCKED_REPORT =
      "error: KOSABI_APPLICABILITY_REPORT_V2={\"status\":\"BLOCKED\"}";

  /** Records each compile's mode and answers with the next exit code. */
  private static final class FakeCompilation implements KotlincStep.Compilation {
    final java.util.List<KotlincMode> modes = new java.util.ArrayList<>();
    private final java.util.Iterator<Integer> exitCodes;

    FakeCompilation(Integer... exitCodes) {
      this.exitCodes = java.util.Arrays.asList(exitCodes).iterator();
    }

    @Override
    public int compile(KotlincMode mode) {
      modes.add(mode);
      return exitCodes.next();
    }
  }

  /** Records whether the state copy was put back or dropped, failing both with [failure]. */
  private static final class FakeStateCopier implements KotlincStep.StateCopier {
    int copies;
    int restores;
    int discards;
    @Nullable IOException failure;
    @Nullable IOException copyFailure;

    @Override
    public KotlincStep.StateCopy copy() throws IOException {
      copies++;
      if (copyFailure != null) {
        throw copyFailure;
      }
      return new KotlincStep.StateCopy() {
        @Override
        public void restore() throws IOException {
          restores++;
          if (failure != null) {
            throw failure;
          }
        }

        @Override
        public void discard() throws IOException {
          discards++;
          if (failure != null) {
            throw failure;
          }
        }
      };
    }
  }

  private int compileCheckingAgainInFull(
      KotlincMode mode,
      FakeCompilation compilation,
      boolean compiledIncrementally,
      FakeStateCopier copier)
      throws Exception {
    return KotlincStep.compileCheckingAgainInFull(
        true,
        mode,
        compilation,
        () -> compiledIncrementally,
        () -> BLOCKED_REPORT,
        () -> {},
        copier,
        "//test:target");
  }

  private int rounds;

  private KotlincMode.Incremental incrementalRound() throws IOException {
    AbsPath workingDir = temporaryPaths.newFolder("round" + rounds++, "kotlinc_working_dir");
    Files.writeString(workingDir.resolve("shrunk-classpath-snapshot.bin").getPath(), "");
    return incrementalMode(workingDir, null);
  }

  @Test
  public void aBlockedIncrementalRoundIsCompiledAgainInFullAndKeepsItsStateIfBlockedAgain()
      throws Exception {
    KotlincMode.Incremental mode = incrementalRound();
    FakeCompilation compilation = new FakeCompilation(1, 1);
    FakeStateCopier copier = new FakeStateCopier();

    assertEquals(1, compileCheckingAgainInFull(mode, compilation, true, copier));

    assertEquals(2, compilation.modes.size());
    assertEquals(
        RebuildReason.APPLICABILITY_CHECKED_IN_FULL,
        ((KotlincMode.Incremental) compilation.modes.get(1)).getRebuildReason());
    // The full compile failed too: the state of the last successful round is put back.
    assertEquals(1, copier.copies);
    assertEquals(1, copier.restores);
    assertEquals(0, copier.discards);
  }

  @Test
  public void aBlockedResultStandsWhenTheStateCannotBePutBack() throws Exception {
    FakeStateCopier copier = new FakeStateCopier();
    copier.failure = new IOException("disk full");

    assertEquals(
        1, compileCheckingAgainInFull(incrementalRound(), new FakeCompilation(1, 1), true, copier));
    assertEquals(1, copier.restores);
  }

  @Test
  public void aFailedRecheckWithoutAStateBackupDropsTheCompilerCaches() throws Exception {
    AbsPath workingDir = temporaryPaths.newFolder("round-nocopy", "kotlinc_working_dir");
    Files.writeString(workingDir.resolve("shrunk-classpath-snapshot.bin").getPath(), "");
    KotlincMode.Incremental mode = incrementalMode(workingDir, null);
    FakeCompilation compilation = new FakeCompilation(1, 1);
    FakeStateCopier copier = new FakeStateCopier();
    copier.copyFailure = new IOException("disk full");

    assertEquals(1, compileCheckingAgainInFull(mode, compilation, true, copier));

    assertEquals(1, copier.copies);
    assertEquals(0, copier.restores);
    assertEquals(0, copier.discards);
    assertFalse(Files.exists(workingDir.getPath()));
  }

  @Test
  public void aPassingResultStandsWhenTheCopyCannotBeDropped() throws Exception {
    FakeStateCopier copier = new FakeStateCopier();
    copier.failure = new IOException("disk full");

    assertEquals(
        0, compileCheckingAgainInFull(incrementalRound(), new FakeCompilation(1, 0), true, copier));
    assertEquals(1, copier.discards);
  }

  @Test
  public void aCompilerFailureIsNotHiddenByAStateThatCannotBePutBack() throws Exception {
    KotlincMode.Incremental mode = incrementalRound();
    FakeStateCopier copier = new FakeStateCopier();
    IOException restoreFailure = new IOException("disk full");
    copier.failure = restoreFailure;
    java.util.concurrent.atomic.AtomicInteger compiles =
        new java.util.concurrent.atomic.AtomicInteger();
    KotlincStep.Compilation compilation =
        compileMode -> {
          if (compiles.incrementAndGet() == 2) {
            throw new IllegalStateException("compiler crashed");
          }
          return 1;
        };

    IllegalStateException thrown =
        assertThrows(
            IllegalStateException.class,
            () ->
                KotlincStep.compileCheckingAgainInFull(
                    true,
                    mode,
                    compilation,
                    () -> true,
                    () -> BLOCKED_REPORT,
                    () -> {},
                    copier,
                    "//test:target"));

    assertEquals(restoreFailure, thrown.getSuppressed()[0]);
  }

  @Test
  public void aFullRoundThatPassesKeepsItsOwnState() throws Exception {
    FakeCompilation compilation = new FakeCompilation(1, 0);
    FakeStateCopier copier = new FakeStateCopier();

    assertEquals(0, compileCheckingAgainInFull(incrementalRound(), compilation, true, copier));

    assertEquals(2, compilation.modes.size());
    assertEquals(0, copier.restores);
    assertEquals(1, copier.discards);
  }

  @Test
  public void aRoundThatAlreadyCompiledInFullIsNotCompiledAgain() throws Exception {
    // An incremental mode in which the compiler compiled in full (changed arguments, for one).
    FakeCompilation compilation = new FakeCompilation(1);
    FakeStateCopier copier = new FakeStateCopier();

    assertEquals(1, compileCheckingAgainInFull(incrementalRound(), compilation, false, copier));

    assertEquals(1, compilation.modes.size());
    assertEquals(0, copier.copies);
  }

  @Test
  public void aPassingOrNonApplicabilityRoundIsCompiledOnce() throws Exception {
    FakeCompilation passing = new FakeCompilation(0);
    assertEquals(
        0, compileCheckingAgainInFull(incrementalRound(), passing, true, new FakeStateCopier()));
    assertEquals(1, passing.modes.size());

    FakeCompilation notVerifying = new FakeCompilation(1);
    assertEquals(
        1,
        KotlincStep.compileCheckingAgainInFull(
            false,
            incrementalRound(),
            notVerifying,
            () -> true,
            () -> BLOCKED_REPORT,
            () -> {},
            new FakeStateCopier(),
            "//test:target"));
    assertEquals(1, notVerifying.modes.size());
  }

  @Test
  public void sourceArchivesAndScriptsHoldKotlinSourcesOfTheRound() throws IOException {
    AbsPath root = temporaryPaths.newFolder("checkout");
    java.nio.file.Path archive = root.resolve("src/lib.src.zip").getPath();
    Files.createDirectories(archive.getParent());
    try (java.util.zip.ZipOutputStream zip =
        new java.util.zip.ZipOutputStream(Files.newOutputStream(archive))) {
      for (String entry : ImmutableList.of("com/x/", "com/x/Provider.kt", "com/x/Other.java")) {
        zip.putNextEntry(new java.util.zip.ZipEntry(entry));
        zip.closeEntry();
      }
    }

    ImmutableList<RelPath> sources =
        KotlincStep.applicabilitySources(
            root,
            ImmutableList.of(
                RelPath.get("src/A.kt"),
                RelPath.get("src/B.kts"),
                RelPath.get("src/C.java"),
                RelPath.get("src/lib.src.zip")),
            RelPath.get("buck-out/work"));

    assertEquals(
        ImmutableList.of(
            RelPath.get("src/A.kt"),
            RelPath.get("src/B.kts"),
            RelPath.get("buck-out/work/com/x/Provider.kt")),
        sources);
  }

  @Test
  public void sourceArchiveEntriesAreListedWhereTheyAreExtracted() throws IOException {
    AbsPath root = temporaryPaths.newFolder("checkout");
    java.nio.file.Path archive = root.resolve("src/lib.src.zip").getPath();
    Files.createDirectories(archive.getParent());
    ImmutableList<RelPath> sources = ImmutableList.of(RelPath.get("src/lib.src.zip"));
    RelPath workingDirectory = RelPath.get("buck-out/work");

    writeArchive(archive, "com/../../Up.kt");
    assertEquals(
        ImmutableList.of(RelPath.get("buck-out/Up.kt")),
        KotlincStep.applicabilitySources(root, sources, workingDirectory));

    for (String outside : ImmutableList.of("/com/x/Absolute.kt", "../../../Outside.kt")) {
      writeArchive(archive, outside);
      assertThrows(
          outside,
          IOException.class,
          () -> KotlincStep.applicabilitySources(root, sources, workingDirectory));
    }
  }

  private static void writeArchive(java.nio.file.Path archive, String... entries)
      throws IOException {
    try (java.util.zip.ZipOutputStream zip =
        new java.util.zip.ZipOutputStream(Files.newOutputStream(archive))) {
      for (String entry : entries) {
        zip.putNextEntry(new java.util.zip.ZipEntry(entry));
        zip.closeEntry();
      }
    }
  }

  @Test
  public void aSourceListThatCannotBeMadeLeavesNoListAndDoesNotFail() throws IOException {
    AbsPath root = temporaryPaths.newFolder("checkout");
    AbsPath stateDir = temporaryPaths.newFolder("incremental_state");
    java.nio.file.Path list = stateDir.resolve(ApplicabilityLedgerFiles.SOURCE_LIST_FILE).getPath();
    Files.writeString(list, "src/Earlier.kt\n");
    java.nio.file.Path archive = root.resolve("src/lib.src.zip").getPath();
    Files.createDirectories(archive.getParent());
    Files.write(archive, new byte[] {1, 2, 3});

    KotlincStep.writeApplicabilitySourceList(
        stateDir,
        root,
        ImmutableList.of(RelPath.get("src/A.kt"), RelPath.get("src/lib.src.zip")),
        RelPath.get("buck-out/work"));

    assertFalse(Files.exists(list));
  }

  @Test
  public void anEarlierSourceListThatCanBeNeitherReplacedNorRemovedFailsTheStep()
      throws IOException {
    AbsPath root = temporaryPaths.newFolder("checkout");
    AbsPath stateDir = temporaryPaths.newFolder("incremental_state");
    // A non-empty directory where the list goes can be neither replaced nor removed.
    java.nio.file.Path list = stateDir.resolve(ApplicabilityLedgerFiles.SOURCE_LIST_FILE).getPath();
    Files.createDirectories(list.resolve("blocker"));

    assertThrows(
        java.io.UncheckedIOException.class,
        () ->
            KotlincStep.writeApplicabilitySourceList(
                stateDir,
                root,
                ImmutableList.of(RelPath.get("src/A.kt")),
                RelPath.get("buck-out/work")));
    assertTrue(Files.isDirectory(list.resolve("blocker")));
  }

  @Test
  public void theSourceListOfTheRoundReplacesTheEarlierOne() throws IOException {
    AbsPath root = temporaryPaths.newFolder("checkout");
    AbsPath stateDir = temporaryPaths.newFolder("incremental_state");
    java.nio.file.Path list = stateDir.resolve(ApplicabilityLedgerFiles.SOURCE_LIST_FILE).getPath();
    Files.writeString(list, "src/Earlier.kt\n");

    KotlincStep.writeApplicabilitySourceList(
        stateDir, root, ImmutableList.of(RelPath.get("src/A.kt")), RelPath.get("buck-out/work"));

    assertEquals(ImmutableList.of("src/A.kt"), Files.readAllLines(list));
  }

  private static final String ABI_GEN_OPTION = "plugin:com.facebook.k2.jvm.abi.gen:";
  private static final String ABI_GEN_GRADLE_OPTION = "plugin:com.facebook.k2.jvm.abi.gen.gradle:";

  @Test
  public void gradleOnlyOptionsOfTheToolchainFailTheStep() {
    for (String option :
        ImmutableList.of(
            "inexactTypesFile=/tmp/inexact.txt",
            "inexactTypesSourceRoots=/tmp/roots.txt",
            "standInSources=/tmp/standins.txt",
            "standInIndex=/tmp/index.txt",
            "lazyStandIns=true",
            "standInClassesDir=/tmp/standin-classes",
            "standInJvmDefault=no-compatibility",
            "standInJvmDefaultPaths=/tmp/modes.txt",
            "stubInferredTypeCheck=true",
            "unreadableImplicitTypes=true",
            "unreadableDeclarations=/tmp/unreadable.txt",
            "stubbedValueClasses=/tmp/value-classes.txt",
            "draft=true",
            "unknownReturnValueStatus=resolved",
            "stubsgenDir=/tmp/stubs",
            "stubsClassDir=/tmp/stubs-classes",
            "stubsgenSkipJavaImports=true")) {
      assertGradleOnly(ImmutableList.of(option), ImmutableList.of());
    }
    assertGradleOnly(
        ImmutableList.of("composableInlineBodies=true", "inexactTypesSourceRoots=/tmp/roots.txt"),
        ImmutableList.of());
    assertGradleOnly(
        ImmutableList.of("composableInlineBodies=true," + ABI_GEN_GRADLE_OPTION + "draft=true"),
        ImmutableList.of());
  }

  @Test
  public void gradleOnlyPluginIdAndOptionsOfTheExtraArgumentsFailTheStep() {
    assertGradleOnly(
        ImmutableList.of(),
        ImmutableList.of("-P", ABI_GEN_GRADLE_OPTION + "inexactTypesFile=/tmp/inexact.txt"));
    assertGradleOnly(
        ImmutableList.of(),
        ImmutableList.of("-P", ABI_GEN_GRADLE_OPTION + "standInIndex=/tmp/index.txt"));
    assertGradleOnly(
        ImmutableList.of(),
        ImmutableList.of("-P", ABI_GEN_GRADLE_OPTION + "anyFutureGradleOption=true"));
    assertGradleOnly(
        ImmutableList.of(),
        ImmutableList.of("-P", ABI_GEN_OPTION + "inexactTypesFile=/tmp/inexact.txt"));
    assertGradleOnly(
        ImmutableList.of(),
        ImmutableList.of("-P " + ABI_GEN_OPTION + "inexactTypesSourceRoots=/tmp/roots.txt"));
    assertGradleOnly(
        ImmutableList.of(),
        ImmutableList.of("-P", ABI_GEN_OPTION + "standInSources=/tmp/standins.txt"));
    assertGradleOnly(ImmutableList.of(), ImmutableList.of("-P", ABI_GEN_OPTION + "draft=true"));
    assertGradleOnly(
        ImmutableList.of(), ImmutableList.of("-P", ABI_GEN_OPTION + "stubsgenDir=/tmp/stubs"));
    assertGradleOnly(
        ImmutableList.of(),
        ImmutableList.of(
            "-P",
            ABI_GEN_OPTION
                + "uncomputedApplierSeverity=error,"
                + ABI_GEN_GRADLE_OPTION
                + "standInIndex=/tmp/index.txt"));
    assertGradleOnly(
        ImmutableList.of(),
        ImmutableList.of(
            "-P",
            ABI_GEN_OPTION
                + "uncomputedApplierSeverity=error,"
                + ABI_GEN_OPTION
                + "inexactTypesFile=/tmp/inexact.txt"));
    assertGradleOnly(
        ImmutableList.of(),
        ImmutableList.of(),
        ImmutableList.of("-P", ABI_GEN_GRADLE_OPTION + "draft=true"));
  }

  @Test
  public void otherKosabiOptionsStillReachTheAbiGenPlugin() {
    ImmutableList<String> options =
        sourceOnlyAbiOptions(
            ImmutableList.of("composableInlineBodies=true"),
            ImmutableList.of(
                "-P",
                ABI_GEN_OPTION + "uncomputedApplierSeverity=error",
                "-P",
                "plugin:com.example.other:inexactTypesFile=/tmp/inexact.txt",
                "-P",
                "plugin:com.example.other:draft=true"),
            ImmutableList.of());

    assertTrue(options.contains(ABI_GEN_OPTION + "composableInlineBodies=true"));
    assertTrue(options.contains(ABI_GEN_OPTION + "uncomputedApplierSeverity=error"));
    assertTrue(options.contains("plugin:com.example.other:inexactTypesFile=/tmp/inexact.txt"));
    assertTrue(options.contains("plugin:com.example.other:draft=true"));
  }

  private static void assertGradleOnly(
      ImmutableList<String> kosabiJvmAbiGenOptions, ImmutableList<String> extraArguments) {
    assertGradleOnly(kosabiJvmAbiGenOptions, extraArguments, ImmutableList.of());
  }

  private static void assertGradleOnly(
      ImmutableList<String> kosabiJvmAbiGenOptions,
      ImmutableList<String> extraArguments,
      ImmutableList<String> verboseModeOnlyExtraArguments) {
    IllegalStateException error =
        assertThrows(
            IllegalStateException.class,
            () ->
                sourceOnlyAbiOptions(
                    kosabiJvmAbiGenOptions, extraArguments, verboseModeOnlyExtraArguments));
    assertTrue(error.getMessage(), error.getMessage().contains("Gradle-only Kosabi options"));
  }

  /** The kotlinc options of a source-only ABI step that runs k2-jvm-abi-gen. */
  private static ImmutableList<String> sourceOnlyAbiOptions(
      ImmutableList<String> kosabiJvmAbiGenOptions,
      ImmutableList<String> extraArguments,
      ImmutableList<String> verboseModeOnlyExtraArguments) {
    BuildTargetValue rule = mock(BuildTargetValue.class);
    when(rule.isSourceOnlyAbi()).thenReturn(true);
    IsolatedExecutionContext context = mock(IsolatedExecutionContext.class);
    when(context.getRuleCellRoot()).thenReturn(TEST_ROOT);
    when(context.getVerbosity()).thenReturn(Verbosity.STANDARD_INFORMATION);
    KotlincStep step =
        new KotlincStep(
            rule,
            Paths.get("abi"),
            ImmutableSortedSet.orderedBy(RelPath.comparator()).build(),
            Paths.get("sources.list"),
            ImmutableList.of(),
            ImmutableList.of(),
            RelPath.get("reports"),
            mock(Kotlinc.class),
            extraArguments,
            verboseModeOnlyExtraArguments,
            mock(CompilerOutputPaths.class),
            false,
            RelPath.get("buck-out"),
            ImmutableMap.of(
                KosabiConfig.PROPERTY_KOSABI_JVM_ABI_GEN_K2_PLUGIN, path("k2-jvm-abi-gen.jar")),
            null,
            ImmutableList.of(),
            ImmutableList.of(),
            ImmutableList.of(),
            ImmutableList.of(),
            false,
            ImmutableList.of(),
            Optional.empty(),
            KotlincMode.NonIncremental.INSTANCE,
            mock(KotlinCDAnalytics.class),
            mock(LanguageVersion.class),
            true,
            false,
            "off",
            kosabiJvmAbiGenOptions,
            false);
    return step.getOptions(context, ImmutableList.of());
  }

  private static KotlincMode.Incremental incrementalMode(
      AbsPath workingDir, @Nullable RebuildReason rebuildReason) {
    return new KotlincMode.Incremental(
        TEST_ROOT,
        TEST_ROOT,
        workingDir,
        KotlinSourceChanges.ToBeCalculated.INSTANCE,
        new ClasspathChanges.NoChanges(ImmutableList.of()),
        null,
        rebuildReason);
  }

  private static AbsPath path(String relativePath) {
    return TEST_ROOT.resolve(relativePath);
  }

  @Test
  public void effectiveJvmDefaultModeReadsLastFlagAndNormalizesLegacyNames() {
    assertEquals(
        "enable", KotlincStep.effectiveJvmDefaultMode(ImmutableList.of("-Xlambdas=class")));
    assertEquals(
        "no-compatibility",
        KotlincStep.effectiveJvmDefaultMode(ImmutableList.of("-jvm-default=no-compatibility")));
    assertEquals(
        "enable", KotlincStep.effectiveJvmDefaultMode(ImmutableList.of("-jvm-default=enable")));
    assertEquals(
        "disable", KotlincStep.effectiveJvmDefaultMode(ImmutableList.of("-jvm-default=disable")));
    assertEquals(
        "no-compatibility",
        KotlincStep.effectiveJvmDefaultMode(ImmutableList.of("-Xjvm-default=all")));
    assertEquals(
        "enable",
        KotlincStep.effectiveJvmDefaultMode(ImmutableList.of("-Xjvm-default=all-compatibility")));
    assertEquals(
        "enable",
        KotlincStep.effectiveJvmDefaultMode(
            ImmutableList.of("-jvm-default=no-compatibility", "-jvm-default=enable")));
    assertEquals(
        "enable",
        KotlincStep.effectiveJvmDefaultMode(ImmutableList.of("-Xjvm-default=compatibility")));
    assertEquals(
        "enable", KotlincStep.effectiveJvmDefaultMode(ImmutableList.of("-jvm-default=bogus")));
  }

  @Test
  public void effectiveJvmDefaultModeReadsTheTwoTokenForm() {
    assertEquals(
        "no-compatibility",
        KotlincStep.effectiveJvmDefaultMode(ImmutableList.of("-jvm-default", "no-compatibility")));
    assertEquals(
        "enable",
        KotlincStep.effectiveJvmDefaultMode(
            ImmutableList.of("-jvm-default", "no-compatibility", "-jvm-default=enable")));
    assertEquals(
        "no-compatibility",
        KotlincStep.effectiveJvmDefaultMode(
            ImmutableList.of(
                "-Xjvm-default=all-compatibility", "-jvm-default", "no-compatibility")));
    assertEquals(
        "enable", KotlincStep.effectiveJvmDefaultMode(ImmutableList.of("-jvm-default", "bogus")));
    assertEquals("enable", KotlincStep.effectiveJvmDefaultMode(ImmutableList.of("-jvm-default")));
    assertEquals(
        "no-compatibility",
        KotlincStep.effectiveJvmDefaultMode(ImmutableList.of("-Xjvm-default", "all")));
    assertEquals(
        "disable",
        KotlincStep.effectiveJvmDefaultMode(
            ImmutableList.of("-Xjvm-default=all", "-Xjvm-default", "disable")));
  }

  @Test
  public void effectiveJvmDefaultModeSkipsEmptyArgumentsAndResetsOnEmptyValues() {
    assertEquals(
        "no-compatibility",
        KotlincStep.effectiveJvmDefaultMode(
            ImmutableList.of("-jvm-default", "", "no-compatibility")));
    assertEquals(
        "no-compatibility",
        KotlincStep.effectiveJvmDefaultMode(
            ImmutableList.of("-Xjvm-default=all", "-jvm-default=")));
    assertEquals(
        "enable",
        KotlincStep.effectiveJvmDefaultMode(ImmutableList.of("-Xjvm-default=", "-jvm-default=")));
    assertEquals(
        "enable",
        KotlincStep.effectiveJvmDefaultMode(
            ImmutableList.of("-jvm-default=no-compatibility", "-jvm-default=")));
    assertEquals(
        "enable",
        KotlincStep.effectiveJvmDefaultMode(
            ImmutableList.of("-Xjvm-default=all", "-Xjvm-default=")));
  }

  @Test
  public void effectiveJvmDefaultModePrefersTheCurrentFlagOverTheLegacyOne() {
    assertEquals(
        "no-compatibility",
        KotlincStep.effectiveJvmDefaultMode(
            ImmutableList.of("-jvm-default=no-compatibility", "-Xjvm-default=all-compatibility")));
    assertEquals(
        "enable",
        KotlincStep.effectiveJvmDefaultMode(
            ImmutableList.of("-Xjvm-default=all", "-jvm-default", "enable")));
  }
}

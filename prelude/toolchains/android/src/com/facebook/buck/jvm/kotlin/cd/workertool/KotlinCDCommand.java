/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.kotlin.cd.workertool;

import com.facebook.buck.cd.model.kotlin.Metadata;
import com.facebook.buck.core.filesystems.AbsPath;
import com.facebook.buck.core.filesystems.RelPath;
import com.facebook.buck.core.util.log.Logger;
import com.facebook.buck.io.file.FileExtensionMatcher;
import com.facebook.buck.io.file.MostFiles;
import com.facebook.buck.io.file.PathMatcher;
import com.facebook.buck.jvm.cd.AbiDirWriter;
import com.facebook.buck.jvm.cd.BuildCommandStepsBuilder;
import com.facebook.buck.jvm.cd.DepFileUtils;
import com.facebook.buck.jvm.cd.JvmCDCommand;
import com.facebook.buck.jvm.cd.command.PostBuildParams;
import com.facebook.buck.jvm.cd.command.kotlin.BuildKotlinCommand;
import com.facebook.buck.jvm.cd.command.kotlin.KotlinExtraParams;
import com.facebook.buck.jvm.cd.serialization.kotlin.ActionMetadataSerializer;
import com.facebook.buck.jvm.java.ActionMetadata;
import com.facebook.buck.jvm.java.CompilerClassToSourceMap;
import com.facebook.buck.jvm.java.CompilerOutputPaths;
import com.facebook.buck.jvm.kotlin.ApplicabilityClasspathState;
import com.facebook.buck.jvm.kotlin.ApplicabilityLedgerFiles;
import com.facebook.buck.jvm.kotlin.ApplicabilityRoundMarker;
import com.facebook.buck.jvm.kotlin.KotlinStepsBuilder;
import com.facebook.buck.jvm.kotlin.cd.analytics.ActionHost;
import com.facebook.buck.jvm.kotlin.cd.analytics.KotlinCDAnalytics;
import com.facebook.buck.jvm.kotlin.cd.analytics.logger.KotlinCDLogger;
import com.facebook.buck.jvm.kotlin.cd.analytics.logger.KotlinCDLoggerAnalytics;
import com.facebook.buck.jvm.kotlin.cd.workertool.postexecutors.ClassAbiWriter;
import com.facebook.buck.jvm.kotlin.cd.workertool.postexecutors.ClassAbiWriterFactory;
import com.facebook.buck.jvm.kotlin.cd.workertool.postexecutors.PreviousOutputs;
import com.facebook.buck.jvm.kotlin.cd.workertool.postexecutors.PreviousStateWriter;
import com.facebook.buck.jvm.kotlin.cd.workertool.postexecutors.PreviousStateWriterFactory;
import com.facebook.buck.jvm.kotlin.cd.workertool.postexecutors.SkippedCompilationTracker;
import com.facebook.buck.jvm.kotlin.cd.workertool.postexecutors.SkippedCompilationTrackerFactory;
import com.facebook.buck.jvm.kotlin.kotlinc.KotlinCompilerInvocation;
import com.facebook.buck.jvm.kotlin.kotlinc.incremental.IncrementalCompilerInputs;
import com.facebook.buck.util.zip.ZipScrubber;
import com.facebook.infer.annotation.Nullsafe;
import com.google.common.base.Preconditions;
import com.google.common.collect.ImmutableMap;
import com.google.common.collect.ImmutableSortedSet;
import com.google.protobuf.Descriptors.Descriptor;
import com.google.protobuf.Descriptors.FieldDescriptor;
import com.google.protobuf.Message;
import com.google.protobuf.util.JsonFormat;
import java.io.Closeable;
import java.io.File;
import java.io.FileReader;
import java.io.IOException;
import java.io.Reader;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashSet;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Objects;
import java.util.Optional;
import java.util.Set;
import java.util.StringJoiner;
import java.util.function.Consumer;
import java.util.stream.Collectors;
import java.util.stream.Stream;
import org.jspecify.annotations.Nullable;
import org.kohsuke.args4j.CmdLineException;
import org.kohsuke.args4j.CmdLineParser;
import org.kohsuke.args4j.Option;

/**
 * KotlinCD main class.
 *
 * <p>This provides a simple executable that can run any of the kotlincd actions.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
public class KotlinCDCommand implements JvmCDCommand {

  private static final String ACTION_META_DATA_FILE = "action_metadata.json";
  private static final PathMatcher KT_PATH_MATCHER = FileExtensionMatcher.of("kt");
  private static final PathMatcher JAVA_PATH_MATCHER = FileExtensionMatcher.of("java");

  static {
    // kotlinc's embedded IntelliJ platform propagates thread contexts unless this is false, and
    // that path needs kotlinx.coroutines.internal.intellij.IntellijCoroutines, which the compiler's
    // runtime does not have. Every kotlincd entry point creates a command before it compiles, so
    // this runs before kotlinc reads the property.
    System.setProperty("ide.propagate.context", "false");
    // Kotlin 2.5's embedded IntelliJ LowMemoryWatcherManager schedules a 15-second periodic
    // GC-time tracker on AppScheduledExecutorService unless this period is <= 0. Disable it in
    // kotlincd where it has no IDE consumers and only adds background thread activity.
    System.setProperty("LowMemoryWatcherManager.REGULAR_TRACKER_UPDATE_PERIOD_MS", "0");
  }

  @Option(name = "--action-id", required = true)
  protected String actionId;

  @Option(name = "--command-file", required = true)
  protected Path commandFile;

  @Option(name = "--incremental-config-file")
  @Nullable
  protected Path incrementalConfigFile;

  @Option(name = "--logging-level")
  private int loggingLevel = 0;

  @Nullable private final String buildUuid;
  private final String executionPlatform;
  private final ActionHost actionHost;
  private final Path scratchDir;

  private final KotlinStepsBuilder stepsBuilder;
  private final BuildKotlinCommand buildKotlinCommand;
  private final PostBuildParams postBuildParams;
  private final Optional<Path> actionMetadataPath;
  private final Logger logger;
  private final SkippedCompilationTracker kotlinClassesTracker;
  private final SkippedCompilationTracker jvmAbiTracker;
  private final KotlinCDAnalytics kotlinCDAnalytics;

  @Nullable private static volatile Thread commandParsingPrewarm;

  /**
   * Starts loading the protobuf and {@link JsonFormat} classes that the constructor needs to parse
   * the command file, on a daemon thread. A one-shot entry point calls this first in {@code main},
   * so that the work overlaps with logger setup and argument parsing. The constructor waits for the
   * thread before it parses the command file.
   */
  public static void prewarmCommandParsing() {
    Thread thread = new Thread(KotlinCDCommand::initCommandParsing, "kotlincd-prewarm");
    thread.setDaemon(true);
    thread.start();
    commandParsingPrewarm = thread;
  }

  private static void initCommandParsing() {
    try {
      com.facebook.buck.cd.model.kotlin.BuildKotlinCommand.Builder builder =
          com.facebook.buck.cd.model.kotlin.BuildKotlinCommand.newBuilder();
      JsonFormat.parser().ignoringUnknownFields().merge("{}", builder);
      initFieldAccessors(builder, new HashSet<>());
    } catch (IOException | RuntimeException e) {
      // The constructor parses the command file without this warm-up.
    }
  }

  /** Initializes the reflective field accessors of each message type reachable from the builder. */
  private static void initFieldAccessors(Message.Builder builder, Set<Descriptor> seen) {
    Descriptor descriptor = Preconditions.checkNotNull(builder.getDescriptorForType());
    if (!seen.add(descriptor)) {
      return;
    }
    builder.getAllFields();
    for (FieldDescriptor field : Preconditions.checkNotNull(descriptor.getFields())) {
      if (field.getJavaType() == FieldDescriptor.JavaType.MESSAGE && !field.isMapField()) {
        initFieldAccessors(Preconditions.checkNotNull(builder.newBuilderForField(field)), seen);
      }
    }
  }

  private static void awaitCommandParsingPrewarm() {
    Thread thread = commandParsingPrewarm;
    if (thread == null) {
      return;
    }
    try {
      thread.join();
    } catch (InterruptedException e) {
      Thread.currentThread().interrupt();
    }
  }

  public KotlinCDCommand(String[] args, ImmutableMap<String, String> env)
      throws CmdLineException, IOException {
    this(args, env, null);
  }

  /** Observes BTA attempts for this command only, before each attempt's result is known. */
  public KotlinCDCommand(
      String[] args,
      ImmutableMap<String, String> env,
      @Nullable Consumer<KotlinCompilerInvocation> invocationSink)
      throws CmdLineException, IOException {
    logger = Logger.get(KotlinCDCommand.class.getName());
    CmdLineParser parser = new CmdLineParser(this);
    try {
      parser.parseArgument(args);
    } catch (CmdLineException e) {
      System.err.println(e.getMessage());
      parser.printUsage(System.err);
      throw e;
    }
    actionMetadataPath = initCurrentActionMetadataPath(env);
    awaitCommandParsingPrewarm();
    com.facebook.buck.cd.model.kotlin.BuildKotlinCommand.Builder builder =
        com.facebook.buck.cd.model.kotlin.BuildKotlinCommand.newBuilder();
    try (Reader reader = new FileReader(commandFile.toFile())) {
      JsonFormat.parser().ignoringUnknownFields().merge(reader, builder);
    }
    String scratchPath = env.get(WORKING_DIRECTORY_ENV_VAR);
    if (scratchPath == null || scratchPath.isEmpty()) {
      throw new IllegalStateException(
          "BUCK_SCRATCH_PATH environment variable must be set and non-empty");
    }
    RelPath buckScratchPath = RelPath.get(scratchPath);
    scratchDir = buckScratchPath.getPath();
    com.facebook.buck.cd.model.kotlin.BuildKotlinCommand proto = builder.build();
    this.buildKotlinCommand =
        BuildKotlinCommand.Companion.fromProto(
            proto.getBuildCommand(), Optional.of(buckScratchPath));
    this.postBuildParams = PostBuildParams.Companion.fromProto(proto.getPostBuildParams());
    CompilerClassToSourceMap.prepare(
        buildKotlinCommand
            .getBaseJarCommand()
            .getCompilerOutputPathsValue()
            .getLibraryCompilerOutputPath(),
        buildKotlinCommand.getBaseJarCommand().getBuildCellRootPath().getPath());
    this.buildUuid = env.get("BUCK_BUILD_ID");
    this.executionPlatform = env.get("INSIDE_RE_WORKER") != null ? "remote_execution" : "local";
    this.actionHost = ActionHost.fromEnv(env);
    this.kotlinCDAnalytics = initKotlinCDAnalytics();
    cleanupOldPostBuildOutputs();
    reclaimPreviousOutputs();

    // Capture pre-compilation timestamps for tracking which files skip compilation.
    this.kotlinClassesTracker =
        SkippedCompilationTrackerFactory.create(
            postBuildParams.getFilesWhichSkippedCompilation(),
            buildKotlinCommand.getKotlinExtraParams().getKotlinClassesDir().getPath());
    this.jvmAbiTracker =
        SkippedCompilationTrackerFactory.create(
            postBuildParams.getJvmAbiFilesWhichSkippedCompilation(),
            buildKotlinCommand
                .getKotlinExtraParams()
                .getJvmAbiGenWorkingDir()
                .map(absPath -> absPath.getPath())
                .orElse(null));

    this.stepsBuilder =
        new KotlinStepsBuilder(
            this.buildKotlinCommand, generateActionMetadata(), kotlinCDAnalytics, invocationSink);
  }

  private Optional<Path> initCurrentActionMetadataPath(ImmutableMap<String, String> env) {
    String actionMetadata = env.get("ACTION_METADATA");
    if (actionMetadata != null) {
      logger.info("ACTION_METADATA: %s", actionMetadata);
      return Optional.of(Paths.get(actionMetadata));
    } else {
      logger.info("ACTION_METADATA is not set");
      return Optional.empty();
    }
  }

  private @Nullable ActionMetadata generateActionMetadata() throws IOException {
    if (!actionMetadataPath.isPresent()) {
      return null;
    }

    com.facebook.buck.cd.model.kotlin.ActionMetadata.Builder builder =
        com.facebook.buck.cd.model.kotlin.ActionMetadata.newBuilder();
    builder.setCurrentMetadata(parseMetadata(actionMetadataPath.get().toFile()));

    Optional<Path> previousActionMetadataPath = getPreviousActionMetadataPath();
    if (previousActionMetadataPath.isPresent()) {
      builder.setPreviousMetadata(
          parseMetadata(previousActionMetadataPath.map(Path::toFile).get()));
    }

    Preconditions.checkNotNull(incrementalConfigFile);
    return ActionMetadataSerializer.deserialize(incrementalConfigFile, builder.build());
  }

  private Optional<Path> getPreviousActionMetadataPath() {
    Preconditions.checkState(postBuildParams.getIncrementalStateDir() != null);
    Path previousMetadataPath =
        postBuildParams.getIncrementalStateDir().resolve(ACTION_META_DATA_FILE);
    if (Files.exists(previousMetadataPath)) {
      logger.info("Previous ACTION_METADATA: %s", previousMetadataPath);
      return Optional.of(previousMetadataPath);
    } else {
      logger.info("Previous ACTION_METADATA does not exist");
      return Optional.empty();
    }
  }

  private static Metadata parseMetadata(File jsonFile) throws IOException {
    Metadata.Builder metadatabuilder = Metadata.newBuilder();

    try (Reader reader = new FileReader(jsonFile)) {
      JsonFormat.parser().ignoringUnknownFields().merge(reader, metadatabuilder);
    }

    return metadatabuilder.build();
  }

  private KotlinCDAnalytics initKotlinCDAnalytics() {
    ImmutableSortedSet<RelPath> sources = buildKotlinCommand.getBaseJarCommand().getJavaSrcs();
    long numKotlinFiles = countSourceFiles(sources, KT_PATH_MATCHER);
    long numJavaFiles = countSourceFiles(sources, JAVA_PATH_MATCHER);
    String[] parts = actionId.split("[\\[\\]]");
    String target = parts[0];
    String subtarget = parts.length > 1 ? parts[1] : "library";

    return new KotlinCDLoggerAnalytics(
        KotlinCDLogger.loadImplementation(),
        buildUuid,
        target,
        subtarget,
        executionPlatform,
        numJavaFiles,
        numKotlinFiles,
        buildKotlinCommand.getKotlinExtraParams().getShouldKotlincRunIncrementally(),
        actionHost);
  }

  private static long countSourceFiles(
      ImmutableSortedSet<RelPath> sources, PathMatcher pathMatcher) {
    return sources.stream().filter(pathMatcher::matches).count();
  }

  /**
   * Makes the outputs this round rewrites in place writable again when Buck2 left them read-only
   * (see {@link PreviousOutputs#needsReclaim}). Runs after {@link #cleanupOldPostBuildOutputs}, so
   * that nothing it deletes is copied first.
   */
  private void reclaimPreviousOutputs() throws IOException {
    if (!buildKotlinCommand.getKotlinExtraParams().getShouldActionRunIncrementally()
        || !buildKotlinCommand.getKotlinExtraParams().getShouldReclaimReadOnlyOutputs()) {
      return;
    }
    Path incrementalStateDir = Objects.requireNonNull(postBuildParams.getIncrementalStateDir());
    Path sentinel = incrementalStateDir.resolve(PreviousOutputs.RECLAIM_SENTINEL);
    if (!PreviousOutputs.needsReclaim(sentinel)) {
      return;
    }
    CompilerOutputPaths outputPaths =
        buildKotlinCommand
            .getBaseJarCommand()
            .getCompilerOutputPathsValue()
            .getLibraryCompilerOutputPath();
    Set<Path> outputs = new LinkedHashSet<>();
    outputs.add(incrementalStateDir);
    outputs.add(outputPaths.getOutputJarDirPath().getPath());
    outputs.add(outputPaths.getAnnotationPath().getPath());
    if (outputPaths.getCompilerClassToSourceMap() != null) {
      outputs.add(outputPaths.getCompilerClassToSourceMap().getPath());
    }
    Stream.of(
            postBuildParams.getDepFile(),
            postBuildParams.getUsedJarsPath(),
            postBuildParams.getFilesWhichSkippedCompilation(),
            postBuildParams.getJvmAbiFilesWhichSkippedCompilation())
        .filter(Objects::nonNull)
        .forEach(outputs::add);
    PreviousOutputs.reclaim(
        new ArrayList<>(outputs),
        sentinel,
        incrementalStateDir.resolve(PreviousOutputs.RECLAIM_DIRECTORY));
  }

  private void cleanupOldPostBuildOutputs() throws IOException {
    if (!buildKotlinCommand.getKotlinExtraParams().getShouldActionRunIncrementally()) {
      return;
    }

    List<Path> oldPostBuildOutputs = new ArrayList<>();
    oldPostBuildOutputs.add(postBuildParams.getLibraryJar());
    oldPostBuildOutputs.add(postBuildParams.getAbiJar());
    oldPostBuildOutputs.add(postBuildParams.getJvmAbiGen());
    oldPostBuildOutputs.add(postBuildParams.getAbiOutputDir());
    oldPostBuildOutputs.addAll(postBuildParams.getUsedClassesPaths());
    oldPostBuildOutputs.addAll(postBuildParams.getOptionalDirsPaths());

    removePaths(oldPostBuildOutputs);
  }

  private static void removePaths(List<Path> paths) throws IOException {
    AbsPath root = AbsPath.of(Paths.get(".").toAbsolutePath().normalize());

    for (Path path : paths) {
      if (path == null) {
        continue;
      }

      if (path.toFile().isDirectory()) {
        MostFiles.deleteRecursivelyIfExists(root.resolve(path));
      } else {
        Files.deleteIfExists(root.resolve(path).getPath());
      }
    }
  }

  protected void maybeWriteClassAbi() {
    if (!postBuildParams.getShouldCreateClassAbi()) {
      Preconditions.checkState(postBuildParams.getJvmAbiGen() == null);
      return;
    }

    ClassAbiWriter classAbiWriter =
        ClassAbiWriterFactory.create(
            buildKotlinCommand.getKotlinExtraParams().getShouldKotlincRunIncrementally(),
            buildKotlinCommand.getKotlinExtraParams().getKotlinClassesDir(),
            buildKotlinCommand.getKotlinExtraParams().getJvmAbiGenWorkingDir().orElse(null),
            postBuildParams.getJvmAbiGen(),
            postBuildParams.getLibraryJar(),
            postBuildParams.getAbiJar());
    classAbiWriter.execute();
  }

  protected void maybeWriteAbiDir() throws IOException {
    Path abiOutputDir = postBuildParams.getAbiOutputDir();
    if (abiOutputDir == null) {
      Preconditions.checkState(postBuildParams.getAbiJar() == null);
      return;
    }
    AbiDirWriter.writeAbiOutputDir(
        Objects.requireNonNull(postBuildParams.getAbiJar()), abiOutputDir);
  }

  public void maybeWriteDepFile() throws IOException {
    Preconditions.checkState(
        (postBuildParams.getDepFile() == null)
            == (postBuildParams.getUsedClassesPaths().isEmpty()));

    if (postBuildParams.getDepFile() != null) {
      // we won't run javac if not necessary and used classes for java may not exist
      List<Path> usedClassesMapPaths = filterExistingFiles(postBuildParams.getUsedClassesPaths());
      Preconditions.checkState(!usedClassesMapPaths.isEmpty());

      DepFileUtils.usedClassesToDepFile(
          usedClassesMapPaths,
          postBuildParams.getDepFile(),
          buildKotlinCommand.getBaseJarCommand().getJarToJarDirMap(),
          buildKotlinCommand.getKotlinExtraParams().getShouldActionRunIncrementally());
    }
  }

  private static List<Path> filterExistingFiles(List<Path> paths) {
    return paths.stream().filter(Files::exists).collect(Collectors.toList());
  }

  protected void maybeCreateOptionalDirs() throws IOException {
    if (postBuildParams.getOptionalDirsPaths().isEmpty()) {
      return;
    }
    for (Path path : postBuildParams.getOptionalDirsPaths()) {
      if (Files.exists(path)) {
        continue;
      }
      Files.createDirectory(path);
    }
  }

  protected void maybeCreateIncrementalStateDir() throws IOException {
    if (postBuildParams.getIncrementalStateDir() == null) {
      return;
    }
    if (!Files.exists(postBuildParams.getIncrementalStateDir())) {
      Files.createDirectory(postBuildParams.getIncrementalStateDir());
    }
  }

  protected void maybeWritePreviousStateForNextIncrementalRun() throws IOException {
    PreviousStateWriter previousStateWriter =
        PreviousStateWriterFactory.create(
            buildKotlinCommand.getKotlinExtraParams().getShouldActionRunIncrementally(),
            postBuildParams.getIncrementalStateDir(),
            actionMetadataPath.orElse(null));

    previousStateWriter.execute();
    KotlinExtraParams extraParams = buildKotlinCommand.getKotlinExtraParams();
    if (!extraParams.getShouldActionRunIncrementally()) {
      return;
    }
    Path incrementalStateDir = Objects.requireNonNull(postBuildParams.getIncrementalStateDir());
    if (extraParams.getShouldTrackIncrementalInputs()) {
      IncrementalCompilerInputs.promotePending(incrementalStateDir);
    }
    if (extraParams.getShouldVerifySourceOnlyAbiConstraints()) {
      ApplicabilityClasspathState.promotePending(incrementalStateDir);
      ApplicabilityLedgerFiles.promotePending(incrementalStateDir);
      ApplicabilityRoundMarker.clear(incrementalStateDir);
    }
  }

  protected void maybeWriteUsedJarsFile() throws IOException {
    if (postBuildParams.getUsedJarsPath() == null) {
      return;
    }

    List<Path> usedClassesMapPaths =
        postBuildParams.getUsedClassesPaths().stream()
            .filter(Files::exists)
            .collect(Collectors.toList());
    Preconditions.checkState(!usedClassesMapPaths.isEmpty());

    DepFileUtils.usedClassesToUsedJars(
        usedClassesMapPaths,
        postBuildParams.getUsedJarsPath(),
        buildKotlinCommand.getKotlinExtraParams().getShouldActionRunIncrementally());
  }

  @Override
  public BuildCommandStepsBuilder getBuildCommand() {
    return stepsBuilder;
  }

  @Override
  public String getActionId() {
    return actionId;
  }

  @Override
  public int getLoggingLevel() {
    return loggingLevel;
  }

  @Override
  public Closeable startAction() {
    return kotlinCDAnalytics.startAction();
  }

  @Override
  public void postExecute() throws IOException {
    CompilerClassToSourceMap.writeCombined(
        buildKotlinCommand
            .getBaseJarCommand()
            .getCompilerOutputPathsValue()
            .getLibraryCompilerOutputPath(),
        buildKotlinCommand.getBaseJarCommand().getBuildCellRootPath().getPath(),
        // The shared javaSrcs protocol field carries both .java and .kt inputs.
        buildKotlinCommand.getBaseJarCommand().getJavaSrcs().stream()
            .map(RelPath::getPath)
            .collect(Collectors.toList()));
    maybeCreateIncrementalStateDir();
    maybeRunPostProcessor();
    postBuildParams.maybeWriteClassNamesFile(
        buildKotlinCommand.getBaseJarCommand().getJarParameters());
    maybeWriteClassAbi();
    maybeWriteAbiDir();
    kotlinClassesTracker.writeSkippedFiles();
    jvmAbiTracker.writeSkippedFiles();
    maybeWriteDepFile();
    maybeCreateOptionalDirs();
    maybeWriteUsedJarsFile();
    maybeWritePreviousStateForNextIncrementalRun();
  }

  protected void maybeRunPostProcessor() throws IOException {
    String postProcessorCmd = postBuildParams.getPostProcessorCmd();
    if (postProcessorCmd == null) {
      return;
    }

    Path libraryJar = postBuildParams.getLibraryJar();
    Preconditions.checkNotNull(libraryJar, "libraryJar must be set when postProcessorCmd is set");

    Path tempDir = Files.createTempDirectory(scratchDir, "postprocessor");
    try {
      Path postprocessedJar = tempDir.resolve("postprocessed_output.jar");
      List<String> cmd = new ArrayList<>(Arrays.asList(postProcessorCmd.split("\\s+")));
      cmd.add(libraryJar.toString());
      cmd.add(postprocessedJar.toString());

      logger.info("Executing post-processor: %s", String.join(" ", cmd));
      ProcessBuilder pb = new ProcessBuilder(cmd);
      pb.inheritIO();
      Process process = pb.start();
      int exitCode;
      try {
        exitCode = process.waitFor();
      } catch (InterruptedException e) {
        Thread.currentThread().interrupt();
        throw new IOException("Post-processor interrupted", e);
      }
      if (exitCode != 0) {
        throw new IOException("Post-processor command failed with exit code " + exitCode);
      }

      Files.copy(postprocessedJar, libraryJar, java.nio.file.StandardCopyOption.REPLACE_EXISTING);
    } finally {
      MostFiles.deleteRecursivelyIfExists(AbsPath.of(tempDir.toAbsolutePath()));
    }

    // Scrub the jar to normalize timestamps for deterministic builds
    ZipScrubber.scrubZip(libraryJar);
  }

  @Override
  public String toString() {
    return new StringJoiner(", ", KotlinCDCommand.class.getSimpleName() + "[", "]")
        .add("actionId='" + actionId + "'")
        .add("commandFile=" + commandFile)
        .add("loggingLevel=" + loggingLevel)
        .toString();
  }
}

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

import static com.facebook.buck.jvm.java.CompilerOutputPaths.getKotlinTempDepFilePath;

import com.facebook.buck.core.filesystems.AbsPath;
import com.facebook.buck.core.filesystems.RelPath;
import com.facebook.buck.jvm.cd.command.kotlin.LanguageVersion;
import com.facebook.buck.jvm.java.JavaPaths;
import com.facebook.infer.annotation.Nullsafe;
import com.google.common.annotations.VisibleForTesting;
import com.google.common.base.Joiner;
import com.google.common.collect.ImmutableList;
import com.google.common.collect.ImmutableSet;
import com.google.common.collect.ImmutableSortedSet;
import java.io.BufferedReader;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.nio.charset.StandardCharsets;
import java.nio.file.FileVisitResult;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.SimpleFileVisitor;
import java.nio.file.StandardCopyOption;
import java.nio.file.attribute.BasicFileAttributes;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Comparator;
import java.util.Enumeration;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Optional;
import java.util.Set;
import java.util.SortedMap;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.concurrent.TimeUnit;
import java.util.jar.Attributes;
import java.util.jar.JarFile;
import java.util.jar.Manifest;
import java.util.stream.Stream;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;
import org.jspecify.annotations.Nullable;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;
import org.objectweb.asm.tree.AnnotationNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.FieldNode;
import org.objectweb.asm.tree.InnerClassNode;
import org.objectweb.asm.tree.MethodNode;
import org.objectweb.asm.tree.ParameterNode;
import org.objectweb.asm.tree.RecordComponentNode;
import org.objectweb.asm.tree.TypeAnnotationNode;

/**
 * Runs the CAS-pinned {@code rokoko-kosabi} binary in shadow mode after a successful
 * non-incremental RE source-only-abi {@link KotlincStep}, compares its {@code .class} (fast-path
 * byte compare with ASM semantic ABI comparison fallback) and {@code .kotlin_module} (exact byte
 * compare) outputs against {@code KotlincStep}'s output directory, verifies its class-usage
 * dep-file is a URI superset of {@code KotlincStep}'s, and returns a structured result for {@code
 * KotlinCDLoggingContext} extras. Never throws or fails the build.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
public class RokokoKosabiShadowRunner {
  static final String EXTRAS_KEY = "RokokoKosabiShadow";
  static final long DEFAULT_TIMEOUT_MS = 30_000L;

  static final String DEFAULT_KOTLINC_VERSION = "2.4.21";
  static final String KOTLINC_VERSION_OPTION_PREFIX =
      "plugin:com.facebook.k2.jvm.abi.gen:kotlincVersion=";
  static final String KOTLINC_VERSION_OPTION =
      KOTLINC_VERSION_OPTION_PREFIX + DEFAULT_KOTLINC_VERSION;
  static final String CERTIFY_LV24_OPTION =
      "plugin:com.facebook.k2.jvm.abi.gen:certifyLanguageVersion24=true";
  static final String COMPOSE_ABI_EMULATION_OPTION =
      "plugin:com.facebook.k2.jvm.abi.gen:enableComposeAbiEmulation=true";

  private static final String COMPILER_VERSION_ENTRY = "META-INF/compiler.version";
  private static final String COMPILER_EMBEDDABLE_PREFIX = "kotlin-compiler-embeddable";
  private static final String COMPILER_PREFIX = "kotlin-compiler";
  private static final String JAR_SUFFIX = ".jar";

  private static final String KOSABI_ABI_GEN_PLUGIN_PREFIX = "plugin:com.facebook.k2.jvm.abi.gen:";
  private static final String ENABLE_COMPOSE_ABI_EMULATION_NAME = "enableComposeAbiEmulation";
  private static final String COMPOSE_PLUGIN_PATH_FRAGMENT = "compose-compiler-plugin";
  static final int EXIT_REFUSAL = 3;
  private static final ImmutableSet<String> EXCLUDED_SHADOW_ABI_GEN_OPTIONS =
      ImmutableSet.of(
          "outputDir",
          "kotlincVersion",
          "certifyLanguageVersion24",
          KosabiConfig.PROPERTY_ROKOKO_KOSABI_BIN,
          KosabiConfig.PROPERTY_ROKOKO_STUBGEN_SO);
  private static final String STUBS_SRC_ZIP_NAME = "stubs.src.zip";
  private static final String STUBGEN_STUBS_JAR_SUFFIX = "_stubgen_stubs.jar";
  private static final String X_JAVA_SOURCE_ROOTS_PREFIX = "-Xjava-source-roots=";
  private static final String JAR_URI_PREFIX = "jar:file://";
  private static final String JAR_ENTRY_SEPARATOR = "!/";
  private static final String KOTLIN_METADATA_DESCRIPTOR = "Lkotlin/Metadata;";
  @VisibleForTesting static final int MAX_FIELD_LEN = 200;
  private static final int MAX_DIFF_SAMPLES = 3;

  static final RokokoKosabiShadowRunner DEFAULT =
      new RokokoKosabiShadowRunner(DEFAULT_TIMEOUT_MS, () -> System.getProperty("java.home"));

  public enum Status {
    EXACT,
    MISMATCH,
    REFUSED,
    ERROR,
    TIMEOUT
  }

  public static final class ShadowResult {
    private final Status status;
    private final long nkMs;
    private final String refusal;
    private final String diff;

    public ShadowResult(Status status, long nkMs, String refusal, String diff) {
      this.status = status;
      this.nkMs = Math.max(0L, nkMs);
      this.refusal = sanitize(refusal);
      this.diff = sanitize(diff);
    }

    public Status getStatus() {
      return status;
    }

    public long getNkMs() {
      return nkMs;
    }

    public String getRefusal() {
      return refusal;
    }

    public String getDiff() {
      return diff;
    }

    /**
     * Formats as {@code status=...;nk_ms=...;refusal=...;diff=...}, JSON-safe for logger extras.
     */
    public String formatExtras() {
      return "status=" + status.name() + ";nk_ms=" + nkMs + ";refusal=" + refusal + ";diff=" + diff;
    }
  }

  public static final class ShadowRequest {
    final AbsPath rokokoKosabiBin;
    final AbsPath ruleCellRoot;
    final Path kotlincOutputDirectory;
    final ImmutableSortedSet<RelPath> sourceFilePaths;
    final ImmutableList<AbsPath> compilationClasspath;
    final ImmutableList<String> extraArguments;
    final LanguageVersion languageVersion;
    final ImmutableList<String> kosabiJvmAbiGenOptions;
    final boolean enableComposeAbiEmulation;
    final boolean trackClassUsage;
    final Optional<AbsPath> depTrackerPath;
    final RelPath reportDirPath;
    final String kotlincVersion;

    public ShadowRequest(
        AbsPath rokokoKosabiBin,
        AbsPath ruleCellRoot,
        Path kotlincOutputDirectory,
        ImmutableSortedSet<RelPath> sourceFilePaths,
        ImmutableList<AbsPath> compilationClasspath,
        ImmutableList<String> extraArguments,
        LanguageVersion languageVersion,
        ImmutableList<String> kosabiJvmAbiGenOptions,
        boolean enableComposeAbiEmulation,
        boolean trackClassUsage,
        Optional<AbsPath> depTrackerPath,
        RelPath reportDirPath) {
      this(
          rokokoKosabiBin,
          ruleCellRoot,
          kotlincOutputDirectory,
          sourceFilePaths,
          compilationClasspath,
          extraArguments,
          languageVersion,
          kosabiJvmAbiGenOptions,
          enableComposeAbiEmulation,
          trackClassUsage,
          depTrackerPath,
          reportDirPath,
          DEFAULT_KOTLINC_VERSION);
    }

    public ShadowRequest(
        AbsPath rokokoKosabiBin,
        AbsPath ruleCellRoot,
        Path kotlincOutputDirectory,
        ImmutableSortedSet<RelPath> sourceFilePaths,
        ImmutableList<AbsPath> compilationClasspath,
        ImmutableList<String> extraArguments,
        LanguageVersion languageVersion,
        ImmutableList<String> kosabiJvmAbiGenOptions,
        boolean enableComposeAbiEmulation,
        boolean trackClassUsage,
        Optional<AbsPath> depTrackerPath,
        RelPath reportDirPath,
        String kotlincVersion) {
      this.rokokoKosabiBin = rokokoKosabiBin;
      this.ruleCellRoot = ruleCellRoot;
      this.kotlincOutputDirectory = kotlincOutputDirectory;
      this.sourceFilePaths = sourceFilePaths;
      this.compilationClasspath = compilationClasspath;
      this.extraArguments = extraArguments;
      this.languageVersion = languageVersion;
      this.kosabiJvmAbiGenOptions = kosabiJvmAbiGenOptions;
      this.enableComposeAbiEmulation = enableComposeAbiEmulation;
      this.trackClassUsage = trackClassUsage;
      this.depTrackerPath = depTrackerPath;
      this.reportDirPath = reportDirPath;
      this.kotlincVersion = kotlincVersion.isEmpty() ? DEFAULT_KOTLINC_VERSION : kotlincVersion;
    }
  }

  /**
   * Resolves the active kotlinc release version (for example {@code "2.4.21"} or {@code "2.5.0"})
   * from {@code kotlinHomeLibraries} by reading {@code META-INF/compiler.version} (or {@code
   * Implementation-Version} in {@code META-INF/MANIFEST.MF}) from the compiler JAR, falling back to
   * parsing the compiler JAR filename and finally {@link #DEFAULT_KOTLINC_VERSION}.
   */
  @VisibleForTesting
  static String resolveKotlincVersion(ImmutableList<AbsPath> kotlinHomeLibraries) {
    @Nullable Path compilerJar = findKotlinCompilerJar(kotlinHomeLibraries);
    if (compilerJar == null) {
      return DEFAULT_KOTLINC_VERSION;
    }
    if (Files.isRegularFile(compilerJar)) {
      @Nullable String fromJar = readCompilerVersionFromJar(compilerJar);
      if (fromJar != null) {
        return fromJar;
      }
    }
    @Nullable Path fileNamePath = compilerJar.getFileName();
    if (fileNamePath != null) {
      @Nullable String fromFileName = parseVersionFromCompilerJarName(fileNamePath.toString());
      if (fromFileName != null) {
        return fromFileName;
      }
    }
    return DEFAULT_KOTLINC_VERSION;
  }

  private static @Nullable Path findKotlinCompilerJar(ImmutableList<AbsPath> kotlinHomeLibraries) {
    @Nullable Path fallbackCompilerJar = null;
    for (AbsPath lib : kotlinHomeLibraries) {
      Path path = lib.getPath();
      @Nullable Path fileNamePath = path.getFileName();
      if (fileNamePath == null) {
        continue;
      }
      String fileName = fileNamePath.toString();
      if (!fileName.endsWith(JAR_SUFFIX)) {
        continue;
      }
      if (matchesCompilerJarPrefix(fileName, COMPILER_EMBEDDABLE_PREFIX)) {
        return path;
      }
      if (fallbackCompilerJar == null && matchesCompilerJarPrefix(fileName, COMPILER_PREFIX)) {
        fallbackCompilerJar = path;
      }
    }
    return fallbackCompilerJar;
  }

  private static boolean matchesCompilerJarPrefix(String fileName, String prefix) {
    if (fileName.equals(prefix + JAR_SUFFIX)) {
      return true;
    }
    String versionedPrefix = prefix + "-";
    return fileName.startsWith(versionedPrefix)
        && fileName.length() > versionedPrefix.length() + JAR_SUFFIX.length()
        && Character.isDigit(fileName.charAt(versionedPrefix.length()));
  }

  private static @Nullable String readCompilerVersionFromJar(Path jarPath) {
    try (JarFile jarFile = new JarFile(jarPath.toFile())) {
      @Nullable ZipEntry entry = jarFile.getEntry(COMPILER_VERSION_ENTRY);
      if (entry != null) {
        try (InputStream in = jarFile.getInputStream(entry);
            BufferedReader reader =
                new BufferedReader(new InputStreamReader(in, StandardCharsets.UTF_8))) {
          @Nullable String line = reader.readLine();
          if (line != null) {
            String trimmed = line.trim();
            if (!trimmed.isEmpty()) {
              return trimmed;
            }
          }
        }
      }
      @Nullable Manifest manifest = jarFile.getManifest();
      Attributes.@Nullable Name implementationVersion = Attributes.Name.IMPLEMENTATION_VERSION;
      if (manifest != null && implementationVersion != null) {
        @Nullable String implVersion = manifest.getMainAttributes().getValue(implementationVersion);
        if (implVersion != null) {
          String trimmed = implVersion.trim();
          if (!trimmed.isEmpty()) {
            return trimmed;
          }
        }
      }
    } catch (IOException ignored) {
      // Fall through to filename parsing / default version.
    }
    return null;
  }

  private static @Nullable String parseVersionFromCompilerJarName(String fileName) {
    for (String prefix : new String[] {COMPILER_EMBEDDABLE_PREFIX, COMPILER_PREFIX}) {
      String versionedPrefix = prefix + "-";
      if (fileName.startsWith(versionedPrefix) && fileName.endsWith(JAR_SUFFIX)) {
        String candidate =
            fileName.substring(versionedPrefix.length(), fileName.length() - JAR_SUFFIX.length());
        if (!candidate.isEmpty() && Character.isDigit(candidate.charAt(0))) {
          return candidate;
        }
      }
    }
    return null;
  }

  @FunctionalInterface
  interface JdkHomeSupplier {
    @Nullable String get();
  }

  private final long timeoutMs;
  private final JdkHomeSupplier jdkHomeSupplier;
  private final RokokoKosabiWorkerPool workerPool;

  @VisibleForTesting
  RokokoKosabiShadowRunner(long timeoutMs, JdkHomeSupplier jdkHomeSupplier) {
    this(timeoutMs, jdkHomeSupplier, RokokoKosabiWorkerPool.DEFAULT);
  }

  @VisibleForTesting
  RokokoKosabiShadowRunner(
      long timeoutMs, JdkHomeSupplier jdkHomeSupplier, RokokoKosabiWorkerPool workerPool) {
    this.timeoutMs = timeoutMs;
    this.jdkHomeSupplier = jdkHomeSupplier;
    this.workerPool = workerPool;
  }

  public ShadowResult run(ShadowRequest request) {
    long startNanos = System.nanoTime();
    @Nullable Path tempDir = null;
    try {
      tempDir = Files.createTempDirectory("rokoko-kosabi-shadow-");
      Path nkOutDir = tempDir.resolve("nk_out");
      @Nullable Path nkDepFile =
          request.trackClassUsage && request.depTrackerPath.isPresent()
              ? tempDir.resolve("nk-class-usage.txt")
              : null;

      ImmutableList<AbsPath> filteredClasspath =
          filterCompilationClasspath(request.compilationClasspath);
      PreparedSources preparedSources =
          prepareSourceFiles(
              request.ruleCellRoot, request.sourceFilePaths, tempDir.resolve("extracted_srcs"));
      if (preparedSources.kotlinSources.isEmpty()) {
        return new ShadowResult(
            Status.REFUSED, elapsedMs(startNanos), "no non-stubgen Kotlin sources", "");
      }

      ImmutableList<String> args =
          buildArguments(
              request,
              filteredClasspath,
              preparedSources.kotlinSources,
              preparedSources.javaSources,
              nkOutDir,
              nkDepFile,
              jdkHomeSupplier.get());

      RokokoKosabiWorkerPool.ExecutionOutcome workerOutcome =
          workerPool.execute(request.rokokoKosabiBin, args, timeoutMs);

      long nkMs;
      int exitCode;
      String diagnosticLine;
      if (workerOutcome.kind == RokokoKosabiWorkerPool.ExecutionOutcome.Kind.FALLBACK_TO_ONE_SHOT) {
        OneShotOutcome oneShot = runOneShot(request, args, tempDir);
        if (oneShot.earlyResult != null) {
          return oneShot.earlyResult;
        }
        nkMs = oneShot.nkMs;
        exitCode = oneShot.exitCode;
        diagnosticLine = oneShot.diagnosticLine;
      } else if (workerOutcome.kind == RokokoKosabiWorkerPool.ExecutionOutcome.Kind.TIMEOUT) {
        return new ShadowResult(
            Status.TIMEOUT, workerOutcome.roundTripMs, workerOutcome.errorMessage, "");
      } else if (workerOutcome.kind == RokokoKosabiWorkerPool.ExecutionOutcome.Kind.INTERRUPTED
          || workerOutcome.kind == RokokoKosabiWorkerPool.ExecutionOutcome.Kind.ERROR) {
        return new ShadowResult(
            Status.ERROR, workerOutcome.roundTripMs, workerOutcome.errorMessage, "");
      } else {
        nkMs = workerOutcome.roundTripMs;
        exitCode = workerOutcome.exitCode;
        diagnosticLine = firstMeaningfulLineFromText(workerOutcome.stderr);
      }

      if (exitCode == EXIT_REFUSAL || exitCode == 1) {
        String refusal = diagnosticLine.isEmpty() ? "exit=" + exitCode : diagnosticLine;
        return new ShadowResult(Status.REFUSED, nkMs, refusal, "");
      }
      if (exitCode != 0) {
        String refusal =
            diagnosticLine.isEmpty()
                ? "exit=" + exitCode
                : "exit=" + exitCode + ": " + diagnosticLine;
        return new ShadowResult(Status.ERROR, nkMs, refusal, "");
      }

      Path kotlincOutDir = request.ruleCellRoot.resolve(request.kotlincOutputDirectory).getPath();
      List<String> diffs = new ArrayList<>();
      String abiDiff = compareAbiOutputs(kotlincOutDir, nkOutDir);
      if (!abiDiff.isEmpty()) {
        diffs.add(abiDiff);
      }

      if (nkDepFile != null) {
        Path kotlincDepFile =
            request.ruleCellRoot.resolve(getKotlinTempDepFilePath(request.reportDirPath)).getPath();
        String usageDiff = compareClassUsageSuperset(kotlincDepFile, nkDepFile, filteredClasspath);
        if (!usageDiff.isEmpty()) {
          diffs.add(usageDiff);
        }
      }

      if (diffs.isEmpty()) {
        return new ShadowResult(Status.EXACT, nkMs, "", "");
      }
      return new ShadowResult(Status.MISMATCH, nkMs, "", Joiner.on(", ").join(diffs));
    } catch (Throwable t) {
      String msg =
          t.getClass().getSimpleName() + (t.getMessage() != null ? ": " + t.getMessage() : "");
      return new ShadowResult(Status.ERROR, elapsedMs(startNanos), msg, "");
    } finally {
      if (tempDir != null) {
        deleteRecursivelyQuietly(tempDir);
      }
    }
  }

  private static final class OneShotOutcome {
    final @Nullable ShadowResult earlyResult;
    final long nkMs;
    final int exitCode;
    final String diagnosticLine;

    private OneShotOutcome(
        @Nullable ShadowResult earlyResult, long nkMs, int exitCode, String diagnosticLine) {
      this.earlyResult = earlyResult;
      this.nkMs = nkMs;
      this.exitCode = exitCode;
      this.diagnosticLine = diagnosticLine;
    }
  }

  private OneShotOutcome runOneShot(ShadowRequest request, ImmutableList<String> args, Path tempDir)
      throws IOException {
    long oneShotStartNanos = System.nanoTime();
    List<String> command = buildProcessCommand(request.rokokoKosabiBin, args, tempDir);
    Path stdoutFile = tempDir.resolve("nk.stdout");
    Path stderrFile = tempDir.resolve("nk.stderr");

    ProcessBuilder pb = new ProcessBuilder(command);
    pb.directory(request.ruleCellRoot.getPath().toFile());
    pb.redirectOutput(stdoutFile.toFile());
    pb.redirectError(stderrFile.toFile());

    Process process = pb.start();
    boolean finished;
    try {
      finished = process.waitFor(timeoutMs, TimeUnit.MILLISECONDS);
    } catch (InterruptedException e) {
      Thread.currentThread().interrupt();
      destroyQuietly(process);
      return new OneShotOutcome(
          new ShadowResult(
              Status.ERROR,
              elapsedMs(oneShotStartNanos),
              "interrupted while waiting for rokoko-kosabi",
              ""),
          0L,
          -1,
          "");
    }

    long nkMs = elapsedMs(oneShotStartNanos);
    if (!finished) {
      destroyQuietly(process);
      return new OneShotOutcome(
          new ShadowResult(Status.TIMEOUT, nkMs, "timeout after " + timeoutMs + "ms", ""),
          nkMs,
          -1,
          "");
    }

    int exitCode = process.exitValue();
    String diagnosticLine =
        exitCode == 0 ? "" : readFirstDiagnosticLine(stderrFile, stdoutFile, "");
    return new OneShotOutcome(null, nkMs, exitCode, diagnosticLine);
  }

  @VisibleForTesting
  static boolean isStubgenSourceZip(RelPath path) {
    Path fileName = path.getPath().getFileName();
    return fileName != null && STUBS_SRC_ZIP_NAME.equals(fileName.toString());
  }

  @VisibleForTesting
  static boolean isStubgenStubsJar(Path path) {
    Path fileName = path.getFileName();
    if (fileName == null) {
      return false;
    }
    String name = fileName.toString();
    return name.startsWith("__") && name.endsWith(STUBGEN_STUBS_JAR_SUFFIX);
  }

  @VisibleForTesting
  static ImmutableList<AbsPath> filterCompilationClasspath(
      ImmutableList<AbsPath> compilationClasspath) {
    ImmutableList.Builder<AbsPath> filtered = ImmutableList.builder();
    for (AbsPath entry : compilationClasspath) {
      if (!isStubgenStubsJar(entry.getPath())) {
        filtered.add(entry);
      }
    }
    return filtered.build();
  }

  static final class PreparedSources {
    final ImmutableList<Path> kotlinSources;
    final ImmutableList<Path> javaSources;

    PreparedSources(ImmutableList<Path> kotlinSources, ImmutableList<Path> javaSources) {
      this.kotlinSources = kotlinSources;
      this.javaSources = javaSources;
    }
  }

  /**
   * Prepares non-stubgen Kotlin and Java source files for {@code rokoko-kosabi}, mirroring {@code
   * KotlinUnarchiverKt.getExpandedSourcePaths}: skips {@code stubs.src.zip}, extracts {@code .kt},
   * {@code .kts}, and {@code .java} entries from {@code .src.zip} / {@code -sources.jar} archives
   * (such as KSP2's {@code generated.src.zip}) into {@code extractionRoot}, and separates {@code
   * .java} sources so they are passed via {@code -Xjava-source-roots=...} (matching {@code
   * KotlincStep}'s Kotlin-only output directory).
   */
  @VisibleForTesting
  static PreparedSources prepareSourceFiles(
      AbsPath ruleCellRoot, ImmutableSortedSet<RelPath> sourceFilePaths, Path extractionRoot)
      throws IOException {
    ImmutableList.Builder<Path> kotlinSources = ImmutableList.builder();
    ImmutableList.Builder<Path> javaSources = ImmutableList.builder();
    int archiveIndex = 0;
    for (RelPath src : sourceFilePaths) {
      if (isStubgenSourceZip(src)) {
        continue;
      }
      Path resolved = ruleCellRoot.resolve(src).getPath();
      String pathString = src.toString();
      if (pathString.endsWith(".kt") || pathString.endsWith(".kts")) {
        kotlinSources.add(resolved);
      } else if (pathString.endsWith(".java")) {
        javaSources.add(resolved);
      } else if (pathString.endsWith(JavaPaths.SRC_ZIP) || pathString.endsWith(JavaPaths.SRC_JAR)) {
        extractSourceArchive(
            resolved,
            extractionRoot.resolve("archive_" + archiveIndex++),
            kotlinSources,
            javaSources);
      }
    }
    return new PreparedSources(kotlinSources.build(), javaSources.build());
  }

  private static void extractSourceArchive(
      Path archivePath,
      Path destDir,
      ImmutableList.Builder<Path> kotlinSources,
      ImmutableList.Builder<Path> javaSources)
      throws IOException {
    if (!Files.isRegularFile(archivePath)) {
      return;
    }
    Path normalizedDestDir = destDir.toAbsolutePath().normalize();
    try (ZipFile zipFile = new ZipFile(archivePath.toFile())) {
      List<ZipEntry> entries = new ArrayList<>();
      Enumeration<? extends ZipEntry> rawEntries = zipFile.entries();
      while (rawEntries.hasMoreElements()) {
        entries.add(rawEntries.nextElement());
      }
      entries.sort(Comparator.comparing(ZipEntry::getName));
      for (ZipEntry entry : entries) {
        if (entry.isDirectory()) {
          continue;
        }
        String name = entry.getName();
        boolean isKotlin = name.endsWith(".kt") || name.endsWith(".kts");
        boolean isJava = name.endsWith(".java");
        if (!isKotlin && !isJava) {
          continue;
        }
        Path outPath = normalizedDestDir.resolve(name).normalize();
        if (!outPath.startsWith(normalizedDestDir)) {
          throw new IOException("Source archive entry escapes extraction dir: " + name);
        }
        Path parent = outPath.getParent();
        if (parent != null) {
          Files.createDirectories(parent);
        }
        try (InputStream in = zipFile.getInputStream(entry)) {
          if (in == null) {
            throw new IOException("Missing stream for source archive entry: " + name);
          }
          Files.copy(in, outPath, StandardCopyOption.REPLACE_EXISTING);
        }
        if (isKotlin) {
          kotlinSources.add(outPath);
        } else {
          javaSources.add(outPath);
        }
      }
    }
  }

  @VisibleForTesting
  static ImmutableList<String> buildArguments(
      ShadowRequest request,
      ImmutableList<AbsPath> filteredClasspath,
      ImmutableList<Path> filteredSources,
      Path nkOutDir,
      @Nullable Path nkDepFile,
      @Nullable String jdkHome) {
    return buildArguments(
        request,
        filteredClasspath,
        filteredSources,
        ImmutableList.of(),
        nkOutDir,
        nkDepFile,
        jdkHome);
  }

  @VisibleForTesting
  static ImmutableList<String> buildArguments(
      ShadowRequest request,
      ImmutableList<AbsPath> filteredClasspath,
      ImmutableList<Path> kotlinSources,
      ImmutableList<Path> javaSources,
      Path nkOutDir,
      @Nullable Path nkDepFile,
      @Nullable String jdkHome) {
    ImmutableList.Builder<String> args = ImmutableList.builder();
    args.add("-d", nkOutDir.toString());

    if (!filteredClasspath.isEmpty()) {
      StringBuilder cp = new StringBuilder();
      for (int i = 0; i < filteredClasspath.size(); i++) {
        if (i > 0) {
          cp.append(File.pathSeparatorChar);
        }
        cp.append(filteredClasspath.get(i).getPath().toString());
      }
      args.add("-classpath", cp.toString());
    }

    boolean hasJdkFlag = false;
    boolean hasComposePluginArg = false;
    for (String arg : request.extraArguments) {
      if (arg.isEmpty() || CompilerPluginUtils.VERBOSE.equals(arg)) {
        continue;
      }
      if (arg.equals("-jdk-home")
          || arg.startsWith("-jdk-home=")
          || arg.equals("-no-jdk")
          || arg.startsWith("-no-jdk=")) {
        hasJdkFlag = true;
      }
      if (arg.startsWith(CompilerPluginUtils.X_PLUGIN_ARG)
          && arg.contains(COMPOSE_PLUGIN_PATH_FRAGMENT)) {
        hasComposePluginArg = true;
      }
      args.add(arg);
    }

    if (request.languageVersion.getSupportsLanguageVersion()) {
      args.add(request.languageVersion.getCompilerArgs());
    }

    if (!hasJdkFlag && jdkHome != null && !jdkHome.isEmpty()) {
      args.add("-jdk-home", jdkHome);
    }

    // Pass the active kotlinc version (plus LV 2.4 certification on 2.4.x) and forward all
    // com.facebook.k2.jvm.abi.gen options (excluding only runner-managed/internal shadow options)
    // so rokoko-kosabi honors or refuses the exact option set KotlincStep ran with.
    // When extraArguments already carries `-Xplugin=...compose-compiler-plugin...`, rokoko-kosabi
    // activates Compose ABI emulation directly from that flag and treats an explicit
    // `enableComposeAbiEmulation` option as a duplicate (ComposeArgumentError::Repeated), so omit
    // it in that case (matching plugin_oracle/run_plugin_oracle.sh).
    args.add("-P", KOTLINC_VERSION_OPTION_PREFIX + request.kotlincVersion);
    if (request.kotlincVersion.startsWith("2.4.")) {
      args.add("-P", CERTIFY_LV24_OPTION);
    }
    if (request.enableComposeAbiEmulation && !hasComposePluginArg) {
      args.add("-P", COMPOSE_ABI_EMULATION_OPTION);
    }
    for (String rawOption : request.kosabiJvmAbiGenOptions) {
      String option =
          rawOption.startsWith(KOSABI_ABI_GEN_PLUGIN_PREFIX)
              ? rawOption.substring(KOSABI_ABI_GEN_PLUGIN_PREFIX.length())
              : rawOption;
      if (option.isEmpty()) {
        continue;
      }
      int eq = option.indexOf('=');
      String name = eq >= 0 ? option.substring(0, eq) : option;
      if (EXCLUDED_SHADOW_ABI_GEN_OPTIONS.contains(name)) {
        continue;
      }
      if ((request.enableComposeAbiEmulation || hasComposePluginArg)
          && ENABLE_COMPOSE_ABI_EMULATION_NAME.equals(name)) {
        continue;
      }
      args.add("-P", KOSABI_ABI_GEN_PLUGIN_PREFIX + option);
    }

    if (nkDepFile != null && request.depTrackerPath.isPresent()) {
      args.add(CompilerPluginUtils.X_PLUGIN_ARG + request.depTrackerPath.get().toString());
      args.add("-P", "plugin:buck_deps_tracker:out=" + nkDepFile.toString());
    }

    for (Path javaSource : javaSources) {
      args.add(X_JAVA_SOURCE_ROOTS_PREFIX + javaSource.toString());
    }
    for (Path source : kotlinSources) {
      args.add(source.toString());
    }
    return args.build();
  }

  private static List<String> buildProcessCommand(
      AbsPath binary, ImmutableList<String> args, Path tempDir) throws IOException {
    // rokoko's @argfile splits on ASCII whitespace without quoting, so use @argfile when all
    // arguments are whitespace-free (always true for Buck paths, avoids OS ARG_MAX on long
    // classpaths) and fall back to direct argv if an argument contains whitespace.
    boolean hasWhitespace = false;
    for (String arg : args) {
      if (containsAsciiWhitespace(arg)) {
        hasWhitespace = true;
        break;
      }
    }
    List<String> command = new ArrayList<>();
    command.add(binary.getPath().toString());
    if (!hasWhitespace) {
      Path argFile = tempDir.resolve("nk.args");
      Files.write(argFile, args, StandardCharsets.UTF_8);
      command.add("@" + argFile.toString());
    } else {
      command.addAll(args);
    }
    return command;
  }

  private static boolean containsAsciiWhitespace(String s) {
    for (int i = 0; i < s.length(); i++) {
      char c = s.charAt(i);
      if (c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\f') {
        return true;
      }
    }
    return false;
  }

  /**
   * Byte-compares {@code .class} and {@code .kotlin_module} entries between {@code kotlincOutDir}
   * and {@code nkOutDir}. Returns an empty string when identical, or a concise diff summary.
   */
  @VisibleForTesting
  static String compareAbiOutputs(Path kotlincOutDir, Path nkOutDir) throws IOException {
    SortedMap<String, Path> expected = collectAbiEntries(kotlincOutDir);
    SortedMap<String, Path> actual = collectAbiEntries(nkOutDir);

    List<String> missing = new ArrayList<>();
    List<String> extra = new ArrayList<>();
    List<String> changed = new ArrayList<>();

    for (Map.Entry<String, Path> entry : expected.entrySet()) {
      String rel = entry.getKey();
      @Nullable Path actualPath = actual.get(rel);
      if (actualPath == null) {
        missing.add(rel);
      } else {
        long mismatchOffset = Files.mismatch(entry.getValue(), actualPath);
        if (mismatchOffset != -1L) {
          if (rel.endsWith(".class")) {
            String abiDiff = compareClassFileAbi(entry.getValue(), actualPath);
            if (!abiDiff.isEmpty()) {
              changed.add(rel + ":" + abiDiff);
            }
          } else {
            changed.add(rel + "@" + mismatchOffset);
          }
        }
      }
    }
    for (String rel : actual.keySet()) {
      if (!expected.containsKey(rel)) {
        extra.add(rel);
      }
    }

    if (missing.isEmpty() && extra.isEmpty() && changed.isEmpty()) {
      return "";
    }
    List<String> parts = new ArrayList<>();
    if (!missing.isEmpty()) {
      parts.add(formatDiffPart("missing", missing));
    }
    if (!extra.isEmpty()) {
      parts.add(formatDiffPart("extra", extra));
    }
    if (!changed.isEmpty()) {
      parts.add(formatDiffPart("changed", changed));
    }
    return Joiner.on(", ").join(parts);
  }

  /**
   * Semantically compares two JVM {@code .class} files at the ABI level via ASM, ignoring constant
   * pool slot ordering, debug attributes, and stub method {@code Code} bodies (matching {@code
   * rokoko-parity-abi}'s {@code compare_abi} projection). Returns empty string when ABI-identical,
   * or a concise label naming the first differing facet or member.
   */
  @VisibleForTesting
  static String compareClassFileAbi(Path expectedPath, Path actualPath) throws IOException {
    ClassNode expected;
    ClassNode actual;
    try {
      expected = readAbiClassNode(expectedPath);
      actual = readAbiClassNode(actualPath);
    } catch (RuntimeException e) {
      return "parse_error";
    }

    if (expected.version != actual.version) {
      return "version";
    }
    if (expected.access != actual.access) {
      return "access";
    }
    if (!Objects.equals(expected.name, actual.name)) {
      return "name";
    }
    if (!Objects.equals(expected.signature, actual.signature)) {
      return "signature";
    }
    if (!Objects.equals(expected.superName, actual.superName)) {
      return "superName";
    }
    if (!sortedStrings(expected.interfaces).equals(sortedStrings(actual.interfaces))) {
      return "interfaces";
    }
    if (!Objects.equals(expected.outerClass, actual.outerClass)
        || !Objects.equals(expected.outerMethod, actual.outerMethod)
        || !Objects.equals(expected.outerMethodDesc, actual.outerMethodDesc)) {
      return "outer";
    }
    if (!Objects.equals(expected.nestHostClass, actual.nestHostClass)) {
      return "nestHost";
    }
    if (!sortedStrings(expected.nestMembers).equals(sortedStrings(actual.nestMembers))) {
      return "nestMembers";
    }
    if (!sortedStrings(expected.permittedSubclasses)
        .equals(sortedStrings(actual.permittedSubclasses))) {
      return "permittedSubclasses";
    }
    if (!canonicalInnerClasses(expected.innerClasses)
        .equals(canonicalInnerClasses(actual.innerClasses))) {
      return "innerClasses";
    }

    if (!canonicalMetadataAnnotations(expected.visibleAnnotations)
        .equals(canonicalMetadataAnnotations(actual.visibleAnnotations))) {
      return "metadata";
    }
    if (!canonicalNonMetadataAnnotations(expected.visibleAnnotations)
        .equals(canonicalNonMetadataAnnotations(actual.visibleAnnotations))) {
      return "visAnn";
    }
    if (!canonicalAnnotations(expected.invisibleAnnotations)
        .equals(canonicalAnnotations(actual.invisibleAnnotations))) {
      return "invisAnn";
    }
    if (!canonicalTypeAnnotations(expected.visibleTypeAnnotations)
        .equals(canonicalTypeAnnotations(actual.visibleTypeAnnotations))) {
      return "visTypeAnn";
    }
    if (!canonicalTypeAnnotations(expected.invisibleTypeAnnotations)
        .equals(canonicalTypeAnnotations(actual.invisibleTypeAnnotations))) {
      return "invisTypeAnn";
    }
    if (!canonicalRecordComponents(expected.recordComponents)
        .equals(canonicalRecordComponents(actual.recordComponents))) {
      return "recordComponents";
    }

    String fieldDiff = compareFieldsAbi(expected.fields, actual.fields);
    if (!fieldDiff.isEmpty()) {
      return fieldDiff;
    }
    return compareMethodsAbi(expected.methods, actual.methods);
  }

  private static ClassNode readAbiClassNode(Path path) throws IOException {
    ClassReader reader = new ClassReader(Files.readAllBytes(path));
    ClassNode node = new ClassNode(Opcodes.ASM9);
    reader.accept(node, ClassReader.SKIP_CODE | ClassReader.SKIP_DEBUG | ClassReader.SKIP_FRAMES);
    return node;
  }

  private static String compareFieldsAbi(
      @Nullable List<FieldNode> expectedList, @Nullable List<FieldNode> actualList) {
    SortedMap<String, FieldNode> expected = new TreeMap<>();
    if (expectedList != null) {
      for (FieldNode f : expectedList) {
        expected.put(f.name + ":" + f.desc, f);
      }
    }
    SortedMap<String, FieldNode> actual = new TreeMap<>();
    if (actualList != null) {
      for (FieldNode f : actualList) {
        actual.put(f.name + ":" + f.desc, f);
      }
    }
    for (Map.Entry<String, FieldNode> entry : expected.entrySet()) {
      String key = entry.getKey();
      @Nullable FieldNode act = actual.get(key);
      if (act == null) {
        return "missing_field:" + key;
      }
      FieldNode exp = entry.getValue();
      String facet = compareFieldNode(exp, act);
      if (!facet.isEmpty()) {
        return "field:" + key + "(" + facet + ")";
      }
    }
    for (String key : actual.keySet()) {
      if (!expected.containsKey(key)) {
        return "extra_field:" + key;
      }
    }
    return "";
  }

  private static String compareFieldNode(FieldNode exp, FieldNode act) {
    if (exp.access != act.access) {
      return "access";
    }
    if (!Objects.equals(exp.signature, act.signature)) {
      return "signature";
    }
    if (!Objects.equals(canonicalConstantValue(exp.value), canonicalConstantValue(act.value))) {
      return "value";
    }
    if (!canonicalAnnotations(exp.visibleAnnotations)
        .equals(canonicalAnnotations(act.visibleAnnotations))) {
      return "visAnn";
    }
    if (!canonicalAnnotations(exp.invisibleAnnotations)
        .equals(canonicalAnnotations(act.invisibleAnnotations))) {
      return "invisAnn";
    }
    if (!canonicalTypeAnnotations(exp.visibleTypeAnnotations)
        .equals(canonicalTypeAnnotations(act.visibleTypeAnnotations))) {
      return "visTypeAnn";
    }
    if (!canonicalTypeAnnotations(exp.invisibleTypeAnnotations)
        .equals(canonicalTypeAnnotations(act.invisibleTypeAnnotations))) {
      return "invisTypeAnn";
    }
    return "";
  }

  private static String compareMethodsAbi(
      @Nullable List<MethodNode> expectedList, @Nullable List<MethodNode> actualList) {
    SortedMap<String, MethodNode> expected = new TreeMap<>();
    if (expectedList != null) {
      for (MethodNode m : expectedList) {
        expected.put(m.name + m.desc, m);
      }
    }
    SortedMap<String, MethodNode> actual = new TreeMap<>();
    if (actualList != null) {
      for (MethodNode m : actualList) {
        actual.put(m.name + m.desc, m);
      }
    }
    for (Map.Entry<String, MethodNode> entry : expected.entrySet()) {
      String key = entry.getKey();
      @Nullable MethodNode act = actual.get(key);
      if (act == null) {
        return "missing_method:" + key;
      }
      MethodNode exp = entry.getValue();
      String facet = compareMethodNode(exp, act);
      if (!facet.isEmpty()) {
        return "method:" + key + "(" + facet + ")";
      }
    }
    for (String key : actual.keySet()) {
      if (!expected.containsKey(key)) {
        return "extra_method:" + key;
      }
    }
    return "";
  }

  private static String compareMethodNode(MethodNode exp, MethodNode act) {
    if (exp.access != act.access) {
      return "access";
    }
    if (!Objects.equals(exp.signature, act.signature)) {
      return "signature";
    }
    if (!nonNullStringList(exp.exceptions).equals(nonNullStringList(act.exceptions))) {
      return "exceptions";
    }
    if (!Objects.equals(
        canonicalAnnotationValue(exp.annotationDefault),
        canonicalAnnotationValue(act.annotationDefault))) {
      return "annDefault";
    }
    if (!canonicalAnnotations(exp.visibleAnnotations)
        .equals(canonicalAnnotations(act.visibleAnnotations))) {
      return "visAnn";
    }
    if (!canonicalAnnotations(exp.invisibleAnnotations)
        .equals(canonicalAnnotations(act.invisibleAnnotations))) {
      return "invisAnn";
    }
    if (!canonicalTypeAnnotations(exp.visibleTypeAnnotations)
        .equals(canonicalTypeAnnotations(act.visibleTypeAnnotations))) {
      return "visTypeAnn";
    }
    if (!canonicalTypeAnnotations(exp.invisibleTypeAnnotations)
        .equals(canonicalTypeAnnotations(act.invisibleTypeAnnotations))) {
      return "invisTypeAnn";
    }
    if (!canonicalParameterAnnotations(
            exp.visibleParameterAnnotations, exp.visibleAnnotableParameterCount)
        .equals(
            canonicalParameterAnnotations(
                act.visibleParameterAnnotations, act.visibleAnnotableParameterCount))) {
      return "visParamAnn";
    }
    if (!canonicalParameterAnnotations(
            exp.invisibleParameterAnnotations, exp.invisibleAnnotableParameterCount)
        .equals(
            canonicalParameterAnnotations(
                act.invisibleParameterAnnotations, act.invisibleAnnotableParameterCount))) {
      return "invisParamAnn";
    }
    if (!canonicalParameters(exp.parameters).equals(canonicalParameters(act.parameters))) {
      return "params";
    }
    return "";
  }

  private static List<String> sortedStrings(@Nullable List<String> input) {
    if (input == null || input.isEmpty()) {
      return Collections.emptyList();
    }
    List<String> copy = new ArrayList<>(input);
    Collections.sort(copy);
    return copy;
  }

  private static List<String> nonNullStringList(@Nullable List<String> input) {
    if (input == null || input.isEmpty()) {
      return Collections.emptyList();
    }
    return input;
  }

  private static List<String> canonicalInnerClasses(@Nullable List<InnerClassNode> nodes) {
    if (nodes == null || nodes.isEmpty()) {
      return Collections.emptyList();
    }
    List<String> out = new ArrayList<>(nodes.size());
    for (InnerClassNode n : nodes) {
      out.add(n.name + "|" + n.outerName + "|" + n.innerName + "|" + n.access);
    }
    Collections.sort(out);
    return out;
  }

  private static List<List<Object>> canonicalRecordComponents(
      @Nullable List<RecordComponentNode> components) {
    if (components == null || components.isEmpty()) {
      return Collections.emptyList();
    }
    List<List<Object>> out = new ArrayList<>(components.size());
    for (RecordComponentNode rc : components) {
      List<Object> tuple = new ArrayList<>(7);
      tuple.add(rc.name == null ? "" : rc.name);
      tuple.add(rc.descriptor == null ? "" : rc.descriptor);
      tuple.add(rc.signature == null ? "" : rc.signature);
      tuple.add(canonicalAnnotations(rc.visibleAnnotations));
      tuple.add(canonicalAnnotations(rc.invisibleAnnotations));
      tuple.add(canonicalTypeAnnotations(rc.visibleTypeAnnotations));
      tuple.add(canonicalTypeAnnotations(rc.invisibleTypeAnnotations));
      out.add(tuple);
    }
    return out;
  }

  private static List<String> canonicalParameters(@Nullable List<ParameterNode> params) {
    if (params == null || params.isEmpty()) {
      return Collections.emptyList();
    }
    List<String> out = new ArrayList<>(params.size());
    for (ParameterNode p : params) {
      out.add(p.name + "|" + p.access);
    }
    return out;
  }

  private static List<List<Object>> canonicalMetadataAnnotations(
      @Nullable List<AnnotationNode> annotations) {
    if (annotations == null || annotations.isEmpty()) {
      return Collections.emptyList();
    }
    List<List<Object>> out = new ArrayList<>();
    for (AnnotationNode ann : annotations) {
      if (KOTLIN_METADATA_DESCRIPTOR.equals(ann.desc)) {
        out.add(canonicalAnnotationNode(ann));
      }
    }
    return out;
  }

  private static List<List<Object>> canonicalNonMetadataAnnotations(
      @Nullable List<AnnotationNode> annotations) {
    if (annotations == null || annotations.isEmpty()) {
      return Collections.emptyList();
    }
    List<List<Object>> out = new ArrayList<>();
    for (AnnotationNode ann : annotations) {
      if (!KOTLIN_METADATA_DESCRIPTOR.equals(ann.desc)) {
        out.add(canonicalAnnotationNode(ann));
      }
    }
    return out;
  }

  private static List<List<Object>> canonicalAnnotations(
      @Nullable List<AnnotationNode> annotations) {
    if (annotations == null || annotations.isEmpty()) {
      return Collections.emptyList();
    }
    List<List<Object>> out = new ArrayList<>(annotations.size());
    for (AnnotationNode ann : annotations) {
      out.add(canonicalAnnotationNode(ann));
    }
    return out;
  }

  private static List<Object> canonicalAnnotationNode(AnnotationNode ann) {
    SortedMap<String, Object> elements = new TreeMap<>();
    if (ann.values != null) {
      for (int i = 0; i + 1 < ann.values.size(); i += 2) {
        String key = String.valueOf(ann.values.get(i));
        Object val = canonicalAnnotationValue(ann.values.get(i + 1));
        elements.put(key, val);
      }
    }
    List<Object> repr = new ArrayList<>(2);
    repr.add(ann.desc == null ? "" : ann.desc);
    repr.add(elements);
    return repr;
  }

  private static List<List<Object>> canonicalTypeAnnotations(
      @Nullable List<TypeAnnotationNode> annotations) {
    if (annotations == null || annotations.isEmpty()) {
      return Collections.emptyList();
    }
    List<List<Object>> out = new ArrayList<>(annotations.size());
    for (TypeAnnotationNode ann : annotations) {
      List<Object> repr = new ArrayList<>(3);
      repr.add(ann.typeRef);
      repr.add(ann.typePath == null ? "" : ann.typePath.toString());
      repr.add(canonicalAnnotationNode(ann));
      out.add(repr);
    }
    return out;
  }

  private static List<List<List<Object>>> canonicalParameterAnnotations(
      @Nullable List<AnnotationNode>[] paramAnnotations, int annotableCount) {
    if (paramAnnotations == null || paramAnnotations.length == 0) {
      return Collections.emptyList();
    }
    int count =
        annotableCount > 0
            ? Math.min(annotableCount, paramAnnotations.length)
            : paramAnnotations.length;
    boolean anyNonEmpty = false;
    List<List<List<Object>>> out = new ArrayList<>(count);
    for (int i = 0; i < count; i++) {
      List<List<Object>> slot = canonicalAnnotations(paramAnnotations[i]);
      if (!slot.isEmpty()) {
        anyNonEmpty = true;
      }
      out.add(slot);
    }
    return anyNonEmpty ? out : Collections.emptyList();
  }

  private static @Nullable Object canonicalConstantValue(@Nullable Object val) {
    if (val instanceof Float) {
      return "F:" + Float.floatToIntBits((Float) val);
    }
    if (val instanceof Double) {
      return "D:" + Double.doubleToLongBits((Double) val);
    }
    return val;
  }

  private static Object canonicalAnnotationValue(@Nullable Object val) {
    if (val == null) {
      return "<null>";
    }
    if (val instanceof Float) {
      return "F:" + Float.floatToIntBits((Float) val);
    }
    if (val instanceof Double) {
      return "D:" + Double.doubleToLongBits((Double) val);
    }
    if (val instanceof Type) {
      return "T:" + ((Type) val).getDescriptor();
    }
    if (val instanceof String[]) {
      return "E:" + Arrays.toString((String[]) val);
    }
    if (val instanceof AnnotationNode) {
      return canonicalAnnotationNode((AnnotationNode) val);
    }
    if (val instanceof List<?>) {
      List<?> list = (List<?>) val;
      List<Object> out = new ArrayList<>(list.size());
      for (Object elem : list) {
        out.add(canonicalAnnotationValue(elem));
      }
      return out;
    }
    if (val instanceof byte[]) {
      return "B[]:" + Arrays.toString((byte[]) val);
    }
    if (val instanceof boolean[]) {
      return "Z[]:" + Arrays.toString((boolean[]) val);
    }
    if (val instanceof short[]) {
      return "S[]:" + Arrays.toString((short[]) val);
    }
    if (val instanceof char[]) {
      return "C[]:" + Arrays.toString((char[]) val);
    }
    if (val instanceof int[]) {
      return "I[]:" + Arrays.toString((int[]) val);
    }
    if (val instanceof long[]) {
      return "J[]:" + Arrays.toString((long[]) val);
    }
    if (val instanceof float[]) {
      float[] arr = (float[]) val;
      int[] bits = new int[arr.length];
      for (int i = 0; i < arr.length; i++) {
        bits[i] = Float.floatToIntBits(arr[i]);
      }
      return "F[]:" + Arrays.toString(bits);
    }
    if (val instanceof double[]) {
      double[] arr = (double[]) val;
      long[] bits = new long[arr.length];
      for (int i = 0; i < arr.length; i++) {
        bits[i] = Double.doubleToLongBits(arr[i]);
      }
      return "D[]:" + Arrays.toString(bits);
    }
    return val;
  }

  private static SortedMap<String, Path> collectAbiEntries(Path root) throws IOException {
    SortedMap<String, Path> entries = new TreeMap<>();
    if (!Files.isDirectory(root)) {
      return entries;
    }
    try (Stream<Path> stream = Files.walk(root)) {
      stream
          .filter(Files::isRegularFile)
          .forEach(
              path -> {
                String rel = root.relativize(path).toString().replace(File.separatorChar, '/');
                if (rel.endsWith(".class") || rel.endsWith(".kotlin_module")) {
                  entries.put(rel, path);
                }
              });
    }
    return entries;
  }

  /**
   * Verifies that {@code nkDepFile} holds a URI superset of {@code kotlincDepFile} for classpath
   * JARs (excluding JDK {@code jrt:} / {@code modules/} entries and stripped stubgen stubs JARs).
   */
  @VisibleForTesting
  static String compareClassUsageSuperset(
      Path kotlincDepFile, Path nkDepFile, ImmutableList<AbsPath> filteredClasspath)
      throws IOException {
    if (!Files.exists(kotlincDepFile)) {
      return "";
    }
    Set<String> allowedJars = new HashSet<>();
    for (AbsPath cpEntry : filteredClasspath) {
      allowedJars.add(canonicalizePathString(cpEntry.getPath()));
    }

    Set<String> expectedUris = readNormalizedJarUris(kotlincDepFile, allowedJars);
    if (expectedUris.isEmpty()) {
      return "";
    }
    if (!Files.exists(nkDepFile)) {
      return "usage_missing=all(" + expectedUris.size() + ")";
    }

    Set<String> actualUris = readNormalizedJarUris(nkDepFile, null);
    List<String> missing = new ArrayList<>();
    for (String uri : expectedUris) {
      if (!actualUris.contains(uri)) {
        missing.add(uri);
      }
    }
    if (missing.isEmpty()) {
      return "";
    }
    return formatDiffPart("usage_missing", missing);
  }

  private static Set<String> readNormalizedJarUris(Path depFile, @Nullable Set<String> allowedJars)
      throws IOException {
    Set<String> uris = new TreeSet<>();
    for (String rawLine : Files.readAllLines(depFile, StandardCharsets.UTF_8)) {
      String line = rawLine.trim();
      if (!line.startsWith(JAR_URI_PREFIX)) {
        continue;
      }
      int sep = line.indexOf(JAR_ENTRY_SEPARATOR);
      if (sep < 0) {
        continue;
      }
      String rawJarPath = line.substring(JAR_URI_PREFIX.length(), sep);
      String entry = line.substring(sep + JAR_ENTRY_SEPARATOR.length());
      if (entry.startsWith("modules/")) {
        continue;
      }
      Path jarPath = Paths.get(rawJarPath);
      if (isStubgenStubsJar(jarPath)) {
        continue;
      }
      String canonicalJar = canonicalizePathString(jarPath);
      if (allowedJars != null && !allowedJars.isEmpty() && !allowedJars.contains(canonicalJar)) {
        continue;
      }
      uris.add(JAR_URI_PREFIX + canonicalJar + JAR_ENTRY_SEPARATOR + entry);
    }
    return uris;
  }

  private static String canonicalizePathString(Path path) {
    try {
      return path.toRealPath().toString();
    } catch (IOException e) {
      return path.toAbsolutePath().normalize().toString();
    }
  }

  private static String formatDiffPart(String label, List<String> items) {
    int sampleCount = Math.min(items.size(), MAX_DIFF_SAMPLES);
    StringBuilder sb = new StringBuilder();
    sb.append(label).append('=').append(items.size()).append('(');
    for (int i = 0; i < sampleCount; i++) {
      if (i > 0) {
        sb.append(',');
      }
      sb.append(items.get(i));
    }
    if (items.size() > sampleCount) {
      sb.append(",+").append(items.size() - sampleCount);
    }
    sb.append(')');
    return sb.toString();
  }

  private static String readFirstDiagnosticLine(Path stderrFile, Path stdoutFile, String fallback) {
    String line = firstMeaningfulLine(stderrFile);
    if (!line.isEmpty()) {
      return line;
    }
    line = firstMeaningfulLine(stdoutFile);
    return line.isEmpty() ? fallback : line;
  }

  static String firstMeaningfulLineFromText(@Nullable String text) {
    if (text == null || text.isEmpty()) {
      return "";
    }
    return firstMeaningfulLine(Arrays.asList(text.split("\\R")));
  }

  private static String firstMeaningfulLine(Path file) {
    if (!Files.exists(file)) {
      return "";
    }
    try {
      return firstMeaningfulLine(Files.readAllLines(file, StandardCharsets.UTF_8));
    } catch (IOException e) {
      return "";
    }
  }

  private static String firstMeaningfulLine(List<String> lines) {
    String firstNonBlank = "";
    for (int i = 0; i < lines.size(); i++) {
      String trimmed = lines.get(i).trim();
      if (trimmed.isEmpty()) {
        continue;
      }
      if (firstNonBlank.isEmpty()) {
        firstNonBlank = trimmed;
      }
      if (trimmed.startsWith("warning:")) {
        continue;
      }
      if (trimmed.startsWith("error: ")) {
        String errorText = trimmed.substring("error: ".length());
        if (errorText.endsWith(":")) {
          String detail = nextMeaningfulDetailLine(lines, i + 1);
          if (!detail.isEmpty()) {
            return errorText + " " + detail;
          }
        }
        return errorText;
      }
      return trimmed;
    }
    return firstNonBlank;
  }

  private static String nextMeaningfulDetailLine(List<String> lines, int startIndex) {
    for (int i = startIndex; i < lines.size(); i++) {
      String trimmed = lines.get(i).trim();
      if (trimmed.isEmpty() || trimmed.startsWith("warning:") || trimmed.equals("error:")) {
        continue;
      }
      if (trimmed.startsWith("error: ")) {
        trimmed = trimmed.substring("error: ".length()).trim();
        if (trimmed.isEmpty()) {
          continue;
        }
      }
      return trimmed;
    }
    return "";
  }

  private static long elapsedMs(long startNanos) {
    return TimeUnit.NANOSECONDS.toMillis(Math.max(0L, System.nanoTime() - startNanos));
  }

  private static void destroyQuietly(Process process) {
    try {
      process.destroyForcibly();
      process.waitFor(5, TimeUnit.SECONDS);
    } catch (InterruptedException e) {
      Thread.currentThread().interrupt();
    } catch (Throwable ignored) {
      // Best-effort process cleanup; never propagate.
    }
  }

  private static void deleteRecursivelyQuietly(Path dir) {
    try {
      if (!Files.exists(dir)) {
        return;
      }
      Files.walkFileTree(
          dir,
          new SimpleFileVisitor<Path>() {
            @Override
            public FileVisitResult visitFile(Path file, BasicFileAttributes attrs) {
              try {
                Files.deleteIfExists(file);
              } catch (IOException ignored) {
                // Best-effort cleanup.
              }
              return FileVisitResult.CONTINUE;
            }

            @Override
            public FileVisitResult postVisitDirectory(Path d, @Nullable IOException exc) {
              try {
                Files.deleteIfExists(d);
              } catch (IOException ignored) {
                // Best-effort cleanup.
              }
              return FileVisitResult.CONTINUE;
            }
          });
    } catch (Throwable ignored) {
      // Best-effort temp cleanup; never propagate.
    }
  }

  @VisibleForTesting
  static String sanitize(@Nullable String raw) {
    if (raw == null || raw.isEmpty()) {
      return "";
    }
    StringBuilder sb = new StringBuilder(Math.min(raw.length(), MAX_FIELD_LEN + 3));
    for (int i = 0; i < raw.length(); i++) {
      char c = raw.charAt(i);
      if (c == '"') {
        sb.append('\'');
      } else if (c == '\\') {
        sb.append('/');
      } else if (c == ';') {
        sb.append(',');
      } else if (c < 0x20 || c == 0x7F) {
        sb.append(' ');
      } else {
        sb.append(c);
      }
    }
    String cleaned = sb.toString().trim();
    if (cleaned.length() > MAX_FIELD_LEN) {
      return cleaned.substring(0, MAX_FIELD_LEN) + "...";
    }
    return cleaned;
  }
}

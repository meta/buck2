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
import java.util.Base64;
import java.util.Collections;
import java.util.Comparator;
import java.util.Enumeration;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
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
import java.util.regex.Pattern;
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
  @VisibleForTesting static final int MAX_EXTRAS_BYTES = 4096;
  private static final int MAX_DIAGNOSTIC_CHARS = 8192;
  private static final int MAX_DIFF_SAMPLES = 3;
  private static final String TELEMETRY_SEPARATOR = ";v2=";
  private static final Pattern VERSION_FLAG_VALUE = Pattern.compile("[0-9]{1,4}\\.[0-9]{1,4}");
  private static final Pattern COMPILER_VERSION_VALUE =
      Pattern.compile("[0-9]{1,4}\\.[0-9]{1,4}(?:\\.[0-9]{1,4})?(?:[-+][A-Za-z0-9.+-]{1,48})?");
  private static final String CAS_SHA256_TAG = ".cas-sha256-";
  private static final Pattern CAS_SHA256_SUFFIX =
      Pattern.compile(Pattern.quote(CAS_SHA256_TAG) + "([0-9a-f]{64})\\z");

  private static @Nullable String binaryRevision(Path binary) {
    Path name = binary.getFileName();
    if (name == null) {
      return null;
    }
    // The CAS pin's smoke test verifies this SHA-256 against the materialized bytes.
    String basename = name.toString();
    int start = basename.length() - CAS_SHA256_TAG.length() - 64;
    if (start <= 0) {
      return null;
    }
    var suffix = CAS_SHA256_SUFFIX.matcher(basename);
    suffix.region(start, basename.length());
    return suffix.matches() ? suffix.group(1) : null;
  }

  static final RokokoKosabiShadowRunner DEFAULT =
      new RokokoKosabiShadowRunner(DEFAULT_TIMEOUT_MS, () -> System.getProperty("java.home"));

  public enum Status {
    EXACT,
    MISMATCH,
    REFUSED,
    ERROR,
    TIMEOUT,
    NO_SHADOW
  }

  private enum Route {
    NONE,
    WORKER,
    ONE_SHOT,
    UNKNOWN
  }

  private enum RefusalCode {
    FRONTEND_ERRORS("01_frontend_errors"),
    INFERRED_DECL("02_inferred_decl"),
    LOWERING_ERRORS("lowering_errors"),
    UNSUPPORTED("unsupported"),
    PROJECTION("projection"),
    WORKER_POOL_SATURATED("worker_pool_saturated"),
    UNKNOWN("unknown");

    final String value;

    RefusalCode(String value) {
      this.value = value;
    }

    static RefusalCode classify(String diagnostic) {
      if (diagnostic.startsWith("frontend errors:")) {
        return FRONTEND_ERRORS;
      }
      if (diagnostic.startsWith("lowering errors:")) {
        return LOWERING_ERRORS;
      }
      if (diagnostic.startsWith("cannot project ")) {
        return PROJECTION;
      }
      String prefix = "not supported by the native ABI yet: ";
      int unsupported = diagnostic.startsWith(prefix) ? 0 : diagnostic.indexOf(": " + prefix);
      if (unsupported >= 0) {
        return diagnostic.contains(", whose type kotlinc infers from code with errors")
            ? INFERRED_DECL
            : UNSUPPORTED;
      }
      return UNKNOWN;
    }
  }

  private enum MismatchKind {
    ABI,
    CLASS_USAGE,
    ABI_AND_CLASS_USAGE
  }

  private static final class ShadowConfig {
    final @Nullable String compiler;
    final @Nullable String lv;
    final @Nullable String api;
    final boolean classUsage;

    ShadowConfig(
        @Nullable String compiler, @Nullable String lv, @Nullable String api, boolean classUsage) {
      this.compiler = compiler;
      this.lv = lv;
      this.api = api;
      this.classUsage = classUsage;
    }

    static ShadowConfig from(ShadowRequest request) {
      String lv = request.languageVersion.getValueForLogs();
      if (lv != null && !VERSION_FLAG_VALUE.matcher(lv).matches()) {
        lv = null;
      }
      String compiler = request.observedKotlincVersion;
      return new ShadowConfig(
          compiler != null && COMPILER_VERSION_VALUE.matcher(compiler).matches() ? compiler : null,
          lv,
          apiVersion(request.extraArguments, lv),
          request.trackClassUsage && request.depTrackerPath.isPresent());
    }

    private static @Nullable String apiVersion(ImmutableList<String> args, @Nullable String lv) {
      String api = lv;
      for (int i = 0; i < args.size(); i++) {
        String arg = args.get(i);
        if (arg.startsWith("-api-version=")) {
          api = arg.substring("-api-version=".length());
        } else if (arg.equals("-api-version")) {
          api = i + 1 < args.size() ? args.get(++i) : null;
        }
      }
      return api != null && VERSION_FLAG_VALUE.matcher(api).matches() ? api : null;
    }
  }

  public static final class ShadowResult {
    private final Status status;
    private final long nkMs;
    private final String refusal;
    private final String diff;

    private final @Nullable ShadowConfig config;
    private final Route route;
    private final @Nullable String revision;
    private final @Nullable RefusalCode refusalCode;
    private final @Nullable MismatchKind mismatchKind;
    private final @Nullable Integer exitCode;
    private final String diagnostic;

    public ShadowResult(Status status, long nkMs, String refusal, String diff) {
      this(
          status,
          nkMs,
          refusal,
          diff,
          null,
          Route.UNKNOWN,
          null,
          null,
          null,
          null,
          status == Status.MISMATCH ? diff : refusal);
    }

    private ShadowResult(
        Status status,
        long nkMs,
        String refusal,
        String diff,
        @Nullable ShadowConfig config,
        Route route,
        @Nullable String revision,
        @Nullable RefusalCode refusalCode,
        @Nullable MismatchKind mismatchKind,
        @Nullable Integer exitCode,
        String diagnostic) {
      this.status = status;
      this.nkMs = Math.max(0L, nkMs);
      this.refusal = sanitize(refusal);
      this.diff = sanitize(diff);
      this.config = config;
      this.route = route;
      this.revision = revision;
      this.refusalCode = refusalCode;
      this.mismatchKind = mismatchKind;
      this.exitCode = exitCode;
      this.diagnostic = diagnostic;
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

    /** The daily dashboard reads the legacy fields and expects {@code diff} to be last. */
    public String formatExtras() {
      Status legacyStatus = status == Status.NO_SHADOW ? Status.REFUSED : status;
      String prefix = "status=" + legacyStatus.name() + ";nk_ms=" + nkMs;
      String suffix = ";refusal=" + refusal + ";diff=" + diff;
      // The old KotlinCD logger interpolates extras values without JSON escaping.
      int encodedBudget =
          MAX_EXTRAS_BYTES - utf8Size(prefix + suffix) - TELEMETRY_SEPARATOR.length();
      int jsonBudget = (encodedBudget / 4) * 3;
      return prefix
          + TELEMETRY_SEPARATOR
          + Base64.getEncoder()
              .encodeToString(formatTelemetry(jsonBudget).getBytes(StandardCharsets.UTF_8))
          + suffix;
    }

    private String formatTelemetry(int jsonBudget) {
      String typedStatus =
          status == Status.ERROR
                  && exitCode == null
                  && refusalCode != RefusalCode.WORKER_POOL_SATURATED
              ? "unknown"
              : status.name().toLowerCase(Locale.ROOT);
      if (Integer.valueOf(1).equals(exitCode)) {
        typedStatus = "error";
      }
      StringBuilder json = new StringBuilder("{\"schema_v\":2,\"status\":");
      json.append('"').append(typedStatus).append('"');
      json.append(",\"nk_ms\":").append(status == Status.NO_SHADOW ? 0L : nkMs);
      appendJsonField(json, "rev", revision);
      appendJsonField(json, "rev_algo", revision == null ? null : "sha256");
      appendJsonField(json, "compiler", config == null ? null : config.compiler);
      appendJsonField(json, "lv", config == null ? null : config.lv);
      appendJsonField(json, "api", config == null ? null : config.api);
      appendJsonField(json, "mode", "shadow");
      appendJsonField(json, "route", route.name().toLowerCase(Locale.ROOT));
      json.append(",\"class_usage\":")
          .append(config == null ? "null" : Boolean.toString(config.classUsage));
      json.append(",\"exit_code\":").append(exitCode);
      appendJsonField(json, "refusal_code", refusalCode == null ? null : refusalCode.value);
      appendJsonField(
          json,
          "mismatch_kind",
          mismatchKind == null ? null : mismatchKind.name().toLowerCase(Locale.ROOT));
      // Reserve the larger spelling of the flag, both quotes, and the closing brace.
      int budget =
          jsonBudget
              - utf8Size(json.toString())
              - ",\"diagnostic_truncated\":false,\"diagnostic_summary\":\"\"}".length();
      StringBuilder escaped = new StringBuilder();
      int offset = 0;
      while (offset < diagnostic.length()) {
        int cp = diagnostic.codePointAt(offset);
        int chars = Character.charCount(cp);
        int mark = escaped.length();
        for (int i = 0; i < chars; i++) {
          appendJsonChar(escaped, diagnostic.charAt(offset + i));
        }
        int appended = escaped.length() - mark;
        // Escapes (including surrogate pairs) are ASCII. Any unescaped char here is BMP.
        int bytes = appended > 1 || cp < 0x80 ? appended : cp < 0x800 ? 2 : 3;
        if (bytes > budget) {
          escaped.setLength(mark);
          break;
        }
        budget -= bytes;
        offset += chars;
      }
      json.append(",\"diagnostic_truncated\":").append(offset < diagnostic.length());
      return json.append(",\"diagnostic_summary\":\"").append(escaped).append("\"}").toString();
    }
  }

  private static int utf8Size(String value) {
    return value.getBytes(StandardCharsets.UTF_8).length;
  }

  private static void appendJsonField(StringBuilder out, String key, @Nullable String value) {
    out.append(",\"").append(key).append("\":");
    if (value == null) {
      out.append("null");
      return;
    }
    out.append('"');
    for (int i = 0; i < value.length(); i++) {
      appendJsonChar(out, value.charAt(i));
    }
    out.append('"');
  }

  private static void appendJsonChar(StringBuilder out, char c) {
    if (c == '"' || c == '\\') {
      out.append('\\').append(c);
    } else if (c < 0x20 || Character.isSurrogate(c)) {
      out.append("\\u")
          .append(Character.forDigit(c >>> 12, 16))
          .append(Character.forDigit((c >>> 8) & 0xf, 16))
          .append(Character.forDigit((c >>> 4) & 0xf, 16))
          .append(Character.forDigit(c & 0xf, 16));
    } else {
      out.append(c);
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
    final @Nullable String observedKotlincVersion;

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
          "");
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
      this.observedKotlincVersion = kotlincVersion.isEmpty() ? null : kotlincVersion;
      this.kotlincVersion = kotlincVersion.isEmpty() ? DEFAULT_KOTLINC_VERSION : kotlincVersion;
    }
  }

  /**
   * Resolves the active kotlinc release version (for example {@code "2.4.21"} or {@code "2.5.0"})
   * from {@code kotlinHomeLibraries} by reading {@code META-INF/compiler.version} (or {@code
   * Implementation-Version} in {@code META-INF/MANIFEST.MF}) from the compiler JAR, falling back to
   * parsing the compiler JAR filename. Returns an empty string when the toolchain version is
   * unknown.
   */
  @VisibleForTesting
  static String resolveKotlincVersion(ImmutableList<AbsPath> kotlinHomeLibraries) {
    @Nullable Path compilerJar = findKotlinCompilerJar(kotlinHomeLibraries);
    if (compilerJar == null) {
      return "";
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
    return "";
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
    @Nullable ShadowConfig config = null;
    Route route = Route.NONE;
    try {
      config = ShadowConfig.from(request);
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
            Status.NO_SHADOW,
            elapsedMs(startNanos),
            "no non-stubgen Kotlin sources",
            "",
            config,
            route,
            null,
            null,
            null,
            null,
            "no non-stubgen Kotlin sources");
      }

      String revision = binaryRevision(request.rokokoKosabiBin.getPath());
      ImmutableList<String> args =
          buildArguments(
              request,
              filteredClasspath,
              preparedSources.kotlinSources,
              preparedSources.javaSources,
              nkOutDir,
              nkDepFile,
              jdkHomeSupplier.get());

      route = Route.WORKER;
      RokokoKosabiWorkerPool.ExecutionOutcome workerOutcome =
          workerPool.execute(request.rokokoKosabiBin, args, timeoutMs);

      long nkMs;
      int exitCode;
      CapturedDiagnostic diagnostic;
      if (workerOutcome.kind == RokokoKosabiWorkerPool.ExecutionOutcome.Kind.FALLBACK_TO_ONE_SHOT) {
        route = Route.ONE_SHOT;
        OneShotOutcome oneShot = runOneShot(request, args, tempDir);
        if (oneShot.status != null) {
          return new ShadowResult(
              oneShot.status,
              oneShot.nkMs,
              oneShot.diagnostic.legacyLine,
              "",
              config,
              route,
              revision,
              null,
              null,
              null,
              oneShot.diagnostic.summary);
        }
        nkMs = oneShot.nkMs;
        exitCode = oneShot.exitCode;
        diagnostic = oneShot.diagnostic;
      } else if (workerOutcome.kind != RokokoKosabiWorkerPool.ExecutionOutcome.Kind.COMPLETED) {
        boolean timedOut =
            workerOutcome.kind == RokokoKosabiWorkerPool.ExecutionOutcome.Kind.TIMEOUT;
        boolean saturated =
            workerOutcome.kind == RokokoKosabiWorkerPool.ExecutionOutcome.Kind.PERMIT_TIMEOUT;
        return new ShadowResult(
            timedOut ? Status.TIMEOUT : Status.ERROR,
            workerOutcome.roundTripMs,
            workerOutcome.errorMessage,
            "",
            config,
            route,
            timedOut ? revision : null,
            saturated ? RefusalCode.WORKER_POOL_SATURATED : null,
            null,
            null,
            workerOutcome.errorMessage);
      } else {
        nkMs = workerOutcome.roundTripMs;
        exitCode = workerOutcome.exitCode;
        diagnostic = exitCode == 0 ? CapturedDiagnostic.EMPTY : captureText(workerOutcome.stderr);
      }

      if (exitCode != 0) {
        // Keep legacy display and buckets; classify independently of the display truncation.
        String line = diagnostic.legacyLine;
        boolean refused = exitCode == EXIT_REFUSAL || exitCode == 1;
        String message = line.isEmpty() ? "exit=" + exitCode : line;
        if (!refused && !line.isEmpty()) {
          message = "exit=" + exitCode + ": " + line;
        }
        return new ShadowResult(
            refused ? Status.REFUSED : Status.ERROR,
            nkMs,
            message,
            "",
            config,
            route,
            revision,
            refused ? diagnostic.refusalCode : null,
            null,
            exitCode,
            diagnostic.summary.isBlank() ? message : diagnostic.summary);
      }

      Path kotlincOutDir = request.ruleCellRoot.resolve(request.kotlincOutputDirectory).getPath();
      String abiDiff = compareAbiOutputs(kotlincOutDir, nkOutDir);
      String usageDiff = "";
      if (nkDepFile != null) {
        Path kotlincDepFile =
            request.ruleCellRoot.resolve(getKotlinTempDepFilePath(request.reportDirPath)).getPath();
        usageDiff = compareClassUsageSuperset(kotlincDepFile, nkDepFile, filteredClasspath);
      }
      if (abiDiff.isEmpty() && usageDiff.isEmpty()) {
        return new ShadowResult(
            Status.EXACT, nkMs, "", "", config, route, revision, null, null, exitCode, "");
      }
      MismatchKind mismatchKind =
          abiDiff.isEmpty()
              ? MismatchKind.CLASS_USAGE
              : usageDiff.isEmpty() ? MismatchKind.ABI : MismatchKind.ABI_AND_CLASS_USAGE;
      String diff =
          abiDiff.isEmpty()
              ? usageDiff
              : usageDiff.isEmpty() ? abiDiff : abiDiff + ", " + usageDiff;
      return new ShadowResult(
          Status.MISMATCH,
          nkMs,
          "",
          diff,
          config,
          route,
          revision,
          null,
          mismatchKind,
          exitCode,
          diff);
    } catch (Throwable t) {
      String msg =
          t.getClass().getSimpleName() + (t.getMessage() != null ? ": " + t.getMessage() : "");
      return new ShadowResult(
          Status.ERROR, elapsedMs(startNanos), msg, "", config, route, null, null, null, null, msg);
    } finally {
      if (tempDir != null) {
        deleteRecursivelyQuietly(tempDir);
      }
    }
  }

  private static final class OneShotOutcome {
    final @Nullable Status status;
    final long nkMs;
    final int exitCode;
    final CapturedDiagnostic diagnostic;

    OneShotOutcome(
        @Nullable Status status, long nkMs, int exitCode, CapturedDiagnostic diagnostic) {
      this.status = status;
      this.nkMs = nkMs;
      this.exitCode = exitCode;
      this.diagnostic = diagnostic;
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
          Status.ERROR,
          elapsedMs(oneShotStartNanos),
          -1,
          CapturedDiagnostic.forMessage("interrupted while waiting for rokoko-kosabi"));
    }

    long nkMs = elapsedMs(oneShotStartNanos);
    if (!finished) {
      destroyQuietly(process);
      return new OneShotOutcome(
          Status.TIMEOUT,
          nkMs,
          -1,
          CapturedDiagnostic.forMessage("timeout after " + timeoutMs + "ms"));
    }

    int exitCode = process.exitValue();
    CapturedDiagnostic diagnostic =
        exitCode == 0 ? CapturedDiagnostic.EMPTY : readDiagnostic(stderrFile);
    if (exitCode != 0 && diagnostic.legacyLine.isEmpty()) {
      diagnostic = readDiagnostic(stdoutFile);
    }
    return new OneShotOutcome(null, nkMs, exitCode, diagnostic);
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

  private static final class CapturedDiagnostic {
    static final CapturedDiagnostic EMPTY = forMessage("");
    final String legacyLine;
    final String summary;
    final RefusalCode refusalCode;

    CapturedDiagnostic(String legacyLine, String summary, RefusalCode refusalCode) {
      this.legacyLine = legacyLine;
      this.summary = summary;
      this.refusalCode = refusalCode;
    }

    static CapturedDiagnostic forMessage(String message) {
      return new CapturedDiagnostic(message, message, RefusalCode.UNKNOWN);
    }
  }

  private static CapturedDiagnostic readDiagnostic(Path file) {
    DiagnosticCapture capture = new DiagnosticCapture();
    try (var reader =
        new BufferedReader(
            new InputStreamReader(Files.newInputStream(file), StandardCharsets.UTF_8))) {
      String line;
      while ((line = reader.readLine()) != null) {
        capture.add(line);
      }
      return capture.result();
    } catch (IOException ignored) {
      return CapturedDiagnostic.EMPTY;
    }
  }

  private static CapturedDiagnostic captureText(String text) {
    DiagnosticCapture capture = new DiagnosticCapture();
    for (String line : text.split("\\R")) {
      capture.add(line);
    }
    return capture.result();
  }

  private static final class DiagnosticCapture {
    private final LegacyDiagnostic legacy = new LegacyDiagnostic();
    private final StringBuilder summary = new StringBuilder();
    private boolean foundError;
    private RefusalCode code = RefusalCode.UNKNOWN;

    void add(String line) {
      String trimmed = line.trim();
      legacy.add(trimmed);
      if (code == RefusalCode.UNKNOWN && !trimmed.startsWith("warning:")) {
        code = RefusalCode.classify(withoutErrorPrefix(trimmed));
      }
      if (!foundError && trimmed.startsWith("error:")) {
        // The first typed error replaces leading context, not the legacy first line.
        foundError = true;
        summary.setLength(0);
      }
      int room = MAX_DIAGNOSTIC_CHARS - summary.length();
      if (room > 0) {
        int end = Math.min(room, line.length());
        if (end < line.length() && Character.isHighSurrogate(line.charAt(end - 1))) {
          end--;
        }
        summary.append(line, 0, end);
        summary.append('\n');
      }
    }

    CapturedDiagnostic result() {
      return new CapturedDiagnostic(legacy.result(), summary.toString(), code);
    }
  }

  static String firstMeaningfulLineFromText(@Nullable String text) {
    if (text == null || text.isEmpty()) {
      return "";
    }
    LegacyDiagnostic legacy = new LegacyDiagnostic();
    for (String line : text.split("\\R")) {
      legacy.add(line.trim());
    }
    return legacy.result();
  }

  private static String withoutErrorPrefix(String line) {
    return line.startsWith("error: ") ? line.substring("error: ".length()) : line;
  }

  private static final class LegacyDiagnostic {
    private String firstNonBlank = "";
    private @Nullable String primary;
    private boolean needsDetail;

    void add(String line) {
      if (line.isEmpty()) {
        return;
      }
      if (firstNonBlank.isEmpty()) {
        firstNonBlank = line;
      }
      if (line.startsWith("warning:")) {
        return;
      }
      if (primary == null) {
        primary = withoutErrorPrefix(line);
        needsDetail = line.startsWith("error: ") && primary.endsWith(":");
      } else if (needsDetail && !line.equals("error:")) {
        String detail = withoutErrorPrefix(line).trim();
        if (!detail.isEmpty()) {
          primary += " " + detail;
          needsDetail = false;
        }
      }
    }

    String result() {
      return primary == null ? firstNonBlank : primary;
    }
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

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
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNotEquals;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;
import static org.mockito.ArgumentMatchers.any;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.never;
import static org.mockito.Mockito.verify;
import static org.mockito.Mockito.when;

import com.facebook.buck.core.build.execution.context.IsolatedExecutionContext;
import com.facebook.buck.core.filesystems.AbsPath;
import com.facebook.buck.core.filesystems.RelPath;
import com.facebook.buck.jvm.cd.command.kotlin.LanguageVersion;
import com.facebook.buck.jvm.core.BuildTargetValue;
import com.facebook.buck.jvm.java.CompilerOutputPaths;
import com.facebook.buck.jvm.kotlin.cd.analytics.KotlinCDAnalytics;
import com.facebook.buck.jvm.kotlin.cd.analytics.KotlinCDLoggingContext;
import com.facebook.buck.jvm.kotlin.kotlinc.Kotlinc;
import com.facebook.buck.jvm.kotlin.kotlinc.incremental.ClasspathChanges;
import com.facebook.buck.jvm.kotlin.kotlinc.incremental.KotlinSourceChanges;
import com.facebook.buck.jvm.kotlin.kotlinc.incremental.KotlincMode;
import com.facebook.buck.step.StepExecutionResult;
import com.facebook.buck.step.StepExecutionResults;
import com.facebook.buck.util.Verbosity;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.google.common.collect.ImmutableList;
import com.google.common.collect.ImmutableMap;
import com.google.common.collect.ImmutableSortedSet;
import java.io.IOException;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.attribute.PosixFilePermissions;
import java.util.ArrayList;
import java.util.Base64;
import java.util.HashSet;
import java.util.List;
import java.util.Optional;
import java.util.Set;
import java.util.concurrent.Callable;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.regex.Pattern;
import java.util.zip.ZipEntry;
import java.util.zip.ZipOutputStream;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TemporaryFolder;
import org.mockito.ArgumentCaptor;
import org.objectweb.asm.AnnotationVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.FieldVisitor;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

public class RokokoKosabiShadowRunnerTest {

  private static final ObjectMapper OBJECT_MAPPER = new ObjectMapper();

  @Rule public TemporaryFolder temporaryFolder = new TemporaryFolder();

  private static JsonNode telemetry(RokokoKosabiShadowRunner.ShadowResult result)
      throws IOException {
    return decodeTelemetry(result.formatExtras());
  }

  private static JsonNode decodeTelemetry(String extras) throws IOException {
    var match = Pattern.compile(";v2=([A-Za-z0-9+/=]+);").matcher(extras);
    assertTrue(extras, match.find());
    return OBJECT_MAPPER.readTree(Base64.getDecoder().decode(match.group(1)));
  }

  private static String legacyField(String extras, String pattern) {
    var match = Pattern.compile(pattern).matcher(extras);
    assertTrue(extras, match.find());
    return match.group(1);
  }

  private Path writeExecutableScript(String name, String body) throws IOException {
    Path script = temporaryFolder.getRoot().toPath().resolve(name);
    Files.writeString(script, "#!/bin/sh\nset -eu\n" + body + "\n", StandardCharsets.UTF_8);
    Files.setPosixFilePermissions(script, PosixFilePermissions.fromString("rwxr-xr-x"));
    return script;
  }

  private static String argParserSnippet() {
    // Expands a single `@argfile` argument and extracts `-d` and `plugin:buck_deps_tracker:out=`.
    return "OUT_DIR=''\n"
        + "DEP_OUT=''\n"
        + "ARGS_FILE=''\n"
        + "if [ \"$#\" -eq 1 ] && [ \"${1#@}\" != \"$1\" ]; then\n"
        + "  ARGS_FILE=\"${1#@}\"\n"
        + "  set -- $(cat \"$ARGS_FILE\")\n"
        + "fi\n"
        + "while [ \"$#\" -gt 0 ]; do\n"
        + "  case \"$1\" in\n"
        + "    -d) OUT_DIR=\"$2\"; shift 2 ;;\n"
        + "    -P)\n"
        + "      case \"$2\" in\n"
        + "        plugin:buck_deps_tracker:out=*)"
        + " DEP_OUT=\"${2#plugin:buck_deps_tracker:out=}\" ;;\n"
        + "      esac\n"
        + "      shift 2 ;;\n"
        + "    *) shift ;;\n"
        + "  esac\n"
        + "done\n";
  }

  @Test
  public void exactMatchAndSupersetClassUsageReportsExactAndCleansTempDir() throws IOException {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path kotlincOut = root.resolve("abi_out").getPath();
    Files.createDirectories(kotlincOut.resolve("com/example"));
    Files.createDirectories(kotlincOut.resolve("META-INF"));
    Files.write(kotlincOut.resolve("com/example/Foo.class"), new byte[] {1, 2, 3, 4});
    Files.write(kotlincOut.resolve("META-INF/example.kotlin_module"), new byte[] {9, 8, 7});

    Path depJar = root.resolve("libs/dep.jar").getPath();
    Files.createDirectories(depJar.getParent());
    Files.write(depJar, new byte[] {0});
    Path stubsJar = root.resolve("build-out/__example_stubgen_stubs.jar").getPath();
    Files.createDirectories(stubsJar.getParent());
    Files.write(stubsJar, new byte[] {0});

    Path srcKt = root.resolve("src/Foo.kt").getPath();
    Files.createDirectories(srcKt.getParent());
    Files.writeString(srcKt, "package com.example\nclass Foo\n", StandardCharsets.UTF_8);

    RelPath reportDir = RelPath.get("reports");
    Path kotlincDepFile = root.resolve(getKotlinTempDepFilePath(reportDir)).getPath();
    Files.createDirectories(kotlincDepFile.getParent());
    String expectedUri = "jar:file://" + depJar.toRealPath() + "!/com/dep/A.class";
    String extraUri = "jar:file://" + depJar.toRealPath() + "!/com/dep/Extra.class";
    String stubUri = "jar:file://" + stubsJar.toRealPath() + "!/com/stub/S.class";
    Files.write(
        kotlincDepFile,
        ImmutableList.of(
            expectedUri,
            stubUri,
            "jrt:/java.base/java/lang/Object.class",
            "jar:file:///jdk/rt.jar!/modules/java.base/java/lang/String.class"),
        StandardCharsets.UTF_8);

    Path tempDirRecord = root.resolve("recorded_temp_dir.txt").getPath();
    Path fakeBin =
        writeExecutableScript(
            "fake_kosabi_exact.sh",
            argParserSnippet()
                + "dirname \"$OUT_DIR\" > \""
                + tempDirRecord
                + "\"\n"
                + "mkdir -p \"$OUT_DIR/com/example\" \"$OUT_DIR/META-INF\"\n"
                + "cp \""
                + kotlincOut.resolve("com/example/Foo.class")
                + "\" \"$OUT_DIR/com/example/Foo.class\"\n"
                + "cp \""
                + kotlincOut.resolve("META-INF/example.kotlin_module")
                + "\" \"$OUT_DIR/META-INF/example.kotlin_module\"\n"
                + "printf '%s\\n%s\\n' '"
                + expectedUri
                + "' '"
                + extraUri
                + "' > \"$DEP_OUT\"");

    RokokoKosabiShadowRunner runner = new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk");
    RokokoKosabiShadowRunner.ShadowResult result =
        runner.run(
            new RokokoKosabiShadowRunner.ShadowRequest(
                AbsPath.of(fakeBin),
                root,
                Paths.get("abi_out"),
                ImmutableSortedSet.orderedBy(RelPath.comparator())
                    .add(RelPath.get("src/Foo.kt"))
                    .add(RelPath.get("build-out/__example_stubgen_stubs_zip__/stubs.src.zip"))
                    .build(),
                ImmutableList.of(AbsPath.of(depJar), AbsPath.of(stubsJar)),
                ImmutableList.of("-module-name", "example", "-no-stdlib"),
                new LanguageVersion("2.4"),
                ImmutableList.of("preserveDeclarationOrder=false"),
                false,
                true,
                Optional.of(root.resolve("dep-tracker.jar")),
                reportDir));

    assertEquals(RokokoKosabiShadowRunner.Status.EXACT, result.getStatus());
    assertEquals("", result.getRefusal());
    assertEquals("", result.getDiff());
    assertTrue(result.formatExtras().startsWith("status=EXACT;nk_ms="));
    assertTrue(result.formatExtras().endsWith(";refusal=;diff="));
    JsonNode typed = telemetry(result);
    assertEquals("exact", typed.path("status").asText());
    assertTrue(typed.path("class_usage").booleanValue());
    assertTrue(typed.path("mismatch_kind").isNull());

    // Verify temp directory was cleaned up in finally.
    Path recordedTempDir = Paths.get(Files.readString(tempDirRecord).trim());
    assertFalse("Temp dir should be deleted after run", Files.exists(recordedTempDir));
  }

  private static byte[] buildSampleClass(
      int classAccess,
      String methodDesc,
      int fieldConstValue,
      String metadataD1,
      String runtimeAnnValue,
      boolean addUnusedCpAndReorderMetadata,
      boolean differentStubBody) {
    ClassWriter cw = new ClassWriter(0);
    if (addUnusedCpAndReorderMetadata) {
      // Shift constant-pool slot numbering/count without changing class ABI.
      cw.newUTF8("unused_cp_entry_for_constant_pool_ordering_test");
      cw.newClass("com/example/UnusedCpOnlyRef");
    }
    cw.visit(
        Opcodes.V11,
        classAccess,
        "com/example/Foo",
        null,
        "java/lang/Object",
        new String[] {"java/io/Serializable"});
    if (addUnusedCpAndReorderMetadata) {
      cw.visitSource("Foo.kt", null);
    }

    AnnotationVisitor meta = cw.visitAnnotation("Lkotlin/Metadata;", true);
    if (addUnusedCpAndReorderMetadata) {
      // Same @kotlin.Metadata fields in a different element-value order.
      meta.visit("xi", 48);
      meta.visit("k", 1);
      AnnotationVisitor d2 = meta.visitArray("d2");
      d2.visit(null, "Lcom/example/Foo;");
      d2.visitEnd();
      AnnotationVisitor d1 = meta.visitArray("d1");
      d1.visit(null, metadataD1);
      d1.visitEnd();
      meta.visit("mv", new int[] {2, 4, 0});
    } else {
      meta.visit("mv", new int[] {2, 4, 0});
      meta.visit("k", 1);
      meta.visit("xi", 48);
      AnnotationVisitor d1 = meta.visitArray("d1");
      d1.visit(null, metadataD1);
      d1.visitEnd();
      AnnotationVisitor d2 = meta.visitArray("d2");
      d2.visit(null, "Lcom/example/Foo;");
      d2.visitEnd();
    }
    meta.visitEnd();

    AnnotationVisitor ann = cw.visitAnnotation("Lcom/example/Tag;", true);
    ann.visit("value", runtimeAnnValue);
    ann.visitEnd();

    FieldVisitor fv =
        cw.visitField(
            Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC | Opcodes.ACC_FINAL,
            "ANSWER",
            "I",
            null,
            fieldConstValue);
    fv.visitEnd();

    MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC, "compute", methodDesc, null, null);
    mv.visitParameter("x", Opcodes.ACC_FINAL);
    mv.visitCode();
    if (differentStubBody) {
      mv.visitInsn(Opcodes.ACONST_NULL);
      mv.visitInsn(Opcodes.ATHROW);
      mv.visitMaxs(1, 2);
    } else {
      mv.visitInsn(Opcodes.ICONST_0);
      mv.visitInsn(Opcodes.IRETURN);
      mv.visitMaxs(1, 2);
    }
    mv.visitEnd();

    cw.visitEnd();
    return cw.toByteArray();
  }

  /**
   * Falsifier (a1): two .class files differing ONLY in constant-pool ordering, unused CP entries,
   * metadata key ordering, SourceFile debug attribute, and stub Code bodies must score EXACT.
   */
  @Test
  public void falsifierConstantPoolOrderingAndUnusedEntriesScoreExact() throws IOException {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path kotlincOut = root.resolve("abi_out").getPath();
    Files.createDirectories(kotlincOut.resolve("com/example"));
    Files.createDirectories(kotlincOut.resolve("META-INF"));

    byte[] kotlincClass =
        buildSampleClass(
            Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL | Opcodes.ACC_SUPER,
            "(I)I",
            42,
            "d1_payload",
            "v1",
            false,
            false);
    byte[] nkClass =
        buildSampleClass(
            Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL | Opcodes.ACC_SUPER,
            "(I)I",
            42,
            "d1_payload",
            "v1",
            true,
            true);

    Path expectedFile = kotlincOut.resolve("com/example/Foo.class");
    Path nkClassFile = root.resolve("nk_reordered.class").getPath();
    Files.write(expectedFile, kotlincClass);
    Files.write(nkClassFile, nkClass);
    Files.write(kotlincOut.resolve("META-INF/example.kotlin_module"), new byte[] {1, 2, 3});

    // Confirm raw bytes actually differ (at constant_pool_count offset 9).
    assertTrue(
        "Raw .class bytes must differ to exercise semantic ABI fallback",
        Files.mismatch(expectedFile, nkClassFile) != -1L);

    Path fakeBin =
        writeExecutableScript(
            "fake_kosabi_reordered_cp.sh",
            argParserSnippet()
                + "mkdir -p \"$OUT_DIR/com/example\" \"$OUT_DIR/META-INF\"\n"
                + "cp \""
                + nkClassFile
                + "\" \"$OUT_DIR/com/example/Foo.class\"\n"
                + "cp \""
                + kotlincOut.resolve("META-INF/example.kotlin_module")
                + "\" \"$OUT_DIR/META-INF/example.kotlin_module\"");

    RokokoKosabiShadowRunner runner = new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk");
    RokokoKosabiShadowRunner.ShadowResult result =
        runner.run(
            new RokokoKosabiShadowRunner.ShadowRequest(
                AbsPath.of(fakeBin),
                root,
                Paths.get("abi_out"),
                ImmutableSortedSet.orderedBy(RelPath.comparator())
                    .add(RelPath.get("src/Foo.kt"))
                    .build(),
                ImmutableList.of(),
                ImmutableList.of("-module-name", "example", "-no-stdlib"),
                new LanguageVersion("2.4"),
                ImmutableList.of(),
                false,
                false,
                Optional.empty(),
                RelPath.get("reports")));

    assertEquals(
        "Expected EXACT for constant-pool-only difference, got diff: " + result.getDiff(),
        RokokoKosabiShadowRunner.Status.EXACT,
        result.getStatus());
    assertEquals("", result.getDiff());
  }

  /**
   * Falsifier (a2): real semantic ABI diffs (access flag, method signature, field
   * constant, @Metadata, annotation value, or corrupt .class) must score MISMATCH naming the
   * differing facet.
   */
  @Test
  public void falsifierRealSemanticAbiDiffsReportMismatchWithExactFacet() throws IOException {
    Path baseDir = temporaryFolder.newFolder("abi_semantic_base").toPath();
    Path expectedClass = baseDir.resolve("expected.class");
    Files.write(
        expectedClass,
        buildSampleClass(
            Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL | Opcodes.ACC_SUPER,
            "(I)I",
            42,
            "d1_payload",
            "v1",
            false,
            false));

    // 1. Access flag diff (ACC_FINAL dropped)
    Path accessDiff = baseDir.resolve("access.class");
    Files.write(
        accessDiff,
        buildSampleClass(
            Opcodes.ACC_PUBLIC | Opcodes.ACC_SUPER, "(I)I", 42, "d1_payload", "v1", false, false));
    assertEquals("access", RokokoKosabiShadowRunner.compareClassFileAbi(expectedClass, accessDiff));

    // 2. Method signature / descriptor diff
    Path methodDiff = baseDir.resolve("method.class");
    Files.write(
        methodDiff,
        buildSampleClass(
            Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL | Opcodes.ACC_SUPER,
            "(J)I",
            42,
            "d1_payload",
            "v1",
            false,
            false));
    assertEquals(
        "missing_method:compute(I)I",
        RokokoKosabiShadowRunner.compareClassFileAbi(expectedClass, methodDiff));

    // 3. Field ConstantValue diff (42 -> 43)
    Path fieldDiff = baseDir.resolve("field.class");
    Files.write(
        fieldDiff,
        buildSampleClass(
            Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL | Opcodes.ACC_SUPER,
            "(I)I",
            43,
            "d1_payload",
            "v1",
            false,
            false));
    assertEquals(
        "field:ANSWER:I(value)",
        RokokoKosabiShadowRunner.compareClassFileAbi(expectedClass, fieldDiff));

    // 4. @kotlin.Metadata diff
    Path metadataDiff = baseDir.resolve("metadata.class");
    Files.write(
        metadataDiff,
        buildSampleClass(
            Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL | Opcodes.ACC_SUPER,
            "(I)I",
            42,
            "d1_mutated",
            "v1",
            false,
            false));
    assertEquals(
        "metadata", RokokoKosabiShadowRunner.compareClassFileAbi(expectedClass, metadataDiff));

    // 5. Runtime annotation value diff
    Path annDiff = baseDir.resolve("ann.class");
    Files.write(
        annDiff,
        buildSampleClass(
            Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL | Opcodes.ACC_SUPER,
            "(I)I",
            42,
            "d1_payload",
            "v2",
            false,
            false));
    assertEquals("visAnn", RokokoKosabiShadowRunner.compareClassFileAbi(expectedClass, annDiff));

    // 6. Corrupt .class bytes -> parse_error (MISMATCH via full runner)
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path kotlincOut = root.resolve("abi_out_corrupt").getPath();
    Files.createDirectories(kotlincOut.resolve("com/example"));
    Files.write(kotlincOut.resolve("com/example/Foo.class"), Files.readAllBytes(expectedClass));

    Path fakeBin =
        writeExecutableScript(
            "fake_kosabi_field_diff.sh",
            argParserSnippet()
                + "mkdir -p \"$OUT_DIR/com/example\"\n"
                + "cp \""
                + fieldDiff
                + "\" \"$OUT_DIR/com/example/Foo.class\"");

    RokokoKosabiShadowRunner runner = new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk");
    RokokoKosabiShadowRunner.ShadowResult result =
        runner.run(
            new RokokoKosabiShadowRunner.ShadowRequest(
                AbsPath.of(fakeBin),
                root,
                Paths.get("abi_out_corrupt"),
                ImmutableSortedSet.orderedBy(RelPath.comparator())
                    .add(RelPath.get("src/Foo.kt"))
                    .build(),
                ImmutableList.of(),
                ImmutableList.of("-module-name", "example", "-no-stdlib"),
                new LanguageVersion("2.4"),
                ImmutableList.of(),
                false,
                false,
                Optional.empty(),
                RelPath.get("reports")));

    assertEquals(RokokoKosabiShadowRunner.Status.MISMATCH, result.getStatus());
    assertTrue(
        "Expected exact field diff in summary, got: " + result.getDiff(),
        result.getDiff().contains("changed=1(com/example/Foo.class:field:ANSWER:I(value))"));
    assertTrue(result.formatExtras().startsWith("status=MISMATCH;"));
    assertEquals("mismatch", telemetry(result).path("status").asText());
    assertEquals("abi", telemetry(result).path("mismatch_kind").asText());
    assertEquals(result.getDiff(), legacyField(result.formatExtras(), "diff=(.*)"));

    Path corruptClass = baseDir.resolve("corrupt.class");
    Files.write(corruptClass, new byte[] {10, 20, 31, 40});
    assertEquals(
        "parse_error", RokokoKosabiShadowRunner.compareClassFileAbi(expectedClass, corruptClass));
  }

  /** Falsifier (a3): a 1-byte mutation in .kotlin_module or missing/extra .class -> MISMATCH. */
  @Test
  public void compareAbiOutputsDetectsKotlinModuleMutationAndMissingExtraEntries()
      throws IOException {
    Path kotlincOut = temporaryFolder.newFolder("kotlinc_out").toPath();
    Path nkOut = temporaryFolder.newFolder("nk_out").toPath();
    Files.createDirectories(kotlincOut.resolve("META-INF"));
    Files.createDirectories(nkOut.resolve("META-INF"));
    Files.write(kotlincOut.resolve("META-INF/m.kotlin_module"), new byte[] {1, 2, 3});
    Files.write(nkOut.resolve("META-INF/m.kotlin_module"), new byte[] {1, 9, 3});
    Files.write(kotlincOut.resolve("Missing.class"), new byte[] {1});
    Files.write(nkOut.resolve("Extra.class"), new byte[] {2});

    String diff = RokokoKosabiShadowRunner.compareAbiOutputs(kotlincOut, nkOut);
    assertTrue(diff, diff.contains("missing=1(Missing.class)"));
    assertTrue(diff, diff.contains("extra=1(Extra.class)"));
    assertTrue(diff, diff.contains("changed=1(META-INF/m.kotlin_module@1)"));
  }

  /** Falsifier (b): dropping a class-usage URI from NK's dep-file must be reported as MISMATCH. */
  @Test
  public void falsifierDroppedClassUsageUriReportsMismatch() throws IOException {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path kotlincOut = root.resolve("abi_out").getPath();
    Files.createDirectories(kotlincOut.resolve("com/example"));
    Files.write(kotlincOut.resolve("com/example/Foo.class"), new byte[] {1, 2, 3});

    Path depJar = root.resolve("libs/dep.jar").getPath();
    Files.createDirectories(depJar.getParent());
    Files.write(depJar, new byte[] {0});

    RelPath reportDir = RelPath.get("reports");
    Path kotlincDepFile = root.resolve(getKotlinTempDepFilePath(reportDir)).getPath();
    Files.createDirectories(kotlincDepFile.getParent());
    String uriA = "jar:file://" + depJar.toRealPath() + "!/com/dep/A.class";
    String uriB = "jar:file://" + depJar.toRealPath() + "!/com/dep/B.class";
    Files.write(kotlincDepFile, ImmutableList.of(uriA, uriB), StandardCharsets.UTF_8);

    // Fake binary writes exact .class bytes, but drops uriB from its class-usage dep file.
    Path fakeBin =
        writeExecutableScript(
            "fake_kosabi_drop_uri.sh",
            argParserSnippet()
                + "mkdir -p \"$OUT_DIR/com/example\"\n"
                + "cp \""
                + kotlincOut.resolve("com/example/Foo.class")
                + "\" \"$OUT_DIR/com/example/Foo.class\"\n"
                + "printf '%s\\n' '"
                + uriA
                + "' > \"$DEP_OUT\"");

    RokokoKosabiShadowRunner runner = new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk");
    var request =
        new RokokoKosabiShadowRunner.ShadowRequest(
            AbsPath.of(fakeBin),
            root,
            Paths.get("abi_out"),
            ImmutableSortedSet.orderedBy(RelPath.comparator())
                .add(RelPath.get("src/Foo.kt"))
                .build(),
            ImmutableList.of(AbsPath.of(depJar)),
            ImmutableList.of("-module-name", "example", "-no-stdlib"),
            new LanguageVersion("2.5"),
            ImmutableList.of(),
            false,
            true,
            Optional.of(root.resolve("dep-tracker.jar")),
            reportDir,
            "2.5.0");
    var result = runner.run(request);

    assertEquals(RokokoKosabiShadowRunner.Status.MISMATCH, result.getStatus());
    assertTrue(
        "Expected dropped class-usage URI mismatch, got: " + result.getDiff(),
        result.getDiff().contains("usage_missing=1(")
            && result.getDiff().contains("com/dep/B.class"));
    assertEquals("class_usage", telemetry(result).path("mismatch_kind").asText());

    Files.write(kotlincOut.resolve("com/example/Missing.class"), new byte[] {1});
    var combined = runner.run(request);
    assertEquals("abi_and_class_usage", telemetry(combined).path("mismatch_kind").asText());
    assertLegacyDashboardParsing(combined, "MISMATCH");
  }

  @Test
  public void refusalExitCodeOneReportsRefusedAndSanitizesSpecialChars() throws IOException {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path fakeBin =
        writeExecutableScript(
            "fake_kosabi_refuse.sh",
            "printf '%s\\n' 'warning: skipped flag' >&2\n"
                + "printf '%s\\n' 'error: unsupported \"feature\"; path=a\\b' >&2\n"
                + "exit 1");

    RokokoKosabiShadowRunner runner = new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk");
    RokokoKosabiShadowRunner.ShadowResult result =
        runner.run(
            new RokokoKosabiShadowRunner.ShadowRequest(
                AbsPath.of(fakeBin),
                root,
                Paths.get("abi_out"),
                ImmutableSortedSet.orderedBy(RelPath.comparator())
                    .add(RelPath.get("src/Foo.kt"))
                    .build(),
                ImmutableList.of(),
                ImmutableList.of(),
                new LanguageVersion("2.4"),
                ImmutableList.of(),
                false,
                false,
                Optional.empty(),
                RelPath.get("reports")));

    assertEquals(RokokoKosabiShadowRunner.Status.REFUSED, result.getStatus());
    assertEquals("unsupported 'feature', path=a/b", result.getRefusal());
    assertEquals(result.getRefusal(), legacyField(result.formatExtras(), "refusal=([^;]*)"));
    assertEquals("error", telemetry(result).path("status").asText());
    assertEquals(1, telemetry(result).path("exit_code").intValue());
  }

  @Test
  public void structuredRefusalExitCodeThreeReportsRefusedAndExitTwoReportsError()
      throws IOException {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path refuseExit3 =
        writeExecutableScript(
            "fake_kosabi_refuse_3.sh",
            "printf '%s\\n' 'error: not supported by the native ABI yet: inline fun' >&2\nexit 3");
    Path refuseExit3Silent = writeExecutableScript("fake_kosabi_refuse_3_silent.sh", "exit 3");
    Path internalErrExit2 =
        writeExecutableScript(
            "fake_kosabi_internal_2.sh",
            "printf '%s\\n' 'error: internal error in kosabi' >&2\nexit 2");

    RokokoKosabiShadowRunner runner = new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk");
    RokokoKosabiShadowRunner.ShadowResult res3 =
        runner.run(
            new RokokoKosabiShadowRunner.ShadowRequest(
                AbsPath.of(refuseExit3),
                root,
                Paths.get("abi_out"),
                ImmutableSortedSet.orderedBy(RelPath.comparator())
                    .add(RelPath.get("src/Foo.kt"))
                    .build(),
                ImmutableList.of(),
                ImmutableList.of(),
                new LanguageVersion("2.4"),
                ImmutableList.of(),
                false,
                false,
                Optional.empty(),
                RelPath.get("reports")));
    assertEquals(RokokoKosabiShadowRunner.Status.REFUSED, res3.getStatus());
    assertEquals("not supported by the native ABI yet: inline fun", res3.getRefusal());
    assertEquals("refused", telemetry(res3).path("status").asText());
    assertEquals("unsupported", telemetry(res3).path("refusal_code").asText());

    RokokoKosabiShadowRunner.ShadowResult res3Silent =
        runner.run(
            new RokokoKosabiShadowRunner.ShadowRequest(
                AbsPath.of(refuseExit3Silent),
                root,
                Paths.get("abi_out"),
                ImmutableSortedSet.orderedBy(RelPath.comparator())
                    .add(RelPath.get("src/Foo.kt"))
                    .build(),
                ImmutableList.of(),
                ImmutableList.of(),
                new LanguageVersion("2.4"),
                ImmutableList.of(),
                false,
                false,
                Optional.empty(),
                RelPath.get("reports")));
    assertEquals(RokokoKosabiShadowRunner.Status.REFUSED, res3Silent.getStatus());
    assertEquals("exit=3", res3Silent.getRefusal());

    RokokoKosabiShadowRunner.ShadowResult res2 =
        runner.run(
            new RokokoKosabiShadowRunner.ShadowRequest(
                AbsPath.of(internalErrExit2),
                root,
                Paths.get("abi_out"),
                ImmutableSortedSet.orderedBy(RelPath.comparator())
                    .add(RelPath.get("src/Foo.kt"))
                    .build(),
                ImmutableList.of(),
                ImmutableList.of(),
                new LanguageVersion("2.4"),
                ImmutableList.of(),
                false,
                false,
                Optional.empty(),
                RelPath.get("reports")));
    assertEquals(RokokoKosabiShadowRunner.Status.ERROR, res2.getStatus());
    assertEquals("exit=2: internal error in kosabi", res2.getRefusal());
  }

  /**
   * Falsifier (c): crash (exit 139), timeout, and unexpected Throwable are all caught cleanly
   * without failing KotlincStep, and still log RokokoKosabiShadow to KotlinCDAnalytics.
   */
  @Test
  public void falsifierCrashTimeoutAndThrowableNeverFailKotlincStep() throws Exception {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path crashBin =
        writeExecutableScript("fake_kosabi_crash.sh", "printf '%s\\n' 'segfault' >&2\nexit 139");
    Path slowBin = writeExecutableScript("fake_kosabi_slow.sh", "sleep 10");

    // 1. Subprocess crash -> KotlincStep succeeds, logs status=ERROR
    String crashExtras =
        executeSourceOnlyKotlincStepWithShadow(
            root,
            AbsPath.of(crashBin),
            new RokokoKosabiShadowRunner(5_000L, () -> "/fake/jdk"),
            true);
    assertNotNull(crashExtras);
    assertTrue(
        "Expected status=ERROR, got: " + crashExtras, crashExtras.startsWith("status=ERROR;"));
    assertTrue(
        "Expected exit=139 in refusal, got: " + crashExtras, crashExtras.contains("exit=139"));

    // 2. Subprocess timeout -> KotlincStep succeeds, logs status=TIMEOUT
    String timeoutExtras =
        executeSourceOnlyKotlincStepWithShadow(
            root, AbsPath.of(slowBin), new RokokoKosabiShadowRunner(150L, () -> "/fake/jdk"), true);
    assertNotNull(timeoutExtras);
    assertTrue(
        "Expected status=TIMEOUT, got: " + timeoutExtras,
        timeoutExtras.startsWith("status=TIMEOUT;"));

    // 3. Unexpected Error (Throwable) from runner -> KotlincStep still succeeds, logs status=ERROR
    RokokoKosabiShadowRunner throwingRunner = mock(RokokoKosabiShadowRunner.class);
    when(throwingRunner.run(any())).thenThrow(new AssertionError("boom"));
    String throwableExtras =
        executeSourceOnlyKotlincStepWithShadow(root, AbsPath.of(crashBin), throwingRunner, true);
    assertNotNull(throwableExtras);
    assertTrue(
        "Expected status=ERROR for Throwable, got: " + throwableExtras,
        throwableExtras.startsWith("status=ERROR;")
            && throwableExtras.contains("AssertionError: boom"));
  }

  private String executeSourceOnlyKotlincStepWithShadow(
      AbsPath root, AbsPath rokokoKosabiBin, RokokoKosabiShadowRunner runner, boolean isReWorker)
      throws Exception {
    BuildTargetValue rule = mock(BuildTargetValue.class);
    when(rule.isSourceOnlyAbi()).thenReturn(true);
    when(rule.getFullyQualifiedName()).thenReturn("fbsource//fbandroid/libraries/bloks-codegen:t");

    IsolatedExecutionContext context = mock(IsolatedExecutionContext.class);
    when(context.getRuleCellRoot()).thenReturn(root);
    when(context.getVerbosity()).thenReturn(Verbosity.STANDARD_INFORMATION);
    when(context.createSubContext(any(), any(), any())).thenReturn(context);

    CompilerOutputPaths outputPaths = mock(CompilerOutputPaths.class);
    when(outputPaths.getWorkingDirectory()).thenReturn(RelPath.get("work"));

    Kotlinc kotlinc = mock(Kotlinc.class);
    // Simulate K2 Kosabi expected early-termination exit code (2) -> translated to SUCCESS (0).
    when(kotlinc.buildWithClasspath(
            any(), any(), any(), any(), any(), any(), any(), any(), any(), any(), any(), any()))
        .thenReturn(2);

    KotlinCDAnalytics analytics = mock(KotlinCDAnalytics.class);
    KotlincStep step =
        new KotlincStep(
            rule,
            Paths.get("abi_out"),
            ImmutableSortedSet.orderedBy(RelPath.comparator())
                .add(RelPath.get("src/Foo.kt"))
                .build(),
            Paths.get("sources.list"),
            ImmutableList.of(),
            ImmutableList.of(),
            RelPath.get("reports"),
            kotlinc,
            ImmutableList.of("-module-name", "t", "-no-stdlib"),
            ImmutableList.of("-verbose"),
            outputPaths,
            false,
            RelPath.get("build-out"),
            ImmutableMap.of(
                KosabiConfig.PROPERTY_KOSABI_JVM_ABI_GEN_K2_PLUGIN,
                root.resolve("k2-jvm-abi-gen.jar"),
                KosabiConfig.PROPERTY_ROKOKO_KOSABI_BIN,
                rokokoKosabiBin),
            null,
            ImmutableList.of(),
            ImmutableList.of(),
            ImmutableList.of(),
            ImmutableList.of(),
            false,
            ImmutableList.of(),
            Optional.empty(),
            KotlincMode.NonIncremental.INSTANCE,
            analytics,
            new LanguageVersion("2.4"),
            true,
            false,
            "off",
            ImmutableList.of("preserveDeclarationOrder=false"),
            false,
            () -> isReWorker,
            runner);

    StepExecutionResult result = step.executeIsolatedStep(context);
    assertEquals(StepExecutionResults.SUCCESS_EXIT_CODE, result.getExitCode());

    ArgumentCaptor<KotlinCDLoggingContext> captor =
        ArgumentCaptor.forClass(KotlinCDLoggingContext.class);
    verify(analytics).log(captor.capture());
    List<String> shadowExtras =
        captor.getValue().getExtras().get(RokokoKosabiShadowRunner.EXTRAS_KEY);
    return shadowExtras == null || shadowExtras.isEmpty() ? null : shadowExtras.get(0);
  }

  @Test
  public void buildArgumentsStripsStubsAndAddsCertifiedOptions() throws IOException {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    AbsPath depJar = root.resolve("libs/dep.jar");
    AbsPath stubsJar = root.resolve("build-out/__my_target_stubgen_stubs.jar");
    AbsPath depTracker = root.resolve("plugins/dep-tracker.jar");

    ImmutableList<AbsPath> filteredCp =
        RokokoKosabiShadowRunner.filterCompilationClasspath(ImmutableList.of(depJar, stubsJar));
    assertEquals(ImmutableList.of(depJar), filteredCp);

    RokokoKosabiShadowRunner.PreparedSources preparedSources =
        RokokoKosabiShadowRunner.prepareSourceFiles(
            root,
            ImmutableSortedSet.orderedBy(RelPath.comparator())
                .add(RelPath.get("src/A.kt"))
                .add(RelPath.get("build-out/__my_target_stubgen_stubs_zip__/stubs.src.zip"))
                .build(),
            root.resolve("extract").getPath());
    ImmutableList<Path> filteredSources = preparedSources.kotlinSources;
    assertEquals(ImmutableList.of(root.resolve("src/A.kt").getPath()), filteredSources);
    assertEquals(ImmutableList.of(), preparedSources.javaSources);

    RokokoKosabiShadowRunner.ShadowRequest request =
        new RokokoKosabiShadowRunner.ShadowRequest(
            root.resolve("rokoko_kosabi"),
            root,
            Paths.get("abi_out"),
            ImmutableSortedSet.orderedBy(RelPath.comparator()).add(RelPath.get("src/A.kt")).build(),
            ImmutableList.of(depJar, stubsJar),
            ImmutableList.of(
                "",
                "-verbose",
                "-Xplugin=/plugins/compose-compiler-plugin.jar",
                "-module-name",
                "m",
                "-no-stdlib"),
            new LanguageVersion("2.4"),
            ImmutableList.of("preserveDeclarationOrder=false", "skipNonAbiBodies=false"),
            true,
            true,
            Optional.of(depTracker),
            RelPath.get("reports"));

    ImmutableList<String> args =
        RokokoKosabiShadowRunner.buildArguments(
            request,
            filteredCp,
            filteredSources,
            root.resolve("nk_out").getPath(),
            root.resolve("nk-usage.txt").getPath(),
            "/usr/jdk25");

    assertFalse(args.contains("-verbose"));
    assertFalse(args.stream().anyMatch(a -> a.contains("_stubgen_stubs.jar")));
    assertFalse(args.stream().anyMatch(a -> a.contains("stubs.src.zip")));
    assertTrue(args.contains("plugin:com.facebook.k2.jvm.abi.gen:skipNonAbiBodies=false"));
    assertTrue(args.contains(RokokoKosabiShadowRunner.KOTLINC_VERSION_OPTION));
    assertTrue(args.contains(RokokoKosabiShadowRunner.CERTIFY_LV24_OPTION));
    // Compose -Xplugin= already activates Compose ABI emulation in rokoko-kosabi; emitting
    // enableComposeAbiEmulation alongside it triggers ComposeArgumentError::Repeated.
    assertFalse(args.contains(RokokoKosabiShadowRunner.COMPOSE_ABI_EMULATION_OPTION));
    assertFalse(args.stream().anyMatch(a -> a.contains("enableComposeAbiEmulation")));
    assertTrue(args.contains("plugin:com.facebook.k2.jvm.abi.gen:preserveDeclarationOrder=false"));
    assertTrue(args.contains("-jdk-home"));
    assertTrue(args.contains("/usr/jdk25"));
    assertTrue(args.contains("-language-version=2.4"));
    assertTrue(args.contains("-Xplugin=" + depTracker));
    assertTrue(args.contains("plugin:buck_deps_tracker:out=" + root.resolve("nk-usage.txt")));
  }

  @Test
  public void buildArgumentsForwardsAllAbiGenOptionsAndExcludesShadowMarkers() {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    ImmutableList<Path> filteredSources = ImmutableList.of(root.resolve("src/A.kt").getPath());

    RokokoKosabiShadowRunner.ShadowRequest request =
        new RokokoKosabiShadowRunner.ShadowRequest(
            root.resolve("rokoko_kosabi"),
            root,
            Paths.get("abi_out"),
            ImmutableSortedSet.orderedBy(RelPath.comparator()).add(RelPath.get("src/A.kt")).build(),
            ImmutableList.of(),
            ImmutableList.of("-module-name", "m", "-no-stdlib"),
            new LanguageVersion("2.4"),
            ImmutableList.of(
                "preserveDeclarationOrder=false",
                "composableInlineBodies=true",
                "serializationLowering=true",
                "unknownReturnValueStatus=resolved",
                "enableComposeAbiEmulation=true",
                "rokoko_kosabi_bin=/tmp/nk",
                "rokoko_stubgen_so=/tmp/libstubgen.so",
                "outputDir=/tmp/other",
                "kotlincVersion=2.3.21",
                "certifyLanguageVersion24=false"),
            true,
            false,
            Optional.empty(),
            RelPath.get("reports"));

    ImmutableList<String> args =
        RokokoKosabiShadowRunner.buildArguments(
            request,
            ImmutableList.of(),
            filteredSources,
            root.resolve("nk_out").getPath(),
            null,
            null);

    assertTrue(args.contains("plugin:com.facebook.k2.jvm.abi.gen:preserveDeclarationOrder=false"));
    assertTrue(args.contains("plugin:com.facebook.k2.jvm.abi.gen:composableInlineBodies=true"));
    assertTrue(args.contains("plugin:com.facebook.k2.jvm.abi.gen:serializationLowering=true"));
    assertTrue(
        args.contains("plugin:com.facebook.k2.jvm.abi.gen:unknownReturnValueStatus=resolved"));
    assertEquals(
        "enableComposeAbiEmulation must not be duplicated",
        1,
        args.stream()
            .filter(RokokoKosabiShadowRunner.COMPOSE_ABI_EMULATION_OPTION::equals)
            .count());
    assertFalse(args.stream().anyMatch(a -> a.contains("rokoko_kosabi_bin")));
    assertFalse(args.stream().anyMatch(a -> a.contains("rokoko_stubgen_so")));
    assertFalse(args.stream().anyMatch(a -> a.contains("outputDir=")));
    assertFalse(args.stream().anyMatch(a -> a.contains("kotlincVersion=2.3.21")));
    assertFalse(args.stream().anyMatch(a -> a.contains("certifyLanguageVersion24=false")));

    // When extraArguments carries Compose -Xplugin=, enableComposeAbiEmulation must be omitted
    // even if both request.enableComposeAbiEmulation and kosabiJvmAbiGenOptions set it.
    RokokoKosabiShadowRunner.ShadowRequest composeWithPlugin =
        new RokokoKosabiShadowRunner.ShadowRequest(
            root.resolve("rokoko_kosabi"),
            root,
            Paths.get("abi_out"),
            ImmutableSortedSet.orderedBy(RelPath.comparator()).add(RelPath.get("src/A.kt")).build(),
            ImmutableList.of(),
            ImmutableList.of(
                "-Xplugin=/plugins/kotlin-compose-compiler-plugin-embeddable-2.4.21.jar",
                "-module-name",
                "m",
                "-no-stdlib"),
            new LanguageVersion("2.4"),
            ImmutableList.of("composableInlineBodies=true", "enableComposeAbiEmulation=true"),
            true,
            false,
            Optional.empty(),
            RelPath.get("reports"));
    ImmutableList<String> composeArgs =
        RokokoKosabiShadowRunner.buildArguments(
            composeWithPlugin,
            ImmutableList.of(),
            filteredSources,
            root.resolve("nk_out").getPath(),
            null,
            null);
    assertTrue(
        composeArgs.contains("plugin:com.facebook.k2.jvm.abi.gen:composableInlineBodies=true"));
    assertFalse(composeArgs.stream().anyMatch(a -> a.contains("enableComposeAbiEmulation")));
  }

  @Test
  public void kotlincStepForwardsAdditionalAbiGenFlagsToShadowRunner() throws Exception {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    AbsPath bin = root.resolve("rokoko_kosabi");
    BuildTargetValue rule = mock(BuildTargetValue.class);
    when(rule.isSourceOnlyAbi()).thenReturn(true);
    when(rule.getFullyQualifiedName()).thenReturn("fbsource//fbandroid/java/com/meta/puffling:ui");
    IsolatedExecutionContext context = mock(IsolatedExecutionContext.class);
    when(context.getRuleCellRoot()).thenReturn(root);
    when(context.getVerbosity()).thenReturn(Verbosity.STANDARD_INFORMATION);
    when(context.createSubContext(any(), any(), any())).thenReturn(context);
    CompilerOutputPaths outputPaths = mock(CompilerOutputPaths.class);
    when(outputPaths.getWorkingDirectory()).thenReturn(RelPath.get("work"));
    Kotlinc kotlinc = mock(Kotlinc.class);
    when(kotlinc.buildWithClasspath(
            any(), any(), any(), any(), any(), any(), any(), any(), any(), any(), any(), any()))
        .thenReturn(0);
    RokokoKosabiShadowRunner runner = mock(RokokoKosabiShadowRunner.class);
    when(runner.run(any()))
        .thenReturn(
            new RokokoKosabiShadowRunner.ShadowResult(
                RokokoKosabiShadowRunner.Status.EXACT, 5L, "", ""));

    KotlincStep step =
        new KotlincStep(
            rule,
            Paths.get("abi_out"),
            ImmutableSortedSet.orderedBy(RelPath.comparator())
                .add(RelPath.get("src/Foo.kt"))
                .build(),
            Paths.get("sources.list"),
            ImmutableList.of(),
            ImmutableList.of(),
            RelPath.get("reports"),
            kotlinc,
            ImmutableList.of("-module-name", "ui", "-no-stdlib"),
            ImmutableList.of(),
            outputPaths,
            false,
            RelPath.get("build-out"),
            ImmutableMap.of(
                KosabiConfig.PROPERTY_KOSABI_JVM_ABI_GEN_K2_PLUGIN,
                root.resolve("k2-jvm-abi-gen.jar"),
                KosabiConfig.PROPERTY_ROKOKO_KOSABI_BIN,
                bin),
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
            new LanguageVersion("2.4"),
            true,
            true,
            "error",
            ImmutableList.of("composableInlineBodies=true", "serializationLowering=true"),
            true,
            () -> true,
            runner);

    step.executeIsolatedStep(context);

    ArgumentCaptor<RokokoKosabiShadowRunner.ShadowRequest> reqCaptor =
        ArgumentCaptor.forClass(RokokoKosabiShadowRunner.ShadowRequest.class);
    verify(runner).run(reqCaptor.capture());
    ImmutableList<String> forwarded = reqCaptor.getValue().kosabiJvmAbiGenOptions;
    assertTrue(forwarded.contains("shallowClassUsage=true"));
    assertTrue(forwarded.contains("abiValidationMode=error"));
    assertTrue(forwarded.contains("composableInlineBodies=true"));
    assertTrue(forwarded.contains("serializationLowering=true"));
    assertTrue(forwarded.contains("keptBodyStubCheck=false"));
  }

  @Test
  public void rokokoKosabiBinNeverAppearsInKotlincXPluginArgs() {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    AbsPath k2Plugin = root.resolve("k2-jvm-abi-gen.jar");
    AbsPath rokokoBin = root.resolve("rokoko_kosabi_linux_x86_64");

    KosabiPluginOptions options =
        new KosabiPluginOptions(
            ImmutableMap.of(
                KosabiConfig.PROPERTY_KOSABI_JVM_ABI_GEN_K2_PLUGIN,
                k2Plugin,
                KosabiConfig.PROPERTY_ROKOKO_KOSABI_BIN,
                rokokoBin,
                KosabiConfig.PROPERTY_ROKOKO_STUBGEN_SO,
                root.resolve("libstubgen.so")));
    assertEquals(rokokoBin, options.getRokokoKosabiBin());
    assertFalse(
        KosabiPluginOptions.withoutRokokoKosabiBin(options.getKosabiPlugins())
            .containsKey(KosabiConfig.PROPERTY_ROKOKO_KOSABI_BIN));

    BuildTargetValue rule = mock(BuildTargetValue.class);
    when(rule.isSourceOnlyAbi()).thenReturn(true);
    IsolatedExecutionContext context = mock(IsolatedExecutionContext.class);
    when(context.getRuleCellRoot()).thenReturn(root);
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
            ImmutableList.of(),
            ImmutableList.of(),
            mock(CompilerOutputPaths.class),
            false,
            RelPath.get("build-out"),
            options.getKosabiPlugins(),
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
            new LanguageVersion("2.4"),
            true,
            false,
            "off",
            ImmutableList.of(),
            false);

    ImmutableList<String> kotlincArgs = step.getOptions(context, ImmutableList.of());
    assertTrue(kotlincArgs.contains("-Xplugin=" + k2Plugin));
    assertFalse(
        "rokoko_kosabi_bin must never appear in kotlinc args: " + kotlincArgs,
        kotlincArgs.stream().anyMatch(a -> a.contains("rokoko_kosabi_linux_x86_64")));
  }

  @Test
  public void shadowSkippedOutsideReOrWhenIncrementalOrUnmatched() throws Exception {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    AbsPath bin = root.resolve("rokoko_kosabi");

    // 1. Non-RE worker -> shadow must NOT run.
    RokokoKosabiShadowRunner nonReRunner = mock(RokokoKosabiShadowRunner.class);
    String nonReExtras = executeSourceOnlyKotlincStepWithShadow(root, bin, nonReRunner, false);
    assertNull(nonReExtras);
    verify(nonReRunner, never()).run(any());

    // 2. Incremental mode -> shadow must NOT run.
    BuildTargetValue rule = mock(BuildTargetValue.class);
    when(rule.isSourceOnlyAbi()).thenReturn(true);
    when(rule.getFullyQualifiedName()).thenReturn("fbsource//fbandroid/libraries/bloks-codegen:t");
    IsolatedExecutionContext context = mock(IsolatedExecutionContext.class);
    when(context.getRuleCellRoot()).thenReturn(root);
    when(context.getVerbosity()).thenReturn(Verbosity.STANDARD_INFORMATION);
    when(context.createSubContext(any(), any(), any())).thenReturn(context);
    CompilerOutputPaths outputPaths = mock(CompilerOutputPaths.class);
    when(outputPaths.getWorkingDirectory()).thenReturn(RelPath.get("work"));
    Kotlinc kotlinc = mock(Kotlinc.class);
    when(kotlinc.buildWithClasspath(
            any(), any(), any(), any(), any(), any(), any(), any(), any(), any(), any(), any()))
        .thenReturn(0);
    RokokoKosabiShadowRunner incRunner = mock(RokokoKosabiShadowRunner.class);

    KotlincStep incStep =
        new KotlincStep(
            rule,
            Paths.get("abi_out"),
            ImmutableSortedSet.orderedBy(RelPath.comparator()).build(),
            Paths.get("sources.list"),
            ImmutableList.of(),
            ImmutableList.of(),
            RelPath.get("reports"),
            kotlinc,
            ImmutableList.of(),
            ImmutableList.of(),
            outputPaths,
            false,
            RelPath.get("build-out"),
            ImmutableMap.of(
                KosabiConfig.PROPERTY_KOSABI_JVM_ABI_GEN_K2_PLUGIN,
                root.resolve("k2-jvm-abi-gen.jar"),
                KosabiConfig.PROPERTY_ROKOKO_KOSABI_BIN,
                bin),
            null,
            ImmutableList.of(),
            ImmutableList.of(),
            ImmutableList.of(),
            ImmutableList.of(),
            false,
            ImmutableList.of(),
            Optional.empty(),
            new KotlincMode.Incremental(
                root,
                root,
                root.resolve("inc_work"),
                KotlinSourceChanges.ToBeCalculated.INSTANCE,
                new ClasspathChanges.NoChanges(ImmutableList.of()),
                null,
                null),
            mock(KotlinCDAnalytics.class),
            new LanguageVersion("2.4"),
            true,
            false,
            "off",
            ImmutableList.of(),
            false,
            () -> true,
            incRunner);
    incStep.executeIsolatedStep(context);
    verify(incRunner, never()).run(any());
  }

  @Test
  public void resolveKotlincVersionReadsJarMetadataOrFilename() throws Exception {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());

    // 1. Unversioned JAR on disk with META-INF/compiler.version -> reads exact version.
    Path compilerJar = root.resolve("kotlin-compiler-embeddable.jar").getPath();
    try (OutputStream out = Files.newOutputStream(compilerJar);
        JarOutputStream jos = new JarOutputStream(out)) {
      jos.putNextEntry(new JarEntry("META-INF/compiler.version"));
      jos.write("2.5.0\n".getBytes(StandardCharsets.UTF_8));
      jos.closeEntry();
    }
    assertEquals(
        "2.5.0",
        RokokoKosabiShadowRunner.resolveKotlincVersion(
            ImmutableList.of(root.resolve("kotlin-stdlib-2.5.0.jar"), AbsPath.of(compilerJar))));

    // 2. Virtual path (not on disk) -> parses version from compiler JAR filename and ignores
    //    unrelated kotlin-compiler-runner-*.jar.
    assertEquals(
        "2.5.0",
        RokokoKosabiShadowRunner.resolveKotlincVersion(
            ImmutableList.of(
                root.resolve("kotlin-compiler-runner-2.4.21.jar"),
                root.resolve("kotlin-compiler-embeddable-2.5.0.jar"))));
    assertEquals(
        "2.3.21",
        RokokoKosabiShadowRunner.resolveKotlincVersion(
            ImmutableList.of(root.resolve("kotlin-compiler-2.3.21.jar"))));

    // 3. Empty or non-compiler classpath has no observed compiler release.
    assertEquals("", RokokoKosabiShadowRunner.resolveKotlincVersion(ImmutableList.of()));
    assertEquals(
        "",
        RokokoKosabiShadowRunner.resolveKotlincVersion(
            ImmutableList.of(root.resolve("kotlin-stdlib-2.5.0.jar"))));
  }

  @Test
  public void resolveKotlincVersionPrefersManifestToFilename() throws IOException {
    AbsPath compilerJar =
        AbsPath.of(temporaryFolder.newFile("kotlin-compiler-embeddable-2.4.21.jar").toPath());
    Manifest manifest = new Manifest();
    manifest.getMainAttributes().putValue("Manifest-Version", "1.0");
    manifest.getMainAttributes().putValue("Implementation-Version", "2.5.0");
    try (JarOutputStream jar =
        new JarOutputStream(Files.newOutputStream(compilerJar.getPath()), manifest)) {
      jar.putNextEntry(new JarEntry("META-INF/compiler.version"));
      jar.closeEntry();
    }

    assertEquals(
        "2.5.0", RokokoKosabiShadowRunner.resolveKotlincVersion(ImmutableList.of(compilerJar)));
  }

  @Test
  public void shadowForwardsDynamicKotlincVersion25FromKotlinHomeLibraries() throws Exception {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    AbsPath bin = root.resolve("rokoko_kosabi");
    AbsPath compilerJar25 = root.resolve("kotlin-compiler-embeddable-2.5.0.jar");

    BuildTargetValue rule = mock(BuildTargetValue.class);
    when(rule.isSourceOnlyAbi()).thenReturn(true);
    when(rule.getFullyQualifiedName()).thenReturn("fbsource//fbandroid/java/com/meta/puffling:m");
    IsolatedExecutionContext context = mock(IsolatedExecutionContext.class);
    when(context.getRuleCellRoot()).thenReturn(root);
    when(context.getVerbosity()).thenReturn(Verbosity.STANDARD_INFORMATION);
    when(context.createSubContext(any(), any(), any())).thenReturn(context);
    CompilerOutputPaths outputPaths = mock(CompilerOutputPaths.class);
    when(outputPaths.getWorkingDirectory()).thenReturn(RelPath.get("work"));
    Kotlinc kotlinc = mock(Kotlinc.class);
    when(kotlinc.buildWithClasspath(
            any(), any(), any(), any(), any(), any(), any(), any(), any(), any(), any(), any()))
        .thenReturn(0);
    RokokoKosabiShadowRunner runner = mock(RokokoKosabiShadowRunner.class);
    when(runner.run(any()))
        .thenReturn(
            new RokokoKosabiShadowRunner.ShadowResult(
                RokokoKosabiShadowRunner.Status.EXACT, 5L, "", ""));

    KotlincStep step =
        new KotlincStep(
            rule,
            Paths.get("abi_out"),
            ImmutableSortedSet.orderedBy(RelPath.comparator())
                .add(RelPath.get("src/Foo.kt"))
                .build(),
            Paths.get("sources.list"),
            ImmutableList.of(),
            ImmutableList.of(compilerJar25),
            RelPath.get("reports"),
            kotlinc,
            ImmutableList.of("-module-name", "m", "-no-stdlib"),
            ImmutableList.of(),
            outputPaths,
            false,
            RelPath.get("build-out"),
            ImmutableMap.of(
                KosabiConfig.PROPERTY_KOSABI_JVM_ABI_GEN_K2_PLUGIN,
                root.resolve("k2-jvm-abi-gen.jar"),
                KosabiConfig.PROPERTY_ROKOKO_KOSABI_BIN,
                bin),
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
            new LanguageVersion("2.5"),
            true,
            false,
            "off",
            ImmutableList.of(),
            false,
            () -> true,
            runner);

    step.executeIsolatedStep(context);

    ArgumentCaptor<RokokoKosabiShadowRunner.ShadowRequest> reqCaptor =
        ArgumentCaptor.forClass(RokokoKosabiShadowRunner.ShadowRequest.class);
    verify(runner).run(reqCaptor.capture());
    RokokoKosabiShadowRunner.ShadowRequest captured = reqCaptor.getValue();
    assertEquals("2.5.0", captured.kotlincVersion);

    ImmutableList<String> args =
        RokokoKosabiShadowRunner.buildArguments(
            captured,
            ImmutableList.of(),
            ImmutableList.of(root.resolve("src/Foo.kt").getPath()),
            root.resolve("nk_out").getPath(),
            null,
            null);
    assertTrue(args.contains("plugin:com.facebook.k2.jvm.abi.gen:kotlincVersion=2.5.0"));
    assertFalse(args.contains(RokokoKosabiShadowRunner.CERTIFY_LV24_OPTION));
    assertTrue(args.contains("-language-version=2.5"));
  }

  private static void writeZip(Path zipPath, ImmutableMap<String, byte[]> entries)
      throws IOException {
    Path parent = zipPath.getParent();
    if (parent != null) {
      Files.createDirectories(parent);
    }
    try (OutputStream out = Files.newOutputStream(zipPath);
        ZipOutputStream zos = new ZipOutputStream(out)) {
      for (java.util.Map.Entry<String, byte[]> e : entries.entrySet()) {
        zos.putNextEntry(new ZipEntry(e.getKey()));
        zos.write(e.getValue());
        zos.closeEntry();
      }
    }
  }

  @Test
  public void prepareSourceFilesExtractsKspArchiveAndSeparatesJavaFromKotlin() throws IOException {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path kspZip = root.resolve("build-out/__t_ksp_gen_sources__/generated.src.zip").getPath();
    writeZip(
        kspZip,
        ImmutableMap.of(
            "com/example/Gen.kt",
            "package com.example\nclass Gen\n".getBytes(StandardCharsets.UTF_8),
            "com/example/GenJava.java",
            "package com.example;\npublic class GenJava {}\n".getBytes(StandardCharsets.UTF_8),
            "com/example/GenClass.class",
            new byte[] {1, 2, 3},
            "META-INF/services/com.example.Svc",
            "com.example.Impl\n".getBytes(StandardCharsets.UTF_8)));

    Path emptyZip = root.resolve("build-out/__t_empty__/empty.src.zip").getPath();
    writeZip(emptyZip, ImmutableMap.of());

    Path stubsZip = root.resolve("build-out/__t_stubgen_stubs_zip__/stubs.src.zip").getPath();
    writeZip(stubsZip, ImmutableMap.of("Stub.kt", "class Stub\n".getBytes(StandardCharsets.UTF_8)));

    Path extractRoot = root.resolve("extracted").getPath();
    RokokoKosabiShadowRunner.PreparedSources prepared =
        RokokoKosabiShadowRunner.prepareSourceFiles(
            root,
            ImmutableSortedSet.orderedBy(RelPath.comparator())
                .add(RelPath.get("src/Main.kt"))
                .add(RelPath.get("src/Helper.java"))
                .add(RelPath.get("build-out/__t_ksp_gen_sources__/generated.src.zip"))
                .add(RelPath.get("build-out/__t_empty__/empty.src.zip"))
                .add(RelPath.get("build-out/__t_stubgen_stubs_zip__/stubs.src.zip"))
                .build(),
            extractRoot);

    assertEquals(2, prepared.kotlinSources.size());
    assertTrue(prepared.kotlinSources.stream().anyMatch(p -> p.endsWith("src/Main.kt")));
    assertTrue(prepared.kotlinSources.stream().anyMatch(p -> p.endsWith("com/example/Gen.kt")));
    assertFalse(prepared.kotlinSources.stream().anyMatch(p -> p.toString().contains("Stub.kt")));

    assertEquals(2, prepared.javaSources.size());
    assertTrue(prepared.javaSources.stream().anyMatch(p -> p.endsWith("src/Helper.java")));
    assertTrue(prepared.javaSources.stream().anyMatch(p -> p.endsWith("com/example/GenJava.java")));

    RokokoKosabiShadowRunner.ShadowRequest req =
        new RokokoKosabiShadowRunner.ShadowRequest(
            root.resolve("rokoko_kosabi"),
            root,
            Paths.get("abi_out"),
            ImmutableSortedSet.orderedBy(RelPath.comparator()).build(),
            ImmutableList.of(),
            ImmutableList.of("-module-name", "m", "-no-stdlib"),
            new LanguageVersion("2.4"),
            ImmutableList.of(),
            false,
            false,
            Optional.empty(),
            RelPath.get("reports"));
    ImmutableList<String> args =
        RokokoKosabiShadowRunner.buildArguments(
            req,
            ImmutableList.of(),
            prepared.kotlinSources,
            prepared.javaSources,
            root.resolve("nk_out").getPath(),
            null,
            "/fake/jdk");

    long javaRootArgs = args.stream().filter(a -> a.startsWith("-Xjava-source-roots=")).count();
    assertEquals(2L, javaRootArgs);
    assertTrue(
        args.stream()
            .anyMatch(a -> a.startsWith("-Xjava-source-roots=") && a.endsWith("src/Helper.java")));
    assertTrue(
        args.stream()
            .anyMatch(
                a ->
                    a.startsWith("-Xjava-source-roots=")
                        && a.endsWith("com/example/GenJava.java")));
    // .java files must never be passed as positional arguments (which would invoke java_half).
    assertFalse(
        args.stream().anyMatch(a -> a.endsWith(".java") && !a.startsWith("-Xjava-source-roots=")));
    assertFalse(args.stream().anyMatch(a -> a.endsWith(".src.zip")));
  }

  @Test
  public void ksp2ShadowWithGeneratedSrcZipMixedJavaAndKspClassesDirScoresExact()
      throws IOException {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path kotlincOut = root.resolve("abi_out").getPath();
    Files.createDirectories(kotlincOut.resolve("com/example"));
    Files.createDirectories(kotlincOut.resolve("META-INF"));
    Files.write(kotlincOut.resolve("com/example/Main.class"), new byte[] {1, 2, 3, 4});
    Files.write(kotlincOut.resolve("com/example/Gen.class"), new byte[] {5, 6, 7, 8});
    Files.write(kotlincOut.resolve("META-INF/example.kotlin_module"), new byte[] {9, 8, 7});

    Path kspClassesDir = root.resolve("build-out/__example_ksp_classes__").getPath();
    Files.createDirectories(kspClassesDir.resolve("com/example"));
    Files.write(kspClassesDir.resolve("com/example/KspGenerated.class"), new byte[] {4, 3, 2, 1});
    Path depJar = root.resolve("libs/dep.jar").getPath();
    Files.createDirectories(depJar.getParent());
    Files.write(depJar, new byte[] {0});
    Path stubsJar = root.resolve("build-out/__example_stubgen_stubs.jar").getPath();
    Files.createDirectories(stubsJar.getParent());
    Files.write(stubsJar, new byte[] {0});

    Path mainKt = root.resolve("src/Main.kt").getPath();
    Files.createDirectories(mainKt.getParent());
    Files.writeString(mainKt, "package com.example\nclass Main\n", StandardCharsets.UTF_8);
    Path helperJava = root.resolve("src/Helper.java").getPath();
    Files.writeString(
        helperJava, "package com.example;\npublic class Helper {}\n", StandardCharsets.UTF_8);

    Path kspZip = root.resolve("build-out/__example_ksp_gen_sources__/generated.src.zip").getPath();
    writeZip(
        kspZip,
        ImmutableMap.of(
            "com/example/Gen.kt",
            "package com.example\nclass Gen\n".getBytes(StandardCharsets.UTF_8),
            "com/example/GenHelper.java",
            "package com.example;\npublic class GenHelper {}\n".getBytes(StandardCharsets.UTF_8)));

    Path recordedArgs = root.resolve("recorded_args.txt").getPath();
    Path fakeBin =
        writeExecutableScript(
            "fake_kosabi_ksp2.sh",
            "if [ \"$#\" -eq 1 ] && [ \"${1#@}\" != \"$1\" ]; then\n"
                + "  cp \"${1#@}\" \""
                + recordedArgs
                + "\"\n"
                + "fi\n"
                + argParserSnippet()
                + "mkdir -p \"$OUT_DIR/com/example\" \"$OUT_DIR/META-INF\"\n"
                + "cp \""
                + kotlincOut.resolve("com/example/Main.class")
                + "\" \"$OUT_DIR/com/example/Main.class\"\n"
                + "cp \""
                + kotlincOut.resolve("com/example/Gen.class")
                + "\" \"$OUT_DIR/com/example/Gen.class\"\n"
                + "cp \""
                + kotlincOut.resolve("META-INF/example.kotlin_module")
                + "\" \"$OUT_DIR/META-INF/example.kotlin_module\"");

    RokokoKosabiShadowRunner runner = new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk");
    RokokoKosabiShadowRunner.ShadowResult result =
        runner.run(
            new RokokoKosabiShadowRunner.ShadowRequest(
                AbsPath.of(fakeBin),
                root,
                Paths.get("abi_out"),
                ImmutableSortedSet.orderedBy(RelPath.comparator())
                    .add(RelPath.get("src/Main.kt"))
                    .add(RelPath.get("src/Helper.java"))
                    .add(RelPath.get("build-out/__example_ksp_gen_sources__/generated.src.zip"))
                    .add(RelPath.get("build-out/__example_stubgen_stubs_zip__/stubs.src.zip"))
                    .build(),
                ImmutableList.of(
                    AbsPath.of(kspClassesDir), AbsPath.of(depJar), AbsPath.of(stubsJar)),
                ImmutableList.of("-module-name", "example", "-no-stdlib"),
                new LanguageVersion("2.4"),
                ImmutableList.of("preserveDeclarationOrder=false"),
                false,
                false,
                Optional.empty(),
                RelPath.get("reports")));

    assertEquals(
        "Expected EXACT for KSP2 + mixed Java+Kotlin shadow, got: " + result.formatExtras(),
        RokokoKosabiShadowRunner.Status.EXACT,
        result.getStatus());

    List<String> captured = Files.readAllLines(recordedArgs, StandardCharsets.UTF_8);
    assertTrue(
        "kspClassesOutput dir must be preserved on -classpath",
        captured.stream().anyMatch(a -> a.contains("__example_ksp_classes__")));
    assertFalse(
        "stubgen stubs.jar must be stripped from -classpath",
        captured.stream().anyMatch(a -> a.contains("_stubgen_stubs.jar")));
    assertTrue(
        captured.stream()
            .anyMatch(a -> a.startsWith("-Xjava-source-roots=") && a.endsWith("src/Helper.java")));
    assertTrue(
        captured.stream()
            .anyMatch(
                a ->
                    a.startsWith("-Xjava-source-roots=")
                        && a.endsWith("com/example/GenHelper.java")));
    assertTrue(captured.stream().anyMatch(a -> a.endsWith("com/example/Gen.kt")));
  }

  @Test
  public void pureJavaSourcesOnlyReturnsRefusedAndZipSlipReportsError() throws IOException {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path onlyJava = root.resolve("src/Only.java").getPath();
    Files.createDirectories(onlyJava.getParent());
    Files.writeString(onlyJava, "class Only {}\n", StandardCharsets.UTF_8);

    RokokoKosabiShadowRunner runner = new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk");
    RokokoKosabiShadowRunner.ShadowResult pureJavaResult =
        runner.run(
            new RokokoKosabiShadowRunner.ShadowRequest(
                root.resolve("nonexistent_bin"),
                root,
                Paths.get("abi_out"),
                ImmutableSortedSet.orderedBy(RelPath.comparator())
                    .add(RelPath.get("src/Only.java"))
                    .build(),
                ImmutableList.of(),
                ImmutableList.of(),
                new LanguageVersion("2.4"),
                ImmutableList.of(),
                false,
                false,
                Optional.empty(),
                RelPath.get("reports")));
    assertEquals(RokokoKosabiShadowRunner.Status.NO_SHADOW, pureJavaResult.getStatus());
    assertTrue(pureJavaResult.getRefusal().contains("no non-stubgen Kotlin sources"));
    assertTrue(pureJavaResult.formatExtras().startsWith("status=REFUSED;"));
    JsonNode noShadow = telemetry(pureJavaResult);
    assertEquals("no_shadow", noShadow.path("status").asText());
    assertEquals(0L, noShadow.path("nk_ms").longValue());
    assertEquals("none", noShadow.path("route").asText());
    assertTrue(noShadow.path("rev").isNull());
    assertTrue(noShadow.path("compiler").isNull());

    Path badZip = root.resolve("build-out/bad.src.zip").getPath();
    writeZip(
        badZip, ImmutableMap.of("../escape.kt", "class Escape\n".getBytes(StandardCharsets.UTF_8)));
    RokokoKosabiShadowRunner.ShadowResult zipSlipResult =
        runner.run(
            new RokokoKosabiShadowRunner.ShadowRequest(
                root.resolve("nonexistent_bin"),
                root,
                Paths.get("abi_out"),
                ImmutableSortedSet.orderedBy(RelPath.comparator())
                    .add(RelPath.get("build-out/bad.src.zip"))
                    .build(),
                ImmutableList.of(),
                ImmutableList.of(),
                new LanguageVersion("2.4"),
                ImmutableList.of(),
                false,
                false,
                Optional.empty(),
                RelPath.get("reports")));
    assertEquals(RokokoKosabiShadowRunner.Status.ERROR, zipSlipResult.getStatus());
    assertTrue(zipSlipResult.getRefusal().contains("escapes extraction dir"));
    assertEquals("unknown", telemetry(zipSlipResult).path("status").asText());
    assertEquals("none", telemetry(zipSlipResult).path("route").asText());
  }

  private Path writePythonWorkerScript(String name, String body) throws IOException {
    Path script = temporaryFolder.getRoot().toPath().resolve(name);
    Files.writeString(script, "#!/usr/bin/env python3\n" + body + "\n", StandardCharsets.UTF_8);
    Files.setPosixFilePermissions(script, PosixFilePermissions.fromString("rwxr-xr-x"));
    return script;
  }

  private RokokoKosabiShadowRunner.ShadowRequest simpleShadowRequest(
      AbsPath root, Path fakeBin, String moduleName) {
    return new RokokoKosabiShadowRunner.ShadowRequest(
        AbsPath.of(fakeBin),
        root,
        Paths.get("abi_out"),
        ImmutableSortedSet.orderedBy(RelPath.comparator()).add(RelPath.get("src/Foo.kt")).build(),
        ImmutableList.of(),
        ImmutableList.of("-module-name", moduleName, "-no-stdlib"),
        new LanguageVersion("2.4"),
        ImmutableList.of(),
        false,
        false,
        Optional.empty(),
        RelPath.get("reports"));
  }

  private Path prepareMinimalSampleOutputs(AbsPath root) throws IOException {
    Path kotlincOut = root.resolve("abi_out").getPath();
    Files.createDirectories(kotlincOut.resolve("com/example"));
    Files.createDirectories(kotlincOut.resolve("META-INF"));
    Files.write(kotlincOut.resolve("com/example/Foo.class"), new byte[] {1, 2, 3, 4});
    Files.write(kotlincOut.resolve("META-INF/example.kotlin_module"), new byte[] {9, 8, 7});
    Path srcKt = root.resolve("src/Foo.kt").getPath();
    Files.createDirectories(srcKt.getParent());
    Files.writeString(srcKt, "package com.example\nclass Foo\n", StandardCharsets.UTF_8);
    return kotlincOut;
  }

  @Test
  public void workerPoolNdjsonCodecHandlesEscapesKeyOrderAndMalformedInput() {
    String encoded =
        RokokoKosabiWorkerPool.encodeRequest(
            42L, ImmutableList.of("-d", "/tmp/out", "quote\"slash\\nl\ntab\tctrl\u0001"));
    assertEquals(
        "{\"id\":42,\"args\":[\"-d\",\"/tmp/out\",\"quote\\\"slash\\\\nl\\ntab\\tctrl\\u0001\"]}",
        encoded);
    assertFalse("NDJSON request must be a single line", encoded.contains("\n"));

    RokokoKosabiWorkerPool.WorkerResponse simple =
        RokokoKosabiWorkerPool.parseResponse("{\"id\":7,\"exit_code\":0,\"stderr\":\"\"}");
    assertNotNull(simple);
    assertEquals(7L, simple.id);
    assertEquals(0, simple.exitCode);
    assertEquals("", simple.stderr);

    RokokoKosabiWorkerPool.WorkerResponse reordered =
        RokokoKosabiWorkerPool.parseResponse(
            " { \"stderr\" : \"error: a\\n\\\"b\\\" \\\\ \\u0041\" ,"
                + " \"extra\" : [1, {\"k\": true, \"n\": null, \"f\": -3.5e+2}] ,"
                + " \"exit_code\" : 3 , \"id\" : 99 } ");
    assertNotNull(reordered);
    assertEquals(99L, reordered.id);
    assertEquals(3, reordered.exitCode);
    assertEquals("error: a\n\"b\" \\ A", reordered.stderr);

    RokokoKosabiWorkerPool.WorkerResponse nullStderr =
        RokokoKosabiWorkerPool.parseResponse("{\"id\":1,\"exit_code\":0,\"stderr\":null}");
    assertNotNull(nullStderr);
    assertEquals("", nullStderr.stderr);

    RokokoKosabiWorkerPool.WorkerResponse omittedStderr =
        RokokoKosabiWorkerPool.parseResponse("{\"id\":2,\"exit_code\":1}");
    assertNotNull(omittedStderr);
    assertEquals("", omittedStderr.stderr);

    assertNull(RokokoKosabiWorkerPool.parseResponse(""));
    assertNull(RokokoKosabiWorkerPool.parseResponse("{}"));
    assertNull(RokokoKosabiWorkerPool.parseResponse("{\"id\":1}"));
    assertNull(RokokoKosabiWorkerPool.parseResponse("{\"exit_code\":0}"));
    assertNull(RokokoKosabiWorkerPool.parseResponse("{\"id\":\"1\",\"exit_code\":0}"));
    assertNull(RokokoKosabiWorkerPool.parseResponse("{\"id\":01,\"exit_code\":0}"));
    assertNull(RokokoKosabiWorkerPool.parseResponse("{\"id\":1,\"exit_code\":0} trailing"));
    assertNull(
        RokokoKosabiWorkerPool.parseResponse("{\"id\":1,\"exit_code\":0,\"stderr\":\"\\q\"}"));
    assertNull(RokokoKosabiWorkerPool.parseResponse("not json"));
  }

  @Test
  public void workerPoolReusesSinglePidAcrossExactAndRefusedAndRespawnsOnExitTwoAndMaxRequests()
      throws IOException {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path kotlincOut = prepareMinimalSampleOutputs(root);
    Path pidLog = root.resolve("worker_pids.log").getPath();

    Path fakeWorker =
        writePythonWorkerScript(
            "fake_kosabi_worker.py",
            "import json, os, shutil, sys\n"
                + "if sys.argv[1:] != ['--worker']:\n"
                + "  sys.stderr.write('expected --worker\\n')\n"
                + "  sys.exit(99)\n"
                + "src_out = "
                + quotePy(kotlincOut.toString())
                + "\n"
                + "pid_log = "
                + quotePy(pidLog.toString())
                + "\n"
                + "for line in sys.stdin:\n"
                + "  req = json.loads(line)\n"
                + "  args = req['args']\n"
                + "  out_dir = args[args.index('-d') + 1]\n"
                + "  mode = args[args.index('-module-name') + 1]\n"
                + "  with open(pid_log, 'a', encoding='utf-8') as f:\n"
                + "    f.write(f'{os.getpid()}:{mode}\\n"
                + "')\n"
                + "  if mode == 'exact':\n"
                + "    shutil.copytree(src_out, out_dir, dirs_exist_ok=True)\n"
                + "    resp = {'id': req['id'], 'exit_code': 0, 'stderr': ''}\n"
                + "  elif mode == 'refused':\n"
                + "    resp = {'id': req['id'], 'exit_code': 3, 'stderr': 'warning: ignore\\n"
                + "error: not supported yet: inline\\n"
                + "'}\n"
                + "  elif mode == 'panic':\n"
                + "    resp = {'id': req['id'], 'exit_code': 2, 'stderr': 'error: internal panic in"
                + " kosabi\\n"
                + "'}\n"
                + "  else:\n"
                + "    resp = {'id': req['id'], 'exit_code': 1, 'stderr': 'unknown mode'}\n"
                + "  sys.stdout.write(json.dumps(resp) + '\\n"
                + "')\n"
                + "  sys.stdout.flush()\n");

    try (RokokoKosabiWorkerPool pool = new RokokoKosabiWorkerPool(1, 3, 60_000L, false)) {
      RokokoKosabiShadowRunner runner =
          new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk", pool);

      // Requests 1, 2, 3 all reuse the same worker PID (EXACT, REFUSED exit 3, EXACT).
      RokokoKosabiShadowRunner.ShadowResult r1 =
          runner.run(simpleShadowRequest(root, fakeWorker, "exact"));
      assertEquals(RokokoKosabiShadowRunner.Status.EXACT, r1.getStatus());
      assertEquals(
          RokokoKosabiWorkerPool.Capability.SUPPORTED, pool.getCachedCapability(fakeWorker));
      assertEquals(1, pool.liveWorkerCount(fakeWorker));

      RokokoKosabiShadowRunner.ShadowResult r2 =
          runner.run(simpleShadowRequest(root, fakeWorker, "refused"));
      assertEquals(RokokoKosabiShadowRunner.Status.REFUSED, r2.getStatus());
      assertEquals("not supported yet: inline", r2.getRefusal());
      assertEquals(1, pool.liveWorkerCount(fakeWorker));

      RokokoKosabiShadowRunner.ShadowResult r3 =
          runner.run(simpleShadowRequest(root, fakeWorker, "exact"));
      assertEquals(RokokoKosabiShadowRunner.Status.EXACT, r3.getStatus());
      // Max requests per worker == 3 reached, so worker is recycled immediately.
      assertEquals(0, pool.liveWorkerCount(fakeWorker));

      // Request 4 spawns a new PID.
      RokokoKosabiShadowRunner.ShadowResult r4 =
          runner.run(simpleShadowRequest(root, fakeWorker, "exact"));
      assertEquals(RokokoKosabiShadowRunner.Status.EXACT, r4.getStatus());
      assertEquals(1, pool.liveWorkerCount(fakeWorker));

      // Request 5 returns exit_code == 2 (internal panic) -> Status.ERROR and worker destroyed.
      RokokoKosabiShadowRunner.ShadowResult r5 =
          runner.run(simpleShadowRequest(root, fakeWorker, "panic"));
      assertEquals(RokokoKosabiShadowRunner.Status.ERROR, r5.getStatus());
      assertEquals("exit=2: internal panic in kosabi", r5.getRefusal());
      assertEquals(0, pool.liveWorkerCount(fakeWorker));

      // Request 6 spawns a fresh PID and succeeds cleanly.
      RokokoKosabiShadowRunner.ShadowResult r6 =
          runner.run(simpleShadowRequest(root, fakeWorker, "exact"));
      assertEquals(RokokoKosabiShadowRunner.Status.EXACT, r6.getStatus());
      assertEquals(1, pool.liveWorkerCount(fakeWorker));

      List<String> logLines = Files.readAllLines(pidLog, StandardCharsets.UTF_8);
      assertEquals(6, logLines.size());
      String pid1 = logLines.get(0).split(":")[0];
      assertEquals(pid1, logLines.get(1).split(":")[0]);
      assertEquals(pid1, logLines.get(2).split(":")[0]);

      String pid2 = logLines.get(3).split(":")[0];
      assertNotEquals("maxRequestsPerWorker should recycle worker PID", pid1, pid2);
      assertEquals(pid2, logLines.get(4).split(":")[0]);

      String pid3 = logLines.get(5).split(":")[0];
      assertNotEquals("exit_code == 2 should respawn worker PID", pid2, pid3);
    }
  }

  @Test
  public void workerPoolKillsAndRespawnsOnTimeoutAndRecoversFromUnexpectedEofAndBadId()
      throws IOException {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path kotlincOut = prepareMinimalSampleOutputs(root);
    Path pidLog = root.resolve("fault_pids.log").getPath();
    Path dieOnceMarker = root.resolve("die_once.marker").getPath();

    Path fakeWorker =
        writePythonWorkerScript(
            "fake_kosabi_faulty_worker.py",
            "import json, os, shutil, sys, time\n"
                + "src_out = "
                + quotePy(kotlincOut.toString())
                + "\n"
                + "pid_log = "
                + quotePy(pidLog.toString())
                + "\n"
                + "marker = "
                + quotePy(dieOnceMarker.toString())
                + "\n"
                + "for line in sys.stdin:\n"
                + "  req = json.loads(line)\n"
                + "  args = req['args']\n"
                + "  out_dir = args[args.index('-d') + 1]\n"
                + "  mode = args[args.index('-module-name') + 1]\n"
                + "  with open(pid_log, 'a', encoding='utf-8') as f:\n"
                + "    f.write(f'{os.getpid()}:{mode}\\n')\n"
                + "  if mode == 'ok':\n"
                + "    shutil.copytree(src_out, out_dir, dirs_exist_ok=True)\n"
                + "    resp = {'id': req['id'], 'exit_code': 0, 'stderr': ''}\n"
                + "  elif mode == 'hang':\n"
                + "    time.sleep(10)\n"
                + "    resp = {'id': req['id'], 'exit_code': 0, 'stderr': ''}\n"
                + "  elif mode == 'die_once':\n"
                + "    if not os.path.exists(marker):\n"
                + "      with open(marker, 'w', encoding='utf-8') as mf:\n"
                + "        mf.write('died')\n"
                + "      sys.exit(137)\n"
                + "    shutil.copytree(src_out, out_dir, dirs_exist_ok=True)\n"
                + "    resp = {'id': req['id'], 'exit_code': 0, 'stderr': ''}\n"
                + "  elif mode == 'wrong_id':\n"
                + "    resp = {'id': req['id'] + 999, 'exit_code': 0, 'stderr': ''}\n"
                + "  elif mode == 'malformed':\n"
                + "    sys.stdout.write('not-json\\n')\n"
                + "    sys.stdout.flush()\n"
                + "    continue\n"
                + "  else:\n"
                + "    resp = {'id': req['id'], 'exit_code': 1, 'stderr': ''}\n"
                + "  sys.stdout.write(json.dumps(resp) + '\\n')\n"
                + "  sys.stdout.flush()\n");

    try (RokokoKosabiWorkerPool pool = new RokokoKosabiWorkerPool(1, 50, 60_000L, false)) {
      RokokoKosabiShadowRunner runner = new RokokoKosabiShadowRunner(300L, () -> "/fake/jdk", pool);

      // 1. Warm up PID1.
      assertEquals(
          RokokoKosabiShadowRunner.Status.EXACT,
          runner.run(simpleShadowRequest(root, fakeWorker, "ok")).getStatus());

      // 2. Hang -> TIMEOUT and destroy PID1.
      RokokoKosabiShadowRunner.ShadowResult timedOut =
          runner.run(simpleShadowRequest(root, fakeWorker, "hang"));
      assertEquals(RokokoKosabiShadowRunner.Status.TIMEOUT, timedOut.getStatus());
      assertEquals("timeout", telemetry(timedOut).path("status").asText());
      assertEquals("worker", telemetry(timedOut).path("route").asText());
      assertEquals(0, pool.liveWorkerCount(fakeWorker));

      // 3. Subsequent request spawns PID2 and succeeds.
      assertEquals(
          RokokoKosabiShadowRunner.Status.EXACT,
          runner.run(simpleShadowRequest(root, fakeWorker, "ok")).getStatus());
      assertEquals(1, pool.liveWorkerCount(fakeWorker));

      // 4. Reused PID2 exits unexpectedly (EOF) -> pool transparently respawns PID3 and retries.
      assertEquals(
          RokokoKosabiShadowRunner.Status.EXACT,
          runner.run(simpleShadowRequest(root, fakeWorker, "die_once")).getStatus());
      assertEquals(1, pool.liveWorkerCount(fakeWorker));

      // 5. Mismatched response id on fresh worker (after retry also fails) -> ERROR & destroy.
      RokokoKosabiShadowRunner.ShadowResult wrongId =
          runner.run(simpleShadowRequest(root, fakeWorker, "wrong_id"));
      assertEquals(RokokoKosabiShadowRunner.Status.ERROR, wrongId.getStatus());
      assertTrue(
          "Expected mismatched id diagnostic, got: " + wrongId.getRefusal(),
          wrongId.getRefusal().contains("mismatched worker response id"));
      assertEquals(0, pool.liveWorkerCount(fakeWorker));

      // 6. Malformed JSON -> ERROR & destroy.
      RokokoKosabiShadowRunner.ShadowResult malformed =
          runner.run(simpleShadowRequest(root, fakeWorker, "malformed"));
      assertEquals(RokokoKosabiShadowRunner.Status.ERROR, malformed.getStatus());
      assertTrue(
          "Expected malformed JSON diagnostic, got: " + malformed.getRefusal(),
          malformed.getRefusal().contains("malformed JSON"));
      assertEquals(0, pool.liveWorkerCount(fakeWorker));

      List<String> logLines = Files.readAllLines(pidLog, StandardCharsets.UTF_8);
      String pid1 = logLines.get(0).split(":")[0];
      String pid2 = logLines.get(2).split(":")[0];
      assertNotEquals("Timeout must destroy and respawn worker PID", pid1, pid2);
      String pid3 = logLines.get(4).split(":")[0];
      assertNotEquals("Unexpected EOF must respawn worker PID", pid2, pid3);
    }
  }

  @Test
  public void workerPoolAutoFallsBackForOldBinaryAndReprobesWhenBinaryChanges() throws IOException {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path kotlincOut = prepareMinimalSampleOutputs(root);
    Path invokeLog = root.resolve("invocations.log").getPath();

    // Old pre---worker binary: rejects --worker with exit 1, handles one-shot invocations cleanly.
    Path fakeBin =
        writeExecutableScript(
            "fake_kosabi_upgradeable.sh",
            "if [ \"${1:-}\" = '--worker' ]; then\n"
                + "  echo 'worker_probe' >> \""
                + invokeLog
                + "\"\n"
                + "  echo 'error: unsupported argument: --worker' >&2\n"
                + "  exit 1\n"
                + "fi\n"
                + "echo 'oneshot' >> \""
                + invokeLog
                + "\"\n"
                + argParserSnippet()
                + "mkdir -p \"$OUT_DIR/com/example\" \"$OUT_DIR/META-INF\"\n"
                + "cp \""
                + kotlincOut.resolve("com/example/Foo.class")
                + "\" \"$OUT_DIR/com/example/Foo.class\"\n"
                + "cp \""
                + kotlincOut.resolve("META-INF/example.kotlin_module")
                + "\" \"$OUT_DIR/META-INF/example.kotlin_module\"");

    try (RokokoKosabiWorkerPool pool = new RokokoKosabiWorkerPool(2, 50, 60_000L, false)) {
      RokokoKosabiShadowRunner runner =
          new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk", pool);

      // First call probes --worker once, caches UNSUPPORTED, and transparently falls back.
      assertEquals(
          RokokoKosabiShadowRunner.Status.EXACT,
          runner.run(simpleShadowRequest(root, fakeBin, "m1")).getStatus());
      assertEquals(
          RokokoKosabiWorkerPool.Capability.UNSUPPORTED, pool.getCachedCapability(fakeBin));

      // Calls 2 and 3 skip --worker completely and go straight to one-shot.
      assertEquals(
          RokokoKosabiShadowRunner.Status.EXACT,
          runner.run(simpleShadowRequest(root, fakeBin, "m2")).getStatus());
      assertEquals(
          RokokoKosabiShadowRunner.Status.EXACT,
          runner.run(simpleShadowRequest(root, fakeBin, "m3")).getStatus());

      List<String> oldLog = Files.readAllLines(invokeLog, StandardCharsets.UTF_8);
      assertEquals(
          "Old binary must only be probed for --worker once",
          1L,
          oldLog.stream().filter("worker_probe"::equals).count());
      assertEquals(3L, oldLog.stream().filter("oneshot"::equals).count());

      // Upgrade binary in place (new size/mtime -> new BinaryKey) to a --worker-capable binary.
      Path pidLog = root.resolve("upgraded_pids.log").getPath();
      Files.writeString(
          fakeBin,
          "#!/usr/bin/env python3\n"
              + "import json, os, shutil, sys\n"
              + "src_out = "
              + quotePy(kotlincOut.toString())
              + "\n"
              + "pid_log = "
              + quotePy(pidLog.toString())
              + "\n"
              + "for line in sys.stdin:\n"
              + "  req = json.loads(line)\n"
              + "  args = req['args']\n"
              + "  out_dir = args[args.index('-d') + 1]\n"
              + "  shutil.copytree(src_out, out_dir, dirs_exist_ok=True)\n"
              + "  with open(pid_log, 'a', encoding='utf-8') as f:\n"
              + "    f.write(f'{os.getpid()}\\n"
              + "')\n"
              + "  sys.stdout.write(json.dumps({'id': req['id'], 'exit_code': 0, 'stderr': ''}) +"
              + " '\\n"
              + "')\n"
              + "  sys.stdout.flush()\n",
          StandardCharsets.UTF_8);
      Files.setPosixFilePermissions(fakeBin, PosixFilePermissions.fromString("rwxr-xr-x"));

      assertEquals(
          RokokoKosabiShadowRunner.Status.EXACT,
          runner.run(simpleShadowRequest(root, fakeBin, "m4")).getStatus());
      assertEquals(
          RokokoKosabiShadowRunner.Status.EXACT,
          runner.run(simpleShadowRequest(root, fakeBin, "m5")).getStatus());
      assertEquals(RokokoKosabiWorkerPool.Capability.SUPPORTED, pool.getCachedCapability(fakeBin));

      List<String> upgradedPids = Files.readAllLines(pidLog, StandardCharsets.UTF_8);
      assertEquals(2, upgradedPids.size());
      assertEquals(upgradedPids.get(0), upgradedPids.get(1));
    }
  }

  @Test
  public void workerPoolHandlesConcurrentRequestsWithinPoolCap() throws Exception {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path kotlincOut = prepareMinimalSampleOutputs(root);
    Path pidLog = root.resolve("concurrent_pids.log").getPath();

    Path fakeWorker =
        writePythonWorkerScript(
            "fake_kosabi_concurrent_worker.py",
            "import json, os, shutil, sys, time\n"
                + "src_out = "
                + quotePy(kotlincOut.toString())
                + "\n"
                + "pid_log = "
                + quotePy(pidLog.toString())
                + "\n"
                + "for line in sys.stdin:\n"
                + "  req = json.loads(line)\n"
                + "  args = req['args']\n"
                + "  out_dir = args[args.index('-d') + 1]\n"
                + "  time.sleep(0.015)\n"
                + "  shutil.copytree(src_out, out_dir, dirs_exist_ok=True)\n"
                + "  with open(pid_log, 'a', encoding='utf-8') as f:\n"
                + "    f.write(f'{os.getpid()}\\n"
                + "')\n"
                + "  sys.stdout.write(json.dumps({'id': req['id'], 'exit_code': 0, 'stderr': ''}) +"
                + " '\\n"
                + "')\n"
                + "  sys.stdout.flush()\n");

    int maxPoolSize = 2;
    int threads = 8;
    int requestsPerThread = 3;
    ExecutorService callers = Executors.newFixedThreadPool(threads);
    try (RokokoKosabiWorkerPool pool =
        new RokokoKosabiWorkerPool(maxPoolSize, 500, 60_000L, false)) {
      RokokoKosabiShadowRunner runner =
          new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk", pool);

      List<Callable<RokokoKosabiShadowRunner.Status>> tasks = new ArrayList<>();
      for (int i = 0; i < threads * requestsPerThread; i++) {
        String mod = "mod_" + i;
        tasks.add(() -> runner.run(simpleShadowRequest(root, fakeWorker, mod)).getStatus());
      }
      List<Future<RokokoKosabiShadowRunner.Status>> futures = callers.invokeAll(tasks);
      for (Future<RokokoKosabiShadowRunner.Status> future : futures) {
        assertEquals(RokokoKosabiShadowRunner.Status.EXACT, future.get());
      }

      List<String> recordedPids = Files.readAllLines(pidLog, StandardCharsets.UTF_8);
      assertEquals(threads * requestsPerThread, recordedPids.size());
      Set<String> distinctPids = new HashSet<>(recordedPids);
      assertTrue("Expected at least 1 worker PID", !distinctPids.isEmpty());
      assertTrue(
          "Pool cap violated: expected <= " + maxPoolSize + " PIDs, got " + distinctPids,
          distinctPids.size() <= maxPoolSize);
      assertTrue(pool.liveWorkerCount(fakeWorker) <= maxPoolSize);
    } finally {
      callers.shutdownNow();
    }
  }

  @Test
  public void workerPoolEvictionDuringInFlightRequestFinishesCleanlyAndLeaksZeroWorkers()
      throws Exception {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path kotlincOut = prepareMinimalSampleOutputs(root);
    Path startedMarker = root.resolve("evict_started.marker").getPath();

    Path binA =
        writePythonWorkerScript(
            "fake_kosabi_evict_a.py",
            "import json, shutil, sys, time\n"
                + "src_out = "
                + quotePy(kotlincOut.toString())
                + "\n"
                + "marker = "
                + quotePy(startedMarker.toString())
                + "\n"
                + "for line in sys.stdin:\n"
                + "  req = json.loads(line)\n"
                + "  args = req['args']\n"
                + "  out_dir = args[args.index('-d') + 1]\n"
                + "  with open(marker, 'w', encoding='utf-8') as f:\n"
                + "    f.write('started')\n"
                + "  time.sleep(0.25)\n"
                + "  shutil.copytree(src_out, out_dir, dirs_exist_ok=True)\n"
                + "  sys.stdout.write(json.dumps({'id': req['id'], 'exit_code': 0, 'stderr': ''}) +"
                + " '\\n"
                + "')\n"
                + "  sys.stdout.flush()\n");

    Path binB =
        writePythonWorkerScript(
            "fake_kosabi_evict_b.py",
            "import json, shutil, sys\n"
                + "src_out = "
                + quotePy(kotlincOut.toString())
                + "\n"
                + "for line in sys.stdin:\n"
                + "  req = json.loads(line)\n"
                + "  args = req['args']\n"
                + "  out_dir = args[args.index('-d') + 1]\n"
                + "  shutil.copytree(src_out, out_dir, dirs_exist_ok=True)\n"
                + "  sys.stdout.write(json.dumps({'id': req['id'], 'exit_code': 0, 'stderr': ''}) +"
                + " '\\n"
                + "')\n"
                + "  sys.stdout.flush()\n");

    ExecutorService exec = Executors.newSingleThreadExecutor();
    try (RokokoKosabiWorkerPool pool = new RokokoKosabiWorkerPool(1, 50, 60_000L, 1, false)) {
      RokokoKosabiShadowRunner runner =
          new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk", pool);

      Future<RokokoKosabiShadowRunner.ShadowResult> inFlightA =
          exec.submit(() -> runner.run(simpleShadowRequest(root, binA, "a")));
      long waitDeadline = System.nanoTime() + java.util.concurrent.TimeUnit.SECONDS.toNanos(5);
      while (!Files.exists(startedMarker) && System.nanoTime() < waitDeadline) {
        Thread.sleep(10);
      }
      assertTrue("binA worker should have started handling request", Files.exists(startedMarker));

      // Trigger eviction of binA while its worker is mid-request.
      assertEquals(
          RokokoKosabiShadowRunner.Status.EXACT,
          runner.run(simpleShadowRequest(root, binB, "b")).getStatus());

      // In-flight request on binA finishes cleanly instead of being killed mid-request,
      // and binA's worker destroys itself rather than parking into the evicted entry.
      assertEquals(RokokoKosabiShadowRunner.Status.EXACT, inFlightA.get().getStatus());
      assertEquals(1, pool.totalLiveWorkerCount());
      assertEquals(1, pool.liveWorkerCount(binB));
    } finally {
      exec.shutdownNow();
    }
  }

  @Test
  public void workerPoolPermitSaturationReportsErrorWithinSingleTimeoutBudget() throws Exception {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path kotlincOut = prepareMinimalSampleOutputs(root);
    Path startedMarker = root.resolve("sat_started.marker").getPath();
    Path releaseMarker = root.resolve("sat_release.marker").getPath();

    Path slowWorker =
        writePythonWorkerScript(
            "fake_kosabi_saturate.py",
            "import json, os, shutil, sys, time\n"
                + "src_out = "
                + quotePy(kotlincOut.toString())
                + "\n"
                + "marker = "
                + quotePy(startedMarker.toString())
                + "\n"
                + "for line in sys.stdin:\n"
                + "  req = json.loads(line)\n"
                + "  args = req['args']\n"
                + "  out_dir = args[args.index('-d') + 1]\n"
                + "  with open(marker, 'w', encoding='utf-8') as f:\n"
                + "    f.write('started')\n"
                + "  until = time.monotonic() + 8\n"
                + "  while not os.path.exists("
                + quotePy(releaseMarker.toString())
                + ") and time.monotonic() < until:\n"
                + "    time.sleep(0.005)\n"
                + "  shutil.copytree(src_out, out_dir, dirs_exist_ok=True)\n"
                + "  sys.stdout.write(json.dumps({'id': req['id'], 'exit_code': 0, 'stderr': ''}) +"
                + " '\\n"
                + "')\n"
                + "  sys.stdout.flush()\n");

    ExecutorService exec = Executors.newSingleThreadExecutor();
    try (RokokoKosabiWorkerPool pool = new RokokoKosabiWorkerPool(1, 50, 60_000L, false)) {
      RokokoKosabiShadowRunner longRunner =
          new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk", pool);
      RokokoKosabiShadowRunner shortRunner =
          new RokokoKosabiShadowRunner(200L, () -> "/fake/jdk", pool);

      Future<RokokoKosabiShadowRunner.ShadowResult> holder =
          exec.submit(() -> longRunner.run(simpleShadowRequest(root, slowWorker, "holder")));
      long waitDeadline = System.nanoTime() + java.util.concurrent.TimeUnit.SECONDS.toNanos(5);
      while (!Files.exists(startedMarker) && System.nanoTime() < waitDeadline) {
        Thread.sleep(10);
      }
      assertTrue("Holder worker should be active", Files.exists(startedMarker));

      try {
        RokokoKosabiShadowRunner.ShadowResult saturated =
            shortRunner.run(simpleShadowRequest(root, slowWorker, "waiter"));
        assertEquals(RokokoKosabiShadowRunner.Status.ERROR, saturated.getStatus());
        assertTrue(
            "Expected pool saturation error, got: " + saturated.getRefusal(),
            saturated.getRefusal().contains("worker pool saturated"));

        JsonNode row = telemetry(saturated);
        assertEquals("error", row.path("status").asText());
        assertEquals("worker_pool_saturated", row.path("refusal_code").asText());
        assertEquals("worker", row.path("route").asText());
        assertEquals(0L, row.path("nk_ms").asLong());
        assertTrue(row.path("exit_code").isNull());
        assertTrue(saturated.formatExtras().startsWith("status=ERROR;nk_ms=0;"));
      } finally {
        Files.writeString(releaseMarker, "");
      }
      assertEquals(RokokoKosabiShadowRunner.Status.EXACT, holder.get().getStatus());
    } finally {
      exec.shutdownNow();
    }
  }

  @Test
  public void firstMeaningfulLineFromTextAppendsFirstDetailLineAfterColonHeader() {
    assertEquals(
        "frontend errors: src/Foo.kt:12:5: Unresolved reference 'bar'.",
        RokokoKosabiShadowRunner.firstMeaningfulLineFromText(
            "warning: unused flag\n"
                + "error: frontend errors:\n"
                + "\n"
                + "warning: skipped note\n"
                + "src/Foo.kt:12:5: Unresolved reference 'bar'.\n"
                + "src/Foo.kt:19:1: Second error.\n"));
    assertEquals(
        "lowering errors: missing symbol Foo",
        RokokoKosabiShadowRunner.firstMeaningfulLineFromText(
            "error: lowering errors:\r\nmissing symbol Foo\r\n"));
    assertEquals(
        "frontend errors:",
        RokokoKosabiShadowRunner.firstMeaningfulLineFromText(
            "error: frontend errors:\n  \nwarning: only warning\n"));
    assertEquals(
        "not supported by the native ABI yet: inline fun",
        RokokoKosabiShadowRunner.firstMeaningfulLineFromText(
            "error: not supported by the native ABI yet: inline fun\nignored second line\n"));
    assertEquals(
        "frontend errors: src/Foo.kt:1:1: unresolved reference",
        RokokoKosabiShadowRunner.firstMeaningfulLineFromText(
            "error: frontend errors:\nerror: \nsrc/Foo.kt:1:1: unresolved reference\n"));
    assertEquals(
        "frontend errors: src/Bar.kt:2:3: nested error prefix",
        RokokoKosabiShadowRunner.firstMeaningfulLineFromText(
            "error: frontend errors:\nerror: src/Bar.kt:2:3: nested error prefix\n"));
    String longDetail = "src/Long.kt:1:1: " + "x".repeat(RokokoKosabiShadowRunner.MAX_FIELD_LEN);
    RokokoKosabiShadowRunner.ShadowResult truncated =
        new RokokoKosabiShadowRunner.ShadowResult(
            RokokoKosabiShadowRunner.Status.REFUSED,
            1L,
            RokokoKosabiShadowRunner.firstMeaningfulLineFromText(
                "error: frontend errors:\n" + longDetail + "\n"),
            "");
    assertTrue(truncated.getRefusal().startsWith("frontend errors: src/Long.kt:1:1: "));
    assertTrue(truncated.getRefusal().endsWith("..."));
    assertEquals(RokokoKosabiShadowRunner.MAX_FIELD_LEN + 3, truncated.getRefusal().length());
  }

  @Test
  public void multilineFrontendErrorsPreservedAcrossOneShotStderrStdoutAndWorkerMode()
      throws Exception {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path stderrBin =
        writeExecutableScript(
            "fake_kosabi_frontend_stderr.sh",
            "printf '%s\\n%s\\n%s\\n' 'warning: noisy' 'error: frontend errors:'"
                + " 'src/A.kt:4:9: Unresolved reference \"foo\"' >&2\nexit 1");
    Path stdoutBin =
        writeExecutableScript(
            "fake_kosabi_frontend_stdout.sh",
            "printf '%s\\n%s\\n' 'error: frontend errors:'"
                + " 'src/B.kt:7:3: Return type mismatch'\nexit 1");
    Path headerOnlyBin =
        writeExecutableScript(
            "fake_kosabi_frontend_header_only.sh",
            "printf '%s\\n' 'error: frontend errors:' >&2\nexit 1");

    RokokoKosabiShadowRunner runner = new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk");

    RokokoKosabiShadowRunner.ShadowResult stderrRes =
        runner.run(simpleShadowRequest(root, stderrBin, "stderr_fe"));
    assertEquals(RokokoKosabiShadowRunner.Status.REFUSED, stderrRes.getStatus());
    assertEquals(
        "frontend errors: src/A.kt:4:9: Unresolved reference 'foo'", stderrRes.getRefusal());

    RokokoKosabiShadowRunner.ShadowResult stdoutRes =
        runner.run(simpleShadowRequest(root, stdoutBin, "stdout_fe"));
    assertEquals(RokokoKosabiShadowRunner.Status.REFUSED, stdoutRes.getStatus());
    assertEquals("frontend errors: src/B.kt:7:3: Return type mismatch", stdoutRes.getRefusal());

    RokokoKosabiShadowRunner.ShadowResult headerOnlyRes =
        runner.run(simpleShadowRequest(root, headerOnlyBin, "header_only_fe"));
    assertEquals(RokokoKosabiShadowRunner.Status.REFUSED, headerOnlyRes.getStatus());
    assertEquals("frontend errors:", headerOnlyRes.getRefusal());

    Path workerScript =
        writePythonWorkerScript(
            "fake_kosabi_frontend_worker.py",
            "import json, sys\n"
                + "for line in sys.stdin:\n"
                + "  req = json.loads(line)\n"
                + "  sys.stdout.write(json.dumps({\n"
                + "    'id': req['id'],\n"
                + "    'exit_code': 1,\n"
                + "    'stderr': 'error: frontend errors:\\n"
                + "src/W.kt:2:1: Unresolved reference \\'x\\'.\\n"
                + "src/W.kt:5:1: second\\n"
                + "',\n"
                + "  }) + '\\n"
                + "')\n"
                + "  sys.stdout.flush()\n");
    try (RokokoKosabiWorkerPool pool = new RokokoKosabiWorkerPool(1, 50, 60_000L, false)) {
      RokokoKosabiShadowRunner workerRunner =
          new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk", pool);
      RokokoKosabiShadowRunner.ShadowResult workerRes =
          workerRunner.run(simpleShadowRequest(root, workerScript, "worker_fe"));
      assertEquals(RokokoKosabiShadowRunner.Status.REFUSED, workerRes.getStatus());
      assertEquals(
          "frontend errors: src/W.kt:2:1: Unresolved reference 'x'.", workerRes.getRefusal());
      JsonNode typed = telemetry(workerRes);
      assertEquals("01_frontend_errors", typed.path("refusal_code").asText());
      assertEquals("error", typed.path("status").asText());
      assertEquals("worker", typed.path("route").asText());
      assertTrue(typed.path("diagnostic_summary").asText().contains("src/W.kt:5:1: second"));
    }
  }

  private static void assertLegacyDashboardParsing(
      RokokoKosabiShadowRunner.ShadowResult result, String legacyStatus) throws IOException {
    String extras = result.formatExtras();
    String key = RokokoKosabiShadowRunner.EXTRAS_KEY;
    String legacy =
        "status="
            + legacyStatus
            + ";nk_ms="
            + result.getNkMs()
            + ";refusal="
            + result.getRefusal()
            + ";diff="
            + result.getDiff();
    String rawEnvelope = "{\"" + key + "\": [\"" + extras + "\"]}";
    String escapedEnvelope =
        OBJECT_MAPPER.writeValueAsString(ImmutableMap.of(key, List.of(extras)));
    assertFalse(extras.contains("\""));
    assertFalse(extras.contains("\\"));
    assertFalse(extras.contains("\n"));
    assertEquals(5, extras.split(";", -1).length);
    assertTrue(
        extras.getBytes(StandardCharsets.UTF_8).length
            <= RokokoKosabiShadowRunner.MAX_EXTRAS_BYTES);
    for (String envelope : List.of(rawEnvelope, escapedEnvelope)) {
      String entry = OBJECT_MAPPER.readTree(envelope).get(key).get(0).textValue();
      assertEquals(extras, entry);
      // Daily: status and nk_ms; refusals: status and refusal; mismatches: status and diff.
      for (String pattern :
          List.of("status=([^;]+)", "nk_ms=([0-9]+)", "refusal=([^;]*)", "diff=(.*)")) {
        assertEquals(legacyField(legacy, pattern), legacyField(entry, pattern));
      }
      assertEquals(telemetry(result), decodeTelemetry(entry));
    }
  }

  @Test
  public void telemetryRoundTripsThroughBothLoggerEnvelopesWithLegacyFields() throws Exception {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    String header =
        "error: src/Example.kt: not supported by the native ABI yet: the declaration"
            + " example, whose type kotlinc infers from code with errors";
    String message = header + "\n" + "\\\";refusal=forged;diff=forged|\t😀".repeat(30) + "\n";
    Files.writeString(root.resolve("refusal.txt").getPath(), message, StandardCharsets.UTF_8);
    Path fakeBin = writeExecutableScript("long_refusal.sh", "cat refusal.txt >&2\nexit 3");
    var runner = new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk");
    var result =
        runner.run(telemetryRequest(root, fakeBin, ImmutableList.of("-api-version", "2.5")));

    assertLegacyDashboardParsing(result, "REFUSED");
    JsonNode typed = telemetry(result);
    assertEquals(2, typed.path("schema_v").intValue());
    assertEquals("refused", typed.path("status").asText());
    assertEquals("02_inferred_decl", typed.path("refusal_code").asText());
    assertEquals("shadow", typed.path("mode").asText());
    assertEquals("one_shot", typed.path("route").asText());
    assertEquals("2.5.0", typed.path("compiler").asText());
    assertEquals("2.5", typed.path("lv").asText());
    assertEquals("2.5", typed.path("api").asText());
    assertFalse(typed.path("diagnostic_truncated").booleanValue());
    assertEquals(message, typed.path("diagnostic_summary").asText());
    assertTrue(typed.path("mismatch_kind").isNull());
  }

  @Test
  public void selectsRealErrorAfterOversizeWarningsAndCapsUtf8WireBytes() throws Exception {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    String error = "error: frontend errors:\n" + "😀;\\\"|=界\t".repeat(900) + "\n";
    String message = "warning: " + "x".repeat(10 * 1024) + "\n" + error;
    Files.writeString(root.resolve("refusal.txt").getPath(), message, StandardCharsets.UTF_8);
    var runner = new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk");
    for (int exitCode : List.of(1, 3)) {
      Path fakeBin =
          writeExecutableScript(
              "oversize_" + exitCode + ".sh", "cat refusal.txt >&2\nexit " + exitCode);
      var result = runner.run(telemetryRequest(root, fakeBin, ImmutableList.of()));
      assertLegacyDashboardParsing(result, "REFUSED");
      JsonNode typed = telemetry(result);
      assertEquals(exitCode == 1 ? "error" : "refused", typed.path("status").asText());
      assertEquals(exitCode, typed.path("exit_code").intValue());
      assertEquals("01_frontend_errors", typed.path("refusal_code").asText());
      assertEquals("2.5", typed.path("api").asText());
      assertTrue(typed.path("diagnostic_truncated").booleanValue());
      String summary = typed.path("diagnostic_summary").asText();
      assertTrue(summary.startsWith("error: frontend errors:\n😀"));
      assertTrue(error.startsWith(summary));
      assertFalse(Character.isHighSurrogate(summary.charAt(summary.length() - 1)));
    }
  }

  @Test
  public void firstActionReportsDigestFromCasBasenameOnBothRoutes() throws Exception {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    String digest = "0123456789abcdef".repeat(4);
    Path oneShot = writeExecutableScript("one-shot.cas-sha256-" + digest, "exit 3");
    Path worker =
        writePythonWorkerScript(
            "worker.cas-sha256-" + digest,
            "import json, sys\n"
                + "for line in sys.stdin:\n"
                + "  print(json.dumps({'id': json.loads(line)['id'], 'exit_code': 3, 'stderr':"
                + " ''}), flush=True)\n");
    try (RokokoKosabiWorkerPool pool = new RokokoKosabiWorkerPool(1, 50, 60_000L, false)) {
      var runner = new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk", pool);
      for (Path bin : List.of(oneShot, worker)) {
        JsonNode first = telemetry(runner.run(telemetryRequest(root, bin, ImmutableList.of())));
        assertEquals(digest, first.path("rev").asText());
        assertEquals("sha256", first.path("rev_algo").asText());
        assertEquals(bin.equals(oneShot) ? "one_shot" : "worker", first.path("route").asText());
      }
      for (String name :
          List.of(
              "local",
              "plain-" + digest,
              "short.cas-sha256-" + digest.substring(1),
              "uppercase.cas-sha256-" + digest.replace('a', 'A'),
              "not-suffix.cas-sha256-" + digest + ".bin")) {
        Path bin = writeExecutableScript(name, "exit 3");
        JsonNode local = telemetry(runner.run(telemetryRequest(root, bin, ImmutableList.of())));
        assertTrue(name, local.path("rev").isNull());
        assertTrue(name, local.path("rev_algo").isNull());
      }
    }
  }

  @Test
  public void laterTypedErrorDoesNotReplaceLegacyNote() throws Exception {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    Path bin =
        writeExecutableScript(
            "note_then_error",
            "printf '%s\\n' 'note: preserve this first'"
                + " 'error: frontend errors:' 'src/Foo.kt:1: bad type' >&2\nexit 3");
    var runner = new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk");
    var result = runner.run(telemetryRequest(root, bin, ImmutableList.of()));
    assertEquals(
        "note: preserve this first", legacyField(result.formatExtras(), "refusal=([^;]*)"));
    JsonNode typed = telemetry(result);
    assertEquals("01_frontend_errors", typed.path("refusal_code").asText());
    assertEquals(
        "error: frontend errors:\nsrc/Foo.kt:1: bad type\n",
        typed.path("diagnostic_summary").asText());
  }

  @Test
  public void classifiesInferredDeclarationMarkerBeyondCaptureBudget() throws Exception {
    AbsPath root = AbsPath.of(temporaryFolder.getRoot().toPath());
    String prefix = "src/VeryLong.kt: not supported by the native ABI yet: the declaration ";
    String line =
        "error: "
            + prefix
            + "x".repeat(8400)
            + ", whose type kotlinc infers from code with errors\n";
    Files.writeString(root.resolve("refusal.txt").getPath(), line, StandardCharsets.UTF_8);
    Path bin = writeExecutableScript("long_inferred_decl", "cat refusal.txt >&2\nexit 3");
    var runner = new RokokoKosabiShadowRunner(10_000L, () -> "/fake/jdk");
    var result = runner.run(telemetryRequest(root, bin, ImmutableList.of()));
    assertEquals(
        prefix + "x".repeat(200 - prefix.length()) + "...",
        legacyField(result.formatExtras(), "refusal=([^;]*)"));
    JsonNode typed = telemetry(result);
    assertEquals("02_inferred_decl", typed.path("refusal_code").asText());
    assertTrue(typed.path("diagnostic_truncated").booleanValue());
    assertTrue(typed.path("diagnostic_summary").asText().startsWith("error: " + prefix));
    assertFalse(typed.path("diagnostic_summary").asText().contains("whose type"));
  }

  private static RokokoKosabiShadowRunner.ShadowRequest telemetryRequest(
      AbsPath root, Path fakeBin, ImmutableList<String> extraArgs) {
    return new RokokoKosabiShadowRunner.ShadowRequest(
        AbsPath.of(fakeBin),
        root,
        Paths.get("abi_out"),
        ImmutableSortedSet.orderedBy(RelPath.comparator()).add(RelPath.get("src/Foo.kt")).build(),
        ImmutableList.of(),
        extraArgs,
        new LanguageVersion("2.5"),
        ImmutableList.of(),
        false,
        false,
        Optional.empty(),
        RelPath.get("reports"),
        "2.5.0");
  }

  private static String quotePy(String s) {
    return "'" + s.replace("\\", "\\\\").replace("'", "\\'") + "'";
  }
}

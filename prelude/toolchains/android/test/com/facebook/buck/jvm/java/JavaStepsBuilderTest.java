/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.java;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertThrows;
import static org.junit.Assert.assertTrue;

import com.facebook.buck.cd.model.java.AbiGenerationMode;
import com.facebook.buck.cd.model.java.BaseJarCommand;
import com.facebook.buck.cd.model.java.BuildCommand;
import com.facebook.buck.cd.model.java.BuildMode;
import com.facebook.buck.cd.model.java.BuildTargetValue;
import com.facebook.buck.cd.model.java.OutputPathsValue;
import com.facebook.buck.cd.model.java.ResolvedJavacOptions;
import com.facebook.buck.core.build.execution.context.IsolatedExecutionContext;
import com.facebook.buck.core.filesystems.RelPath;
import com.facebook.buck.jvm.cd.command.java.BuildJavaCommand;
import com.facebook.buck.step.StepExecutionResult;
import com.facebook.buck.util.ClassLoaderCache;
import com.facebook.buck.util.Console;
import com.facebook.buck.util.Verbosity;
import java.io.ByteArrayOutputStream;
import java.io.PrintStream;
import java.io.UncheckedIOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.Base64;
import java.util.List;
import java.util.Optional;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;
import java.util.zip.ZipOutputStream;
import javax.tools.ToolProvider;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TemporaryFolder;

public class JavaStepsBuilderTest {
  private static final String EXTERNAL =
      "package dep; public interface External extends java.util.Map<String, String> {}";
  private static final String INHERITED =
      "package p; import dep.External; public abstract class Foo implements External {"
          + " public Entry<String, String> entry; }";
  private static final String DIAGNOSTIC = "KOSABI_JASABI_MISSING_SUPERTYPES: dep.External";

  @Rule public TemporaryFolder temporaryFolder = new TemporaryFolder();

  @Test
  public void ordinarySourceOnlyLibraryRejectsMissingInheritedProvider() throws Exception {
    Compilation compilation = new Compilation();
    assertMissingProvider(compilation.execute(), DIAGNOSTIC);
  }

  @Test
  public void ordinaryLibraryUsesReducedJarAndDirectoryClasspath() throws Exception {
    for (boolean directory : List.of(false, true)) {
      Compilation compilation = new Compilation();
      compilation.model.addSourceOnlyAbiClasspath(
          relative(directory ? compilation.dependencies : compilation.provider));
      compilation.assertSuccess();
    }
  }

  @Test
  public void explicitImportsAndQualifiedOwnersDoNotRequireInheritedProvider() throws Exception {
    for (String source :
        List.of(
            "package p; import dep.External; import java.util.Map.Entry;"
                + " public abstract class Foo implements External { public Entry<?, ?> entry; }",
            "package p; import dep.External; public abstract class Foo implements External {"
                + " public java.util.Map.Entry<?, ?> entry; }")) {
      Compilation compilation = new Compilation();
      compilation.source(source);
      compilation.assertSuccess();
    }
  }

  @Test
  public void inheritedStaticImportsRequireTheirProvider() throws Exception {
    for (String imported : List.of("Entry", "*")) {
      Compilation compilation = new Compilation();
      compilation.source(
          "package p; import static dep.External."
              + imported
              + "; public class Foo { public Entry<?, ?> entry; }");
      assertMissingProvider(compilation.execute(), DIAGNOSTIC);
      compilation.model.addSourceOnlyAbiClasspath(relative(compilation.provider));
      compilation.assertSuccess();
    }
  }

  @Test
  public void outerClassAvailabilityDoesNotSupplyMissingSupertypes() throws Exception {
    Compilation compilation = new Compilation();
    compilation.compileDependency(
        "Middle", "package dep; public interface Middle extends java.util.Map<String, String> {}");
    compilation.compileDependency(
        "External", "package dep; public interface External extends Middle {}");
    compilation.writeJar(compilation.provider, "dep/External.class", "dep/Middle.class");
    Path outerOnly = compilation.root.resolve("outer-only.jar");
    compilation.writeJar(outerOnly, "dep/External.class");
    compilation.model.addSourceOnlyAbiClasspath(relative(outerOnly));
    assertMissingProvider(compilation.execute(), "KOSABI_JASABI_MISSING_SUPERTYPES: dep.Middle");
  }

  @Test
  public void migrationWarnsInsteadOfRejecting() throws Exception {
    Compilation compilation = new Compilation();
    compilation.base.setAbiGenerationMode(AbiGenerationMode.MIGRATING_TO_SOURCE_ONLY);
    StepExecutionResult warning = compilation.execute();
    assertEquals(warning.toString(), 0, warning.getExitCode());
    assertTrue(warning.toString(), warning.getStderr().orElse("").contains(DIAGNOSTIC));
    assertTrue(
        warning.toString(), warning.getStderr().orElse("").contains("Errors: 0. Warnings: 1."));
    compilation.options.addExtraArguments("-Werror");
    StepExecutionResult result = compilation.execute();
    assertMissingProvider(result, DIAGNOSTIC);
    assertTrue(
        result.getStderr().orElse(""), result.getStderr().orElse("").contains("Warnings: 1"));
  }

  @Test
  public void classAndSourceModesDoNotReadValidationClasspath() throws Exception {
    for (AbiGenerationMode mode : List.of(AbiGenerationMode.CLASS, AbiGenerationMode.SOURCE)) {
      Compilation compilation = new Compilation();
      compilation.base.setAbiGenerationMode(mode);
      compilation.model.addSourceOnlyAbiClasspath(
          relative(compilation.root.resolve("missing.jar")));
      compilation.assertSuccess();
    }
  }

  @Test
  public void abiGenerationDoesNotReadLibraryValidationClasspath() throws Exception {
    for (BuildTargetValue.Type type :
        List.of(BuildTargetValue.Type.SOURCE_ABI, BuildTargetValue.Type.SOURCE_ONLY_ABI)) {
      Compilation compilation = new Compilation();
      compilation.source("package p; public class Foo {}");
      compilation.model.setBuildMode(BuildMode.ABI);
      compilation.base.getBuildTargetValueBuilder().setType(type);
      compilation.base.setAbiGenerationMode(
          type == BuildTargetValue.Type.SOURCE_ABI
              ? AbiGenerationMode.SOURCE
              : AbiGenerationMode.SOURCE_ONLY);
      compilation.model.addSourceOnlyAbiClasspath(
          relative(compilation.root.resolve("missing.jar")));
      compilation.assertSuccess();
    }
  }

  @Test
  public void emptyReducedClasspathStillIncludesPlatformTypes() throws Exception {
    Compilation compilation = new Compilation();
    compilation.source(
        "package p; public abstract class Foo implements java.util.Map<String, String> {"
            + " public Entry<String, String> entry; }");
    compilation.base.clearCompileTimeClasspathPaths();
    compilation.assertSuccess();
  }

  @Test
  public void explicitBootClasspathIsAvailableToValidation() throws Exception {
    Compilation compilation = new Compilation();
    compilation.options.addBootclasspathList(relative(compilation.provider));
    compilation.assertSuccess();
  }

  @Test
  public void missingAndCorruptValidationJarsFailClosed() throws Exception {
    for (boolean exists : List.of(false, true)) {
      Compilation compilation = new Compilation();
      Path broken = compilation.root.resolve("broken.jar");
      if (exists) {
        Files.writeString(broken, "not a zip");
      }
      compilation.model.addSourceOnlyAbiClasspath(relative(broken));
      UncheckedIOException failure = assertThrows(UncheckedIOException.class, compilation::execute);
      assertTrue(
          failure.getMessage(),
          failure.getMessage().contains("Cannot read source-only ABI classpath entry"));
      assertTrue(failure.getMessage(), failure.getMessage().contains("broken.jar"));
    }
  }

  @Test
  public void localSourceTypesRemainAvailable() throws Exception {
    Compilation compilation = new Compilation();
    compilation.base.clearCompileTimeClasspathPaths();
    compilation.base.addJavaSrcs(relative(compilation.root.resolve("External.java")));
    compilation.assertSuccess();
  }

  @Test
  public void annotationProcessorGeneratedSourceTypesRemainAvailable() throws Exception {
    assertGeneratedProviderAvailable(false);
  }

  @Test
  public void annotationProcessorGeneratedBinaryTypesRemainAvailable() throws Exception {
    assertGeneratedProviderAvailable(true);
  }

  @Test
  public void annotationProcessorGeneratedDefaultPackageBinaryTypesRemainAvailable()
      throws Exception {
    Compilation compilation = new Compilation();
    compilation.source(
        "public abstract class Foo implements External { public Entry<String, String> entry; }");
    compilation.generateProvider(
        true, "External", "public interface External extends java.util.Map<String, String> {}");
    compilation.assertSuccess();
  }

  private void assertGeneratedProviderAvailable(boolean binary) throws Exception {
    Compilation compilation = new Compilation();
    compilation.generateProvider(binary);
    compilation.assertSuccess();
    try (ZipFile zip = new ZipFile(compilation.root.resolve("output/library.jar").toFile())) {
      assertTrue(zip.getEntry("dep/External.class") != null);
    }
  }

  @Test
  public void unwrittenProcessorOutputDoesNotSupplyAnInheritedProvider() throws Exception {
    Compilation compilation = new Compilation();
    compilation.installProcessor("processingEnv.getFiler().createClassFile(\"dep.External\");");
    assertMissingProvider(compilation.execute(), DIAGNOSTIC);
  }

  @Test
  public void emptyProcessorClassFailsCompilation() throws Exception {
    Compilation compilation = new Compilation();
    compilation.installProcessor(
        "processingEnv.getFiler().createClassFile(\"dep.External\").openOutputStream().close();");
    StepExecutionResult result = compilation.execute();
    assertEquals(result.toString(), 1, result.getExitCode());
    assertTrue(result.toString(), result.getStderr().orElse("").contains("class file truncated"));
  }

  @Test
  public void annotationProcessingDoesNotDisableValidation() throws Exception {
    Compilation compilation = new Compilation();
    compilation.generateProvider(false);
    compilation.source(
        "package p; import dep.Middle; public abstract class Foo implements Middle {"
            + " public Entry<String, String> entry; }");
    compilation.compileDependency(
        "Middle", "package dep; public interface Middle extends java.util.Map<String, String> {}");
    compilation.base.addCompileTimeClasspathPaths(relative(compilation.dependencies));
    assertMissingProvider(compilation.execute(), "KOSABI_JASABI_MISSING_SUPERTYPES: dep.Middle");
  }

  @Test
  public void appliedSourceAnnotationsAreIgnoredButRetainedAnnotationsAreChecked()
      throws Exception {
    for (String retention : List.of("SOURCE", "CLASS", "RUNTIME", "")) {
      Compilation compilation = new Compilation();
      compilation.source(
          "package p; import dep.External; import java.lang.annotation.*; "
              + (retention.isEmpty() ? "" : "@Retention(RetentionPolicy." + retention + ") ")
              + "@interface Applied { Class<?> value(); } public abstract class Foo implements"
              + " External { @Applied(Entry.class) public int value; }");
      if (retention.equals("SOURCE")) {
        compilation.assertSuccess();
      } else {
        assertMissingProvider(compilation.execute(), DIAGNOSTIC);
      }
    }
  }

  @Test
  public void sourceAnnotationValuesInsideRetainedAnnotationsAndDefaultsAreChecked()
      throws Exception {
    for (boolean defaultValue : List.of(false, true)) {
      Compilation compilation = new Compilation();
      compilation.source(
          "package p; import dep.External; import java.lang.annotation.*; "
              + "@Retention(RetentionPolicy.SOURCE) @interface Nested { Class<?> value(); } "
              + "public abstract class Foo implements External { "
              + (defaultValue
                  ? "@interface Retained { Nested value() default @Nested(Entry.class); }"
                  : "@interface Retained { Nested value(); } @Retained(@Nested(Entry.class)) public"
                      + " int value;")
              + " }");
      assertMissingProvider(compilation.execute(), DIAGNOSTIC);
    }
  }

  private static void assertMissingProvider(StepExecutionResult result, String diagnostic) {
    assertEquals(result.toString(), 1, result.getExitCode());
    assertTrue(result.toString(), result.getStderr().orElse("").contains(diagnostic));
  }

  private final class Compilation {
    final Path root = temporaryFolder.newFolder().toPath();
    final Path dependencies = Files.createDirectory(root.resolve("dependencies"));
    final Path provider = root.resolve("provider.jar");
    final BuildCommand.Builder model = BuildCommand.newBuilder().setBuildMode(BuildMode.LIBRARY);
    final BaseJarCommand.Builder base = BaseJarCommand.newBuilder();
    final ResolvedJavacOptions.Builder options =
        ResolvedJavacOptions.newBuilder()
            .setLanguageLevelOptions(
                ResolvedJavacOptions.JavacLanguageLevelOptions.newBuilder()
                    .setSourceLevel("11")
                    .setTargetLevel("11"))
            .addExtraArguments("-proc:none")
            .addExtraArguments("-Xlint:-options");

    Compilation() throws Exception {
      compileDependency("External", EXTERNAL);
      writeJar(provider, "dep/External.class");
      source(INHERITED);
      var paths =
          OutputPathsValue.OutputPaths.newBuilder()
              .setOutputJarDirPath(relative(root.resolve("output")))
              .setOutputJarPath(relative(root.resolve("output/library.jar")))
              .build();
      base.setAbiGenerationMode(AbiGenerationMode.SOURCE_ONLY)
          .setBuildTargetValue(
              BuildTargetValue.newBuilder()
                  .setFullyQualifiedName("//:plain-java-validation")
                  .setType(BuildTargetValue.Type.LIBRARY))
          .setOutputPathsValue(
              OutputPathsValue.newBuilder()
                  .setLibraryTargetFullyQualifiedName("//:plain-java-validation")
                  .setLibraryPaths(paths)
                  .setSourceAbiPaths(paths)
                  .setSourceOnlyAbiPaths(paths))
          .setJarParameters(
              com.facebook.buck.cd.model.java.JarParameters.newBuilder()
                  .setJarPath(paths.getOutputJarPath()))
          .addCompileTimeClasspathPaths(relative(provider))
          .addJavaSrcs(relative(root.resolve("Foo.java")));
    }

    void source(String text) throws Exception {
      Files.writeString(root.resolve("Foo.java"), text);
    }

    void compileDependency(String name, String source) throws Exception {
      Path file = root.resolve(name + ".java");
      Files.writeString(file, source);
      assertEquals(
          0,
          ToolProvider.getSystemJavaCompiler()
              .run(
                  null,
                  null,
                  null,
                  "-classpath",
                  dependencies.toString(),
                  "-d",
                  dependencies.toString(),
                  file.toString()));
    }

    void writeJar(Path jar, String... entries) throws Exception {
      try (ZipOutputStream zip = new ZipOutputStream(Files.newOutputStream(jar))) {
        for (String entry : entries) {
          zip.putNextEntry(new ZipEntry(entry));
          zip.write(Files.readAllBytes(dependencies.resolve(entry)));
          zip.closeEntry();
        }
      }
    }

    void generateProvider(boolean binary) throws Exception {
      generateProvider(binary, "dep.External", EXTERNAL);
    }

    void generateProvider(boolean binary, String name, String definition) throws Exception {
      compileDependency("External", definition);
      String output =
          binary
              ? "try (java.io.OutputStream out = processingEnv.getFiler().createClassFile(\""
                  + name
                  + "\").openOutputStream()) { out.write(java.util.Base64.getDecoder().decode(\""
                  + Base64.getEncoder()
                      .encodeToString(
                          Files.readAllBytes(
                              dependencies.resolve(name.replace('.', '/') + ".class")))
                  + "\")); }"
              : "try (java.io.Writer out = processingEnv.getFiler().createSourceFile(\""
                  + name
                  + "\").openWriter()) { out.write(\""
                  + definition
                  + "\"); }";
      installProcessor(output);
      base.clearCompileTimeClasspathPaths();
    }

    void installProcessor(String output) throws Exception {
      compileDependency(
          "ProviderProcessor",
          "public class ProviderProcessor extends javax.annotation.processing.AbstractProcessor {"
              + " private boolean generated; public java.util.Set<String>"
              + " getSupportedAnnotationTypes() { return java.util.Set.of(\"*\"); } public"
              + " javax.lang.model.SourceVersion getSupportedSourceVersion() { return"
              + " javax.lang.model.SourceVersion.latestSupported(); } public boolean"
              + " process(java.util.Set<? extends javax.lang.model.element.TypeElement>"
              + " annotations, javax.annotation.processing.RoundEnvironment round) { if"
              + " (!generated) { generated = true; try { "
              + output
              + " } catch (java.io.IOException e) { throw new java.io.UncheckedIOException(e); } }"
              + " return false; } }");
      options
          .clearExtraArguments()
          .addExtraArguments("-proc:full")
          .addExtraArguments("-Xlint:-options");
      options.setJavaAnnotationProcessorParams(
          ResolvedJavacOptions.JavacPluginParams.newBuilder()
              .addPluginProperties(
                  ResolvedJavacOptions.ResolvedJavacPluginProperties.newBuilder()
                      .setSupportsAbiGenerationFromSource(true)
                      .setRunsOnJavaOnly(true)
                      .addProcessorNames("ProviderProcessor")
                      .addClasspath(relative(dependencies))));
    }

    StepExecutionResult execute() throws Exception {
      model.setBaseJarCommand(base.setResolvedJavacOptions(options));
      BuildJavaCommand command =
          BuildJavaCommand.Companion.fromProto(
              BuildCommand.parseFrom(model.build().toByteArray()),
              Optional.of(RelPath.get(relative(root.resolve("scratch")))));
      JavaStepsBuilder builder = new JavaStepsBuilder(command);
      ByteArrayOutputStream diagnostics = new ByteArrayOutputStream();
      try (ClassLoaderCache cache = new ClassLoaderCache();
          PrintStream stderr = new PrintStream(diagnostics, true, StandardCharsets.UTF_8)) {
        var context =
            new IsolatedExecutionContext(
                cache,
                new Console(Verbosity.STANDARD_INFORMATION, stderr, stderr),
                builder.getRuleCellRoot());
        for (var step : builder.getSteps()) {
          StepExecutionResult result = step.executeIsolatedStep(context);
          if (result.getExitCode() != 0) {
            return result;
          }
        }
      }
      return new StepExecutionResult(0, Optional.of(diagnostics.toString(StandardCharsets.UTF_8)));
    }

    void assertSuccess() throws Exception {
      StepExecutionResult result = execute();
      assertEquals(result.toString(), 0, result.getExitCode());
      assertTrue(Files.isRegularFile(root.resolve("output/library.jar")));
      assertFalse(result.getStderr().orElse("").contains("KOSABI_JASABI"));
    }
  }

  private static String relative(Path path) {
    return Paths.get("").toAbsolutePath().relativize(path.toAbsolutePath()).toString();
  }
}

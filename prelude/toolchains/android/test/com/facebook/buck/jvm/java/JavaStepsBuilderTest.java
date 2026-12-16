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
import com.facebook.buck.core.filesystems.AbsPath;
import com.facebook.buck.core.filesystems.RelPath;
import com.facebook.buck.jvm.cd.command.java.BuildJavaCommand;
import com.facebook.buck.jvm.java.abi.StubJar;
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
import java.util.ArrayList;
import java.util.Base64;
import java.util.List;
import java.util.Map;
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
  public void constantProviderSelectionPreservesNormalConsumersAcrossAllAbiViews()
      throws Exception {
    for (boolean text : List.of(false, true)) {
      Compilation compilation = constantCompilation();
      String type = text ? "String" : "int";
      Object expected = text ? "partsuffix" : Integer.valueOf(7);
      if (text) {
        compilation.compileDependency(
            "External",
            "package dep; public class External { public static final String VALUE = \"part\"; }");
        compilation.writeJar(compilation.provider, "dep/External.class");
        compilation.source(
            "package p; public class Foo { public static final String VALUE = dep.External.VALUE +"
                + " \"suffix\"; }");
      }
      compilation.base.setAbiGenerationMode(AbiGenerationMode.CLASS);
      compilation.assertSuccess();
      Path library = compilation.root.resolve("full.jar");
      Files.copy(compilation.root.resolve("output/library.jar"), library);
      Path classAbi = compilation.root.resolve("class-abi.jar");
      new StubJar(AbsPath.of(library), false).writeTo(AbsPath.of(classAbi));
      assertConstantConsumer(library, type, expected, true);
      assertConstantConsumer(classAbi, type, expected, true);

      compilation.base.setAbiGenerationMode(AbiGenerationMode.SOURCE_ONLY);
      compilation.base.getBuildTargetValueBuilder().setType(BuildTargetValue.Type.SOURCE_ONLY_ABI);
      compilation.model.setBuildMode(BuildMode.ABI);
      compilation.base.clearCompileTimeClasspathPaths();
      compilation.assertSuccess();
      assertConstantConsumer(compilation.root.resolve("output/library.jar"), type, expected, false);

      compilation.model.setBuildMode(BuildMode.LIBRARY);
      compilation.base.getBuildTargetValueBuilder().setType(BuildTargetValue.Type.LIBRARY);
      compilation.base.addCompileTimeClasspathPaths(relative(compilation.provider));
      assertMissingProvider(
          compilation.execute(), "SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS: dep.External");
      compilation.model.addSourceOnlyAbiClasspath(relative(compilation.provider));
      compilation.assertSuccess();
      compilation.model.setBuildMode(BuildMode.ABI);
      compilation.base.getBuildTargetValueBuilder().setType(BuildTargetValue.Type.SOURCE_ONLY_ABI);
      compilation.assertSuccess();
      assertConstantConsumer(compilation.root.resolve("output/library.jar"), type, expected, true);
    }
  }

  @Test
  public void constantValidationDoesNotChangeClassOrSourceModes() throws Exception {
    for (AbiGenerationMode mode : List.of(AbiGenerationMode.CLASS, AbiGenerationMode.SOURCE)) {
      Compilation compilation = constantCompilation();
      compilation.base.setAbiGenerationMode(mode);
      compilation.model.addSourceOnlyAbiClasspath(relative(compilation.root.resolve("absent.jar")));
      compilation.assertSuccess();
    }
  }

  private void assertConstantConsumer(Path jar, String type, Object expected, boolean succeeds)
      throws Exception {
    Path output = temporaryFolder.newFolder().toPath();
    Path source = output.resolve("Consumer.java");
    Files.writeString(
        source,
        "package p; public class Consumer {"
            + " @java.lang.annotation.Retention(java.lang.annotation.RetentionPolicy.RUNTIME)"
            + " public @interface Value { "
            + type
            + " value(); }"
            + " @Value(Foo.VALUE) public static class Annotated {} }");
    var compiler = ToolProvider.getSystemJavaCompiler();
    var diagnostics = new javax.tools.DiagnosticCollector<javax.tools.JavaFileObject>();
    boolean compiled;
    try (var manager =
        compiler.getStandardFileManager(
            diagnostics, java.util.Locale.ROOT, StandardCharsets.UTF_8)) {
      compiled =
          compiler
              .getTask(
                  null,
                  manager,
                  diagnostics,
                  List.of(
                      "-proc:none",
                      "-source",
                      "11",
                      "-target",
                      "11",
                      "-Xlint:-options",
                      "-classpath",
                      jar.toString(),
                      "-d",
                      output.toString()),
                  null,
                  manager.getJavaFileObjects(source))
              .call();
    }
    assertEquals(diagnostics.getDiagnostics().toString(), succeeds, compiled);
    if (!succeeds) {
      assertTrue(
          diagnostics.getDiagnostics().toString(),
          diagnostics.getDiagnostics().stream()
              .anyMatch(d -> d.getMessage(java.util.Locale.ROOT).contains("constant")));
      return;
    }
    try (var loader =
        new java.net.URLClassLoader(new java.net.URL[] {output.toUri().toURL()}, null)) {
      var annotation = loader.loadClass("p.Consumer$Annotated").getDeclaredAnnotations()[0];
      assertEquals(expected, annotation.annotationType().getMethod("value").invoke(annotation));
    }
  }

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

  @Test
  public void constantProviderIsRequiredForOrdinarySourceOnlyLibraries() throws Exception {
    Compilation compilation = constantCompilation();
    assertMissingProvider(
        compilation.execute(), "SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS: dep.External");
    compilation.model.addSourceOnlyAbiClasspath(relative(compilation.provider));
    compilation.assertSuccess();
  }

  @Test
  public void nonPrivateConstantsAndPrivateDependencyChainsRequireProviders() throws Exception {
    for (String declaration :
        List.of(
            "public static final int VALUE = dep.External.VALUE;",
            "protected static final int VALUE = dep.External.VALUE;",
            "static final int VALUE = dep.External.VALUE;",
            "private static final int FIRST = dep.External.VALUE;"
                + " private static final int SECOND = FIRST + 1;"
                + " public static final int VALUE = SECOND;",
            "private static class Hidden { static final int VALUE = dep.External.VALUE; }"
                + " public static final int VALUE = Hidden.VALUE;",
            "private static class Hidden { public static final int VALUE = dep.External.VALUE;"
                + " }",
            "private interface Hidden { int VALUE = dep.External.VALUE; }")) {
      Compilation compilation = constantCompilation();
      compilation.source("package p; public class Foo { " + declaration + " }");
      assertMissingProvider(
          compilation.execute(), "SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS: dep.External");
    }
  }

  @Test
  public void implementationOnlyConstantReferencesRemainAllowed() throws Exception {
    for (String declaration :
        List.of(
            "private static final int VALUE = dep.External.VALUE;",
            "public static final int VALUE = Integer.parseInt(\"1\") + dep.External.VALUE;",
            "public int value() { return dep.External.VALUE; }",
            "private static class Hidden { private static final int VALUE = dep.External.VALUE;"
                + " }")) {
      Compilation compilation = constantCompilation();
      compilation.source("package p; public class Foo { " + declaration + " }");
      compilation.assertSuccess();
    }
  }

  @Test
  public void sourceAnnotationsDiscardConstantReferencesButRetainedValuesKeepThem()
      throws Exception {
    for (String retention : List.of("SOURCE", "CLASS", "RUNTIME", "")) {
      Compilation compilation = constantCompilation();
      compilation.source(
          "package p; import java.lang.annotation.*; "
              + (retention.isEmpty() ? "" : "@Retention(RetentionPolicy." + retention + ") ")
              + "@interface Applied { int value(); } public class Foo {"
              + " private static final int ALIAS = dep.External.VALUE;"
              + " @Applied(ALIAS) public int field; }");
      if (retention.equals("SOURCE")) {
        compilation.assertSuccess();
      } else {
        assertMissingProvider(
            compilation.execute(), "SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS: dep.External");
      }
    }
  }

  @Test
  public void constantsInsideNestedSourceAnnotationValuesAndDefaultsRemainChecked()
      throws Exception {
    for (boolean defaultValue : List.of(false, true)) {
      Compilation compilation = constantCompilation();
      compilation.source(
          "package p; import java.lang.annotation.*;"
              + " @Retention(RetentionPolicy.SOURCE) @interface Nested { int value(); }"
              + " public class Foo {"
              + (defaultValue
                  ? "@interface Retained { Nested value() default @Nested(dep.External.VALUE); }"
                  : "@interface Retained { Nested value(); }"
                      + " @Retained(@Nested(dep.External.VALUE)) public int field;")
              + " }");
      assertMissingProvider(
          compilation.execute(), "SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS: dep.External");
    }
  }

  @Test
  public void sourceAnnotationDeclarationsStillSupplyOrdinaryConstants() throws Exception {
    Compilation compilation = constantCompilation();
    compilation.compileDependency(
        "External",
        "package dep; @java.lang.annotation.Retention(java.lang.annotation.RetentionPolicy.SOURCE)"
            + " public @interface External { int VALUE = 7; }");
    compilation.writeJar(compilation.provider, "dep/External.class");
    assertMissingProvider(
        compilation.execute(), "SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS: dep.External");
    compilation.model.addSourceOnlyAbiClasspath(relative(compilation.provider));
    compilation.assertSuccess();
  }

  @Test
  public void constantMigrationWarnsAndRespectsWarningsAsErrors() throws Exception {
    Compilation compilation = constantCompilation();
    compilation.base.setAbiGenerationMode(AbiGenerationMode.MIGRATING_TO_SOURCE_ONLY);
    StepExecutionResult result = compilation.execute();
    assertEquals(result.toString(), 0, result.getExitCode());
    assertTrue(
        result.getStderr().orElse(""),
        result
            .getStderr()
            .orElse("")
            .contains("SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS: dep.External"));
    compilation.options.addExtraArguments("-Werror");
    assertMissingProvider(
        compilation.execute(), "SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS: dep.External");
  }

  @Test
  public void constantValidationUsesPlatformBootDirectoryAndLocalSourceProviders()
      throws Exception {
    Compilation platform = constantCompilation();
    platform.source(
        "package p; public class Foo { public static final int VALUE = Integer.MAX_VALUE; }");
    platform.assertSuccess();
    platform.source(
        "package p; public class Foo { public static final String VALUE ="
            + " javax.xml.XMLConstants.NULL_NS_URI; }");
    platform.assertSuccess();
    platform.source(
        "package p; public class Foo { public static final short VALUE ="
            + " org.w3c.dom.Node.ELEMENT_NODE; }");
    platform.assertSuccess();
    Compilation boot = constantCompilation();
    boot.options.addBootclasspathList(relative(boot.provider));
    boot.assertSuccess();
    Compilation directory = constantCompilation();
    directory.model.addSourceOnlyAbiClasspath(relative(directory.dependencies));
    directory.assertSuccess();
    Compilation local = constantCompilation();
    local.base.clearCompileTimeClasspathPaths();
    local.base.addJavaSrcs(relative(local.root.resolve("External.java")));
    local.assertSuccess();
  }

  @Test
  public void generatedSourceAndBinaryConstantProvidersRemainAvailable() throws Exception {
    for (boolean binary : List.of(false, true)) {
      Compilation compilation = constantCompilation();
      compilation.generateProvider(
          binary,
          "dep.External",
          "package dep; public class External { public static final int VALUE = 7; }");
      compilation.assertSuccess();
    }
  }

  @Test
  public void outerClassDoesNotSupplyNestedConstantProvider() throws Exception {
    Compilation compilation = constantCompilation();
    compilation.compileDependency(
        "External",
        "package dep; public class External { public static class Nested {"
            + " public static final int VALUE = 7; } }");
    compilation.writeJar(compilation.provider, "dep/External.class", "dep/External$Nested.class");
    Path outer = compilation.root.resolve("outer.jar");
    compilation.writeJar(outer, "dep/External.class");
    compilation.model.addSourceOnlyAbiClasspath(relative(outer));
    compilation.source(
        "package p; public class Foo { public static final int VALUE = dep.External.Nested.VALUE;"
            + " }");
    assertMissingProvider(
        compilation.execute(), "SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS: dep.External.Nested");
  }

  @Test
  public void namedAndWildcardStaticConstantImportsRequireTheirProvider() throws Exception {
    for (String imported : List.of("VALUE", "*")) {
      Compilation compilation = constantCompilation();
      compilation.source(
          "package p; import static dep.External."
              + imported
              + "; public class Foo { public static final int RESULT = VALUE; }");
      assertMissingProvider(
          compilation.execute(), "SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS: dep.External");
    }
  }

  @Test
  public void inheritedConstantsRequireEveryClassJavacSearches() throws Exception {
    List<String> unreported = new ArrayList<>();
    for (String[] row :
        new String[][] {
          {
            "public class Foo { private static final int ALIAS = dep.Sub.V;"
                + " public static final int VALUE = ALIAS; }",
            "base",
            "dep.Sub"
          },
          {"public class Foo { public static final int VALUE = dep.Sub.V; }", "base", "dep.Sub"},
          {
            "public class Foo { public @interface Value { int value(); }"
                + " @Value(dep.Sub.V) public int field; }",
            "base",
            "dep.Sub"
          },
          {
            "public class Foo { private static final int ALIAS = dep.Impl.V;"
                + " public static final int VALUE = ALIAS; }",
            "base",
            "dep.Impl"
          },
          {
            "public class Foo { private static final int ALIAS = dep.ISub.V;"
                + " public static final int VALUE = ALIAS; }",
            "base",
            "dep.ISub"
          },
          {
            "public class Foo { public static final int VALUE = dep.SubWithNested.Nested.V; }",
            "base",
            "dep.SubWithNested"
          },
          {
            "public class Foo extends dep.Sub { public static final int VALUE = V; }",
            "base",
            "dep.Sub"
          },
          {
            "import static dep.Sub.V; public class Foo { public static final int VALUE = V; }",
            "base",
            "dep.Sub"
          },
          {
            "import static dep.Sub.*; public class Foo { public static final int VALUE = V; }",
            "base",
            "dep.Sub"
          },
          {
            "public class Foo { public static final int VALUE = dep.SubWithIface.V; }",
            "base,sub",
            "dep.OffIface"
          },
          {
            "public class Foo { public static final int VALUE = dep.IfaceSubOffBase.V; }",
            "base,sub",
            "dep.OffRoot"
          },
          {
            "import static dep.SubOfBase2.V; public class Foo {"
                + " public static final int VALUE = V; }",
            "base2,sub",
            "dep.OffRoot"
          },
          {
            "public class Foo extends dep.SubWithIface { public static final int VALUE = V; }",
            "base,sub",
            "dep.OffIface"
          },
        }) {
      Compilation compilation = inheritedConstantCompilation(row[1]);
      compilation.source("package p; " + row[0]);
      StepExecutionResult result = compilation.execute();
      String stderr = result.getStderr().orElse("");
      if (result.getExitCode() != 1
          || !stderr.contains("SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS: " + row[2] + "\n")) {
        unreported.add(row[0] + " (expected " + row[2] + "): " + stderr);
      }
    }
    assertEquals(List.of(), unreported);
  }

  @Test
  public void inheritedConstantsResolvableOnTheReducedClasspathRemainAllowed() throws Exception {
    List<String> rejected = new ArrayList<>();
    for (String[] row :
        new String[][] {
          {
            "public class Foo { private static final int ALIAS = dep.Base.V;"
                + " public static final int VALUE = ALIAS; }",
            "base"
          },
          {
            "public class Foo { private static final int ALIAS = dep.Sub.V;"
                + " public static final int VALUE = ALIAS; }",
            "base,sub"
          },
          {"public class Foo { public static final int VALUE = dep.SubOfBase2.V; }", "base2,sub"},
          {
            "public class Foo extends dep.Sub { private static final int OWN = 1;"
                + " public static final int VALUE = OWN; }",
            "base"
          },
          {
            "import static dep.Base.V; public class Foo { public static final int VALUE = V; }",
            "base"
          },
          {
            "import static dep.Base.V; public class Foo implements dep.OffIface {"
                + " public static final int VALUE = V; }",
            "base"
          },
          {
            "public class Foo { static final int OWN = 1; public static class Inner extends dep.Sub"
                + " { public static final int VALUE = OWN; } }",
            "base"
          },
        }) {
      Compilation compilation = inheritedConstantCompilation(row[1]);
      compilation.source("package p; " + row[0]);
      StepExecutionResult result = compilation.execute();
      if (result.getExitCode() != 0) {
        rejected.add(row[0] + ": " + result.getStderr().orElse(""));
      }
    }
    assertEquals(List.of(), rejected);
  }

  @Test
  public void constantsReachedThroughAnotherSourceFileResolveAgainstThatFilesImports()
      throws Exception {
    String marker = "SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS: ";
    List<String> wrong = new ArrayList<>();
    // Foo.java references A.X; A.java, in the same compilation, declares X with its own imports.
    for (String[] row :
        new String[][] {
          // A.java, Foo.java's own imports, reduced classpath, classes named (none: builds)
          {"import static dep.Base.V; class A { static final int X = V; }", "", "base", ""},
          {"import static dep.Base.*; class A { static final int X = V; }", "", "base", ""},
          {
            "import static dep.Base.V; class A { static final int X = V; }",
            "import static dep.Base2.V;",
            "base",
            ""
          },
          {"import static dep.Sub.V; class A { static final int X = V; }", "", "base,sub", ""},
          {"import dep.Sub; class A { static final int X = Sub.V; }", "", "base,sub", ""},
          {
            "import dep.BaseWithNested.Nested; class A { static final int X = Nested.V; }",
            "",
            "base",
            ""
          },
          {"import static dep.Base.V; class A { static final int X = V; }", "", "off", "dep.Base"},
          {"import static dep.Base.*; class A { static final int X = V; }", "", "off", "dep.Base"},
          {"import static dep.Sub.V; class A { static final int X = V; }", "", "base", "dep.Sub"},
          {"import dep.Sub; class A { static final int X = Sub.V; }", "", "base", "dep.Sub"},
          {
            "import dep.BaseWithNested.Nested; class A { static final int X = Nested.V; }",
            "",
            "off",
            "dep.BaseWithNested, dep.BaseWithNested.Nested"
          },
        }) {
      Compilation compilation = inheritedConstantCompilation(row[2]);
      compilation.source(
          "package p; "
              + row[1]
              + " public class Foo { public static final int VALUE = A.X;"
              + " public @interface Ann { int value(); } @Ann(A.X) public int field; }");
      Path second = compilation.root.resolve("A.java");
      Files.writeString(second, "package p; " + row[0]);
      compilation.base.addJavaSrcs(relative(second));
      StepExecutionResult result = compilation.execute();
      List<String> named = new ArrayList<>();
      result
          .getStderr()
          .orElse("")
          .lines()
          .filter(line -> line.contains(marker))
          .forEach(
              line -> named.add(line.substring(line.indexOf(marker) + marker.length()).trim()));
      boolean expected =
          row[3].isEmpty()
              ? result.getExitCode() == 0 && named.isEmpty()
              : result.getExitCode() == 1
                  && !named.isEmpty()
                  && named.stream().allMatch(row[3]::equals);
      if (!expected) {
        wrong.add(
            row[0]
                + " | "
                + row[1]
                + " | "
                + row[2]
                + ": exit "
                + result.getExitCode()
                + ", "
                + named);
      }
    }
    assertEquals(List.of(), wrong);
  }

  /**
   * Providers on the full classpath: {@code base} (the classes that declare {@code V}), {@code sub}
   * (subtypes that inherit it), {@code base2} ({@code Base2 extends OffRoot} declares it) and
   * {@code off} (supertypes that do not declare it). {@code selected} lists those on the reduced
   * classpath.
   */
  private Compilation inheritedConstantCompilation(String selected) throws Exception {
    Compilation compilation = new Compilation();
    for (String[] dependency :
        new String[][] {
          {"Base", "public class Base { public static final int V = 7; }"},
          {"BaseIface", "public interface BaseIface { int V = 7; }"},
          {
            "BaseWithNested",
            "public class BaseWithNested { public static class Nested {"
                + " public static final int V = 7; } }"
          },
          {"OffIface", "public interface OffIface {}"},
          {"OffRoot", "public class OffRoot {}"},
          {"Base2", "public class Base2 extends OffRoot { public static final int V = 7; }"},
          {"Sub", "public class Sub extends Base {}"},
          {"Impl", "public class Impl implements BaseIface {}"},
          {"ISub", "public interface ISub extends BaseIface {}"},
          {"SubWithNested", "public class SubWithNested extends BaseWithNested {}"},
          {"SubWithIface", "public class SubWithIface extends Base implements OffIface {}"},
          {
            "IfaceSubOffBase",
            "public class IfaceSubOffBase extends OffRoot implements BaseIface {}"
          },
          {"SubOfBase2", "public class SubOfBase2 extends Base2 {}"},
        }) {
      compilation.compileDependency(dependency[0], "package dep; " + dependency[1]);
    }
    Map<String, String[]> jars =
        Map.of(
            "base",
            new String[] {
              "dep/Base.class",
              "dep/BaseIface.class",
              "dep/BaseWithNested.class",
              "dep/BaseWithNested$Nested.class"
            },
            "base2",
            new String[] {"dep/Base2.class"},
            "off",
            new String[] {"dep/OffIface.class", "dep/OffRoot.class"},
            "sub",
            new String[] {
              "dep/Sub.class",
              "dep/Impl.class",
              "dep/ISub.class",
              "dep/SubWithNested.class",
              "dep/SubWithIface.class",
              "dep/IfaceSubOffBase.class",
              "dep/SubOfBase2.class"
            });
    List<String> reduced = List.of(selected.split(","));
    for (Map.Entry<String, String[]> jar : jars.entrySet()) {
      Path path = compilation.root.resolve(jar.getKey() + ".jar");
      compilation.writeJar(path, jar.getValue());
      compilation.base.addCompileTimeClasspathPaths(relative(path));
      if (reduced.contains(jar.getKey())) {
        compilation.model.addSourceOnlyAbiClasspath(relative(path));
      }
    }
    return compilation;
  }

  private Compilation constantCompilation() throws Exception {
    Compilation compilation = new Compilation();
    compilation.compileDependency(
        "External", "package dep; public class External { public static final int VALUE = 7; }");
    compilation.writeJar(compilation.provider, "dep/External.class");
    compilation.source(
        "package p; public class Foo { public static final int VALUE = dep.External.VALUE; }");
    return compilation;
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

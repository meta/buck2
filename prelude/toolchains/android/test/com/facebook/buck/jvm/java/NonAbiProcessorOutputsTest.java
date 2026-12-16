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
import static org.junit.Assert.assertTrue;

import com.facebook.buck.jvm.java.abi.source.api.NonAbiProcessorOutputs;
import com.google.common.collect.ImmutableList;
import com.google.common.collect.ImmutableSet;
import com.sun.source.util.JavacTask;
import com.sun.source.util.Trees;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.io.Writer;
import java.net.URI;
import java.util.Set;
import javax.annotation.processing.AbstractProcessor;
import javax.annotation.processing.ProcessingEnvironment;
import javax.annotation.processing.Processor;
import javax.annotation.processing.RoundEnvironment;
import javax.lang.model.SourceVersion;
import javax.lang.model.element.TypeElement;
import javax.tools.DiagnosticCollector;
import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.SimpleJavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.StandardLocation;
import javax.tools.ToolProvider;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TemporaryFolder;

/** Compiles with javac through a {@link ListenableFileManager} that reports to the recorder. */
public class NonAbiProcessorOutputsTest {
  @Rule public TemporaryFolder temporaryFolder = new TemporaryFolder();

  @Test
  public void testRecordsOnlyTypesThatWrappedProcessorsGenerate() throws IOException {
    NonAbiProcessorOutputs outputs = new NonAbiProcessorOutputs();

    compile(
        outputs,
        outputs.wrap(new SourceGenerator("com.example", "FromNonAbiProcessor")),
        new SourceGenerator("com.example", "FromAbiProcessor"));

    assertEquals(ImmutableSet.of("com.example.FromNonAbiProcessor"), outputs.getGeneratedTypes());
  }

  @Test
  public void testWrappedProcessorsGetTheJavacProcessingEnvironment() throws IOException {
    NonAbiProcessorOutputs outputs = new NonAbiProcessorOutputs();
    CastingProcessor casting = new CastingProcessor();
    TreesProcessor trees = new TreesProcessor();

    compile(outputs, outputs.wrap(casting), outputs.wrap(trees));

    assertTrue(casting.gotJavacProcessingEnvironment);
    assertTrue(trees.gotTrees);
  }

  private void compile(NonAbiProcessorOutputs outputs, Processor... processors) throws IOException {
    JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
    DiagnosticCollector<JavaFileObject> diagnostics = new DiagnosticCollector<>();
    try (StandardJavaFileManager standardFileManager =
        compiler.getStandardFileManager(diagnostics, null, null)) {
      standardFileManager.setLocation(
          StandardLocation.SOURCE_OUTPUT, ImmutableList.of(temporaryFolder.newFolder("sources")));
      standardFileManager.setLocation(
          StandardLocation.CLASS_OUTPUT, ImmutableList.of(temporaryFolder.newFolder("classes")));
      ListenableFileManager fileManager = new ListenableFileManager(standardFileManager);
      fileManager.setNonAbiProcessorOutputs(outputs);
      JavaCompiler.CompilationTask task =
          compiler.getTask(
              null,
              fileManager,
              diagnostics,
              ImmutableList.of(),
              null,
              ImmutableList.of(
                  new SourceFile("com/example/Root.java", "package com.example; class Root { }")));
      task.setProcessors(ImmutableList.copyOf(processors));
      assertTrue(diagnostics.getDiagnostics().toString(), task.call());
    }
  }

  private static class SourceFile extends SimpleJavaFileObject {
    private final String contents;

    private SourceFile(String path, String contents) {
      super(URI.create("string:///" + path), Kind.SOURCE);
      this.contents = contents;
    }

    @Override
    public CharSequence getCharContent(boolean ignoreEncodingErrors) {
      return contents;
    }
  }

  private abstract static class TestProcessor extends AbstractProcessor {
    @Override
    public Set<String> getSupportedAnnotationTypes() {
      return ImmutableSet.of("*");
    }

    @Override
    public SourceVersion getSupportedSourceVersion() {
      return SourceVersion.latestSupported();
    }

    @Override
    public boolean process(Set<? extends TypeElement> annotations, RoundEnvironment roundEnv) {
      return false;
    }
  }

  /** Generates one class in the first round. */
  private static class SourceGenerator extends TestProcessor {
    private final String packageName;
    private final String simpleName;
    private boolean generated = false;

    private SourceGenerator(String packageName, String simpleName) {
      this.packageName = packageName;
      this.simpleName = simpleName;
    }

    @Override
    public boolean process(Set<? extends TypeElement> annotations, RoundEnvironment roundEnv) {
      if (!generated) {
        generated = true;
        try (Writer writer =
            processingEnv
                .getFiler()
                .createSourceFile(packageName + "." + simpleName)
                .openWriter()) {
          writer.write(String.format("package %s; class %s { }", packageName, simpleName));
        } catch (IOException e) {
          throw new UncheckedIOException(e);
        }
      }
      return false;
    }
  }

  /** Casts its environment to javac's implementation, as processors built on javac internals do. */
  private static class CastingProcessor extends TestProcessor {
    private boolean gotJavacProcessingEnvironment = false;

    @Override
    public synchronized void init(ProcessingEnvironment processingEnv) {
      super.init(processingEnv);
      try {
        Class.forName("com.sun.tools.javac.processing.JavacProcessingEnvironment")
            .cast(processingEnv);
      } catch (ClassNotFoundException e) {
        throw new AssertionError(e);
      }
      gotJavacProcessingEnvironment = true;
    }
  }

  /** Gets the compiler tree API from its environment, which only javac's implementation offers. */
  private static class TreesProcessor extends TestProcessor {
    private boolean gotTrees = false;

    @Override
    public synchronized void init(ProcessingEnvironment processingEnv) {
      super.init(processingEnv);
      Trees.instance(processingEnv);
      JavacTask.instance(processingEnv);
      gotTrees = true;
    }
  }
}

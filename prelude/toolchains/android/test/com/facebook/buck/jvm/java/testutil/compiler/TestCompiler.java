/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.java.testutil.compiler;

import static org.hamcrest.MatcherAssert.assertThat;
import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;

import com.facebook.buck.jvm.java.abi.source.FrontendOnlyJavacTask;
import com.facebook.buck.jvm.java.abi.source.api.ErrorSuppressingDiagnosticListener;
import com.facebook.buck.jvm.java.abi.source.api.NonAbiProcessorOutputs;
import com.facebook.buck.jvm.java.lang.model.ElementsExtended;
import com.facebook.buck.jvm.java.plugin.adapter.BuckJavacPlugin;
import com.facebook.buck.jvm.java.plugin.adapter.BuckJavacTask;
import com.facebook.buck.jvm.java.plugin.adapter.TreesMessager;
import com.facebook.buck.util.zip.DeterministicManifest;
import com.google.common.base.Joiner;
import com.google.common.io.ByteStreams;
import com.sun.source.tree.CompilationUnitTree;
import com.sun.source.util.JavacTask;
import com.sun.source.util.TaskListener;
import com.sun.source.util.Trees;
import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.lang.reflect.InvocationTargetException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.Collections;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Set;
import java.util.function.Consumer;
import java.util.stream.Collectors;
import javax.annotation.processing.Messager;
import javax.annotation.processing.Processor;
import javax.lang.model.element.Element;
import javax.lang.model.element.TypeElement;
import javax.lang.model.util.Types;
import javax.tools.Diagnostic;
import javax.tools.DiagnosticListener;
import javax.tools.FileObject;
import javax.tools.ForwardingJavaFileManager;
import javax.tools.JavaCompiler;
import javax.tools.JavaFileManager;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import org.hamcrest.Matchers;
import org.junit.rules.ExternalResource;
import org.junit.rules.TemporaryFolder;

/**
 * A {@link org.junit.Rule} for working with javac in tests.
 *
 * <p>Add it as a public field like this:
 *
 * <p>
 *
 * <pre>
 * &#64;Rule
 * public TestCompiler testCompiler = new TestCompiler();
 * </pre>
 */
public class TestCompiler extends ExternalResource implements AutoCloseable {
  private final TemporaryFolder inputFolder = new TemporaryFolder();
  private final TemporaryFolder outputFolder = new TemporaryFolder();
  private final Classes classes = new ClassesImpl(outputFolder);
  private final JavaCompiler javaCompiler = ToolProvider.getSystemJavaCompiler();
  private final DiagnosticMessageCollector<JavaFileObject> diagnosticCollector =
      new DiagnosticMessageCollector<>();
  private final StandardJavaFileManager fileManager =
      javaCompiler.getStandardFileManager(diagnosticCollector, null, null);
  private final List<JavaFileObject> sourceFiles = new ArrayList<>();
  private final List<String> additionalOptions = new ArrayList<>();
  private final List<Processor> addedProcessors = new ArrayList<>();
  private final NonAbiProcessorOutputs nonAbiProcessorOutputs = new NonAbiProcessorOutputs();
  private boolean recordNonAbiProcessorOutputs = false;
  private String sourceLevel;
  private String targetLevel;

  private TestCompiler classpathCompiler;
  private BuckJavacTask javacTask;
  private boolean useFrontendOnlyJavacTask = false;
  private boolean allowCompilationErrors = false;
  private final Set<String> classpath = new LinkedHashSet<>();

  public void addClasspathFileContents(String fileName, String... lines) throws IOException {
    if (javacTask != null) {
      throw new AssertionError("Can't add contents after creating the task");
    }

    getClasspathCompiler().addSourceFileContents(fileName, lines);
  }

  private TestCompiler getClasspathCompiler() {
    if (classpathCompiler == null) {
      classpathCompiler = new TestCompiler();
      try {
        classpathCompiler.before();
      } catch (Throwable throwable) {
        throw new AssertionError(throwable);
      }
      classpath.add(classpathCompiler.getOutputDir());
    }

    return classpathCompiler;
  }

  public void addClasspathSourceFile(Path file) throws IOException {
    if (javacTask != null) {
      throw new AssertionError("Can't add contents after creating the task");
    }

    getClasspathCompiler().addSourceFile(file);
  }

  public void addClasspath(Collection<Path> paths) {
    paths.stream().map(Path::toString).forEach(classpath::add);
  }

  public void setManifest(DeterministicManifest manifest) throws IOException {
    File metaInfDir = outputFolder.newFolder("META-INF");
    File manifestFile = new File(metaInfDir, "MANIFEST.MF");

    try (FileOutputStream out = new FileOutputStream(manifestFile)) {
      manifest.write(out);
    }
  }

  public void addSourceFileContents(String fileName, String... lines) throws IOException {
    if (javacTask != null) {
      throw new AssertionError("Can't add contents after creating the task");
    }
    Path sourceFilePath = inputFolder.getRoot().toPath().resolve(fileName);

    sourceFilePath.toFile().getParentFile().mkdirs();
    Files.write(sourceFilePath, Arrays.asList(lines), StandardCharsets.UTF_8);

    fileManager.getJavaFileObjects(sourceFilePath.toFile()).forEach(sourceFiles::add);
  }

  public void addSourceFile(Path file) throws IOException {
    Path outputFile = outputFolder.getRoot().toPath().resolve(file.getFileName());
    ByteStreams.copy(Files.newInputStream(file), Files.newOutputStream(outputFile));

    fileManager.getJavaFileObjects(outputFile.toFile()).forEach(sourceFiles::add);
  }

  public void useFrontendOnlyJavacTask() {
    if (javacTask != null) {
      throw new AssertionError("Can't change the task type after creating it");
    }

    this.useFrontendOnlyJavacTask = true;
  }

  public JavaFileManager getFileManager() {
    return fileManager;
  }

  public void setTaskListener(TaskListener taskListener) {
    getJavacTask().setTaskListener(taskListener);
  }

  public void addPostEnterCallback(Consumer<Set<Element>> callback) {
    getJavacTask().addPostEnterCallback(callback);
  }

  public void addPlugin(BuckJavacPlugin plugin, String... args) {
    BuckJavacTask task = getJavacTask();

    task.addPlugin(plugin, args);
  }

  public void addCompilerOptions(List<String> options) {
    additionalOptions.addAll(options);
  }

  public void setProcessors(List<Processor> processors) {
    List<Processor> allProcessors = new ArrayList<>(processors);
    allProcessors.addAll(addedProcessors);
    getJavacTask().setProcessors(allProcessors);
  }

  /**
   * Runs {@code processor} in addition to the processors passed to {@link #setProcessors}. The
   * types that a processor which does not affect the ABI generates are recorded as in a library
   * compile, and {@link #getTypesFromNonAbiProcessors} returns them.
   */
  public void addProcessor(Processor processor, boolean doesNotAffectAbi) {
    if (javacTask != null) {
      throw new AssertionError("Can't add processors after creating the task");
    }
    if (doesNotAffectAbi) {
      addedProcessors.add(nonAbiProcessorOutputs.wrap(processor));
      recordNonAbiProcessorOutputs = true;
    } else {
      addedProcessors.add(processor);
    }
  }

  public Set<String> getTypesFromNonAbiProcessors() {
    return nonAbiProcessorOutputs.getGeneratedTypes();
  }

  /**
   * Records types as the library compile does for a generated-source archive that only processors
   * which do not affect the ABI produced, such as KSP output when every KSP processor is so.
   */
  public void recordTypesFromNonAbiGeneratedSources(Collection<String> typeNames) {
    nonAbiProcessorOutputs.recordGeneratedTypes(typeNames);
  }

  public void setAllowCompilationErrors(boolean allowCompileErrors) {
    this.allowCompilationErrors = allowCompileErrors;
  }

  public void setSourceLevel(String sourceLevel) {
    this.sourceLevel = sourceLevel;
  }

  public void setTargetLevel(String targetLevel) {
    this.targetLevel = targetLevel;
  }

  public Iterable<? extends CompilationUnitTree> parse() throws IOException {
    Iterable<? extends CompilationUnitTree> result = getJavacTask().parse();
    if (!allowCompilationErrors && !diagnosticCollector.getDiagnosticMessages().isEmpty()) {
      fail("Compilation failed! Diagnostics:\n" + String.join("\n", getDiagnosticMessages()));
    }
    return result;
  }

  public Iterable<? extends TypeElement> enter() throws IOException {
    BuckJavacTask javacTask = getJavacTask();

    try {
      @SuppressWarnings("unchecked")
      Iterable<? extends TypeElement> result =
          (Iterable<? extends TypeElement>)
              javacTask.getClass().getMethod("enter").invoke(javacTask);
      return result;
    } catch (IllegalAccessException | NoSuchMethodException e) {
      throw new AssertionError(e);
    } catch (InvocationTargetException e) {
      Throwable cause = e.getCause();
      if (cause instanceof IOException) {
        throw (IOException) cause;
      } else if (!getErrorMessages().isEmpty()) {
        return Collections.emptyList();
      }

      throw new AssertionError(e);
    } finally {
      if (!allowCompilationErrors && !diagnosticCollector.getErrorMessages().isEmpty()) {
        fail("Compilation failed! Diagnostics:\n" + String.join("\n", getDiagnosticMessages()));
      }
    }
  }

  public void compile() {
    boolean success = getJavacTask().call();
    if (!allowCompilationErrors) {
      if (!success) {
        fail("Compilation failed! Diagnostics:\n" + String.join("\n", getDiagnosticMessages()));
      }
      assertTrue("Compilation encountered errors", success);
    }
  }

  public List<String> getDiagnosticMessages() {
    return diagnosticCollector.getDiagnosticMessages();
  }

  public List<String> getErrorMessages() {
    return diagnosticCollector.getErrorMessages();
  }

  public List<String> getNoteMessages() {
    return diagnosticCollector.getNoteMessages();
  }

  public Classes getClasses() {
    return classes;
  }

  public ElementsExtended getElements() {
    return getJavacTask().getElements();
  }

  public Trees getTrees() {
    BuckJavacTask javacTask = getJavacTask();
    return javacTask.getTrees();
  }

  public Types getTypes() {
    return getJavacTask().getTypes();
  }

  public Messager getMessager() {
    return new TreesMessager(getTrees());
  }

  public BuckJavacTask getJavacTask() {
    if (javacTask == null) {
      compileClasspath();

      List<String> options = new ArrayList<>(additionalOptions);
      options.add("-d");
      options.add(outputFolder.getRoot().toString());
      if (!classpath.isEmpty()) {
        options.add("-cp");
        options.add(Joiner.on(File.pathSeparatorChar).join(classpath));
      }
      if (sourceLevel != null) {
        options.add("-source");
        options.add(sourceLevel);
      }
      if (targetLevel != null) {
        options.add("-target");
        options.add(targetLevel);
      }

      ErrorSuppressingDiagnosticListener errorSuppressingDiagnosticListener =
          new ErrorSuppressingDiagnosticListener(diagnosticCollector);
      JavacTask innerTask =
          (JavacTask)
              javaCompiler.getTask(
                  null,
                  recordNonAbiProcessorOutputs
                      ? new OutputRecordingFileManager(fileManager, nonAbiProcessorOutputs)
                      : fileManager,
                  useFrontendOnlyJavacTask
                      ? errorSuppressingDiagnosticListener
                      : diagnosticCollector,
                  options,
                  null,
                  sourceFiles);

      if (useFrontendOnlyJavacTask) {
        javacTask = new FrontendOnlyJavacTask(innerTask);
        errorSuppressingDiagnosticListener.setTask(innerTask);
      } else {
        javacTask = new BuckJavacTask(innerTask);
      }
      javacTask.setProcessors(addedProcessors);
    }

    return javacTask;
  }

  private String getOutputDir() {
    return outputFolder.getRoot().toString();
  }

  private void compileClasspath() {
    if (classpathCompiler == null) {
      return;
    }

    classpathCompiler.compile();
    assertThat(classpathCompiler.getDiagnosticMessages(), Matchers.empty());
  }

  public void init() {
    try {
      before();
    } catch (Throwable throwable) {
      throw new AssertionError(throwable);
    }
  }

  @Override
  protected void before() throws Throwable {
    inputFolder.create();
    outputFolder.create();
  }

  @Override
  protected void after() {
    if (classpathCompiler != null) {
      classpathCompiler.after();
    }
    outputFolder.delete();
    inputFolder.delete();
  }

  @Override
  public void close() {
    after();
  }

  /** Reports Java outputs to {@code outputs}, as the library compile's file manager does. */
  private static class OutputRecordingFileManager
      extends ForwardingJavaFileManager<StandardJavaFileManager> {
    private final NonAbiProcessorOutputs outputs;

    private OutputRecordingFileManager(
        StandardJavaFileManager fileManager, NonAbiProcessorOutputs outputs) {
      super(fileManager);
      this.outputs = outputs;
    }

    @Override
    public JavaFileObject getJavaFileForOutput(
        Location location, String className, JavaFileObject.Kind kind, FileObject sibling)
        throws IOException {
      JavaFileObject output = super.getJavaFileForOutput(location, className, kind, sibling);
      outputs.onJavaFileForOutput(className, kind);
      return output;
    }
  }

  /**
   * There's an issue with using the built in {@link javax.tools.DiagnosticCollector}. Grabbing the
   * {@link Diagnostic}s after compilation can lead to incorrect error messages. The references to
   * info that make up the Diagnostic's error message string may be GC-ed by the time we request the
   * message. To work around this, we use our own DiagnosticCollector that grabs the string of the
   * diagnostic at the time its reported and collect that instead.
   */
  private static class DiagnosticMessageCollector<S> implements DiagnosticListener<S> {
    private final List<Diagnostic<? extends S>> diagnostics = new ArrayList<>();

    @Override
    public void report(Diagnostic<? extends S> diagnostic) {
      diagnostics.add(diagnostic);
    }

    private List<String> getDiagnosticMessages() {
      return diagnostics.stream().map(Diagnostic::toString).collect(Collectors.toList());
    }

    private List<String> getErrorMessages() {
      return diagnostics.stream()
          .filter(d -> d.getKind() == Diagnostic.Kind.ERROR)
          .map(Diagnostic::toString)
          .collect(Collectors.toList());
    }

    private List<String> getNoteMessages() {
      return diagnostics.stream()
          .filter(d -> d.getKind() == Diagnostic.Kind.NOTE)
          .map(Diagnostic::toString)
          .collect(Collectors.toList());
    }
  }
}

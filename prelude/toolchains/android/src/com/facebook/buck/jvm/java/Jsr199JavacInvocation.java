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

import static com.facebook.buck.jvm.java.abi.AbiGenerationModeUtils.getDiagnosticKindForSourceOnlyAbiCompatibility;
import static com.google.common.util.concurrent.MoreExecutors.directExecutor;

import com.facebook.buck.cd.model.java.AbiGenerationMode;
import com.facebook.buck.core.filesystems.AbsPath;
import com.facebook.buck.core.filesystems.RelPath;
import com.facebook.buck.core.util.log.Logger;
import com.facebook.buck.io.filesystem.impl.ProjectFilesystemUtils;
import com.facebook.buck.jvm.core.BuildTargetValue;
import com.facebook.buck.jvm.java.abi.SourceBasedAbiStubber;
import com.facebook.buck.jvm.java.abi.SourceVersionUtils;
import com.facebook.buck.jvm.java.abi.StubGenerator;
import com.facebook.buck.jvm.java.abi.source.api.FrontendOnlyJavacTaskProxy;
import com.facebook.buck.jvm.java.abi.source.api.NonAbiProcessorOutputs;
import com.facebook.buck.jvm.java.abi.source.api.SourceOnlyAbiRuleInfoFactory;
import com.facebook.buck.jvm.java.abi.source.api.StopCompilation;
import com.facebook.buck.jvm.java.plugin.PluginLoader;
import com.facebook.buck.jvm.java.plugin.api.BuckJavacTaskProxy;
import com.facebook.buck.jvm.java.plugin.api.PluginClassLoader;
import com.facebook.buck.jvm.java.plugin.api.PluginClassLoaderFactory;
import com.facebook.buck.util.zip.JarBuilder;
import com.facebook.infer.annotation.Nullsafe;
import com.google.common.annotations.VisibleForTesting;
import com.google.common.base.Throwables;
import com.google.common.collect.ImmutableList;
import com.google.common.collect.ImmutableSortedSet;
import com.google.common.collect.Iterables;
import com.google.common.collect.Lists;
import com.google.common.util.concurrent.FutureCallback;
import com.google.common.util.concurrent.Futures;
import com.google.common.util.concurrent.ListeningExecutorService;
import com.google.common.util.concurrent.MoreExecutors;
import com.google.common.util.concurrent.SettableFuture;
import com.google.common.util.concurrent.ThreadFactoryBuilder;
import java.io.IOException;
import java.io.Writer;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Enumeration;
import java.util.List;
import java.util.Objects;
import java.util.Optional;
import java.util.Set;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executors;
import java.util.function.Function;
import java.util.function.Supplier;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;
import javax.lang.model.SourceVersion;
import javax.tools.Diagnostic;
import javax.tools.DiagnosticCollector;
import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import org.jspecify.annotations.Nullable;

/** JSR-199 javac invocation object created during java compilation. */
@Nullsafe(Nullsafe.Mode.LOCAL)
class Jsr199JavacInvocation implements ResolvedJavac.Invocation {

  private static final Logger LOG = Logger.get(Jsr199JavacInvocation.class);

  /**
   * The top-level type that a generated source entry such as {@code com/example/Foo.java} declares
   * under its file name. Another top-level type in the same file is not recorded, so the check
   * keeps reporting it.
   */
  @VisibleForTesting
  static String topLevelTypeOfSourceEntry(String entryName) {
    return entryName.substring(0, entryName.length() - ".java".length()).replace('/', '.');
  }

  private static final ListeningExecutorService THREAD_POOL =
      MoreExecutors.listeningDecorator(
          Executors.newCachedThreadPool(new ThreadFactoryBuilder().setNameFormat("javac").build()));

  private static final int SUCCESS_EXIT_CODE = 0;
  private static final int ERROR_EXIT_CODE = 1;

  static final String NO_JAVA_FILES_ERROR_MESSAGE =
      "No Java files provided for library compilation";

  private final Supplier<JavaCompiler> compilerConstructor;
  private final JavacExecutionContext context;
  private final BuildTargetValue invokingRule;
  private final CompilerOutputPathsValue compilerOutputPathsValue;
  private final AbiGenerationMode abiCompatibilityMode;
  private final ImmutableList<String> options;
  private final JavacPluginParams annotationProcessorParams;
  private final JavacPluginParams pluginParams;
  private final ImmutableSortedSet<RelPath> javaSourceFilePaths;
  private final RelPath pathToSrcsList;
  private final AbiGenerationMode abiGenerationMode;
  @Nullable private final JarParameters abiJarParameters;
  @Nullable private final JarParameters libraryJarParameters;
  @Nullable private final SourceOnlyAbiRuleInfoFactory ruleInfoFactory;
  private final ImmutableList<RelPath> localClassDirectories;
  private final boolean trackClassUsage;

  @Nullable private CompilerWorker worker;

  public Jsr199JavacInvocation(
      Supplier<JavaCompiler> compilerConstructor,
      JavacExecutionContext context,
      BuildTargetValue invokingRule,
      CompilerOutputPathsValue compilerOutputPathsValue,
      ImmutableList<String> options,
      JavacPluginParams annotationProcessorParams,
      JavacPluginParams pluginParams,
      ImmutableSortedSet<RelPath> javaSourceFilePaths,
      RelPath pathToSrcsList,
      boolean trackClassUsage,
      @Nullable JarParameters abiJarParameters,
      @Nullable JarParameters libraryJarParameters,
      AbiGenerationMode abiGenerationMode,
      AbiGenerationMode abiCompatibilityMode,
      @Nullable SourceOnlyAbiRuleInfoFactory ruleInfoFactory,
      ImmutableList<RelPath> localClassDirectories) {
    this.compilerConstructor = compilerConstructor;
    this.context = context;
    this.invokingRule = invokingRule;
    this.compilerOutputPathsValue = compilerOutputPathsValue;
    this.abiCompatibilityMode = abiCompatibilityMode;
    this.options = options;
    this.annotationProcessorParams = annotationProcessorParams;
    this.pluginParams = pluginParams;
    this.javaSourceFilePaths = javaSourceFilePaths;
    this.pathToSrcsList = pathToSrcsList;
    this.trackClassUsage = trackClassUsage;
    this.abiJarParameters = abiJarParameters;
    this.libraryJarParameters = libraryJarParameters;
    this.abiGenerationMode = abiGenerationMode;
    this.ruleInfoFactory = ruleInfoFactory;
    this.localClassDirectories = localClassDirectories;
  }

  @Override
  public int buildSourceOnlyAbiJar(boolean isMixedModule) throws InterruptedException {
    return getWorker()
        .buildSourceOnlyAbiJar(
            compilerOutputPathsValue.getSourceOnlyAbiCompilerOutputPath().getOutputJarDirPath(),
            isMixedModule);
  }

  @Override
  public int buildSourceAbiJar() throws InterruptedException {
    return getWorker()
        .buildSourceAbiJar(
            compilerOutputPathsValue.getSourceAbiCompilerOutputPath().getOutputJarDirPath());
  }

  @Override
  public boolean foundNoSourceFiles() {
    return worker != null && worker.foundNoSourceFiles;
  }

  @Override
  public int buildClasses() throws InterruptedException {
    // write javaSourceFilePaths to classes file
    // for buck user to have a list of all .java files to be compiled
    // since we do not print them out to console in case of error
    try {
      AbsPath ruleCellRoot = context.getRuleCellRoot();

      ProjectFilesystemUtils.writeLinesToPath(
          ruleCellRoot,
          () ->
              javaSourceFilePaths.stream()
                  .map(Object::toString)
                  .map(ResolvedJavac.ARGFILES_ESCAPER)
                  .iterator(),
          pathToSrcsList.getPath());
    } catch (IOException e) {
      throw new RuntimeException("Error writing list of .java files to compile.", e);
    }

    return getWorker().buildClasses();
  }

  private CompilerWorker getWorker() {
    if (worker == null) {
      worker = new CompilerWorker(THREAD_POOL);
    }

    return worker;
  }

  @Override
  public void close() {
    // Must close the worker first so that the compiler has a chance to exit.
    if (worker != null) {
      worker.close();
      worker = null;
    }
  }

  private class CompilerWorker implements AutoCloseable {

    private final ListeningExecutorService executor;

    private final SettableFuture<Integer> compilerResult = SettableFuture.create();
    private final SettableFuture<Boolean> shouldCompileFullJar = SettableFuture.create();
    private final DiagnosticCollector<JavaFileObject> diagnostics = new DiagnosticCollector<>();
    private final List<AutoCloseable> closeables = new ArrayList<>();

    @Nullable private BuckJavacTaskProxy lazyJavacTask;

    @Nullable private String compilerThreadName;
    @Nullable private JavaInMemoryFileManager inMemoryFileManager;
    @Nullable private final ClassUsageTracker classUsageTracker;
    @Nullable private final CompilerClassToSourceMap classToSourceMap;
    private volatile boolean foundNoSourceFiles;

    private CompilerWorker(ListeningExecutorService executor) {
      this.executor = executor;
      this.classUsageTracker = trackClassUsage ? new ClassUsageTracker() : null;
      this.classToSourceMap =
          invokingRule.isLibraryJar()
                  && compilerOutputPathsValue
                          .getLibraryCompilerOutputPath()
                          .getCompilerClassToSourceMap()
                      != null
              ? new CompilerClassToSourceMap()
              : null;
    }

    public int buildSourceOnlyAbiJar(RelPath outputJarDirPath, boolean isMixedModule)
        throws InterruptedException {
      return buildAbiJar(true, outputJarDirPath, isMixedModule);
    }

    public int buildSourceAbiJar(RelPath outputJarDirPath) throws InterruptedException {
      return buildAbiJar(false, outputJarDirPath, false);
    }

    private int buildAbiJar(
        boolean buildSourceOnlyAbi, RelPath outputJarDirPath, boolean isMixedModule)
        throws InterruptedException {
      SettableFuture<Integer> abiResult = SettableFuture.create();
      // abi is ready when compiler task finished
      Futures.addCallback(
          compilerResult,
          new FutureCallback<>() {
            @Override
            public void onSuccess(@Nullable Integer exitCode) {
              abiResult.set(exitCode);
            }

            @Override
            public void onFailure(Throwable t) {
              // Propagate failure
              abiResult.setException(t);
            }
          },
          directExecutor());

      JarParameters jarParameters = Objects.requireNonNull(abiJarParameters);
      BuckJavacTaskProxy javacTask = getJavacTask(buildSourceOnlyAbi);
      if (buildSourceOnlyAbi) {
        javacTask
            .getElements()
            .setLocalClassDirectories(
                localClassDirectories.stream()
                    .map(
                        directory ->
                            ProjectFilesystemUtils.getPathForRelativePath(
                                context.getRuleCellRoot(), directory))
                    .collect(ImmutableList.toImmutableList()));
      }
      // abi could be ready when compiler phase finished
      javacTask.addPostEnterCallback(
          topLevelTypes -> {
            try {
              AbsPath ruleCellRoot = context.getRuleCellRoot();
              if (buildSuccessful()) {
                // Only attempt to build stubs if the build is successful so far; errors can
                // put javac into an unknown state.
                JarBuilder jarBuilder = null;
                if (!isMixedModule) {
                  jarBuilder = newJarBuilder(jarParameters).setShouldHashEntries(true);
                }
                StubGenerator stubGenerator =
                    new StubGenerator(
                        getTargetVersion(options),
                        javacTask.getElements(),
                        javacTask.getTypes(),
                        isMixedModule
                            ? new DowngradeMissingAnnotationErrorMessager(javacTask.getMessager())
                            : javacTask.getMessager(),
                        jarBuilder,
                        abiCompatibilityMode,
                        options.contains("-parameters"),
                        false,
                        isMixedModule
                            ? Objects.requireNonNull(abiJarParameters)
                                .getEntriesToJar()
                                .first()
                                .toAbsolutePath()
                            : null);
                stubGenerator.generate(topLevelTypes);

                if (!isMixedModule) {
                  Objects.requireNonNull(jarBuilder)
                      .createJarFile(
                          ProjectFilesystemUtils.getPathForRelativePath(
                              ruleCellRoot, jarParameters.getJarPath()));
                }
              }

              debugLogDiagnostics();
              int exitCode;
              if (buildSuccessful()) {
                if (classUsageTracker != null) {
                  new DefaultClassUsageFileWriter()
                      .writeFile(
                          classUsageTracker.getClassUsageMap(),
                          CompilerOutputPaths.getJavaDepFilePath(outputJarDirPath),
                          ruleCellRoot,
                          context.getConfiguredBuckOut());
                }
                exitCode = SUCCESS_EXIT_CODE;
              } else {
                reportDiagnosticsToUser();
                exitCode = ERROR_EXIT_CODE;
              }

              boolean waitingForPipeline = needToWaitForPipeline();
              // abi result is ready.
              abiResult.set(exitCode);

              if (waitingForPipeline) {
                // Blocks till `shouldCompileFullJar` is set
                switchToFullJarIfRequested();
              }

            } catch (IOException e) {
              abiResult.setException(e);
            } catch (InterruptedException | ExecutionException e) {
              // These come from the `shouldCompileFullJar.get()` in the
              // `switchToFullJarIfRequested()`, which should never throw
              throw new AssertionError(e);
            }
          });

      try {
        String threadName = startCompiler(javacTask);
        return Objects.requireNonNull(abiResult.get());
      } catch (ExecutionException e) {
        Throwables.throwIfUnchecked(Objects.requireNonNull(e.getCause()));
        throw new RuntimeException("Failed to generate abi: %s", e.getCause());
      }
    }

    private boolean needToWaitForPipeline() {
      return invokingRule.isSourceAbi();
    }

    private void switchToFullJarIfRequested() throws InterruptedException, ExecutionException {
      if (!Objects.requireNonNull(shouldCompileFullJar.get())) {
        throw new StopCompilation();
      }
    }

    public int buildClasses() throws InterruptedException {
      shouldCompileFullJar.set(true);
      try {
        String threadName = startCompiler(getJavacTask(false));
        return Objects.requireNonNull(compilerResult.get());
      } catch (ExecutionException e) {
        Throwables.throwIfUnchecked(Objects.requireNonNull(e.getCause()));
        throw new RuntimeException("Failed to compile", e.getCause());
      }
    }

    /**
     * Returns a snapshot of the diagnostics gathered so far. Formatting a diagnostic can make javac
     * lazily complete an annotation type and report a new diagnostic into the collector, so
     * iterating the collector's live view directly risks a ConcurrentModificationException on the
     * compiler thread. Iterate this copy instead.
     */
    private List<Diagnostic<? extends JavaFileObject>> diagnosticsSnapshot() {
      return new ArrayList<>(diagnostics.getDiagnostics());
    }

    private void debugLogDiagnostics() {
      for (Diagnostic<? extends JavaFileObject> diagnostic : diagnosticsSnapshot()) {
        LOG.debug("javac: %s", DiagnosticPrettyPrinter.format(diagnostic));
      }
    }

    private void reportDiagnosticsToUser() {
      if (context.getVerbosity().shouldPrintStandardInformation()) {
        List<Diagnostic<? extends JavaFileObject>> cleanDiagnostics =
            DiagnosticCleaner.clean(diagnosticsSnapshot());

        int numErrors = 0;
        int numWarnings = 0;
        for (Diagnostic<? extends JavaFileObject> diagnostic : cleanDiagnostics) {
          Diagnostic.Kind kind = diagnostic.getKind();
          if (kind == Diagnostic.Kind.ERROR) {
            ++numErrors;
          } else if (kind == Diagnostic.Kind.WARNING || kind == Diagnostic.Kind.MANDATORY_WARNING) {
            ++numWarnings;
          }

          context
              .getStdErr()
              .println(
                  DiagnosticPrettyPrinter.format(
                      diagnostic, Optional.of(context.getRuleCellRoot())));
        }

        if (numErrors > 0 || numWarnings > 0) {
          context.getStdErr().printf("Errors: %d. Warnings: %d.%n", numErrors, numWarnings);
        }
      }
    }

    private boolean buildSuccessful() {
      return diagnosticsSnapshot().stream()
          .noneMatch(diag -> diag.getKind() == Diagnostic.Kind.ERROR);
    }

    private void addCloseable(Object maybeCloseable) {
      if (maybeCloseable instanceof AutoCloseable) {
        closeables.add((AutoCloseable) maybeCloseable);
      }
    }

    @Override
    public void close() {
      if (!compilerResult.isDone()) {
        // Make sure `.get()` won't hang forever if `compilerResult` is not initialized.
        // Note, `set` is no-op is `.setFuture` is already called.
        compilerResult.set(ERROR_EXIT_CODE);

        shouldCompileFullJar.set(false);
        try {
          compilerResult.get();
        } catch (InterruptedException e) {
          Thread.currentThread().interrupt();
        } catch (ExecutionException e) {
          throw new AssertionError(e);
        }
      }
    }

    private String startCompiler(BuckJavacTaskProxy javacTask)
        throws ExecutionException, InterruptedException {
      if (compilerThreadName == null) {
        SettableFuture<String> threadName = SettableFuture.create();
        compilerResult.setFuture(executor.submit(() -> runCompilerTask(javacTask, threadName)));
        compilerThreadName = Objects.requireNonNull(threadName.get());
      }
      return compilerThreadName;
    }

    private int runCompilerTask(BuckJavacTaskProxy javacTask, SettableFuture<String> threadName)
        throws IOException {
      threadName.set(Thread.currentThread().getName());
      String fullyQualifiedName = invokingRule.getFullyQualifiedName();
      try {
        boolean success = false;
        try {
          success = javacTask.call();
        } catch (IllegalStateException ex) {
          String message = Objects.requireNonNull(ex.getLocalizedMessage());
          if (message.equals("no source files") || message.equals("error: no source files")) {
            success = true;
            foundNoSourceFiles = true;
          }
        }
        if (javacTask instanceof FrontendOnlyJavacTaskProxy) {
          if (success) {
            return SUCCESS_EXIT_CODE;
          } else {
            debugLogDiagnostics();
            reportDiagnosticsToUser();
            return ERROR_EXIT_CODE;
          }
        }

        debugLogDiagnostics();

        AbsPath ruleCellRoot = context.getRuleCellRoot();
        if (success && buildSuccessful()) {
          if (abiGenerationMode == AbiGenerationMode.MIGRATING_TO_SOURCE_ONLY
              && ruleInfoFactory != null
              && ruleInfoFactory.shouldValidateInheritedMemberTypes()) {
            reportDiagnosticsToUser();
          }
          if (classUsageTracker != null) {
            new DefaultClassUsageFileWriter()
                .writeFile(
                    classUsageTracker.getClassUsageMap(),
                    CompilerOutputPaths.getJavaDepFilePath(
                        compilerOutputPathsValue
                            .getLibraryCompilerOutputPath()
                            .getOutputJarDirPath()),
                    ruleCellRoot,
                    context.getConfiguredBuckOut());
          }
        } else {
          reportDiagnosticsToUser();
          return ERROR_EXIT_CODE;
        }

        if (classToSourceMap != null) {
          Path mapPath =
              ruleCellRoot
                  .resolve(
                      compilerOutputPathsValue.getLibraryCompilerOutputPath().getWorkingDirectory())
                  .getPath()
                  .resolve(CompilerClassToSourceMap.JAVA_FILE_NAME);
          try {
            classToSourceMap.write(mapPath);
          } catch (IOException e) {
            throw new IOException("Failed to write compiler class-to-source map: " + mapPath, e);
          }
        }

        if (libraryJarParameters == null) {
          return SUCCESS_EXIT_CODE;
        }

        newJarBuilder(libraryJarParameters)
            .createJarFile(
                Objects.requireNonNull(
                    ProjectFilesystemUtils.getPathForRelativePath(
                        ruleCellRoot, libraryJarParameters.getJarPath())));

        return SUCCESS_EXIT_CODE;
      } catch (RuntimeException e) {
        if (e.getCause() instanceof StopCompilation) {
          return SUCCESS_EXIT_CODE;
        } else if (javacTask instanceof FrontendOnlyJavacTaskProxy) {
          throw new RuntimeException(
              String.format(
                  "The compiler crashed attempting to generate a source-only ABI: %s.\n"
                      + "Try building %s instead and fixing any errors that are emitted.\n"
                      + "If there are none, file an issue, with the crash trace from the log.\n",
                  fullyQualifiedName,
                  compilerOutputPathsValue.getLibraryTargetFullyQualifiedName()),
              e);
        } else {
          throw new RuntimeException(e.getCause() != null ? e.getCause() : e);
        }
      } finally {
        for (AutoCloseable closeable : Lists.reverse(closeables)) {
          try {
            closeable.close();
          } catch (Exception e) {
            LOG.warn(e, "Unable to close %s; we may be leaking memory.", closeable);
          }
        }
      }
    }

    private BuckJavacTaskProxy getJavacTask(boolean generatingSourceOnlyAbi) {
      if (lazyJavacTask == null) {
        try {
          JavaCompiler compiler = compilerConstructor.get();

          StandardJavaFileManager standardFileManager =
              compiler.getStandardFileManager(null, null, null);
          addCloseable(standardFileManager);

          // Ensure plugins are loaded from their own classloader.
          PluginFactory pluginFactory =
              new PluginFactory(
                  compiler.getClass().getClassLoader(), context.getClassLoaderCache());

          PluginLoaderJavaFileManager fileManager;
          AbsPath ruleCellRoot = context.getRuleCellRoot();
          if (libraryJarParameters != null) {
            Path directToJarPath =
                ProjectFilesystemUtils.getPathForRelativePath(
                    ruleCellRoot, libraryJarParameters.getJarPath());
            inMemoryFileManager =
                new JavaInMemoryFileManager(
                    standardFileManager,
                    directToJarPath,
                    libraryJarParameters.getRemoveEntryPredicate());
            addCloseable(inMemoryFileManager);
            fileManager =
                new PluginLoaderJavaFileManager(
                    context, inMemoryFileManager, pluginFactory, pluginParams);
          } else {
            inMemoryFileManager = null;
            fileManager =
                new PluginLoaderJavaFileManager(
                    context, standardFileManager, pluginFactory, pluginParams);
          }

          Iterable<? extends JavaFileObject> compilationUnits;
          List<String> typesFromNonAbiArchives = new ArrayList<>();
          try {
            compilationUnits =
                createCompilationUnits(
                    fileManager,
                    ruleCellRoot::resolve,
                    javaSourceFilePaths,
                    ruleInfoFactory == null
                        ? List.of()
                        : ruleInfoFactory.getNonAbiGeneratedSourceArchives(),
                    typesFromNonAbiArchives);
            compilationUnits.forEach(this::addCloseable);
          } catch (IOException e) {
            LOG.warn(e, "Error building compilation units");
            throw e;
          }

          List<String> classNamesForAnnotationProcessing = ImmutableList.of();
          Writer compilerOutputWriter = new java.io.PrintWriter(context.getStdErr());
          PluginClassLoaderFactory loaderFactory =
              PluginLoader.newFactory(context.getClassLoaderCache());

          ListenableFileManager wrappedFileManager =
              new ListenableFileManager(fileManager, classToSourceMap, ruleCellRoot.getPath());
          if (classUsageTracker != null) {
            wrappedFileManager.addListener(classUsageTracker);
          }
          BuckJavacTaskProxy javacTask;
          if (generatingSourceOnlyAbi) {
            javacTask =
                FrontendOnlyJavacTaskProxy.getTask(
                    loaderFactory,
                    compiler,
                    compilerOutputWriter,
                    wrappedFileManager,
                    diagnostics,
                    options,
                    classNamesForAnnotationProcessing,
                    compilationUnits);
          } else {
            javacTask =
                BuckJavacTaskProxy.getTask(
                    loaderFactory,
                    compiler,
                    compilerOutputWriter,
                    wrappedFileManager,
                    diagnostics,
                    options,
                    classNamesForAnnotationProcessing,
                    compilationUnits);
          }

          PluginClassLoader pluginLoader = loaderFactory.getPluginClassLoader(javacTask);

          Diagnostic.Kind diagnosticKind =
              getDiagnosticKindForSourceOnlyAbiCompatibility(abiGenerationMode);
          NonAbiProcessorOutputs nonAbiProcessorOutputs = null;
          if (diagnosticKind != null
              && !generatingSourceOnlyAbi
              && ruleInfoFactory != null
              && ruleInfoFactory.shouldValidateInheritedMemberTypes()) {
            nonAbiProcessorOutputs = new NonAbiProcessorOutputs();
            nonAbiProcessorOutputs.recordGeneratedTypes(typesFromNonAbiArchives);
            wrappedFileManager.setNonAbiProcessorOutputs(nonAbiProcessorOutputs);
            javacTask.addTaskListener(
                SourceBasedAbiStubber.newInheritedMemberTypeValidatingTaskListener(
                    pluginLoader,
                    javacTask,
                    ruleInfoFactory.create(fileManager),
                    () ->
                        diagnosticsSnapshot().stream()
                            .anyMatch(diagnostic -> diagnostic.getKind() == Diagnostic.Kind.ERROR),
                    diagnosticKind,
                    nonAbiProcessorOutputs.getGeneratedTypes(),
                    wrappedFileManager::runUntracked));
          }

          // Ensure annotation processors are loaded from their own classloader. If we don't do
          // this, then the evidence suggests that they get one polluted with Buck's own classpath,
          // which means that libraries that have dependencies on different versions of Buck's deps
          // may choke with novel errors that don't occur on the command line.
          AnnotationProcessorFactory processorFactory =
              new AnnotationProcessorFactory(
                  compiler.getClass().getClassLoader(),
                  context.getClassLoaderCache(),
                  invokingRule.getFullyQualifiedName());
          addCloseable(processorFactory);

          javacTask.setProcessors(
              processorFactory.createProcessors(
                  context, annotationProcessorParams, nonAbiProcessorOutputs));
          lazyJavacTask = javacTask;
        } catch (IOException e) {
          LOG.error(e);
          throw new RuntimeException("IOException during compilation", e);
        }
      }

      return lazyJavacTask;
    }

    private JarBuilder newJarBuilder(JarParameters jarParameters) {
      JarBuilder jarBuilder = new JarBuilder();
      Objects.requireNonNull(inMemoryFileManager).writeToJar(jarBuilder);
      AbsPath rootPath = context.getRuleCellRoot();
      return jarBuilder
          .setEntriesToJar(jarParameters.getEntriesToJar().stream().map(rootPath::resolve))
          .setOverrideEntriesToJar(
              jarParameters.getOverrideEntriesToJar().stream().map(rootPath::resolve))
          .setMainClass(jarParameters.getMainClass().orElse(null))
          .setManifestFile(
              jarParameters
                  .getManifestFile()
                  .map(rootPath::resolve)
                  .map(AbsPath::getPath)
                  .orElse(null))
          .setShouldMergeManifests(true)
          .setRemoveEntryPredicate(jarParameters.getRemoveEntryPredicate());
    }

    private Iterable<? extends JavaFileObject> createCompilationUnits(
        StandardJavaFileManager fileManager,
        Function<RelPath, AbsPath> absolutifier,
        Set<RelPath> javaSourceFilePaths,
        List<Path> nonAbiGeneratedSourceArchives,
        List<String> typesFromNonAbiArchives)
        throws IOException {
      List<JavaFileObject> compilationUnits = new ArrayList<>();
      boolean seenZipOrJarSources = false;
      for (RelPath path : javaSourceFilePaths) {
        String pathString = path.toString();
        if (pathString.endsWith(".java")) {
          // For an ordinary .java file, create a corresponding JavaFileObject.
          Iterable<? extends JavaFileObject> javaFileObjects =
              fileManager.getJavaFileObjects(absolutifier.apply(path).toFile());
          compilationUnits.add(Iterables.getOnlyElement(javaFileObjects));
        } else if (pathString.endsWith(JavaPaths.SRC_ZIP)
            || pathString.endsWith(JavaPaths.SRC_JAR)) {
          // For a Zip of .java files, create a JavaFileObject for each .java entry.
          AbsPath archive = absolutifier.apply(path);
          Path normalizedArchive = archive.getPath().toAbsolutePath().normalize();
          boolean nonAbiArchive =
              nonAbiGeneratedSourceArchives.stream()
                  .anyMatch(p -> p.toAbsolutePath().normalize().equals(normalizedArchive));
          ZipFile zipFile = new ZipFile(archive.toFile());
          boolean hasZipFileBeenUsed = false;
          seenZipOrJarSources = true;
          for (Enumeration<? extends ZipEntry> entries = zipFile.entries();
              entries.hasMoreElements(); ) {
            ZipEntry entry = entries.nextElement();
            if (!entry.getName().endsWith(".java")) {
              continue;
            }

            hasZipFileBeenUsed = true;
            compilationUnits.add(new ZipEntryJavaFileObject(zipFile, entry));
            if (nonAbiArchive) {
              typesFromNonAbiArchives.add(topLevelTypeOfSourceEntry(entry.getName()));
            }
          }

          if (!hasZipFileBeenUsed) {
            zipFile.close();
          }
        } else {
          throw new RuntimeException(
              String.format(
                  "Unexpected file in java source paths: %s. Only .java files, .src.zip files, "
                      + "and .src.jar files are allowed.",
                  pathString));
        }
      }

      // Bail now if none of the given files were Java files - we don't want to run non-Java files
      // through javac and it's unlikely that this was the user's intention.
      //
      // If we've seen a source zip file that was empty, allow it. Annotation processor rules
      // generate zip files of java sources which may not contain any java files if there were no
      // annotations to process. Since this process is automated, it doesn't make sense to raise
      // a human-facing error message in that case.
      if (!seenZipOrJarSources && !javaSourceFilePaths.isEmpty() && compilationUnits.isEmpty()) {
        throw new RuntimeException(NO_JAVA_FILES_ERROR_MESSAGE);
      }
      return compilationUnits;
    }
  }

  private static SourceVersion getTargetVersion(Iterable<String> options) {
    boolean foundTarget = false;
    for (String option : options) {
      if (option.equals("-target")) {
        foundTarget = true;
      } else if (foundTarget) {
        return SourceVersionUtils.getSourceVersionFromTarget(option);
      }
    }

    throw new AssertionError("Unreachable code");
  }
}
